//! Replacing what the window has open with another workspace, a file or a script's target, or
//! with the welcome view. An answer may come long after its question, so each one starts over
//! with what was agreed, and what began meanwhile is asked about before anything closes.

use super::*;
use crate::record_form::OpenField;

/// What the questions say drops the work when a file is opened over it.
pub(super) const OPENING: &str = "Opening a file";

type Then = Box<dyn FnOnce(&mut Shell, &mut Window, &mut Context<Shell>)>;

/// One way out of the open workspace, carried from answer to answer.
pub(super) struct Exit {
    /// What the questions name as ending the work.
    pub(super) verb: &'static str,
    /// The folder of the workspace being left, None when none was open.
    pub(super) dir: Option<PathBuf>,
    /// The folder about to open, which must still open when the work goes.
    pub(super) into: Option<PathBuf>,
    /// Whether the file in `os_open_pending` is what opens.
    pub(super) os_open: bool,
    /// Closes the workspace and opens what follows.
    pub(super) then: Then,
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

/// The sentence naming the text of the `n` open fields that `verb` drops; None for none.
pub(super) fn field_detail(verb: &str, n: usize) -> Option<String> {
    let fields = match n {
        0 => return None,
        1 => "an open field".to_owned(),
        n => format!("{n} open fields"),
    };
    Some(format!(
        "{verb} drops text in {fields} that cannot be staged."
    ))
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

impl Shell {
    /// Opens `script` on `target`, picked in a dialog. On what is open already it opens beside
    /// the other tabs; a target that cannot open is refused before anything closes, and any
    /// other replaces what is open once work not in `agreed` was asked about.
    pub(super) fn open_script_target(
        &mut self,
        target: ScriptTarget,
        script: PathBuf,
        text: String,
        agreed: Stakes,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.closing {
            return;
        }
        if let Some(ws) = &self.workspace {
            match &target {
                ScriptTarget::File(db) => {
                    let real = match resolve_file(db) {
                        Ok((real, kind)) if kind != FileKind::Script => real,
                        Ok(_) => {
                            let e = format!("{}: not a database file", db.display());
                            return show_error("Cannot open file", e, window, cx);
                        }
                        Err(e) => return show_error("Cannot open file", e, window, cx),
                    };
                    if self.file.as_ref().is_some_and(|f| f.path == real) {
                        return self.bind_script_to_file(script, text, window, cx);
                    }
                }
                ScriptTarget::Connection { workspace, conn } => {
                    if std::fs::canonicalize(workspace).is_ok_and(|real| real == ws.dir()) {
                        return self.bind_script_to(conn, script, text, window, cx);
                    }
                    if let Err(e) = Workspace::open(workspace) {
                        return show_error("Cannot open workspace", e.to_string(), window, cx);
                    }
                }
            }
        }
        let open = move |shell: &mut Self, window: &mut Window, cx: &mut Context<Self>| match target
        {
            ScriptTarget::File(db) => shell.open_script_on(db, script, text, window, cx),
            ScriptTarget::Connection { workspace, conn } => {
                shell.open_script_in(workspace, &conn, script, text, window, cx)
            }
        };
        if self.asking.is_some() {
            eprintln!("dbento: skipped opening a script: another question is open");
            return;
        }
        let exit = Exit {
            verb: OPENING,
            dir: self.workspace.as_ref().map(|ws| ws.dir().to_path_buf()),
            into: None,
            os_open: false,
            then: Box::new(open),
        };
        self.leave_workspace_for(exit, Some(agreed), window, cx);
    }

    /// Runs `exit.then` once every open transaction has ended and work not in `agreed` was asked
    /// about. Every answer comes back here, so it ends only what was named. Nothing happens once
    /// the window closes, another workspace is open or another question is on screen.
    pub(super) fn leave_workspace_for(
        &mut self,
        exit: Exit,
        agreed: Option<Stakes>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.closing {
            return;
        }
        let dir = exit.dir.as_deref();
        if !dir.is_none_or(|dir| self.still_in(dir, STALE_DIALOG, window, cx)) {
            return;
        }
        let (verb, os_open) = (exit.verb, exit.os_open);
        let open = open_txns(self.tabs.iter(), cx);
        if !open.is_empty() {
            if self.asking.is_some() || self.txn_asking {
                return;
            }
            self.ask_txn(open, verb, window, cx, move |shell, window, cx| {
                shell.leave_workspace_for(exit, agreed, window, cx)
            });
            self.txn_os_open = os_open;
            return;
        }
        let now = self.stakes(Leaving::Workspace, window, cx);
        if !now.is_nothing() && !agreed.is_some_and(|a| now.within(&a)) {
            if self.asking.is_some() {
                return;
            }
            let (title, go, detail) = now.question(verb);
            let answers = Answers { keep: "Keep", go };
            self.ask_once(title, detail, answers, window, cx, move |s, w, cx| {
                s.leave_workspace_for(exit, Some(now), w, cx);
            });
            if let Some(q) = &mut self.asking {
                q.os_open = os_open;
            }
            return;
        }
        if exit
            .into
            .is_some_and(|dir| self.cannot_open(&dir, window, cx))
        {
            return;
        }
        // Closed now, so a later step finds only what was opened since.
        if now.form {
            self.shut_connection_form(window, cx);
        }
        for held in &now.work {
            held.dialog.close(window, cx);
        }
        (exit.then)(self, window, cx);
    }

    /// Whether `dir` cannot open in place of the open workspace, which an error then says. The
    /// welcome view shows its own error instead.
    pub(super) fn cannot_open(
        &mut self,
        dir: &Path,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.workspace.is_none() {
            return false;
        }
        let Err(e) = Workspace::open(dir) else {
            return false;
        };
        self.refresh_recents();
        cx.notify();
        show_error("Cannot open workspace", e.to_string(), window, cx);
        true
    }
}
