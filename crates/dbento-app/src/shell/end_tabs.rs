//! Closing tabs, disconnecting and unlocking: each asks about what it ends in one question, and
//! every answer starts over with what was agreed, so work begun meanwhile is asked about too.

use super::at_stake::{TabRisk, cancels, covered};
use super::replace::settle;
use super::*;
use crate::staged::{draft_detail, field_detail};

/// The tabs one close ends, by identity, and the tab active afterwards.
pub(super) struct TabClose {
    pub(super) ids: Vec<EntityId>,
    pub(super) keep: Option<EntityId>,
}

// How many edits the tabs of `risks` have staged.
fn staged(risks: &[TabRisk]) -> usize {
    risks.iter().filter_map(|r| r.edits).map(|(_, n)| n).sum()
}

// The titles of the tabs of `risks` whose statement would be cancelled.
fn running(risks: &[TabRisk]) -> Vec<String> {
    let running = risks.iter().filter(|r| r.run.is_some());
    running.map(|r| r.title.clone()).collect()
}

// The sentences for the value panel drafts and the open fields that `verb` drops.
fn typed_detail(verb: &str, risks: &[TabRisk]) -> [Option<String>; 2] {
    let open = risks.iter().flat_map(|r| &r.fields);
    let names: Vec<_> = open.map(|f| f.name.as_str()).collect();
    [
        draft_detail(verb, risks.iter().map(|r| r.drafts.len()).sum()),
        field_detail(verb, &names),
    ]
}

// The sentence for the whole-result exports that `verb` cancels. One of loaded rows goes on.
fn exports_detail(verb: &str, risks: &[TabRisk]) -> Option<String> {
    let exports = risks.iter().filter_map(|r| r.export.as_ref());
    let files: Vec<&str> = exports.map(|(_, file)| file.as_str()).collect();
    cancels(verb, "export", "to", &files)
}

fn sentences(parts: impl IntoIterator<Item = Option<String>>) -> String {
    let parts: Vec<String> = parts.into_iter().flatten().collect();
    parts.join(" ")
}

impl Shell {
    fn tab_by_id(&self, id: EntityId) -> Option<Entity<QueryTab>> {
        self.tabs.iter().find(|t| t.entity_id() == id).cloned()
    }

