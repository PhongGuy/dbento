//! Replacing what the window has open with a picked file or script target: the answer may come
//! long after the question, so the work open by then is asked about before anything closes.

use super::*;

/// What the questions say drops the work when a file is opened over it.
pub(super) const OPENING: &str = "Opening a file";

// What a settled question goes on to do; boxed, since settling a transaction starts it over.
type Then = Box<dyn FnOnce(&mut Shell, &mut Window, &mut Context<Shell>)>;

/// The work one tab would lose if its workspace closed.
pub(super) struct TabRisk {
    tab: EntityId,
    /// The staged edits' stamp, when there are any.
    edits: Option<u64>,
    drafts: usize,
    /// The run whose statement would be cancelled.
    run: Option<u64>,
    /// Its SQL could not be written as a draft.
    unkept: bool,
}

impl TabRisk {
    fn is_nothing(&self) -> bool {
        self.edits.is_none() && self.drafts == 0 && self.run.is_none() && !self.unkept
    }

    // Whether agreeing to lose `agreed` covers losing this: the same work, or less of it.
    fn within(&self, agreed: &TabRisk) -> bool {
        self.tab == agreed.tab
            && (self.edits.is_none() || self.edits == agreed.edits)
            && self.drafts <= agreed.drafts
            && (self.run.is_none() || self.run == agreed.run)
            && (!self.unkept || agreed.unkept)
    }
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
    /// The work every open tab would lose if the workspace closed now.
    pub(super) fn at_risk(&mut self, cx: &mut Context<Self>) -> Vec<TabRisk> {
        let panel = self.value_panel.clone();
        self.tabs
            .iter()
            .map(|tab| {
                let unkept = tab.update(cx, |t, cx| t.flush_draft(cx)).is_err();
                let m = tab.read(cx).model().read(cx);
                TabRisk {
                    tab: tab.entity_id(),
                    edits: (!m.edits().is_empty()).then(|| m.edits().stamp()),
                    drafts: panel.read(cx).drafts_for(tab.entity_id()),
                    run: (m.running() || m.settling()).then(|| m.run_id()),
                    unkept,
                }
            })
            .collect()
    }

    /// Opens `script` on `target`, picked in a dialog. On what is open already it opens beside
    /// the other tabs; a target that cannot open is refused before anything closes, and any
    /// other replaces what is open once work not in `agreed` was asked about.
    pub(super) fn open_script_target(
        &mut self,
        target: ScriptTarget,
        script: PathBuf,
        text: String,
        agreed: Vec<TabRisk>,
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
        agreed: Vec<TabRisk>,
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
        let now = self.at_risk(cx);
        if (now.iter()).all(|risk| risk.is_nothing() || agreed.iter().any(|a| risk.within(a))) {
            return then(self, window, cx);
        }
        self.guard_discard(OPENING, window, cx, then);
    }
}
