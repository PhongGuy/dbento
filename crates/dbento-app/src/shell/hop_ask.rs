//! What a followed link, Back or Forward meets in the tab it loads into: a session that takes no
//! load, or typed text: an open editor's is staged, or named in a question when it cannot be, as
//! a value panel draft is.

use dbento_core::RelationRef;
use gpui_kit::{Context, Entity, Window};

use super::replace::settle;
use super::{Answers, Shell};
use crate::query_tab::QueryTab;
use crate::staged::{discard_drafts_title, discard_fields_title, draft_detail, field_detail};
use crate::tab_model::{fence_text, showing};
use crate::ui;

/// Whether a hop may load into its tab.
pub(super) enum HopRoom {
    /// The session no longer matches the workspace, which a notice says.
    Fenced,
    /// Nothing is typed there.
    Free,
    /// Typed text was staged, and the tab keeps its edits.
    Staged,
    /// A question is up; its Discard starts the hop over.
    Asked,
}

impl Shell {
    /// Settles the open editors of `tab` before a hop to `rel` replaces its rows. Edits staged
    /// earlier are left to the load's own question. `again` runs once the user agrees to lose the
    /// text that cannot be staged.
    pub(super) fn free_for_hop(
        &mut self,
        tab: &Entity<QueryTab>,
        rel: &RelationRef,
        window: &mut Window,
        cx: &mut Context<Self>,
        again: impl FnOnce(&mut Self, &mut Window, &mut Context<Self>) + 'static,
    ) -> HopRoom {
        let model = tab.read(cx).model().clone();
        if let Some(fence) = model.read(cx).fence() {
            let (text, kind) = (fence_text(fence).to_owned(), ui::NoticeKind::Warning);
            ui::notice(window, cx, ui::Notice { text, kind });
            return HopRoom::Fenced;
        }
        let before = model.read(cx).edits().len();
        let fields = settle(tab, window, cx);
        if model.read(cx).edits().len() != before {
            return HopRoom::Staged;
        }
        let names: Vec<_> = fields.iter().map(|f| f.name.as_str()).collect();
        let drafts = model.read(cx).panel_drafts().len();
        let verb = showing(rel);
        let parts = [draft_detail(&verb, drafts), field_detail(&verb, &names)];
        let detail = parts.into_iter().flatten().collect::<Vec<_>>().join(" ");
        if detail.is_empty() {
            return HopRoom::Free;
        }
        let answers = Answers {
            keep: "Keep",
            go: "Discard",
        };
        let title = match names.len() {
            0 => discard_drafts_title(drafts),
            n => discard_fields_title(n),
        };
        let tab = tab.clone();
        self.ask_once(title, detail, answers, window, cx, move |s, w, cx| {
            let pane = tab.read(cx).results_pane().clone();
            pane.update(cx, |p, cx| p.discard_editors(w, cx));
            tab.update(cx, |t, cx| t.forget_panel_drafts(cx));
            again(s, w, cx);
        });
        HopRoom::Asked
    }
}
