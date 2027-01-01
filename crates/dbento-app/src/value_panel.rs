//! The value panel: a right-dock view of the grid cell under the cursor, editing a text or
//! JSON value of an editable browse result through a draft.

use std::ops::Range;
use std::sync::Arc;

use dbento_core::{CellRef, EditValue, display_key};
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Editor, EditorState, InputEvent, Rope};
use gpui_kit::component::{ActiveTheme as _, Disableable as _, Sizable as _};
use gpui_kit::{
    AnyElement, App, AppContext as _, Context, Entity, EntityId, EventEmitter, Hsla, ImageSource,
    InteractiveElement as _, IntoElement, ObjectFit, ParentElement as _, PathPromptOptions, Render,
    RenderImage, Role, SharedString, StatefulInteractiveElement as _, Styled as _,
    StyledImage as _, Subscription, Task, TestSupportExt as _, UniformListScrollHandle, Window,
    div, img, px, uniform_list,
};

use crate::export::land_error_text;
use crate::objects::size_words;
use crate::open_work::{self, Work};
use crate::query_tab::QueryTab;
use crate::record::row_title;
use crate::results_pane::{CursorCell, filter_mark};
use crate::scroll::scroll_list;
use crate::shell::panel_box;
use crate::staged::{GridRow, cell_of};
use crate::tab_model::{SaveState, TabModel};
use crate::value_view::{
    CellCopy, Declared, DraftCheck, HIDDEN_CHARACTERS, IMAGE_LIMITS, Prepared, PreviewError,
    REPLACE_FILE_CAP, ReadCapped, RgbaPreview, ValueKind, ValueTab, check_draft, copy_cell,
    count_label, default_tab, edit_offer, file_bytes, format_draft, has_hidden, hex_row,
    hex_row_count, image_caption, prepare, read_capped, save_bytes, suggested_name, tabs_for,
    whole_copy,
};
use crate::{theme, ui};

/// What the value panel asks of the shell.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ValuePanelEvent {
    /// The panel's X was pressed.
    Close,
}

/// The cell's shown value: its staged value on the browse result, else the loaded one; None for DEFAULT.
fn shown_cell<'a>(m: &'a TabModel, at: &CursorCell) -> Option<CellRef<'a>> {
    let store = &m.results().get(at.stmt)?.store;
    let browse = at.stmt == 0 && m.browse_result();
    let staged = match at.row {
        GridRow::Inserted(ix) => m.edits().new_cell(ix, at.col),
        GridRow::Loaded(r) => m.edits().cell(r, at.col),
    }
    .filter(|_| browse);
    match (staged, at.row) {
        (Some(value), _) => cell_of(value),
        (None, GridRow::Inserted(_)) => None,
        (None, GridRow::Loaded(r)) => store.cell(r, at.col),
    }
}

// The run that brought the rows shown. A further page is a run of its own but leaves them, so
// `run_id` would not do.
fn rows_run(m: &TabModel) -> u64 {
    m.fresh_run().0
}

/// What puts a loaded row at a position: the filter in force, the local sort and that very row.
type Standing = (Option<u64>, Option<(usize, bool)>, Option<u64>);

/// The [`Standing`] of `at`. Rows arriving under a sort can change its row alone.
fn standing(m: &TabModel, at: &CursorCell) -> Standing {
    let Some(store) = m.results().get(at.stmt).map(|r| &r.store) else {
        return (None, None, None);
    };
    let loaded = match at.row {
        GridRow::Loaded(row) => store.loaded_row(row),
        GridRow::Inserted(_) => None,
    };
    (filter_mark(m, at.stmt), store.local_sort(), loaded)
}

/// Why the model will not let the panel change the cell at `at`, or None.
fn model_block(m: &TabModel, at: &CursorCell) -> Option<&'static str> {
    if let Some(block) = m.edit_block() {
        Some(block.reason())
    } else if !m.editable() || at.stmt != 0 {
        Some("Open the table to edit its values")
    } else if m.save_state() != SaveState::Idle {
        Some("Saving changes")
    } else if !m.can_set(at.row, at.col) {
        Some("This column cannot be edited")
    } else {
        None
    }
}

// An editor shaped for its content: JSON folds and scrolls sideways, text wraps unfolded.
fn editor_for(json: bool, window: &mut Window, cx: &mut Context<EditorState>) -> EditorState {
    let state = EditorState::new(window, cx);
    if json {
        state.language("json").folding(true).soft_wrap(false)
    } else {
        state.folding(false).soft_wrap(true)
    }
}

/// Why Apply found its cell gone: the row was deleted, the result replaced or editing stopped.
const CANNOT_EDIT: &str = "This cell can no longer be edited";
/// Why Save found a different value under its cell once the dialog closed.
const RESULT_CHANGED: &str = "The result changed while choosing the file";
/// Why a parked draft did not come back.
const DROPPED: &str = "Unapplied draft dropped: the cell changed";

// What the panel draws from the followed tab beyond its cell key: the why line's block and
// whether staging and Set NULL are offered. A notify that leaves it unchanged draws nothing new.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Outside {
    block: Option<&'static str>,
    stage: bool,
    null: bool,
}

// A cell the panel may stage on: its position, the run it belongs to and, on an inserted row,
// the row's id, so a late file read finds the row again or stages nothing.
#[derive(Debug, Clone, Copy)]
struct Target {
    model: EntityId,
    at: CursorCell,
    run: u64,
    row_id: Option<u64>,
}

// The cell a Save to file began on, and what its failure calls it.
struct Saved {
    target: Target,
    stood: Standing,
    place: String,
}

// A cell's identity, cheap to compare on every notify: the run, the filter the shown rows follow
// (it decides which row is at a position), the staged edits' stamp, the cell by its loaded row, which
// stays when others land above it, and the shown slice's address and length, so a re-staged or
// reloaded value reads as a new cell. Stamps only ever compare for equality: undo brings an older one
// back.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CellKey {
    run: u64,
    filter: Option<u64>,
    stamp: u64,
    at: CursorCell,
    cell: (u8, usize, usize),
}

impl CellKey {
    fn new(m: &TabModel, at: CursorCell) -> Self {
        let cell = match shown_cell(m, &at) {
            None => (0, 0, 0),
            Some(CellRef::Null) => (1, 0, 0),
            Some(CellRef::Text(s)) => (2, s.as_ptr() as usize, s.len()),
            Some(CellRef::Bytes(b)) => (3, b.as_ptr() as usize, b.len()),
            Some(_) => (4, 0, 0),
        };
        let (filter, _, loaded) = standing(m, &at);
        Self {
            run: rows_run(m),
            filter,
            stamp: m.edits().stamp(),
            at: CursorCell {
                row: loaded.map_or(at.row, GridRow::Loaded),
                ..at
            },
            cell,
        }
    }
}

// The editable copy of one cell's stored text, with what was checked on its last change.
struct Draft {
    at: CursorCell,
    // An inserted row's id: its index shifts when an earlier inserted row goes.
    row_id: Option<u64>,
    run: u64,
    kind: ValueKind,
    declared: Declared,
    // Its column's name as shown.
    name: String,
    opening: String,
    editor: Entity<EditorState>,
    dirty: bool,
    // The text last checked while an input method was composing in it; None once that ended.
    composed: Option<Rope>,
    // Its rows went while it was parked: it only waits to say so in the panel.
    lost: bool,
    check: DraftCheck,
    hidden: bool,
    _changes: [Subscription; 2],
}

