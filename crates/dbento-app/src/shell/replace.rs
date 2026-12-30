//! Replacing what the window has open with a picked file or script target: the answer may come
//! long after the question, so the work open by then is asked about before anything closes.

use super::*;
use crate::record_form::OpenField;

/// What the questions say drops the work when a file is opened over it.
pub(super) const OPENING: &str = "Opening a file";

// What a settled question goes on to do; boxed, since settling a transaction starts it over.
type Then = Box<dyn FnOnce(&mut Shell, &mut Window, &mut Context<Shell>)>;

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

/// Stages what is typed in the open editors of `tabs`, and counts the fields that stay open
/// because their text cannot be staged.
pub(super) fn settle_all<'a>(
    tabs: impl Iterator<Item = &'a Entity<QueryTab>>,
    window: &mut Window,
    cx: &mut Context<Shell>,
) -> usize {
    tabs.map(|tab| settle(tab, window, cx).len()).sum()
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
        self.replace_open(agreed, Box::new(open), window, cx);
    }

    // Runs `then`, which closes what is open, once every open transaction is settled and work
    // not in `agreed` was asked about. Another question on screen keeps the user's attention.
    fn replace_open(
        &mut self,
        agreed: Stakes,
        then: Then,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.closing {
            return;
        }
        if self.asking.is_some() {
            eprintln!("dbento: skipped opening a script: another question is open");
            return;
        }
        let open = open_txns(self.tabs.iter(), cx);
        if !open.is_empty() {
            return self.ask_txn(open, OPENING, window, cx, move |shell, window, cx| {
                shell.replace_open(agreed, then, window, cx)
            });
        }
        if self.stakes(Leaving::Workspace, window, cx).within(&agreed) {
            return then(self, window, cx);
        }
        self.guard_discard(OPENING, window, cx, then);
    }
}
