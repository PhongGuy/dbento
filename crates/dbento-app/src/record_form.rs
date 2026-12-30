//! The record view: one row of a result as a Name / Value form, one line per column, whose
//! editable values open one at a time in a wrapping textarea.

use dbento_core::{EditValue, display_key};
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{InputEvent, RopeExt as _, Textarea, TextareaState};
use gpui_kit::component::scroll::ScrollbarAxis;
use gpui_kit::component::{ActiveTheme as _, Disableable as _, Sizable as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, AppContext as _, ClipboardItem, Context, Entity, EntityId, FocusHandle,
    Focusable, InteractiveElement, IntoElement, ParentElement, Render, SharedString,
    StatefulInteractiveElement as _, Styled, Subscription, TestSupportExt, Window, div, px,
};

use crate::keymap::{CancelRecordEdit, CommitRecordEdit};
use crate::record::{
    DOCUMENT_CAP, Marker, RecordField, Was, capped_document, display_text, edit_text,
    edits_as_bytes, more_fields_text, parse_edit, record_at, record_fields, row_title,
};
use crate::scroll::ScrollArea as _;
use crate::staged::{self, GridRow};
use crate::tab_model::{SaveState, TabModel};
use crate::{theme, ui};

/// Whether Enter types a newline in a field of `type_name` holding `text`: long-text types
/// (JSON, JSONB, XML, any case) and values that already span lines; elsewhere Enter stages.
pub fn enter_inserts_newline(type_name: &str, text: &str) -> bool {
    ["json", "jsonb", "xml"]
        .iter()
        .any(|t| type_name.eq_ignore_ascii_case(t))
        || text.contains('\n')
}

/// The key hint under an open field, for a field where Enter stages (false) or types a
/// newline (true).
pub fn edit_hint(multiline: bool) -> &'static str {
    #[cfg(target_os = "macos")]
    const MULTI: &str = "⌘+Enter save · Enter new line · Esc cancel";
    #[cfg(not(target_os = "macos"))]
    const MULTI: &str = "Ctrl+Enter save · Enter new line · Esc cancel";
    if multiline {
        MULTI
    } else {
        "Enter save · Shift+Enter new line · Esc cancel"
    }
}

/// The text size of a stacked field's name.
pub const STACKED_NAME_SIZE: gpui_kit::Pixels = px(13.);
/// The text size of a stacked field's type.
pub const STACKED_TYPE_SIZE: gpui_kit::Pixels = px(11.);

/// The border of a stacked field's value box: the theme's input border.
pub fn box_border(cx: &App) -> gpui_kit::Hsla {
    cx.theme().input
}

/// The open editor's padding at the kit's small input size, which a stacked value box shares
/// so the editor's border can cover the box's.
const EDIT_PX: gpui_kit::Pixels = px(8.);
const EDIT_PY: gpui_kit::Pixels = px(2.);

/// The leading key-marker slot and its gap to the name; stacked boxes inset by both.
const MARKER_SLOT: gpui_kit::Pixels = px(12.);
const MARKER_GAP: gpui_kit::Pixels = px(4.);

/// The text of a field left open because it cannot be staged, and which field it is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenField {
    /// The form, or the results pane for a cell.
    view: EntityId,
    /// The statement, table row and result column.
    at: (usize, usize, usize),
    /// Its column's name as shown.
    pub(crate) name: String,
    text: SharedString,
}

pub(crate) const ROWS_CHANGED: &str = "its rows changed";

/// Says that the text typed in column `name` went because of `why`, never what it was.
pub(crate) fn say_dropped(name: &str, why: &str, window: &mut Window, cx: &mut App) {
    let text = format!("The text typed in \"{name}\" was dropped because {why}.");
    let kind = ui::NoticeKind::Warning;
    ui::notice(window, cx, ui::Notice { text, kind });
}