// What became of the followed tab's parked draft on a refresh.
enum Unparked {
    Nothing,
    Back(Box<Draft>),
    Dropped,
}

// What the panel has for the cell under the cursor.
enum State {
    Empty,
    Default,
    Loading,
    Ready(Box<Prepared>),
}

/// The value panel's state; the shell decides whether it is in the dock.
pub struct ValuePanel {
    open: bool,
    tab: Option<Entity<QueryTab>>,
    key: Option<CellKey>,
    showing: Option<CursorCell>,
    state: State,
    view: Option<ValueTab>,
    generation: u64,
    copies: u64,
    renders: u64,
    // The Text or JSON view's editor, with the generation and tab it was built for.
    editor: Option<(u64, ValueTab, Entity<EditorState>)>,
    // The Image view's preview, held until the cell changes or the panel closes.
    image: Option<Arc<RenderImage>>,
    // The shown cell's declared column type.
    declared: Option<Declared>,
    // The draft over an editable cell, and the generation a draft was last tried for.
    draft: Option<Draft>,
    drafted: Option<u64>,
    // Changed drafts set aside by query tab while the panel is closed, and whether the
    // followed tab's one was dropped because its cell changed meanwhile.
    parked: Vec<(EntityId, Draft)>,
    dropped: bool,
    // Why the last Apply or Set NULL staged nothing, until the draft changes.
    action_error: Option<String>,
    // Why Format left the draft as it was; it does not stop Apply.
    format_error: Option<String>,
    // Why the last Save or Replace from file failed; it does not stop Apply either.
    file_error: Option<String>,
    // The outside state as last rendered.
    drawn: Outside,
    hex_scroll: UniformListScrollHandle,
    _prepare: Option<Task<()>>,
    _follows: Vec<Subscription>,
}

impl EventEmitter<ValuePanelEvent> for ValuePanel {}

impl ValuePanel {
    /// A closed panel with nothing selected.
    pub fn new(_cx: &mut Context<Self>) -> Self {
        Self {
            open: false,
            tab: None,
            key: None,
            showing: None,
            state: State::Empty,
            view: None,
            generation: 0,
            copies: 0,
            renders: 0,
            editor: None,
            image: None,
            declared: None,
            draft: None,
            drafted: None,
            parked: Vec::new(),
            dropped: false,
            action_error: None,
            format_error: None,
            file_error: None,
            drawn: Outside::default(),
            hex_scroll: UniformListScrollHandle::new(),
            _prepare: None,
            _follows: Vec::new(),
        }
    }

    /// Records whether the panel is in the dock; a closed panel drops what it showed.
    pub fn set_open(&mut self, open: bool, cx: &mut Context<Self>) {
        self.open = open;
        if open {
            self.refresh(cx);
        } else {
            self.park();
            self.forget(cx);
        }
        cx.notify();
    }

    // Sets a changed draft aside under its tab, replacing any older one; a clean draft goes.
    fn park(&mut self) {
        let (Some(tab), Some(d)) = (&self.tab, self.draft.take()) else {
            return;
        };
        if d.dirty {
            let id = tab.entity_id();
            self.parked.retain(|(t, _)| *t != id);
            self.parked.push((id, d));
        }
    }

    /// Unapplied drafts held for query tab `tab`: its live dirty draft when it is the followed
    /// tab, plus a parked one.
    pub fn drafts_for(&self, tab: EntityId) -> usize {
        let live = self.tab.as_ref().map(Entity::entity_id) == Some(tab) && self.pinned().is_some();
        let parked = self.parked.iter().filter(|(t, d)| *t == tab && !d.lost);
        usize::from(live) + parked.count()
    }

    /// The editor and text of each draft `drafts_for` counts, which tell a changed or replaced
    /// draft from the one seen before.
    pub fn draft_texts(&self, tab: EntityId, cx: &App) -> Vec<(EntityId, SharedString)> {
        let followed = self.tab.as_ref().map(Entity::entity_id) == Some(tab);
        let live = self.draft.iter().filter(|d| followed && d.dirty);
        let parked = self.parked.iter().filter(|(t, d)| *t == tab && !d.lost);
        live.chain(parked.map(|(_, d)| d))
            .map(|d| (d.editor.entity_id(), d.editor.read(cx).value()))
            .collect()
    }

    /// Unapplied drafts held for every tab, live and parked.
    pub fn drafts_total(&self) -> usize {
        let parked = self.parked.iter().filter(|(_, d)| !d.lost);
        usize::from(self.pinned().is_some()) + parked.count()
    }

    /// Forgets the draft parked for query tab `tab`, once that tab is gone.
    pub fn drop_tab(&mut self, tab: EntityId) {
        self.parked.retain(|(t, _)| *t != tab);
    }

    /// Forgets the drafts of query tab `tab` that the user agreed to lose, live or parked. The tab
    /// may be mid-update, so the panel looks at it again only later.
    pub(crate) fn forget_drafts(&mut self, tab: EntityId, cx: &mut Context<Self>) {
        self.drop_tab(tab);
        if self.tab.as_ref().map(Entity::entity_id) == Some(tab) {
            self.forget(cx);
        }
        let panel = cx.weak_entity();
        cx.defer(move |cx| {
            panel.update(cx, |p, cx| p.refresh(cx)).ok();
        });
    }

    /// Notes that the rows under query tab `tab`'s parked draft went, which the user was told.
    pub(crate) fn lose_parked(&mut self, tab: EntityId) {
        let gone = self.parked.iter_mut().filter(|(t, _)| *t == tab);
        gone.for_each(|(_, d)| d.lost = true);
    }

    // Tells the followed tab's model which drafts sit on its rows, for the question it asks before
    // new rows replace them.
    fn count_drafts(&self, cx: &mut Context<Self>) {
        let (Some(tab), Some(model)) = (&self.tab, self.followed_model(cx)) else {
            return;
        };
        let (id, run) = (tab.entity_id(), rows_run(model.read(cx)));
        let live = self.draft.iter().filter(|d| d.dirty);
        let parked = (self.parked.iter()).filter_map(|(t, d)| (*t == id).then_some(d));
        let names = live.chain(parked).filter(|d| d.run == run);
        let drafts: Vec<_> = names.map(|d| d.name.clone()).collect();
        if model.read(cx).panel_drafts() != drafts {
            model.update(cx, |m, _| m.note_drafts(drafts));
        }
    }

    /// Forgets every parked draft and the live one, when all tabs close at once.
    pub fn drop_all(&mut self, cx: &mut Context<Self>) {
        // Nothing parks here: the followed tab is closing too.
        self.parked.clear();
        self.forget(cx);
        cx.notify();
    }

