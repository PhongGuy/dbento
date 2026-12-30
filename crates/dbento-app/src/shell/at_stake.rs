//! What leaving the window or the workspace would lose, and the one question that names all of
//! it. Open transactions have their own question, which comes first.

use super::*;
use crate::open_work::{self, Held, Work};
use crate::record_form::OpenField;

/// What is about to go: the window with everything in it, or only the open workspace, which
/// leaves downloads, imports, exports of loaded rows and the team dialog as they are.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Leaving {
    Window,
    Workspace,
}

/// The work one tab would lose if it closed.
pub(super) struct TabRisk {
    tab: EntityId,
    title: String,
    /// The staged edits' stamp and count, when there are any.
    edits: Option<(u64, usize)>,
    /// Each unapplied value panel draft: its editor and text.
    drafts: Vec<(EntityId, SharedString)>,
    /// Each open field whose text cannot be staged.
    fields: Vec<OpenField>,
    /// The run whose statement would be cancelled.
    run: Option<u64>,
    /// The whole-result export that would be cancelled, and its file's name.
    export: Option<(u64, String)>,
    /// Its title and SQL, when they could not be written as a draft.
    unkept: Option<(String, String)>,
}

impl TabRisk {
    fn is_nothing(&self) -> bool {
        self.edits.is_none()
            && self.drafts.is_empty()
            && self.fields.is_empty()
            && self.run.is_none()
            && self.export.is_none()
            && self.unkept.is_none()
    }

    // Whether agreeing to lose `agreed` covers losing this: the same work, or less of it.
    fn within(&self, agreed: &TabRisk) -> bool {
        self.tab == agreed.tab
            && (self.edits.is_none() || self.edits == agreed.edits)
            && self.drafts.iter().all(|d| agreed.drafts.contains(d))
            && self.fields.iter().all(|f| agreed.fields.contains(f))
            && (self.run.is_none() || self.run == agreed.run)
            && (self.export.is_none() || self.export == agreed.export)
            && (self.unkept.is_none() || self.unkept == agreed.unkept)
    }
}

// What the team dialog would lose. A call under way covers the text it was started with, so
// agreeing to stop one covers what is left typed once it has failed.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum TeamRisk {
    Typed,
    Calling,
}

/// Everything that leaving would lose at one moment.
pub(super) struct Stakes {
    leaving: Leaving,
    tabs: Vec<TabRisk>,
    downloads: Vec<(DownloadId, String)>,
    work: Vec<Held>,
    form: bool,
    team: Option<TeamRisk>,
}

impl Stakes {
    pub(super) fn is_nothing(&self) -> bool {
        self.tabs.iter().all(TabRisk::is_nothing)
            && self.downloads.is_empty()
            && self.work.is_empty()
            && !self.form
            && self.team.is_none()
    }

    /// Whether agreeing to lose `agreed` covers losing this: the same work, or less of it.
    pub(super) fn within(&self, agreed: &Stakes) -> bool {
        let tab = |t: &TabRisk| t.is_nothing() || agreed.tabs.iter().any(|a| t.within(a));
        self.tabs.iter().all(tab)
            && self.downloads.iter().all(|d| agreed.downloads.contains(d))
            && (self.work.iter()).all(|w| agreed.work.iter().any(|a| a.id == w.id))
            && (!self.form || agreed.form)
            && self.team <= agreed.team
    }