    // What closing `tab` for good would lose. An open apply prompt is answered with a roll back,
    // so its edits are not asked about; edited SQL goes with the tab's draft.
    fn closing_risk(
        &self,
        tab: &Entity<QueryTab>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> TabRisk {
        let fields = settle(tab, window, cx);
        let mut risk = self.tab_risk(tab, fields, cx);
        let t = tab.read(cx);
        if t.apply_dialog_open() {
            risk.edits = None;
        }
        risk.unkept = t.edited(cx).then(|| (t.title(), t.sql(cx)));
        risk
    }

    /// Closes the tab `id`, if it is still open, once its transaction has ended and work not in
    /// `agreed` was asked about. Save writes the file and closes only once it is written.
    pub(super) fn close_tab_asked(
        &mut self,
        id: EntityId,
        agreed: Option<Vec<TabRisk>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        const VERB: &str = "Closing the tab";
        let Some(tab) = self.tab_by_id(id).filter(|_| !self.closing) else {
            return;
        };
        if txn_open(&tab, cx) {
            return self.ask_txn(vec![tab], VERB, window, cx, move |shell, window, cx| {
                shell.close_tab_asked(id, agreed, window, cx);
            });
        }
        let risks = vec![self.closing_risk(&tab, window, cx)];
        if covered(&risks, agreed.as_deref()) {
            if let Some(ix) = self.tabs.iter().position(|t| t.entity_id() == id) {
                self.remove_tab(ix, window, cx);
            }
            return;
        }
        let edited = risks[0].unkept.is_some();
        let binding = binding_of(&tab, cx);
        let save = edited && binding.is_some();
        // Beside Save, the button names what happens to the SQL that Save would write.
        let staged = staged(&risks);
        let (title, go) = match staged {
            0 if save => ("Close this tab?".to_owned(), "Discard"),
            0 => ("Close this tab?".to_owned(), "Close"),
            n => (discard_title(n), "Discard"),
        };
        let [drafts, fields] = typed_detail(VERB, &risks);
        let detail = sentences([
            (staged > 0).then(|| discard_drops(VERB, staged)),
            drafts,
            fields,
            running_detail("Closing", &running(&risks)),
            exports_detail(VERB, &risks),
            edited.then(|| unsaved_detail(binding.as_ref())),
        ]);
        let answers = Answers { keep: "Keep", go };
        self.ask_or_save(
            title,
            detail,
            answers,
            save,
            window,
            cx,
            move |shell, save, window, cx| {
                if save {
                    let Some(tab) = shell.tab_by_id(id) else {
                        return;
                    };
                    let Some(binding) = binding_of(&tab, cx) else {
                        return;
                    };
                    shell.save_bound(&tab, &binding, window, cx);
                    // A failed write or a conflict question leaves the SQL edited and the tab open.
                    if tab.read(cx).edited(cx) {
                        return;
                    }
                }
                shell.close_tab_asked(id, Some(risks), window, cx);
            },
        );
    }

    /// Closes the tabs of `close` still open, once their transactions have ended and work not
    /// in `agreed` was asked about in one question; Keep closes none.
    pub(super) fn close_tabs_asked(
        &mut self,
        close: TabClose,
        agreed: Option<Vec<TabRisk>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.closing {
            return;
        }
        let closing = self
            .tabs
            .iter()
            .filter(|t| close.ids.contains(&t.entity_id()));
        let closing: Vec<Entity<QueryTab>> = closing.cloned().collect();
        let open = open_txns(closing.iter(), cx);
        if !open.is_empty() {
            let verb = "Closing these tabs";
            return self.ask_txn(open, verb, window, cx, move |shell, window, cx| {
                shell.close_tabs_asked(close, agreed, window, cx);
            });
        }
        let risks: Vec<TabRisk> = (closing.iter())
            .map(|tab| self.closing_risk(tab, window, cx))
            .collect();
        if covered(&risks, agreed.as_deref()) {
            return self.remove_tabs(&close.ids, close.keep, window, cx);
        }
        let (ask, verb) = match closing.len() {
            1 => ("Close this tab?", "Closing the tab"),
            _ => ("Close these tabs?", "Closing the tabs"),
        };
        let staged = staged(&risks);
        let (title, go) = match staged {
            0 => (ask.to_owned(), "Close"),
            n => (discard_title(n), "Discard"),
        };
        let unsaved = match risks.iter().filter(|r| r.unkept.is_some()).count() {
            0 => None,
            1 => Some("1 closing tab has SQL not saved anywhere.".to_owned()),
            n => Some(format!("{n} closing tabs have SQL not saved anywhere.")),
        };
        let [drafts, fields] = typed_detail(verb, &risks);
        let detail = sentences([
            (staged > 0).then(|| discard_drops(verb, staged)),
            drafts,
            fields,
            running_detail(verb, &running(&risks)),
            exports_detail(verb, &risks),
            unsaved,
        ]);
        let answers = Answers { keep: "Keep", go };
        self.ask_once(title, detail, answers, window, cx, move |shell, w, cx| {
            shell.close_tabs_asked(close, Some(risks), w, cx);
        });
    }

    /// Disconnects `conn` and its children in the workspace of `dir`, once their transactions
    /// have ended and work not in `agreed` was asked about.
    pub(super) fn disconnect_asked(
        &mut self,
        dir: PathBuf,
        conn: String,
        agreed: Option<Vec<TabRisk>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        const VERB: &str = "Disconnecting";
        if self.closing || !self.still_in(&dir, STALE_DIALOG, window, cx) {
            return;
        }
        let open = open_txns(self.tabs_on(&conn, cx).iter(), cx);
        if !open.is_empty() {
            return self.ask_txn(open, VERB, window, cx, move |shell, window, cx| {
                shell.disconnect_asked(dir, conn, agreed, window, cx);
            });
        }
        let risks = self.retire_risks(&conn, window, cx);
        if covered(&risks, agreed.as_deref()) {
            return self.disconnect_now(&conn, cx);
        }
        let ask = (format!("Disconnect {conn}?"), "Disconnect");
        let (title, go, detail) = retire_question(&risks, ask, VERB);
        let answers = Answers { keep: "Keep", go };
        self.ask_once(title, detail, answers, window, cx, move |shell, w, cx| {
            shell.disconnect_asked(dir, conn, Some(risks), w, cx);
        });
    }

    /// Unlocks the read-only file session of `dir`, once work not in `agreed` was asked about.
    /// Nothing while an unlock is already running.
    pub(super) fn unlock_asked(
        &mut self,
        dir: PathBuf,
        agreed: Option<Vec<TabRisk>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.unlocking || self.closing || !self.still_in(&dir, STALE_DIALOG, window, cx) {
            return;
        }
        let Some(file) = self.file.as_ref().filter(|f| !f.writable) else {
            return;
        };
        let ask = (format!("Unlock {}?", display_name(&file.path)), "Unlock");
        let first = (self.workspace.as_ref()).and_then(|ws| ws.connections().first());
        let Some(conn) = first.map(|c| c.name().to_owned()) else {
            return;
        };
        let risks = self.retire_risks(&conn, window, cx);
        if covered(&risks, agreed.as_deref()) {
            return self.unlock_now(&conn, window, cx);
        }
        let (title, go, detail) = retire_question(&risks, ask, "Unlocking");
        let answers = Answers { keep: "Keep", go };
        self.ask_once(title, detail, answers, window, cx, move |shell, w, cx| {
            shell.unlock_asked(dir, Some(risks), w, cx);
        });
    }

    /// Reconnects `tab` for a Retry, which asks about a running export only.
    pub(super) fn retry_asked(
        &mut self,
        tab: &Entity<QueryTab>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (mut agreed, _) = self.reconnect_risks(tab, cx);
        agreed.iter_mut().for_each(|risk| risk.export = None);
        self.reconnect_asked(tab, Some(agreed), window, cx);
    }

    /// Reconnects `tab` when the user asked for it, once a statement or an export not in
    /// `agreed` was asked about. A connection gone meanwhile is named.
    pub(super) fn reconnect_asked(
        &mut self,
        tab: &Entity<QueryTab>,
        agreed: Option<Vec<TabRisk>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let name = tab.read(cx).session_conn().name().to_owned();
        if !self.tabs.contains(tab) || !self.may_open_on(&name, window, cx) {
            return;
        }
        let (risks, detail) = self.reconnect_risks(tab, cx);
        if covered(&risks, agreed.as_deref()) {
            return self.reconnect_tab(tab, cx);
        }
        let (title, go) = (format!("Reconnect {name}?"), "Reconnect");
        let answers = Answers { keep: "Keep", go };
        let (detail, tab) = (detail.unwrap_or_default(), tab.clone());
        self.ask_once(title, detail, answers, window, cx, move |shell, w, cx| {
            shell.reconnect_asked(&tab, Some(risks), w, cx);
        });
    }

    /// The statement and the whole-result export that reconnecting `tab` would cancel, and the
    /// sentences naming them; None for neither. Staged edits and typed text outlive it.
    pub(super) fn reconnect_risks(
        &self,
        tab: &Entity<QueryTab>,
        cx: &App,
    ) -> (Vec<TabRisk>, Option<String>) {
        const VERB: &str = "Reconnecting";
        let mut risk = self.tab_risk(tab, Vec::new(), cx);
        risk.edits = None;
        risk.drafts.clear();
        let risks = vec![risk];
        let detail = sentences([
            running_detail(VERB, &running(&risks)),
            exports_detail(VERB, &risks),
        ]);
        (risks, (!detail.is_empty()).then_some(detail))
    }

    // The tabs on `conn` or a child of it.
    fn tabs_on(&self, conn: &str, cx: &App) -> Vec<Entity<QueryTab>> {
        let on =
            |t: &&Entity<QueryTab>| runs_on(&t.read(cx).model().read(cx).spec().connection, conn);
        self.tabs.iter().filter(on).cloned().collect()
    }

    // What retiring the sessions of `conn` would lose, with what is typed in open cell and field
    // editors staged first. The tabs stay open, and with them what is typed in the value panel.
    // A field whose text cannot be staged stays too, unless new rows go with the staged edits:
    // that shifts the grid's rows, which drops the field on whichever row it is.
    fn retire_risks(
        &self,
        conn: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<TabRisk> {
        let tabs = self.tabs_on(conn, cx);
        let risk = |tab: &Entity<QueryTab>| {
            let mut fields = settle(tab, window, cx);
            if tab.read(cx).model().read(cx).edits().inserted() == 0 {
                fields.clear();
            }
            let mut risk = self.tab_risk(tab, fields, cx);
            risk.drafts.clear();
            risk
        };
        tabs.iter().map(risk).collect()
    }
}

// The question before `verb` retires the sessions behind `risks`, as title, button and detail;
// `plain` is the title and button without staged edits.
fn retire_question(
    risks: &[TabRisk],
    plain: (String, &'static str),
    verb: &str,
) -> (String, &'static str, String) {
    let staged = staged(risks);
    let (title, go) = match staged {
        0 => plain,
        n => (discard_title(n), "Discard"),
    };
    let [_, fields] = typed_detail(verb, risks);
    let detail = sentences([
        (staged > 0).then(|| discard_drops(verb, staged)),
        fields,
        running_detail(verb, &running(risks)),
        exports_detail(verb, risks),
    ]);
    (title, go, detail)
}