impl OpenField {
    pub(crate) fn new(
        view: EntityId,
        at: (usize, usize, usize),
        name: String,
        text: SharedString,
    ) -> Self {
        Self {
            view,
            at,
            name,
            text,
        }
    }
}

/// The field whose value the editor holds.
struct Editing {
    /// Its result column.
    col: usize,
    /// The column's name as shown, kept for when the result it came from is gone.
    name: String,
    /// The editor's text as the field opened.
    opened: SharedString,
}

/// The form over one table row of one result of a tab.
pub struct RecordForm {
    model: Entity<TabModel>,
    stmt: usize,
    row: usize,
    focus: FocusHandle,
    editor: Entity<TextareaState>,
    editing: Option<Editing>,
    /// Whether Enter types a newline in the open field rather than staging it.
    multiline: bool,
    /// Why the open edit could not stage.
    error: Option<String>,
    /// The first word of every element id: `record` or `inspector`.
    prefix: &'static str,
    /// Each field as a name line over a filled value box, for a narrow dock.
    stacked: bool,
    /// Whether a row with a stored document shows it whole instead of its fields.
    document_mode: bool,
    /// The capped shell text of the last document shown, so a notify does not render it again.
    document_cache: Option<(DocumentKey, SharedString)>,
    _observe: Subscription,
    _leave: Subscription,
    _typed: Subscription,
}

impl RecordForm {
    /// A form over `model`, showing table row 0 of result 0 until told otherwise.
    pub fn new(model: Entity<TabModel>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        Self::build(model, "record", false, window, cx)
    }

    /// A form whose ids start `inspector-` instead of `record-`, each field stacked.
    pub fn inspector(model: Entity<TabModel>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        Self::build(model, "inspector", true, window, cx)
    }

    fn build(
        model: Entity<TabModel>,
        prefix: &'static str,
        stacked: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        // Staged edits and arriving rows change what the shown row reads.
        let observe = cx.observe(&model, |this, _, cx| {
            // A save that ended or a deletion taken back can lift the reason.
            if this.error.is_some() && this.stages(cx) {
                this.error = None;
            }
            cx.notify();
        });
        // The keymap decides Enter: it stages unless the editor's context says `multiline`.
        let editor = cx.new(|cx| {
            TextareaState::new(window, cx)
                .auto_grow(1, 10)
                .soft_wrap(true)
        });
        // A one-line value that gains a line break edits as multi-line from then on.
        let typed = cx.subscribe(&editor, |this: &mut Self, editor, e: &InputEvent, cx| {
            if matches!(e, InputEvent::Change)
                && this.editing.is_some()
                && !this.multiline
                && editor.read(cx).text().lines_len() > 1
            {
                this.multiline = true;
                cx.notify();
            }
        });
        let focus = cx.focus_handle();
        // Leaving the form stages its open field, so two forms over one tab never both hold
        // one; the window losing focus (switching apps) leaves the field open. Text that cannot
        // be staged stays in its field, so no click drops it unasked.
        let leave = cx.on_focus_out(&focus, window, |this, _, window, cx| {
            if window.is_window_active() {
                this.stage_open(window, cx);
            }
        });
        RecordForm {
            model,
            stmt: 0,
            row: 0,
            focus,
            editor,
            editing: None,
            multiline: false,
            error: None,
            prefix,
            stacked,
            document_mode: false,
            document_cache: None,
            _observe: observe,
            _leave: leave,
            _typed: typed,
        }
    }

    /// Shows table row `row` of result `stmt`, staging an open edit first; false when its text
    /// cannot be staged, which keeps the form on its row.
    pub fn show(
        &mut self,
        stmt: usize,
        row: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if (self.stmt, self.row) == (stmt, row) {
            return true;
        }
        // Followers ask on every notify, so text already refused is not tried again.
        if self.error.is_some() && !self.stages(cx) {
            return false;
        }
        if !self.finish_edit(true, window, cx) {
            return false;
        }
        self.stmt = stmt;
        self.row = row;
        cx.notify();
        true
    }

