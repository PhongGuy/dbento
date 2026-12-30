//! The discard question's part about open cell and field editors: the model knows that one is
//! open, and the view, which holds the text, stages it before the question is asked. A child
//! module, so it reads `TabModel`'s private state.

use gpui_kit::{Context, EntityId};

use super::{Discard, TabModel};
use crate::staged::{discard_fields_title, discard_title, field_detail};

pub(super) const UNSAVED: &str = "Not saved to the database yet.";

/// Whether `action` puts other rows under the open editors. Leaving the browse keeps the rows, and
/// closing a result settles its editors itself.
pub(super) fn replaces_rows(action: &Discard) -> bool {
    !matches!(action, Discard::Edit | Discard::Close(_))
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

    // Whether `action` could drop what is typed in an open editor. The run of a browse change was
    // asked about with the change, and the run after a save asks nothing.
    pub(super) fn typed_over(&self, action: &Discard) -> bool {
        let decided = matches!(action, Discard::Run(..)) && self.unstarted.is_some();
        !self.editors.is_empty() && replaces_rows(action) && !decided
    }

    /// The question that waits for the open editors to be staged.
    pub fn unsettled_question(&self) -> Option<u64> {
        self.discard.as_ref().filter(|q| !q.settled).map(|q| q.id)
    }

    /// Words question `id` now that the editors are staged but for the `open` fields, by name,
    /// whose text cannot be. True when nothing is at stake, so the caller answers it with Discard
    /// unasked.
    pub fn settle_question(&mut self, id: u64, open: &[&str], cx: &mut Context<Self>) -> bool {
        let fields = open.len();
        let staged = self.edits.len();
        if fields == 0 {
            // A view that went with its editor open never said so.
            self.editors.clear();
        }
        let Some(q) = self.discard.as_mut().filter(|q| q.id == id && !q.settled) else {
            return false;
        };
        q.settled = true;
        q.fields = fields;
        if staged == 0 && fields == 0 {
            return true;
        }
        q.title = match staged {
            0 => discard_fields_title(fields),
            n => discard_title(n),
        };
        let edits = (staged > 0).then(|| UNSAVED.to_owned());
        let parts = edits
            .into_iter()
            .chain(field_detail(&verb(&q.action), open));
        q.detail = parts.collect::<Vec<_>>().join(" ");
        cx.notify();
        false
    }
}