    // Takes the followed tab's parked draft back when its cell still holds the text it opened
    // with, on its row as it is now; any change drops it. One whose cell takes no value now comes
    // back as it would have stayed, and cannot be applied. A save in flight leaves it parked.
    fn unpark(&mut self, cx: &App) -> Unparked {
        let (Some(tab), Some(model)) = (&self.tab, self.followed_model(cx)) else {
            return Unparked::Nothing;
        };
        let m = model.read(cx);
        let id = tab.entity_id();
        let Some(ix) = self.parked.iter().position(|(t, _)| *t == id) else {
            return Unparked::Nothing;
        };
        if self.pinned().is_some() || m.save_state() != SaveState::Idle {
            return Unparked::Nothing;
        }
        let (_, mut d) = self.parked.swap_remove(ix);
        let row = draft_row(m, d.at.row, d.row_id).filter(|&row| {
            rows_run(m) == d.run
                && match m.settable(row, d.at.col) {
                    Some(EditValue::Text(t)) => t == d.opening,
                    Some(_) => false,
                    None => !m.can_set(row, d.at.col),
                }
        });
        match row {
            Some(row) => {
                d.at.row = row;
                Unparked::Back(Box::new(d))
            }
            None => Unparked::Dropped,
        }
    }

    /// Whether the panel is in the dock.
    pub fn is_open(&self) -> bool {
        self.open
    }

    /// Follows `tab`'s grid cursor, or shows nothing without a tab.
    pub fn follow(&mut self, tab: Option<Entity<QueryTab>>, cx: &mut Context<Self>) {
        if self.tab.as_ref().map(Entity::entity_id) == tab.as_ref().map(Entity::entity_id) {
            return;
        }
        // Replacing the list drops the old tab's subscriptions.
        self._follows = match &tab {
            Some(t) => {
                let (model, pane) = (
                    t.read(cx).model().clone(),
                    t.read(cx).results_pane().clone(),
                );
                let table = pane.read(cx).table().clone();
                vec![
                    cx.observe(&model, |this, _, cx| this.refresh(cx)),
                    cx.observe(&pane, |this, _, cx| this.refresh(cx)),
                    cx.observe(&table, |this, _, cx| this.refresh(cx)),
                ]
            }
            None => Vec::new(),
        };
        if let Some(tab) = &tab {
            let panel = cx.weak_entity();
            tab.update(cx, |t, _| t.followed_by(panel));
        }
        // The tab being left keeps its changed draft for when it is followed again.
        self.park();
        self.tab = tab;
        self.forget(cx);
        self.refresh(cx);
        cx.notify();
    }

    /// The cell the panel shows or is preparing.
    pub fn showing(&self) -> Option<CursorCell> {
        self.showing
    }

    /// Whether a preparation is running.
    pub fn loading(&self) -> bool {
        matches!(self.state, State::Loading)
    }

    /// Bumped once per new cell.
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// Cells copied out of the store so far.
    pub fn copies(&self) -> u64 {
        self.copies
    }

    /// Times the panel has rendered so far.
    pub fn renders(&self) -> u64 {
        self.renders
    }

    /// The prepared views of the shown cell.
    pub fn prepared(&self) -> Option<&Prepared> {
        match &self.state {
            State::Ready(p) => Some(p),
            State::Empty | State::Default | State::Loading => None,
        }
    }

    /// The selected view.
    pub fn tab(&self) -> Option<ValueTab> {
        self.view
    }

    /// The draft when there is one, else the Text or JSON view's editor, once rendered.
    pub fn editor(&self) -> Option<&Entity<EditorState>> {
        self.draft()
            .or_else(|| self.editor.as_ref().map(|(.., e)| e))
    }

    /// The draft editor on an editable text or JSON cell: the stored text as it opened.
    pub fn draft(&self) -> Option<&Entity<EditorState>> {
        self.draft.as_ref().map(|d| &d.editor)
    }

    /// The draft's cell while its text differs from the opening text.
    pub fn pinned(&self) -> Option<CursorCell> {
        self.draft.as_ref().filter(|d| d.dirty).map(|d| d.at)
    }

    /// Stages the draft as `EditValue::Text` through `TabModel::set_value`; false when it is
    /// unchanged, blocked by the JSON check, or refused (then `value-panel-error` says why).
    pub fn apply(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(d) = &self.draft else {
            return false;
        };
        if !d.dirty || matches!(d.check, DraftCheck::Blocks(_)) {
            return false;
        }
        let (at, run, row_id, text) =
            (d.at, d.run, d.row_id, d.editor.read(cx).value().to_string());
        // The model re-checks the cell, so a deleted row or a replaced result stages nothing.
        let staged = at.stmt == 0
            && self.followed_model(cx).is_some_and(|m| {
                m.update(cx, |m, cx| {
                    let row = draft_row(m, at.row, row_id);
                    rows_run(m) == run
                        && row
                            .is_some_and(|row| m.set_value(row, at.col, EditValue::Text(text), cx))
                })
            });
        if !staged {
            self.action_error = Some(CANNOT_EDIT.to_owned());
            cx.notify();
            return false;
        }
        self.draft = None;
        self.key = None;
        self.refresh(cx);
        true
    }

    /// Drops the draft; the panel follows the cursor again.
    pub fn discard(&mut self, cx: &mut Context<Self>) {
        self.draft = None;
        self.action_error = None;
        self.format_error = None;
        self.file_error = None;
        self.key = None;
        self.refresh(cx);
    }

    /// Pretty-prints the draft with `format_draft`; changes only the draft, or says why not.
    pub fn format(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(d) = self
            .draft
            .as_ref()
            .filter(|d| matches!(d.kind, ValueKind::Json))
        else {
            return;
        };
        let editor = d.editor.clone();
        match format_draft(&editor.read(cx).value()) {
            // Setting the text emits no change event, so the draft is re-checked by hand.
            Ok(pretty) => {
                editor.update(cx, |e, cx| e.set_value(pretty, window, cx));
                self.draft_changed(cx);
            }
            Err(why) => {
                self.format_error = Some(why);
                cx.notify();
            }
        }
    }

    /// Stages `EditValue::Null` on the shown cell, dropping any draft; false when refused.
    pub fn set_null(&mut self, cx: &mut Context<Self>) -> bool {
        let staged = match (self.null_target(cx), self.followed_model(cx)) {
            (Some(at), Some(model)) => {
                model.update(cx, |m, cx| m.set_value(at.row, at.col, EditValue::Null, cx))
            }
            (None, _) | (_, None) => false,
        };
        if !staged {
            self.action_error = Some(CANNOT_EDIT.to_owned());
            cx.notify();
            return false;
        }
        self.draft = None;
        self.action_error = None;
        self.key = None;
        self.refresh(cx);
        true
    }

    // The cell Set NULL would stage, when the value offers it and the column takes NULL.
    fn null_target(&self, cx: &App) -> Option<CursorCell> {
        let State::Ready(p) = &self.state else {
            return None;
        };
        if !edit_offer(&p.kind, p.cap, self.declared.as_ref()?).set_null {
            return None;
        }
        let at = self.stage_target(cx)?.at;
        let model = self.followed_model(cx)?;
        model.read(cx).nullable(at.col).then_some(at)
    }

    // The cell Replace from file would stage, when the value offers it.
    fn replace_target(&self, cx: &App) -> Option<Target> {
        let State::Ready(p) = &self.state else {
            return None;
        };
        if !edit_offer(&p.kind, p.cap, self.declared.as_ref()?).replace {
            return None;
        }
        self.stage_target(cx)
    }