    /// Focuses the open field's editor, or the form with none open.
    pub fn take_keys(&self, window: &mut Window, cx: &mut App) {
        if self.editing.is_some() {
            self.editor.read(cx).focus_handle(cx).focus(window, cx);
        } else {
            self.focus.focus(window, cx);
        }
    }

    /// Whether a row with a stored document shows it instead of its fields.
    pub fn document_mode(&self) -> bool {
        self.document_mode
    }

    /// Shows (true) or leaves (false) the document of each row that has one; rows without a
    /// document keep showing their fields.
    pub fn set_document_mode(&mut self, on: bool, cx: &mut Context<Self>) {
        if self.document_mode != on {
            self.document_mode = on;
            cx.notify();
        }
    }

    /// (stmt, row) shown.
    pub fn shown(&self) -> (usize, usize) {
        (self.stmt, self.row)
    }

    /// Opens the editor on result column `col` (staging an open one first); false when the
    /// field is not editable, or when the open one cannot be staged, which keeps the keys.
    pub fn begin_edit(&mut self, col: usize, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let Some(field) = self.field_at(col, cx).filter(|f| f.editable) else {
            return false;
        };
        if !self.finish_edit(true, window, cx) {
            self.take_keys(window, cx);
            return false;
        }
        let text = edit_text(&field.value);
        self.multiline = enter_inserts_newline(&field.type_name, &text);
        self.editor.update(cx, |s, cx| {
            s.set_value(text, window, cx);
            s.focus(window, cx);
            s.select_all(window, cx);
        });
        self.editing = Some(Editing {
            col,
            name: display_key(&field.name),
            opened: self.editor.read(cx).value(),
        });
        self.note_open(true, cx);
        self.error = None;
        cx.notify();
        true
    }

    /// Closes the open field unstaged because its row now addresses other data; typed text is
    /// lost by that, so a notice names its column, never the text.
    pub fn drop_moved(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(open) = &self.editing
            && self.editor.read(cx).value() != open.opened
        {
            say_dropped(&open.name, ROWS_CHANGED, window, cx);
        }
        self.finish_edit(false, window, cx);
    }

    /// Stages the open edit for leaving the form; a value that does not parse stays open.
    pub fn stage_open(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.finish_edit(true, window, cx);
    }

