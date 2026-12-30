//! Replacing what the window has open with another workspace, a file or a script's target, or
//! with the welcome view. An answer may come long after its question, so each one starts over
//! with what was agreed, and what began meanwhile is asked about before anything closes.

use super::*;
use crate::record_form::OpenField;

/// What the questions say drops the work when a file is opened over it.
pub(super) const OPENING: &str = "Opening a file";

/// What replaces the open workspace.
pub(super) enum Open {
    Welcome,
    Workspace(PathBuf),
    /// A database file or a script. A newer one that waits on its question takes its place.
    File(PathBuf),
    Script(ScriptOpen),
}

/// A script's `text`, read from `script`, on its way to the target picked for it.
pub(super) struct ScriptOpen {
    pub(super) target: ScriptTarget,
    pub(super) script: PathBuf,
    pub(super) text: String,
}

/// One way out of the open workspace, carried from answer to answer.
pub(super) struct Exit {
    /// What the questions name as ending the work.
    pub(super) verb: &'static str,
    /// The folder of the workspace being left, None when none was open.
    pub(super) dir: Option<PathBuf>,
    /// What opens in its place, which must still open when the work goes.
    pub(super) into: Open,
}

// Stages what is typed in `tab`'s open cell and field editors, so it counts as an edit; the
// fields whose text cannot be staged stay open and are returned.
pub(super) fn settle(
    tab: &Entity<QueryTab>,
    window: &mut Window,
    cx: &mut Context<Shell>,
) -> Vec<OpenField> {
    let pane = tab.read(cx).results_pane().clone();
    pane.update(cx, |p, cx| p.settle_editors(window, cx))
}

/// The text of the script at `script`, or why it cannot be read.
pub(super) fn script_text(script: &Path) -> Result<String, String> {
    match read_text_file(script) {
        Ok(Some(text)) => Ok(text),
        Ok(None) => {
            let path = script.to_path_buf();
            Err(FileOpenError::NotFound { path }.to_string())
        }
        Err(e) => Err(e.to_string()),
    }
}

// The real path of the database file at `db`, or why it is none.
fn database_file(db: &Path) -> Result<PathBuf, String> {
    match resolve_file(db)? {
        (real, kind) if kind != FileKind::Script => Ok(real),
        _ => Err(format!("{}: not a database file", db.display())),
    }
}

/// The real path of the database file or script at `path`, or why it cannot open.
pub(super) fn openable(path: &Path) -> Result<PathBuf, String> {
    let (real, kind) = resolve_file(path)?;
    if kind == FileKind::Script {
        script_text(&real)?;
    }
    Ok(real)
}

// Why connection `conn` of the workspace in `dir` cannot open.
fn connection_in(dir: &Path, conn: &str) -> Result<(), String> {
    let ws = Workspace::open(dir).map_err(|e| e.to_string())?;
    match ws.connections().iter().any(|c| c.name() == conn) {
        true => Ok(()),
        false => Err(script_target_gone(conn)),
    }
}

impl Open {
    // The error's title and text when this cannot open now.
    fn refusal(&self) -> Option<(&'static str, String)> {
        const FILE: &str = "Cannot open file";
        const WORKSPACE: &str = "Cannot open workspace";
        let (title, tried) = match self {
            Open::Welcome => return None,
            Open::Workspace(dir) => (
                WORKSPACE,
                Workspace::open(dir).map(drop).map_err(|e| e.to_string()),
            ),
            Open::File(path) => (FILE, openable(path).map(drop)),
            Open::Script(s) => match &s.target {
                ScriptTarget::File(db) => (FILE, database_file(db).map(drop)),
                ScriptTarget::Connection { workspace, conn } => {
                    (WORKSPACE, connection_in(workspace, conn))
                }
            },
        };
        tried.err().map(|why| (title, why))
    }
}

impl Shell {
    /// Opens `script` on `target`, picked in a dialog. On what is open already it opens beside
    /// the other tabs; a target that cannot open is refused before anything closes, and any
    /// other replaces what is open once work not in `agreed` was asked about.
    pub(super) fn open_script_target(
        &mut self,
        target: ScriptTarget,
        script: PathBuf,
        text: String,
        agreed: Option<Stakes>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // On what is open already the script opens beside the other tabs.
        if let Some(ws) = &self.workspace {
            match &target {
                ScriptTarget::File(db) => {
                    let real = database_file(db).ok();
                    if real.is_some() && self.file.as_ref().map(|f| &f.path) == real.as_ref() {
                        self.waiting = None;
                        return self.bind_script_to_file(script, text, window, cx);
                    }
                }
                ScriptTarget::Connection { workspace, conn } => {
                    if std::fs::canonicalize(workspace).is_ok_and(|real| real == ws.dir()) {
                        self.waiting = None;
                        return self.bind_script_to(conn, script, text, window, cx);
                    }
                }
            }
        }
        let into = Open::Script(ScriptOpen {
            target,
            script,
            text,
        });
        if self.cannot_open(&into, window, cx) {
            return;
        }
        if self.closing || self.question_up(cx) {
            return self.wait_to_open(into, cx);
        }
        self.waiting = None;
        let exit = Exit {
            verb: OPENING,
            dir: self.workspace.as_ref().map(|ws| ws.dir().to_path_buf()),
            into,
        };
        self.leave_workspace_for(exit, agreed, window, cx);
    }