    // The question's title and button, then one sentence for each kind of work that `verb` ends.
    fn question(&self, verb: &str) -> (String, &'static str, String) {
        let tabs = || self.tabs.iter();
        let staged: usize = tabs().filter_map(|t| t.edits).map(|(_, n)| n).sum();
        let drafts = tabs().map(|t| t.drafts.len()).sum();
        let fields = tabs().map(|t| t.fields.len()).sum();
        let lost = tabs().filter(|t| t.unkept.is_some()).count();
        let running: Vec<String> = (tabs().filter(|t| t.run.is_some()))
            .map(|t| t.title.clone())
            .collect();
        let downloads: Vec<&str> = self.downloads.iter().map(|(_, f)| f.as_str()).collect();
        let mut exports: Vec<&str> = (tabs().filter_map(|t| t.export.as_ref()))
            .map(|(_, file)| file.as_str())
            .collect();
        let (mut imports, mut typed) = (Vec::new(), Vec::new());
        for held in &self.work {
            match &held.work {
                Work::LoadedExport(file) => exports.push(file),
                Work::Import(table) => imports.push(table.as_str()),
                Work::Name(title) => typed.push(format!(
                    "{verb} drops the text typed in \"{}\".",
                    display_key(title)
                )),
                Work::Params => typed.push(format!("{verb} drops the query parameters you typed.")),
                Work::NewIndex => {
                    typed.push(format!("{verb} drops the new index you are filling in."));
                }
            }
        }
        let (title, go) = match (staged, self.leaving) {
            (0, Leaving::Window) => ("Close Dbento?".to_owned(), "Close"),
            (0, Leaving::Workspace) => ("Close the open tabs?".to_owned(), "Close"),
            (n, _) => (discard_title(n), "Discard"),
        };
        let mut parts = Vec::new();
        parts.extend((staged > 0).then(|| discard_drops(verb, staged)));
        parts.extend(draft_detail(verb, drafts));
        parts.extend(field_detail(verb, fields));
        parts.extend((lost > 0).then(|| lost_detail(lost)));
        let form = || format!("{verb} drops unsaved changes in the connection form.");
        parts.extend(self.form.then(form));
        parts.extend(typed);
        parts.extend(self.team.map(|team| match team {
            TeamRisk::Typed => format!("{verb} drops what you typed in Team workspace."),
            TeamRisk::Calling => format!("{verb} stops the team sign-in or join."),
        }));
        parts.extend(running_detail(verb, &running));
        parts.extend(cancels(verb, "export", "to", &exports));
        parts.extend(cancels(verb, "import", "into", &imports));
        parts.extend(cancels(verb, "download", "of", &downloads));
        (title, go, parts.join(" "))
    }
}

// "`verb` cancels the `noun` `to` ..." with each name escaped: both of two, else the first and a
// count of the rest; None for none.
fn cancels(verb: &str, noun: &str, to: &str, names: &[&str]) -> Option<String> {
    let shown: Vec<String> = names.iter().map(|n| display_key(n)).collect();
    let text = match shown.as_slice() {
        [] => return None,
        [one] => format!("the {noun} {to} {one}"),
        [a, b] => format!("the {noun}s {to} {a} and {b}"),
        [a, rest @ ..] => format!("the {noun} {to} {a} and {} others", rest.len()),
    };
    Some(format!("{verb} cancels {text}."))
}

// The question's sentence when `lost` tabs' drafts could not be written.
fn lost_detail(lost: usize) -> String {
    match lost {
        1 => "1 tab could not be kept as a draft.".to_owned(),
        n => format!("{n} tabs could not be kept as drafts."),
    }
}