    /// Stages the open edit; text that does not parse stays open with its error and is returned.
    pub fn settle(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Option<OpenField> {
        if self.finish_edit(true, window, cx) {
            return None;
        }
        let open = self.editing.as_ref()?;
        let at = (self.stmt, self.row, open.col);
        let text = self.editor.read(cx).value();
        Some(OpenField::new(cx.entity_id(), at, open.name.clone(), text))
    }

    /// The result column being edited.
    pub fn editing(&self) -> Option<usize> {
        self.editing.as_ref().map(|open| open.col)
    }

    /// The open field's column name, as shown to the user.
    pub fn editing_name(&self) -> Option<&str> {
        self.editing.as_ref().map(|open| open.name.as_str())
    }

    /// Why the open edit could not stage.
    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    /// Whether a field is open and has the keys.
    pub fn typing(&self, window: &Window, cx: &App) -> bool {
        self.editing.is_some() && self.editor.read(cx).focus_handle(cx).is_focused(window)
    }

    /// Why the form stays on its row while another is selected, and how to let it go; None with
    /// no field open.
    pub fn held_text(&self, cx: &App) -> Option<String> {
        let open = self.editing.as_ref()?;
        let title = row_title(record_at(self.model.read(cx), self.stmt, self.row));
        let name = &open.name;
        let parses = (self.field_at(open.col, cx)).is_none_or(|f| self.parsed(&f, cx).is_ok());
        Some(if parses {
            format!(
                "{title} stays here while the field \"{name}\" is open. Press Escape in the \
                 field to drop its text."
            )
        } else {
            format!(
                "{title} stays here until the text in \"{name}\" is corrected. Press Escape in \
                 the field to drop it."
            )
        })
    }

    /// Whether the open field's text could be staged as it stands; true with none open.
    pub fn stages(&self, cx: &App) -> bool {
        let Some(field) = self.editing().and_then(|col| self.field_at(col, cx)) else {
            return true;
        };
        self.typed_value(&field, cx).is_ok()
    }

    /// The name of the open field when its text could not be staged as it stands.
    pub(crate) fn held_name(&self, cx: &App) -> Option<&str> {
        let open = self.editing.as_ref()?;
        (!self.stages(cx)).then_some(open.name.as_str())
    }

    /// Whether a field is open on a row marked for deletion with text that is valid, so correcting
    /// it helps nothing.
    pub fn held_by_deletion(&self, cx: &App) -> bool {
        let Some(field) = self.editing().and_then(|col| self.field_at(col, cx)) else {
            return false;
        };
        let m = self.model.read(cx);
        matches!(record_at(m, self.stmt, self.row),
            GridRow::Loaded(r) if m.edits().is_deleted(r))
            && self.parsed(&field, cx).is_ok()
    }

    /// Whether a field's Revert takes clicks: no save is in flight.
    pub fn revert_live(&self, cx: &App) -> bool {
        self.model.read(cx).save_state() == SaveState::Idle
    }

    /// The field editor's textarea.
    pub fn editor(&self) -> &Entity<TextareaState> {
        &self.editor
    }

    /// The element id `<prefix>-<name>`.
    fn id(&self, name: &str) -> SharedString {
        format!("{}-{name}", self.prefix).into()
    }

    /// The shown row's field for result column `col`.
    fn field_at(&self, col: usize, cx: &App) -> Option<RecordField> {
        record_fields(self.model.read(cx), self.stmt, self.row)
            .into_iter()
            .find(|f| f.col == col)
    }

    /// What the editor's text reads as over the open `field`: None for no change.
    fn parsed(&self, field: &RecordField, cx: &App) -> Result<Option<EditValue>, String> {
        let text = self.editor.read(cx).value();
        parse_edit(&text, &field.value, edits_as_bytes(field))
    }

    /// As `parsed`, but a change to a field that takes none just now is refused with the reason.
    fn typed_value(&self, field: &RecordField, cx: &App) -> Result<Option<EditValue>, String> {
        let value = self.parsed(field, cx)?;
        if value.is_none() || field.editable {
            return Ok(value);
        }
        let m = self.model.read(cx);
        let deleted = matches!(record_at(m, self.stmt, self.row),
            GridRow::Loaded(r) if m.edits().is_deleted(r));
        let why = if m.save_state() != SaveState::Idle {
            "The staged edits are being saved, so nothing can change until that ends."
        } else if deleted {
            "This row is marked for deletion, so its values cannot change."
        } else {
            "This value cannot be changed now."
        };
        Err(why.to_owned())
    }

    /// Closes the editor, staging its text through `set_value` (one undo step) when `stage`;
    /// text that cannot be staged keeps it open with the error instead. Returns whether it closed.
    pub fn finish_edit(
        &mut self,
        stage: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(col) = self.editing() else {
            return true;
        };
        // A field gone with its row has nothing to stage into.
        if stage && let Some(field) = self.field_at(col, cx) {
            match self.typed_value(&field, cx) {
                Ok(Some(value)) => {
                    let (stmt, row) = (self.stmt, self.row);
                    self.model.update(cx, |m, cx| {
                        let at = record_at(m, stmt, row);
                        m.set_value(at, col, value, cx)
                    });
                }
                Ok(None) => {}
                Err(why) => {
                    self.error = Some(why);
                    cx.notify();
                    return false;
                }
            }
        }
        // The form takes focus back only from its own input, never from the SQL editor.
        if self.editor.read(cx).focus_handle(cx).is_focused(window) {
            self.focus.focus(window, cx);
        }
        self.editing = None;
        self.note_open(false, cx);
        self.error = None;
        cx.notify();
        true
    }

    // Tells the model whether new rows would take an open field with them.
    fn note_open(&self, open: bool, cx: &mut Context<Self>) {
        let form = cx.entity_id();
        self.model.update(cx, |m, cx| {
            m.note_editor(form, open);
            // The pane may say that a filter waits for this field.
            cx.notify();
        });
    }

    /// The dim "was" line under a staged field, with Revert and, for a capped original,
    /// Copy original.
    fn was_line(&self, col: usize, was: Was, cx: &Context<Self>) -> gpui_kit::Div {
        let (stmt, row) = (self.stmt, self.row);
        let revert = Button::new((self.id("revert"), col))
            .ghost()
            .xsmall()
            .label("Revert")
            .disabled(!self.revert_live(cx))
            .on_click(cx.listener(move |this, _, window, cx| {
                // An open draft of this field would restage the value once committed.
                if this.editing() == Some(col) {
                    this.finish_edit(false, window, cx);
                }
                this.model.update(cx, |m, cx| {
                    let at = record_at(m, stmt, row);
                    m.revert_cell(at, col, cx)
                });
            }));
        let copy = was.copy.map(|text| {
            Button::new((self.id("was-copy"), col))
                .ghost()
                .xsmall()
                .label("Copy original")
                .on_click(move |_, _, cx| {
                    cx.write_to_clipboard(ClipboardItem::new_string(text.clone()))
                })
        });
        div()
            .flex()
            .items_center()
            .gap_1()
            .pt_1()
            .text_xs()
            .child(
                div()
                    .id((self.id("was"), col))
                    .aria_label(was.text.clone())
                    .test_support()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_color(theme::dim(cx))
                    .child(was.text),
            )
            .child(revert)
            .children(copy)
    }

    /// The dim line under the was line naming what a reload found in the database now.
    fn fresh_line(&self, col: usize, text: String, cx: &Context<Self>) -> gpui_kit::Div {
        div().pt_1().text_xs().child(
            div()
                .id((self.id("fresh"), col))
                .aria_label(text.clone())
                .test_support()
                .truncate()
                .text_color(theme::dim(cx))
                .child(text),
        )
    }

    /// One Name / Value line: the 220 px name cell with its key marker and type, then the
    /// wrapping value.
    fn field(&self, f: RecordField, cx: &Context<Self>) -> AnyElement {
        let (dim, modified_fill) = (theme::dim(cx), theme::edit_pending(cx).fill);
        let theme = cx.theme();
        let (border, fg, danger) = (theme.border, theme.foreground, theme.danger);
        let (mono, mono_size) = (theme.mono_font_family.clone(), theme.mono_font_size);
        let col = f.col;
        let was = f.was.map(|was| self.was_line(col, was, cx));
        let fresh = f.fresh.map(|text| self.fresh_line(col, text, cx));
        let marker = f.marker.map(|m| {
            let (id, icon) = match m {
                Marker::PrimaryKey => ("pk", ui::Icons::KeyRound),
                Marker::ForeignKey => ("fk", ui::Icons::Link),
                Marker::Locator => ("lock", ui::Icons::Lock),
            };
            div()
                .id((self.id(id), col))
                .test_support()
                .flex()
                .flex_none()
                .items_center()
                .h(LINE)
                .child(ui::icon(icon, px(12.), dim))
        });
        let type_text = match &f.references {
            Some(r) => format!("{} → {r}", f.type_name),
            None => f.type_name.clone(),
        };
        let value = display_text(&f.value, &f.type_name);
        let placeholder = matches!(f.value, EditValue::Null | EditValue::Default);
        let name = div()
            .flex()
            .items_start()
            .gap(MARKER_GAP)
            // A fixed slot, empty without a marker, keeps every name on one left edge.
            .child(div().flex_none().w(MARKER_SLOT).children(marker))
            .child(
                div()
                    .id((self.id("name"), col))
                    .aria_label(f.name.clone())
                    .test_support()
                    .min_w_0()
                    .truncate()
                    .when(self.stacked, |d| d.text_size(STACKED_NAME_SIZE))
                    .text_color(fg)
                    .child(f.name),
            )
            .child(
                div()
                    .id((self.id("type"), col))
                    .aria_label(type_text.clone())
                    .test_support()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_right()
                    // Stacked types are small sans labels; the wide form keeps them mono.
                    .when(self.stacked, |d| d.text_size(STACKED_TYPE_SIZE))
                    .when(!self.stacked, |d| {
                        d.font_family(mono.clone()).text_size(mono_size)
                    })
                    .text_color(dim)
                    .child(type_text),
            );
        let value = if self.editing() == Some(col) {
            // Stopping the click keeps a click inside the editor from re-opening it.
            let error = self.error().map(str::to_owned).map(|e| {
                div()
                    .id(self.id("error"))
                    .aria_label(e.clone())
                    .test_support()
                    .pt_1()
                    .text_xs()
                    .text_color(danger)
                    .child(e)
            });
            let hint = edit_hint(self.multiline);
            let hint = div()
                .id(self.id("hint"))
                .aria_label(hint)
                .test_support()
                .pt_1()
                .text_xs()
                .text_color(dim)
                .child(hint);
            div()
                .id(self.id("editor"))
                // `multiline` turns off the keymap's Enter-stages binding for this field.
                .key_context(if self.multiline {
                    "RecordEditor multiline"
                } else {
                    "RecordEditor"
                })
                .test_support()
                .on_click(|_, _, cx| cx.stop_propagation())
                .child(
                    // The box grows outward by its padding and border, so the text stays
                    // where the read-only value drew it; in a stacked box the border lies on
                    // the box's own. A wrapper takes the margins so the width stretches too.
                    div().mx(-(EDIT_PX + px(1.))).my(-(EDIT_PY + px(1.))).child(
                        Textarea::new(&self.editor)
                            .font_family(mono)
                            .text_size(mono_size)
                            .small(),
                    ),
                )
                .child(hint)
                .children(error)
                .into_any_element()
        } else {
            div()
                .id((self.id("value"), col))
                .aria_label(value.clone())
                .test_support()
                .font_family(mono)
                .text_size(mono_size)
                .text_color(if placeholder { dim } else { fg })
                .when(f.editable, |d| {
                    d.cursor_text()
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.begin_edit(col, window, cx);
                        }))
                })
                .child(value)
                .into_any_element()
        };
        let row = if self.stacked {
            // The app canvas recesses the box from the panel in both themes; the editor
            // fill is the panel's own white in the light theme.
            let boxed = (self.id("box"), col).into();
            stacked_line(name, value, boxed, border, theme.background, box_border(cx))
                .children(was.map(|w| w.ml(MARKER_SLOT + MARKER_GAP)))
                .children(fresh.map(|f| f.ml(MARKER_SLOT + MARKER_GAP)))
        } else {
            line(
                name,
                div().child(value).children(was).children(fresh),
                border,
            )
        }
        .when(f.modified, |d| d.bg(modified_fill));
        if f.modified {
            div()
                .id((self.id("modified"), col))
                .test_support()
                .child(row)
                .into_any_element()
        } else {
            row.into_any_element()
        }
    }
}