    /// Closes the workspace and opens `exit.into` once every open transaction has ended and work
    /// not in `agreed` was asked about. Every answer comes back here, so it ends only what was
    /// named, and a target that went away meanwhile is refused with the workspace left as it is.
    /// While another question is on screen, or the window closes or waits for a Commit to close,
    /// what was to open waits; nothing happens once another workspace is open.
    pub(super) fn leave_workspace_for(
        &mut self,
        mut exit: Exit,
        agreed: Option<Stakes>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let about_file = matches!(exit.into, Open::File(_));
        // A newer file took the place of the one first asked about.
        if about_file && let Some(newer) = self.waiting.take_if(|w| matches!(w, Open::File(_))) {
            exit.into = newer;
        }
        if self.closing || self.commit_waiting {
            return self.wait_unless_newer(exit.into, cx);
        }
        let dir = exit.dir.as_deref();
        if !dir.is_none_or(|dir| self.still_in(dir, STALE_DIALOG, window, cx)) {
            return;
        }
        let verb = exit.verb;
        let open = open_txns(self.tabs.iter(), cx);
        if !open.is_empty() {
            if self.question_up(cx) {
                return self.wait_unless_newer(exit.into, cx);
            }
            self.ask_txn(open, verb, window, cx, move |shell, window, cx| {
                shell.leave_workspace_for(exit, agreed, window, cx)
            });
            self.txn_about_file = about_file;
            return;
        }
        let now = self.stakes(Leaving::Workspace, window, cx);
        if !now.is_nothing() && !agreed.is_some_and(|a| now.within(&a)) {
            if self.question_up(cx) {
                return self.wait_unless_newer(exit.into, cx);
            }
            let (title, go, detail) = now.question(verb);
            let answers = Answers { keep: "Keep", go };
            self.ask_once(title, detail, answers, window, cx, move |s, w, cx| {
                s.leave_workspace_for(exit, Some(now), w, cx);
            });
            if let Some(q) = &mut self.asking {
                q.about_file = about_file;
            }
            return;
        }
        let into = exit.into;
        if self.cannot_open(&into, window, cx) {
            return;
        }
        // Closed now, so a later step finds only what was opened since.
        if now.form {
            self.shut_connection_form(window, cx);
        }
        for held in &now.work {
            held.dialog.close(window, cx);
        }
        match into {
            Open::Welcome => self.leave_workspace(window, cx),
            Open::Workspace(dir) => self.open_workspace(dir, window, cx),
            Open::File(path) => self.open_file(path, window, cx),
            Open::Script(s) => match s.target {
                ScriptTarget::File(db) => self.open_script_on(db, s.script, s.text, window, cx),
                ScriptTarget::Connection { workspace, conn } => {
                    self.open_script_in(workspace, &conn, s.script, s.text, window, cx);
                }
            },
        }
    }

    /// Whether `into` cannot open in place of the open workspace, which an error then says. The
    /// welcome view shows its own error instead.
    pub(super) fn cannot_open(
        &mut self,
        into: &Open,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.workspace.is_none() {
            return false;
        }
        let Some((title, why)) = into.refusal() else {
            return false;
        };
        self.refresh_recents();
        cx.notify();
        self.tell_error(title, why, window, cx);
        true
    }

    /// Whether a question that decides about open work is on screen or still being carried out,
    /// or a close waits for a Commit and may ask one next. A tab's own discard question counts.
    pub(super) fn question_up(&self, cx: &App) -> bool {
        self.asking.is_some()
            || self.txn_asking
            || self.commit_waiting
            || self.tabs.iter().any(|t| t.read(cx).asks_discard())
    }

    /// Puts the folder `dir` in the recent list, whether or not it opens.
    pub(super) fn remember_folder(&mut self, dir: &Path, cx: &mut Context<Self>) {
        if let Ok(real) = std::fs::canonicalize(dir) {
            self.update_saved(move |s| s.remember_workspace(&real), cx);
            self.refresh_recents();
        }
    }

    /// Keeps `open`, the newest request, until the question on screen is answered; it goes with
    /// the window if that closes. A folder joins the recent list now, so it can be found then.
    pub(super) fn wait_to_open(&mut self, open: Open, cx: &mut Context<Self>) {
        if let Open::Workspace(dir) = &open {
            self.remember_folder(dir, cx);
        }
        // Closing the workspace is asked for again rather than kept, but it is newer too.
        self.waiting = (!matches!(open, Open::Welcome)).then_some(open);
    }

    // `wait_to_open` for a request that may be older than the one waiting already.
    fn wait_unless_newer(&mut self, open: Open, cx: &mut Context<Self>) {
        if self.waiting.is_none() {
            self.wait_to_open(open, cx);
        }
    }

    /// Lets the waiting request go its normal way, once no question, wait or error is left that
    /// it could open over.
    pub(super) fn open_waiting(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.closing || self.question_up(cx) || self.telling > 0 {
            return;
        }
        match self.waiting.take() {
            None | Some(Open::Welcome) => {}
            Some(Open::Workspace(dir)) => self.switch_workspace(dir, window, cx),
            Some(Open::File(path)) => self.open_requested(path, window, cx),
            Some(Open::Script(s)) => {
                self.open_script_target(s.target, s.script, s.text, None, window, cx);
            }
        }
    }

    /// Drops the file waiting on a question about a file, once that was declined.
    pub(super) fn decline_file(&mut self) {
        self.waiting.take_if(|open| matches!(open, Open::File(_)));
    }

    /// `show_error`, after which a waiting request goes on once the error was read.
    pub(super) fn tell_error(
        &mut self,
        title: &'static str,
        detail: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.telling += 1;
        let read = ask_error(title, detail, window, cx);
        cx.spawn_in(window, async move |this, cx| {
            let _ = read.recv().await;
            let _ = this.update_in(cx, |shell, window, cx| {
                shell.telling -= 1;
                shell.open_waiting(window, cx);
            });
        })
        .detach();
    }
}