    // Where a stage from the panel lands, when the model lets it be set: the draft's own row
    // while there is a draft, else the shown cell of the current run.
    fn stage_target(&self, cx: &App) -> Option<Target> {
        let model = self.followed_model(cx)?;
        let m = model.read(cx);
        let (at, run, row_id) = match &self.draft {
            Some(d) => {
                let row = draft_row(m, d.at.row, d.row_id)?;
                (CursorCell { row, ..d.at }, d.run, d.row_id)
            }
            None => {
                let at = self.showing?;
                let row_id = match at.row {
                    GridRow::Inserted(ix) => Some(m.edits().new_row_id(ix)?),
                    GridRow::Loaded(_) => None,
                };
                (at, self.key?.run, row_id)
            }
        };
        (rows_run(m) == run && model_block(m, &at).is_none()).then_some(Target {
            model: model.entity_id(),
            at,
            run,
            row_id,
        })
    }

    /// Asks where to save the shown value and writes it whole there, never opening the file. A
    /// draft, changed or not, is saved as it is shown when asked. Any other value is read from the model
    /// once the dialog closes, if the same row still shows there under the same run, filter and
    /// sort.
    pub fn save_to_file(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (State::Ready(p), Some(at), Some(declared), Some(key), Some(model)) = (
            &self.state,
            self.showing,
            self.declared.clone(),
            self.key,
            self.followed_model(cx),
        ) else {
            return;
        };
        let Some(name) = suggested_name(&p.kind, &declared) else {
            return;
        };
        // An inserted row is found again by its id, since an earlier one may go meanwhile.
        let row_id = match (&self.draft, at.row) {
            (Some(d), _) => d.row_id,
            (None, GridRow::Inserted(ix)) => model.read(cx).edits().new_row_id(ix),
            (None, GridRow::Loaded(_)) => None,
        };
        // The panel shows this text and not the cell's, whichever row stands there by now.
        // Without a change it is the text the cell held as the draft opened, to the byte.
        let changed = self.draft.as_ref().is_some_and(|d| d.dirty);
        let typed = self.draft.as_ref().map(|d| match d.dirty {
            true => CellCopy::Text(d.editor.read(cx).value().to_string()),
            false => CellCopy::Text(d.opening.clone()),
        });
        self.file_error = None;
        cx.notify();
        let run = key.run;
        // Named now, since the result may be gone by the time the save fails.
        let m = model.read(cx);
        let records = m.spec().temp_records();
        let column = (m.results().get(at.stmt))
            .and_then(|r| r.store.columns().get(at.col))
            .map_or("", |c| c.name());
        let saved = Saved {
            target: Target {
                model: model.entity_id(),
                at,
                run,
                row_id,
            },
            stood: standing(m, &at),
            place: format!("{}, {}", display_key(column), row_title(at.row)),
        };
        let dir = model.read(cx).spec().workspace.dir().to_path_buf();
        let reply = cx.prompt_for_new_path(&dir, Some(name));
        cx.spawn_in(window, async move |this, cx| {
            let path = match reply.await {
                Ok(Ok(Some(path))) => path,
                Ok(Ok(None)) | Err(_) => return,
                Ok(Err(e)) => {
                    let why = format!("Could not save the file: {e}");
                    let _ = this.update_in(cx, |this, window, cx| {
                        this.save_failed(&saved, why, window, cx);
                    });
                    return;
                }
            };
            // The shown value may be a staged edit, which only the model's thread can read.
            // A draft without a change goes with its row or its result, as any stored value does.
            let copy = model.read_with(cx, |m, _| {
                let stands = rows_run(m) == run && draft_row(m, at.row, row_id).is_some();
                typed.filter(|_| changed || stands).or_else(|| {
                    let row = draft_row(m, at.row, row_id).filter(|_| {
                        rows_run(m) == run
                            && filter_mark(m, at.stmt) == key.filter
                            && standing(m, &at) == saved.stood
                    })?;
                    shown_cell(m, &CursorCell { row, ..at }).map(whole_copy)
                })
            });
            let Some(copy) = copy else {
                let _ = this.update_in(cx, |this, window, cx| {
                    this.save_failed(&saved, RESULT_CHANGED.to_owned(), window, cx);
                });
                return;
            };
            let file = path.file_name().map_or_else(
                || path.display().to_string(),
                |f| f.to_string_lossy().into_owned(),
            );
            // The write outlives the tab and the panel's cell, but not the window.
            let Ok(held) = this.update_in(cx, |_, window, cx| {
                open_work::hold(Work::ValueFile(file.clone()), |_| true, window, cx)
            }) else {
                return;
            };
            let to = path.clone();
            let written = cx
                .background_spawn(async move {
                    let bytes = file_bytes(copy, &declared).ok_or(RESULT_CHANGED.to_owned())?;
                    save_bytes(&to, &bytes, records.as_ref())
                        .map(|()| bytes.len())
                        .map_err(|e| format!("Could not save the file: {}", land_error_text(&e)))
                })
                .await;
            drop(held);
            let _ = this.update_in(cx, |this, window, cx| match written {
                Ok(len) => {
                    let len = u64::try_from(len).unwrap_or(u64::MAX);
                    let notice = ui::Notice {
                        text: format!("Saved {} to {file}", size_words(len)),
                        kind: ui::NoticeKind::Success,
                    };
                    ui::notice(window, cx, notice);
                }
                Err(why) => this.save_failed(&saved, why, window, cx),
            });
        })
        .detach();
    }