/// What a cached document text was rendered for: run id, epoch, result, shown row, local sort,
/// under a sort the loaded row count, and the filter the shown rows follow.
type DocumentKey = (
    u64,
    u64,
    usize,
    u64,
    Option<(usize, bool)>,
    u64,
    Option<u64>,
);

/// The line `id` over a form that stays on its row while another is selected. It wraps, as it
/// says what to do.
pub fn held_line(id: &'static str, text: String) -> impl IntoElement {
    div()
        .id(id)
        .aria_label(text.clone())
        .test_support()
        .flex_none()
        .px_3()
        .py_1()
        .text_xs()
        .child(text)
}

/// The shared line height, so the sans name and the mono type and value sit on one baseline.
const LINE: gpui_kit::Pixels = px(18.);

/// A form line: the 220 px name cell, a hairline divider, then the value cell; at least 30 px
/// tall with a hairline under it.
fn line(name: impl IntoElement, value: impl IntoElement, border: gpui_kit::Hsla) -> gpui_kit::Div {
    let cell = || div().py(px(6.)).px_3().min_w_0();
    div()
        .flex()
        .min_h(px(30.))
        .border_b_1()
        .border_color(border)
        .text_sm()
        .line_height(LINE)
        .child(
            cell()
                .flex_none()
                .w(px(220.))
                .border_r_1()
                .border_color(border)
                .child(name),
        )
        .child(cell().flex_1().child(value))
}