impl Shell {
    /// Everything `leaving` would lose now. Text in open cell and field editors is staged first
    /// and every tab's draft is written, so only what cannot be kept counts.
    pub(super) fn stakes(
        &mut self,
        leaving: Leaving,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Stakes {
        let panel = self.value_panel.clone();
        let tabs = (self.tabs.iter())
            .map(|tab| {
                let fields = settle(tab, window, cx);
                let unkept = tab.update(cx, |t, cx| t.flush_draft(cx)).is_err();
                let t = tab.read(cx);
                let m = t.model().read(cx);
                let edits = m.edits();
                TabRisk {
                    tab: tab.entity_id(),
                    title: t.title(),
                    edits: (!edits.is_empty()).then(|| (edits.stamp(), edits.len())),
                    drafts: panel.read(cx).draft_texts(tab.entity_id(), cx),
                    fields,
                    run: (m.running() || m.settling()).then(|| m.run_id()),
                    export: (m.running_export()).map(|(id, path)| (id, file_name_of(path))),
                    unkept: unkept.then(|| (t.title(), t.sql(cx))),
                }
            })
            .collect();
        let whole = leaving == Leaving::Window;
        let mut work = open_work::held(window, cx);
        work.retain(|held| whole || held.work.is_dialog());
        let downloads = match leaving {
            Leaving::Window => self.downloads.read(cx).running_files(),
            Leaving::Workspace => Vec::new(),
        };
        let form = self.connection_form.as_ref();
        Stakes {
            leaving,
            tabs,
            downloads,
            work,
            form: form.is_some_and(|(f, _)| f.read(cx).unsaved(cx)),
            team: self.team_risk(cx).filter(|_| whole),
        }
    }

    // The team dialog's call under way, else whether a field differs from what it opened with.
    fn team_risk(&self, cx: &App) -> Option<TeamRisk> {
        let dialog = self.team_dialog()?.read(cx);
        if dialog.signing_in() {
            return Some(TeamRisk::Calling);
        }
        let (server, user) = match dialog.mode() {
            TeamDialogMode::Join => ("", ""),
            TeamDialogMode::SignIn { server, username } => (server.as_str(), username.as_str()),
        };
        let first = [
            (TeamField::Server, server),
            (TeamField::User, user),
            (TeamField::Password, ""),
            (TeamField::Folder, ""),
        ];
        let typed =
            |(field, first): (TeamField, &str)| dialog.input(field).read(cx).value() != first;
        first.into_iter().any(typed).then_some(TeamRisk::Typed)
    }

    /// Asks whether closing the window may lose `now`. Close goes the title bar's way again,
    /// which asks about anything that began under the question; `waived` keeps an open
    /// transaction that could not end from asking a second time.
    pub(super) fn ask_close(
        &mut self,
        now: Stakes,
        waived: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (title, go, detail) = now.question("Closing Dbento");
        let answers = Answers {
            keep: "Keep open",
            go,
        };
        self.ask_once(title, detail, answers, window, cx, move |s, window, cx| {
            s.txn_waived = waived;
            s.close_agreed = Some(now);
            s.title_close(window, cx);
        });
        if let Some(q) = &mut self.asking {
            q.window_close = true;
        }
    }

    /// Runs `then`, which closes the workspace, at once when nothing is at risk, else behind the
    /// keep-or-discard question that names `verb` as what ends the work.
    pub(super) fn guard_discard(
        &mut self,
        verb: &'static str,
        window: &mut Window,
        cx: &mut Context<Self>,
        then: impl FnOnce(&mut Self, &mut Window, &mut Context<Self>) + 'static,
    ) {
        let risk = self.stakes(Leaving::Workspace, window, cx);
        if risk.is_nothing() {
            return then(self, window, cx);
        }
        let (title, go, detail) = risk.question(verb);
        let answers = Answers { keep: "Keep", go };
        let opened = self.workspace.as_ref().map(|ws| ws.dir().to_path_buf());
        self.ask_once(title, detail, answers, window, cx, move |s, w, cx| {
            if !opened.is_none_or(|dir| s.still_in(&dir, STALE_DIALOG, w, cx)) {
                return;
            }
            let now = s.stakes(Leaving::Workspace, w, cx);
            if !now.within(&risk) {
                // Asked again: a file the operating system opens now still replaces the one
                // that waits on the answer. The answered question was the latest one.
                let os_open = s.os_open_question == Some(s.questions);
                s.guard_discard(verb, w, cx, then);
                if os_open && s.os_open_pending.is_some() {
                    s.os_open_question = s.asking.as_ref().map(|q| q.serial);
                }
                return;
            }
            // Closed now, so a later step finds only what was opened since.
            if now.form {
                s.shut_connection_form(w, cx);
            }
            for held in &now.work {
                held.dialog.close(w, cx);
            }
            then(s, w, cx);
        });
    }

    /// Closes the connection form with all that lies above it: it could save nowhere once its
    /// workspace is gone. An import outlives the workspace, so beside one only the form closes.
    pub(super) fn shut_connection_form(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.drop_connection_form(window, cx) {
            return;
        }
        let work = open_work::held(window, cx);
        if self.import_open() || work.iter().any(|h| matches!(h.work, Work::Import(_))) {
            self.form_dialog.close(window, cx);
        } else {
            window.close_all_dialogs(cx);
        }
    }
}