    /// Asks for a file and stages its bytes on the shown binary cell, refusing a file over
    /// REPLACE_FILE_CAP; the cell is re-checked once the file is read, and a change stages nothing.
    pub fn replace_from_file(&mut self, cx: &mut Context<Self>) {
        let Some(target) = self.replace_target(cx) else {
            return;
        };
        self.file_error = None;
        cx.notify();
        let reply = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some("Replace value".into()),
        });
        cx.spawn(async move |this, cx| {
            let path = match reply.await {
                Ok(Ok(Some(paths))) => paths.into_iter().next(),
                Ok(Ok(None)) | Err(_) => None,
                Ok(Err(e)) => {
                    let why = ReadCapped::Io(std::io::Error::other(e.to_string())).to_string();
                    let _ = this.update(cx, |this, cx| this.file_failed(why, cx));
                    None
                }
            };
            let Some(path) = path else {
                return;
            };
            let read = cx
                .background_spawn(async move { read_capped(&path, REPLACE_FILE_CAP) })
                .await;
            let _ = this.update(cx, |this, cx| this.finish_replace(target, read, cx));
        })
        .detach();
    }

    // Stages the read bytes on the target cell when its run and row are still there and the
    // model still lets it be set; anything else says why on the error line.
    fn finish_replace(
        &mut self,
        target: Target,
        read: Result<Vec<u8>, ReadCapped>,
        cx: &mut Context<Self>,
    ) {
        let bytes = match read {
            Ok(bytes) => bytes,
            Err(e) => return self.file_failed(e.to_string(), cx),
        };
        let Target {
            model: asked,
            at,
            run,
            row_id,
        } = target;
        // Runs count from one on every tab, so the tab followed by now is compared too.
        let followed = self.followed_model(cx);
        let staged = followed.is_some_and(|model| {
            if model.entity_id() != asked {
                return false;
            }
            model.update(cx, |m, cx| {
                let Some(row) = draft_row(m, at.row, row_id) else {
                    return false;
                };
                let at = CursorCell { row, ..at };
                rows_run(m) == run
                    && model_block(m, &at).is_none()
                    && m.set_value(row, at.col, EditValue::Bytes(bytes), cx)
            })
        });
        if !staged {
            return self.file_failed(CANNOT_EDIT.to_owned(), cx);
        }
        // A draft begun on another cell while the file was chosen stays.
        if self.draft_on(&target, cx) {
            self.draft = None;
        }
        self.action_error = None;
        self.key = None;
        self.refresh(cx);
    }

    // Whether the draft sits on `target`'s cell: the same run, column and row, found by id on
    // an inserted row.
    fn draft_on(&self, target: &Target, cx: &App) -> bool {
        let (Some(d), Some(model)) = (&self.draft, self.followed_model(cx)) else {
            return false;
        };
        let m = model.read(cx);
        d.run == target.run
            && d.at.stmt == target.at.stmt
            && d.at.col == target.at.col
            && draft_row(m, d.at.row, d.row_id).is_some()
            && draft_row(m, d.at.row, d.row_id) == draft_row(m, target.at.row, target.row_id)
    }

    // Says why saving the cell `saved` failed: under the value while the panel still shows that
    // cell of that result, or nothing since its row went; else in a notice naming it.
    fn save_failed(
        &mut self,
        saved: &Saved,
        why: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.open && self.still_on(saved, cx) {
            return self.file_failed(why, cx);
        }
        let notice = ui::Notice {
            text: format!("{why} ({})", saved.place),
            kind: ui::NoticeKind::Warning,
        };
        ui::notice(window, cx, notice);
    }

    // Whether the panel is where it was when `saved` was: on that very cell, found by id on an
    // inserted row, or empty because that row is gone from the same result.
    fn still_on(&self, saved: &Saved, cx: &App) -> bool {
        let Target {
            model: asked,
            at: was,
            run,
            row_id,
        } = saved.target;
        let Some(model) = self.followed_model(cx) else {
            return false;
        };
        let m = model.read(cx);
        if model.entity_id() != asked || rows_run(m) != run || standing(m, &was) != saved.stood {
            return false;
        }
        let row = draft_row(m, was.row, row_id);
        match self.showing {
            None => row.is_none(),
            Some(at) => row.is_some_and(|row| at == CursorCell { row, ..was }),
        }
    }

    // Shows why a Save or Replace from file did nothing.
    fn file_failed(&mut self, why: String, cx: &mut Context<Self>) {
        self.file_error = Some(why);
        cx.notify();
    }

    // The followed query tab's model.
    fn followed_model(&self, cx: &App) -> Option<Entity<TabModel>> {
        self.tab.as_ref().map(|t| t.read(cx).model().clone())
    }

    /// The shown preview, while the Image view has one.
    pub fn image(&self) -> Option<&Arc<RenderImage>> {
        self.image.as_ref()
    }

    /// Shows view `tab`; ignored unless the shown value offers it.
    pub fn set_tab(&mut self, tab: ValueTab, cx: &mut Context<Self>) {
        let offered = self
            .prepared()
            .is_some_and(|p| tabs_for(&p.kind).contains(&tab));
        if offered && self.view != Some(tab) {
            self.view = Some(tab);
            cx.notify();
        }
    }

    /// Installs a background preparation; ignored unless `generation` is the current one.
    pub fn install(&mut self, generation: u64, mut prepared: Prepared, cx: &mut Context<Self>) {
        if generation != self.generation {
            return;
        }
        self.view = default_tab(&prepared.kind);
        // The decoded pixels move into the render image; a preview that fails opens on Hex
        // with its error.
        if let Some(Ok(preview)) = &mut prepared.preview {
            match render_image(preview) {
                Ok(image) => self.image = Some(image),
                Err(e) => prepared.preview = Some(Err(e)),
            }
        }
        if matches!(prepared.preview, Some(Err(_))) {
            self.view = Some(ValueTab::Hex);
        }
        self.state = State::Ready(Box::new(prepared));
        self._prepare = None;
        cx.notify();
    }

    // Drops the shown value and its key, so the next refresh starts from nothing.
    fn forget(&mut self, cx: &mut Context<Self>) {
        self.key = None;
        self.showing = None;
        self.generation += 1;
        self.clear(cx);
    }

    // Drops the prepared value, any preparation still running, the editors and the preview.
    // The preview leaves every window's atlas in a deferred effect, once no window is
    // mid-update and all of them are reachable.
    fn clear(&mut self, cx: &mut Context<Self>) {
        self.state = State::Empty;
        self.view = None;
        self.editor = None;
        self.declared = None;
        self.draft = None;
        self.drafted = None;
        self.dropped = false;
        self.action_error = None;
        self.format_error = None;
        self.file_error = None;
        self._prepare = None;
        if let Some(image) = self.image.take() {
            cx.defer(move |cx| cx.drop_image(image, None));
        }
    }

    // The key is computed from the cell's identity first, and the cell is copied only when
    // the key changed, so scrolling, fetching and every other notify cost one comparison.
    fn refresh(&mut self, cx: &mut Context<Self>) {
        if self.open {
            self.refresh_cell(cx);
        }
        self.count_drafts(cx);
    }

    fn refresh_cell(&mut self, cx: &mut Context<Self>) {
        // A changed draft holds the panel on its cell until a new run replaces the result.
        if let Some(d) = &self.draft
            && d.dirty
            && self.followed_model(cx).map(|m| rows_run(m.read(cx))) == Some(d.run)
        {
            return self.notify_if_outside_changed(cx);
        }
        let unparked = self.unpark(cx);
        // A restored draft's cell stands in for the cursor's, so later notifies hold on it.
        let at = match &unparked {
            Unparked::Back(d) => Some(d.at),
            Unparked::Nothing | Unparked::Dropped => self
                .tab
                .as_ref()
                .and_then(|t| t.read(cx).results_pane().read(cx).cursor_cell(cx)),
        };
        let key = at.and_then(|at| {
            let m = self.tab.as_ref()?.read(cx).model().read(cx);
            Some(CellKey::new(m, at))
        });
        // Without a cell there is no key to differ, so a value left from a draft is cleared here.
        let same = key == self.key && (key.is_some() || matches!(self.state, State::Empty));
        // The why line follows a save starting or ending even when the cell is the same.
        if same && matches!(unparked, Unparked::Nothing) {
            // Only its place changed, so what the panel holds of the cell stays, its scroll included.
            if std::mem::replace(&mut self.showing, at) != at {
                cx.notify();
            }
            return self.notify_if_outside_changed(cx);
        }
        self.key = key;
        self.generation += 1;
        self.clear(cx);
        self.showing = at;
        // A restored draft is this cell's draft already, so sync_draft builds no other.
        match unparked {
            Unparked::Back(d) => {
                self.draft = Some(*d);
                self.drafted = Some(self.generation);
            }
            Unparked::Dropped => self.dropped = true,
            Unparked::Nothing => {}
        }
        let (Some(tab), Some(at)) = (self.tab.clone(), at) else {
            return cx.notify();
        };
        let m = tab.read(cx).model().read(cx);
        // A restored draft is shown over the text it opened with: its cell may have moved or gone.
        let (declared, cell) = match &self.draft {
            Some(d) => (d.declared.clone(), Some(CellRef::Text(&d.opening))),
            None => {
                let columns = m.results().get(at.stmt).map(|r| r.store.columns());
                let Some(col) = columns.and_then(|c| c.get(at.col)) else {
                    return cx.notify();
                };
                (Declared::of(col), shown_cell(m, &at))
            }
        };
        self.declared = Some(declared.clone());
        let Some(copy) = cell.map(|c| copy_cell(c, &declared, IMAGE_LIMITS.max_encoded)) else {
            self.state = State::Default;
            return cx.notify();
        };
        self.copies += 1;
        self.state = State::Loading;
        let generation = self.generation;
        // Detection, JSON parsing and image decoding run off the UI thread: a panic there
        // must not reach the main thread's panic hook.
        self._prepare = Some(cx.spawn(async move |this, cx| {
            let prepared = cx
                .background_spawn(async move { prepare(copy, &declared, IMAGE_LIMITS) })
                .await;
            this.update(cx, |this, cx| this.install(generation, prepared, cx))
                .ok();
        }));
        cx.notify();
    }

    // Builds the Text or JSON view's editor once per cell and view, never per frame, so a
    // large value reaches the editor once; it needs the window, so render calls it.
    fn sync_editor(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (None, State::Ready(p), Some(view @ (ValueTab::Text | ValueTab::Json))) =
            (&self.draft, &self.state, self.view)
        else {
            self.editor = None;
            return;
        };
        if self
            .editor
            .as_ref()
            .is_some_and(|(g, v, _)| *g == self.generation && *v == view)
        {
            return;
        }
        let json = view == ValueTab::Json;
        let text = if json {
            p.pretty.clone().or_else(|| p.text.clone())
        } else {
            p.text.clone()
        }
        .unwrap_or_default();
        let editor = cx.new(|cx| {
            let mut state = editor_for(json, window, cx)
                .line_number(false)
                .default_value(text);
            state.set_readonly(true, cx);
            state
        });
        self.editor = Some((self.generation, view, editor));
    }

    // Builds the draft once per cell, from the model's whole stored text, when the model lets
    // the first statement's browse result set the cell and the value is edited as text.
    fn sync_draft(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.drafted == Some(self.generation) {
            return;
        }
        let (State::Ready(p), Some(at), Some(declared), Some(model)) = (
            &self.state,
            self.showing,
            &self.declared,
            self.followed_model(cx),
        ) else {
            return;
        };
        self.drafted = Some(self.generation);
        let m = model.read(cx);
        if at.stmt != 0
            || !m.can_set(at.row, at.col)
            || edit_offer(&p.kind, p.cap, declared).text.is_err()
        {
            return;
        }
        let Some(EditValue::Text(opening)) = m.settable(at.row, at.col) else {
            return;
        };
        let row_id = match at.row {
            GridRow::Inserted(ix) => Some(m.edits().new_row_id(ix)),
            GridRow::Loaded(_) => None,
        };
        // An inserted row without an id cannot be followed, so it gets no draft.
        if row_id == Some(None) {
            return;
        }
        let row_id = row_id.flatten();
        let name = (m.results().first())
            .and_then(|r| r.store.columns().get(at.col))
            .map_or_else(String::new, |c| display_key(c.name()));
        let (run, kind, declared) = (rows_run(m), p.kind.clone(), declared.clone());
        let json = matches!(kind, ValueKind::Json);
        // Typed text lands as typed: no auto-closed brackets, no indent added on Enter.
        let editor = cx.new(|cx| {
            editor_for(json, window, cx)
                .auto_close(false)
                .smart_indent(false)
                .line_number(false)
                .default_value(opening.clone())
        });
        let changes = cx.subscribe(&editor, |this, _, e: &InputEvent, cx| {
            if matches!(e, InputEvent::Change) {
                this.draft_changed(cx);
            }
        });
        let preedits = cx.observe(&editor, |this, editor, cx| {
            this.preedit_changed(&editor, cx)
        });
        self.editor = None;
        self.draft = Some(Draft {
            at,
            row_id,
            run,
            hidden: has_hidden(&opening),
            kind,
            declared,
            name,
            opening,
            editor,
            dirty: false,
            composed: None,
            lost: false,
            check: DraftCheck::Fine,
            _changes: [changes, preedits],
        });
    }

    // Follows text an input method has not committed, which the editor reports only by notifying.
    // The end of a composition counts too: a cancelled one takes its text back in silence. The
    // blinking cursor notifies as well, so the same text again is no change.
    fn preedit_changed(&mut self, editor: &Entity<EditorState>, cx: &mut Context<Self>) {
        // A parked draft's editor still notifies, and is not the live one.
        let Some(d) = self.draft.as_mut().filter(|d| d.editor == *editor) else {
            return;
        };
        // Cloning a rope shares its text, so this copies nothing however large the draft is.
        let editor = editor.read(cx);
        let composed = editor.is_composing().then(|| editor.text().clone());
        if d.composed != composed {
            d.composed = composed;
            self.draft_changed(cx);
        }
    }

    // Re-checks the draft after each edit; any edit clears a refused Apply's error.
    fn draft_changed(&mut self, cx: &mut Context<Self>) {
        let Some(d) = &mut self.draft else {
            return;
        };
        let value = d.editor.read(cx).value();
        d.dirty = value.as_ref() != d.opening.as_str();
        d.check = if d.dirty {
            check_draft(&value, &d.kind, &d.declared)
        } else {
            DraftCheck::Fine
        };
        d.hidden = has_hidden(&value);
        self.action_error = None;
        self.format_error = None;
        self.file_error = None;
        self.count_drafts(cx);
        cx.notify();
    }

    // The draft's error and warning, then Format on a JSON draft, Set NULL where the cell takes
    // it, and Apply and Discard while the draft differs.
    fn actions(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let d = self.draft.as_ref();
        let error = self.action_message();
        let warns = match d.map(|d| (&d.check, d.dirty)) {
            Some((DraftCheck::Warns(why), true)) => Some(why.as_str()),
            Some((DraftCheck::Warns(_) | DraftCheck::Blocks(_) | DraftCheck::Fine, _)) | None => {
                None
            }
        };
        let warning = [
            d.is_some_and(|d| d.hidden).then_some(HIDDEN_CHARACTERS),
            warns,
        ]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join("\n");
        let format = d.filter(|d| matches!(d.kind, ValueKind::Json)).map(|_| {
            ui::secondary(
                ui::accessibility_id(Button::new("value-panel-format"), "value-panel-format")
                    .xsmall()
                    .label("Format")
                    .on_click(cx.listener(|this, _, window, cx| this.format(window, cx))),
            )
        });
        let set_null = self.null_target(cx).map(|_| {
            ui::secondary(
                ui::accessibility_id(Button::new("value-panel-set-null"), "value-panel-set-null")
                    .xsmall()
                    .label("Set NULL")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.set_null(cx);
                    })),
            )
        });
        let replace = self.replace_target(cx).map(|_| {
            ui::secondary(
                ui::accessibility_id(
                    Button::new("value-panel-replace-file"),
                    "value-panel-replace-file",
                )
                .xsmall()
                .label("Replace from file")
                .on_click(cx.listener(|this, _, _, cx| this.replace_from_file(cx))),
            )
        });
        let save = self.saveable().then(|| {
            ui::secondary(
                ui::accessibility_id(
                    Button::new("value-panel-save-file"),
                    "value-panel-save-file",
                )
                .xsmall()
                .label("Save to file")
                .on_click(cx.listener(|this, _, window, cx| this.save_to_file(window, cx))),
            )
        });
        let blocked = self.draft_block(cx).is_some()
            || self.action_error.is_some()
            || d.is_some_and(|d| matches!(d.check, DraftCheck::Blocks(_)));
        let apply = d.filter(|d| d.dirty).map(|_| {
            [
                ui::accessibility_id(Button::new("value-panel-apply"), "value-panel-apply")
                    .primary()
                    .xsmall()
                    .label("Apply")
                    .disabled(blocked)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.apply(cx);
                    })),
                ui::secondary(
                    ui::accessibility_id(Button::new("value-panel-discard"), "value-panel-discard")
                        .xsmall()
                        .label("Discard")
                        .on_click(cx.listener(|this, _, _, cx| this.discard(cx))),
                ),
            ]
        });
        let buttons = [format, set_null, replace, save]
            .into_iter()
            .flatten()
            .chain(apply.into_iter().flatten())
            .collect::<Vec<_>>();
        if error.is_none() && warning.is_empty() && buttons.is_empty() {
            return None;
        }
        let row =
            (!buttons.is_empty()).then(|| div().flex().gap_1().px_3().py_1().children(buttons));
        Some(
            div()
                .id("value-panel-actions")
                .test_support()
                .flex()
                .flex_col()
                .flex_none()
                .children(error.map(|e| Self::line("value-panel-error", e, cx.theme().danger)))
                .children(
                    (!warning.is_empty())
                        .then(|| Self::line("value-panel-warning", warning, cx.theme().warning)),
                )
                .children(row)
                .into_any_element(),
        )
    }

    // One coloured message line, labelled with its text.
    fn line(id: &'static str, text: String, color: Hsla) -> impl IntoElement {
        div()
            .id(id)
            .aria_label(text.clone())
            .test_support()
            .px_3()
            .py_1()
            .text_color(color)
            .child(text)
    }

    // Whether the shown value has a file form to save.
    fn saveable(&self) -> bool {
        match (&self.state, &self.declared) {
            (State::Ready(p), Some(declared)) => suggested_name(&p.kind, declared).is_some(),
            (State::Ready(_), None) | (State::Empty | State::Default | State::Loading, _) => false,
        }
    }

    // The action row's error: a refused Apply or Set NULL, a refused Format, a failed Save or
    // Replace from file, else what the draft check blocks on.
    fn action_message(&self) -> Option<String> {
        let d = self.draft.as_ref();
        self.action_error
            .clone()
            .or_else(|| self.format_error.clone())
            .or_else(|| self.file_error.clone())
            .or_else(|| match d.map(|d| (&d.check, d.dirty)) {
                Some((DraftCheck::Blocks(why), true)) => Some(why.clone()),
                Some((DraftCheck::Blocks(_) | DraftCheck::Warns(_) | DraftCheck::Fine, _))
                | None => None,
            })
    }

    fn outside(&self, cx: &App) -> Outside {
        let block = match &self.draft {
            Some(_) => self.draft_block(cx),
            None => self
                .showing
                .zip(self.followed_model(cx))
                .and_then(|(at, model)| model_block(model.read(cx), &at)),
        };
        Outside {
            block,
            stage: self.stage_target(cx).is_some(),
            null: self.null_target(cx).is_some(),
        }
    }

    // Scrolling notifies the followed tab every frame; re-render only when what is drawn from
    // it changed. The shell caches the panel, so a tab read in render never redraws it alone:
    // everything render draws from the tab belongs in `Outside`.
    fn notify_if_outside_changed(&mut self, cx: &mut Context<Self>) {
        if self.outside(cx) != self.drawn {
            cx.notify();
        }
    }

    // Why the draft cannot be applied now: its run or row is gone, or the model refuses it.
    fn draft_block(&self, cx: &App) -> Option<&'static str> {
        let d = self.draft.as_ref()?;
        let Some(model) = self.followed_model(cx) else {
            return Some(CANNOT_EDIT);
        };
        let m = model.read(cx);
        match draft_row(m, d.at.row, d.row_id) {
            Some(row) if rows_run(m) == d.run => model_block(m, &CursorCell { row, ..d.at }),
            Some(_) | None => Some(CANNOT_EDIT),
        }
    }

    // The why line: what keeps a changed draft from applying, else why the shown cell has no
    // draft, from the model first and then from the value itself.
    fn why(&self, p: &Prepared, cx: &Context<Self>) -> Option<AnyElement> {
        let text = match &self.draft {
            Some(d) => {
                let block = self.draft_block(cx)?;
                if d.dirty {
                    format!("{block}: the draft is kept but cannot be applied")
                } else {
                    block.to_owned()
                }
            }
            None => {
                let at = self.showing?;
                let model = self.followed_model(cx)?;
                let declared = self.declared.as_ref()?;
                model_block(model.read(cx), &at)
                    .or_else(|| edit_offer(&p.kind, p.cap, declared).text.err())?
                    .to_owned()
            }
        };
        Some(
            div()
                .id("value-panel-why")
                .aria_label(text.clone())
                .test_support()
                .flex_none()
                .px_3()
                .py_1()
                .text_color(theme::dim(cx))
                .child(text)
                .into_any_element(),
        )
    }

    // The Hex view's rows `range`, each a mono line labelled with its text.
    fn hex_rows(&mut self, range: Range<usize>, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let (mono, mono_size) = (
            cx.theme().mono_font_family.clone(),
            cx.theme().mono_font_size,
        );
        let Some(bytes) = self.prepared().and_then(|p| p.bytes.as_deref()) else {
            return Vec::new();
        };
        range
            .filter_map(|i| {
                let line = hex_row(bytes, i)?;
                Some(
                    div()
                        .id(("value-panel-hex-row", i))
                        .aria_label(line.clone())
                        .test_support()
                        .px_2()
                        .h(px(20.))
                        .font_family(mono.clone())
                        .text_size(mono_size)
                        .whitespace_nowrap()
                        .child(line)
                        .into_any_element(),
                )
            })
            .collect()
    }

    // The view switcher over the tabs the shown kind offers; none for NULL and unsupported.
    fn tabs(&self, window: &mut Window, cx: &mut Context<Self>) -> Option<AnyElement> {
        let tabs = tabs_for(&self.prepared()?.kind);
        if tabs.is_empty() {
            return None;
        }
        let options: Vec<_> = tabs.iter().map(|t| (t.id(), t.label())).collect();
        let selected = self
            .view
            .and_then(|v| tabs.iter().position(|&t| t == v))
            .unwrap_or_default();
        let this = cx.entity().downgrade();
        let control = ui::segmented_ids(
            "value-panel-tabs",
            &options,
            selected,
            move |ix, _, cx| {
                if let Some(&tab) = tabs.get(*ix) {
                    this.update(cx, |p, cx| p.set_tab(tab, cx)).ok();
                }
            },
            window,
            cx,
        );
        Some(
            div()
                .flex_none()
                .px_3()
                .py_1()
                .child(control)
                .into_any_element(),
        )
    }

    // A one-line dim note in place of a view.
    fn note(id: &'static str, text: &'static str, cx: &Context<Self>) -> AnyElement {
        div()
            .id(id)
            .aria_label(text)
            .test_support()
            .px_3()
            .py_2()
            .text_color(theme::dim(cx))
            .child(text)
            .into_any_element()
    }

    // The preview scaled to fit, captioned with the format and the image's own size.
    fn image_view(&self, p: &Prepared, cx: &Context<Self>) -> AnyElement {
        let (ValueKind::Image(format), Some(Ok(preview)), Some(image)) =
            (&p.kind, &p.preview, &self.image)
        else {
            return div().flex_1().min_h_0().into_any_element();
        };
        let caption = image_caption(*format, preview.source_width, preview.source_height);
        div()
            .id("value-panel-image")
            .aria_label(caption.clone())
            .test_support()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .child(
                div().flex_1().min_h_0().p_3().child(
                    img(ImageSource::Render(Arc::clone(image)))
                        .object_fit(ObjectFit::Contain)
                        .size_full(),
                ),
            )
            .child(
                div()
                    .flex_none()
                    .px_3()
                    .py_1()
                    .text_color(theme::dim(cx))
                    .child(caption),
            )
            .into_any_element()
    }

    fn body(&self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        // A save refused after its cell went still says why under the empty panel.
        let note = |id, text, cx: &mut Context<Self>| {
            div()
                .flex()
                .flex_col()
                .child(Self::note(id, text, cx))
                .children(self.actions(cx))
                .into_any_element()
        };
        let p = match &self.state {
            State::Empty => {
                return note("value-panel-empty", "Select a cell to view its value", cx);
            }
            State::Default => return note("value-panel-note", "DEFAULT", cx),
            State::Loading => return div().flex_1().into_any_element(),
            State::Ready(p) => p,
        };
        let why = self.why(p, cx);
        let note = match p.kind {
            ValueKind::Null => Some("NULL"),
            ValueKind::Unsupported => Some("(unsupported value)"),
            ValueKind::Text | ValueKind::Json | ValueKind::Binary | ValueKind::Image(_) => None,
        };
        if let Some(note) = note {
            return div()
                .flex()
                .flex_col()
                .child(Self::note("value-panel-note", note, cx))
                .children(why)
                .children(self.actions(cx))
                .into_any_element();
        }
        // A draft takes the Text and JSON views' place, writable.
        let editor = match (&self.draft, &self.editor) {
            (Some(d), _) => Some((&d.editor, false)),
            (None, Some((.., e))) => Some((e, true)),
            (None, None) => None,
        };
        let view = match (self.view, editor) {
            (Some(tab @ (ValueTab::Text | ValueTab::Json)), Some((editor, readonly))) => div()
                .id(if tab == ValueTab::Json {
                    "value-panel-json"
                } else {
                    "value-panel-text"
                })
                .role(Role::Group)
                .test_support()
                .flex_1()
                .min_h_0()
                .child(
                    Editor::new(editor)
                        .readonly(readonly)
                        .bordered(false)
                        .h_full(),
                )
                .into_any_element(),
            (Some(ValueTab::Hex), _) => scroll_list(
                uniform_list(
                    "value-panel-hex",
                    hex_row_count(p.bytes.as_ref().map_or(0, Vec::len)),
                    cx.processor(|this, range: Range<usize>, _, cx| this.hex_rows(range, cx)),
                )
                .flex_1()
                .min_h_0(),
                &self.hex_scroll,
            )
            .into_any_element(),
            (Some(ValueTab::Image), _) => self.image_view(p, cx),
            (Some(ValueTab::Text | ValueTab::Json) | None, _) => {
                div().flex_1().min_h_0().into_any_element()
            }
        };
        let tabs = self.tabs(window, cx);
        let actions = self.actions(cx);
        // One error line at a time: an action's error stands in for the preview's until it clears.
        let error = match &p.preview {
            Some(Err(_)) if self.action_message().is_some() => None,
            Some(Err(e)) => {
                let message = e.message();
                Some(
                    div()
                        .id("value-panel-error")
                        .aria_label(message.clone())
                        .test_support()
                        .flex_none()
                        .px_3()
                        .py_1()
                        .text_color(cx.theme().danger)
                        .child(message),
                )
            }
            Some(Ok(_)) | None => None,
        };
        let count = count_label(p).map(|label| {
            div()
                .id("value-panel-count")
                .aria_label(label.clone())
                .test_support()
                .flex_none()
                .px_3()
                .py_1()
                .text_color(theme::dim(cx))
                .child(label)
        });
        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .children(tabs)
            .children(error)
            .child(view)
            .children(count)
            .children(why)
            .children(actions)
            .into_any_element()
    }
}