/// A stacked form line for a narrow dock: the name line, then the value in a filled, bordered
/// mono box `box_id` at least 22 px tall, with a hairline under both. The box is inset past
/// the marker slot so it starts where the name does.
fn stacked_line(
    name: impl IntoElement,
    value: impl IntoElement,
    box_id: gpui_kit::ElementId,
    border: gpui_kit::Hsla,
    fill: gpui_kit::Hsla,
    box_border: gpui_kit::Hsla,
) -> gpui_kit::Div {
    div()
        .flex()
        .flex_col()
        .gap_1()
        .px_3()
        .py(px(6.))
        .border_b_1()
        .border_color(border)
        .text_sm()
        .line_height(LINE)
        .child(name)
        .child(
            div()
                .id(box_id)
                .test_support()
                .ml(MARKER_SLOT + MARKER_GAP)
                .min_h(px(22.))
                .px(EDIT_PX)
                .py(EDIT_PY)
                .rounded_sm()
                .border_1()
                .border_color(box_border)
                .bg(fill)
                .child(value),
        )
}

impl Focusable for RecordForm {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Render for RecordForm {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let m = self.model.read(cx);
        let fields = record_fields(m, self.stmt, self.row);
        let at = record_at(m, self.stmt, self.row);
        let more = match at {
            GridRow::Loaded(r) => {
                (m.results().get(self.stmt)).and_then(|res| more_fields_text(&res.store, r))
            }
            GridRow::Inserted(_) => None,
        };
        // Only a loaded row of an engine with documents offers the mode; the shell text is
        // built only while it is shown.
        let document = match at {
            GridRow::Loaded(r) => m
                .results()
                .get(self.stmt)
                .and_then(|res| res.store.document(r)),
            GridRow::Inserted(_) => None,
        };
        let has_document = document.is_some();
        let document_text = match (document, at) {
            (Some(doc), GridRow::Loaded(r)) if self.document_mode => {
                let store = &m.results()[self.stmt].store;
                // A sorted store reorders as rows arrive, so its shown rows key by count too.
                let sorted = store.local_sort();
                let rows = if sorted.is_some() {
                    store.searched()
                } else {
                    0
                };
                let filter = store.filter_mark();
                let key = (m.run_id(), m.epoch(), self.stmt, r, sorted, rows, filter);
                match &self.document_cache {
                    Some((k, text)) if *k == key => Some(text.clone()),
                    _ => {
                        let text: SharedString =
                            capped_document(doc.to_shell(true), DOCUMENT_CAP).into();
                        self.document_cache = Some((key, text.clone()));
                        Some(text)
                    }
                }
            }
            _ => None,
        };
        let deleted = self.stmt == 0
            && m.browse_result()
            && matches!(at, GridRow::Loaded(r) if m.edits().is_deleted(r));
        // A conflicting delete has no staged cell for a fresh line, so the mark carries it.
        let gone = (deleted && m.row_gone(at)).then(|| staged::fresh_text(staged::Fresh::Gone));
        let dim = theme::dim(cx);
        let (border, danger) = (cx.theme().border, cx.theme().danger);
        let root = div()
            .id(self.id("view"))
            .test_support()
            .key_context("RecordView")
            .track_focus(&self.focus)
            .on_action(cx.listener(|this, _: &CommitRecordEdit, window, cx| {
                this.finish_edit(true, window, cx);
            }))
            .on_action(cx.listener(|this, _: &CancelRecordEdit, window, cx| {
                this.finish_edit(false, window, cx);
            }))
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0();
        if fields.is_empty() {
            return root.child(
                div()
                    // The inspector's panel owns `inspector-empty`.
                    .id(self.id(if self.stacked { "form-empty" } else { "empty" }))
                    .aria_label("No rows")
                    .test_support()
                    .p_3()
                    .text_sm()
                    .text_color(dim)
                    .child("No rows"),
            );
        }
        let mode = has_document.then(|| {
            div().flex_none().px_3().py_1().child(ui::segmented(
                self.id("mode"),
                &["Fields", "Document"],
                usize::from(self.document_mode),
                cx.listener(|this, ix: &usize, _, cx| this.set_document_mode(*ix == 1, cx)),
                window,
                cx,
            ))
        });
        if let Some(text) = document_text {
            let mono = cx.theme().mono_font_family.clone();
            let mono_size = cx.theme().mono_font_size;
            return root.children(mode).child(
                div()
                    .id(self.id("document"))
                    .aria_label(text.clone())
                    .test_support()
                    .flex_1()
                    .min_h_0()
                    .px_3()
                    .py(px(6.))
                    .font_family(mono)
                    .text_size(mono_size)
                    .child(text)
                    .scrolls(ScrollbarAxis::Vertical),
            );
        }
        let lines: Vec<_> = fields.into_iter().map(|f| self.field(f, cx)).collect();
        // Fields past the result's columns are a count, read in full under Document.
        let more = more.map(|text| {
            div()
                .id(self.id("more-fields"))
                .aria_label(text.clone())
                .test_support()
                .px_3()
                .py(px(6.))
                .pl(px(12.) + MARKER_SLOT + MARKER_GAP)
                .text_sm()
                .line_height(LINE)
                .text_color(dim)
                .child(text)
        });
        let heading = |text: &'static str| div().text_xs().text_color(dim).child(text);
        let deleted_mark = deleted.then(|| {
            let fresh = gone.map(|text| {
                div()
                    .id(self.id("fresh-row"))
                    .aria_label(text.clone())
                    .test_support()
                    .min_w_0()
                    .truncate()
                    .text_color(dim)
                    .child(text)
            });
            div()
                .flex()
                .gap_2()
                .min_w_0()
                .text_xs()
                .child(
                    div()
                        .id(self.id("deleted"))
                        .aria_label("Deleted")
                        .test_support()
                        .flex_none()
                        .text_color(danger)
                        .child("Deleted"),
                )
                .children(fresh)
        });
        // Stacked fields name themselves, so the narrow form heads only a deleted row.
        let header = if self.stacked {
            div().children(deleted_mark.map(|d| d.px_3().py_1()))
        } else {
            // The Name heading sits past the same empty marker slot as the names below it.
            let name_heading = div()
                .flex()
                .gap(MARKER_GAP)
                .child(div().flex_none().w(MARKER_SLOT))
                .child(heading("Name").id(self.id("heading-name")).test_support());
            let value_heading = div()
                .flex()
                .justify_between()
                .child(heading("Value"))
                .children(deleted_mark);
            line(name_heading, value_heading, border)
        };
        root.children(mode)
            .child(
                div()
                    .id(self.id("header"))
                    .test_support()
                    .flex_none()
                    .child(header),
            )
            .child(
                div()
                    .id(self.id("fields"))
                    .flex_1()
                    .min_h_0()
                    .when(deleted, |d| d.bg(theme::edit_deleted(cx)).line_through())
                    .children(lines)
                    .children(more)
                    .scrolls(ScrollbarAxis::Vertical),
            )
    }
}
