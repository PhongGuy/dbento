//! The discard question's part about open cell and field editors, and about texts changed in the
//! value panel: the model knows that one is open, and the view, which holds the text, stages an
//! editor's before the question is asked. A child module, so it reads `TabModel`'s private state.

use gpui_kit::{Context, EntityId};

use super::{Discard, DraftsLost, TabModel};
use crate::staged::{
    discard_drafts_title, discard_fields_title, discard_title, draft_detail, field_detail,
};

pub(super) const UNSAVED: &str = "Not saved to the database yet.";

/// Whether `action` puts other rows under the open editors. Leaving the browse keeps the rows, and
/// closing a result settles its editors itself.
pub(super) fn replaces_rows(action: &Discard) -> bool {
    !matches!(action, Discard::Edit | Discard::Close(_))
}

// Whether `action` replaces the result a value panel draft was opened on. Sorting or filtering the
// loaded rows only moves its row, and a result with a draft on it does not close.
fn replaces_result(action: &Discard) -> bool {
    replaces_rows(action) && !matches!(action, Discard::SortLoaded(..) | Discard::FilterLoaded(..))
}

fn verb(action: &Discard) -> String {
    match action {
        Discard::Run(..) => "Running".to_owned(),
        Discard::Rerun(_) => "Running again".to_owned(),
        Discard::Explain(_) => "Explaining".to_owned(),
        Discard::Filter(..) | Discard::FilterLoaded(..) => "Filtering".to_owned(),
        Discard::Sort(_) | Discard::SetSort(_) | Discard::SortLoaded(..) => "Sorting".to_owned(),
        Discard::Edit => "Editing".to_owned(),
        Discard::Close(_) => "Closing".to_owned(),
        Discard::Open(rel) => showing(rel),
    }
}

/// "Showing `rel`", what the question calls loading that table over the rows.
pub(crate) fn showing(rel: &dbento_core::RelationRef) -> String {
    format!("Showing {}", dbento_core::display_key(rel.name()))
}

impl TabModel {
    /// Notes that `view` opened or closed an editor over this tab's rows.
    pub fn note_editor(&mut self, view: EntityId, open: bool) {
        if open {
            self.editors.insert(view);
        } else {
            self.editors.remove(&view);
        }
    }

    /// Notes the texts changed in the value panel and not applied that sit on this tab's rows, by
    /// their columns' names as shown.
    pub fn note_drafts(&mut self, drafts: Vec<String>) {
        self.panel_drafts = drafts;
    }

    /// The columns of the value panel drafts on this tab's rows.
    pub(crate) fn panel_drafts(&self) -> &[String] {
        &self.panel_drafts
    }

    /// Whether staged edits, open cell or field editors, or value panel drafts hold the rows shown:
    /// whatever would replace them unasked waits.
    pub(super) fn holds_rows(&self) -> bool {
        !self.edits.is_empty() || !self.editors.is_empty() || !self.panel_drafts.is_empty()
    }

    // New rows replace the ones the noted drafts sit on. Those agreed to are noted no more.
    pub(super) fn lose_drafts(&mut self, cx: &mut Context<Self>) {
        if !self.panel_drafts.is_empty() {
            cx.emit(DraftsLost(std::mem::take(&mut self.panel_drafts)));
        }
    }

    // How many value panel drafts `action` would drop.
    fn drafts_under(&self, action: &Discard) -> usize {
        if replaces_result(action) {
            self.panel_drafts.len()
        } else {
            0
        }
    }

    // Lets go of what the user agreed to lose to `action`, so that it does not ask again.
    pub(super) fn agree_to(&mut self, action: &Discard) {
        if replaces_rows(action) {
            self.editors.clear();
        }
        if replaces_result(action) {
            self.panel_drafts.clear();
        }
    }

    // Whether `action` could drop what is typed in an open editor or the value panel. The run of a
    // browse change was asked about with the change, and the run after a save asks nothing.
    pub(super) fn typed_over(&self, action: &Discard) -> bool {
        let decided = matches!(action, Discard::Run(..)) && self.unstarted.is_some();
        let open = !self.editors.is_empty() && replaces_rows(action);
        (open || self.drafts_under(action) > 0) && !decided
    }

    /// The question that waits for the open editors to be staged.
    pub fn unsettled_question(&self) -> Option<u64> {
        self.discard.as_ref().filter(|q| !q.settled).map(|q| q.id)
    }

    /// Words question `id` now that the editors are staged but for the `open` fields, by name,
    /// whose text cannot be, and the value panel drafts. True when nothing is at stake, so the
    /// caller answers it with Discard unasked.
    pub fn settle_question(&mut self, id: u64, open: &[&str], cx: &mut Context<Self>) -> bool {
        let fields = open.len();
        let staged = self.edits.len();
        let drafts = (self.discard.as_ref()).map_or(0, |q| self.drafts_under(&q.action));
        if fields == 0 {
            self.forget_editors();
        }
        let Some(q) = self.discard.as_mut().filter(|q| q.id == id && !q.settled) else {
            return false;
        };
        q.settled = true;
        q.fields = fields;
        q.drafts = drafts;
        if staged == 0 && fields == 0 && drafts == 0 {
            return true;
        }
        q.title = match staged {
            0 if fields == 0 => discard_drafts_title(drafts),
            0 => discard_fields_title(fields),
            n => discard_title(n),
        };
        let edits = (staged > 0).then(|| UNSAVED.to_owned());
        let parts = edits
            .into_iter()
            .chain(draft_detail(&verb(&q.action), drafts))
            .chain(field_detail(&verb(&q.action), open));
        q.detail = parts.collect::<Vec<_>>().join(" ");
        cx.notify();
        false
    }
}