impl Render for ValuePanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.renders += 1;
        self.sync_draft(window, cx);
        self.sync_editor(window, cx);
        self.drawn = self.outside(cx);
        let dirty = self.pinned().map(|_| {
            div()
                .id("value-panel-dirty")
                .aria_label("Unapplied draft")
                .test_support()
                .pr_2()
                .text_color(cx.theme().warning)
                .child("Unapplied draft")
        });
        let dropped = self.dropped.then(|| {
            Self::line(
                "value-panel-dropped",
                DROPPED.to_owned(),
                cx.theme().warning,
            )
        });
        let header = ui::panel_header("Value", cx).children(dirty).child(
            ui::panel_close("value-panel-close", cx)
                .on_click(cx.listener(|_, _, _, cx| cx.emit(ValuePanelEvent::Close))),
        );
        panel_box(cx)
            .id("value-panel")
            .test_support()
            .flex()
            .flex_col()
            .text_color(cx.theme().sidebar_foreground)
            .child(header)
            .children(dropped)
            .child(self.body(window, cx))
    }
}

// Where the draft's row is now: a loaded row stays put, an inserted row is found by its id.
fn draft_row(m: &TabModel, row: GridRow, row_id: Option<u64>) -> Option<GridRow> {
    match (row, row_id) {
        (GridRow::Loaded(_), _) => Some(row),
        (GridRow::Inserted(_), Some(id)) => m.edits().new_row_index(id).map(GridRow::Inserted),
        (GridRow::Inserted(_), None) => None,
    }
}

// Moves a decoded preview's BGRA pixels into a one-frame render image, leaving the preview's
// sizes behind for the caption.
fn render_image(preview: &mut RgbaPreview) -> Result<Arc<RenderImage>, PreviewError> {
    let bgra = std::mem::take(&mut preview.bgra);
    let buffer = image::RgbaImage::from_raw(preview.width, preview.height, bgra)
        .ok_or_else(|| PreviewError::Decode("bad buffer".to_owned()))?;
    Ok(Arc::new(RenderImage::new(vec![image::Frame::new(buffer)])))
}
