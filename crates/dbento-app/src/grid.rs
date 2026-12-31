//! The result grid: a kit `DataTable` delegate over one statement's `ResultStore`, and the
//! text each cell shows.

use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::ops::RangeInclusive;
use std::rc::Rc;

use dbento_core::{
    CellRef, ColumnInfo, EditValue, Engine, FilterTextError, FkDirection, display_key,
};
use gpui_kit::base::ElementExt as _;
use gpui_kit::base::actions::{SelectNextColumn, SelectPrevColumn};
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::table::{Column, TableDelegate, TableEvent, TableSelection, TableState};
use gpui_kit::component::{ActiveTheme as _, Size, h_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, Bounds, Context, Div, Edges, Entity, Focusable as _, FontWeight,
    InteractiveElement, IntoElement, Modifiers, MouseButton, MouseDownEvent, MouseExitEvent,
    MouseMoveEvent, ParentElement, Pixels, Role, ScrollHandle, ScrollStrategy, SharedString,
    Stateful, StatefulInteractiveElement, Styled, TestSupportExt, Window, canvas, div, fill, point,
    px, size,
};

use crate::ai_settings::clip_error;
use crate::away_editor::AwayEditor;
use crate::grid_menu::GridTarget;
use crate::results::ResultStore;
use crate::runner::RunnerTuning;
use crate::staged::{GridRow, RowEdit, was_fresh_text};
use crate::tab_model::TabModel;
use crate::{settings, settings_store, theme, ui};

/// The kit's 4 px top and bottom cell padding would crowd a mono line in a grid row;
/// every column drops the vertical padding and centres its single line instead.
const CELL_PADDING: Edges<Pixels> = Edges {
    top: px(0.),
    right: px(8.),
    bottom: px(0.),
    left: px(8.),
};

/// The content width that makes a column `width` wide once the kit adds `CELL_PADDING`.
fn without_cell_padding(width: Pixels) -> Pixels {
    width - CELL_PADDING.left - CELL_PADDING.right
}

const MAX_TEXT_CHARS: usize = 256;
const MAX_HEX_BYTES: usize = 32;

/// The text a cell shows and whether it is dimmed. NULL is a dimmed "NULL"; text shows its
/// first line, at most 256 characters; bytes show as `\x` hex of the first 32 bytes, with
/// "…" when longer, followed by the byte count.
pub fn cell_display(cell: CellRef<'_>) -> (SharedString, bool) {
    match cell {
        CellRef::Null => ("NULL".into(), true),
        CellRef::Text(s) => {
            let line = s.lines().next().unwrap_or("");
            (
                line.chars().take(MAX_TEXT_CHARS).collect::<String>().into(),
                false,
            )
        }
        CellRef::Bytes(b) => {
            let mut out = String::from("\\x");
            for byte in b.iter().take(MAX_HEX_BYTES) {
                let _ = write!(out, "{byte:02x}");
            }
            if b.len() > MAX_HEX_BYTES {
                out.push('…');
            }
            let unit = if b.len() == 1 { "byte" } else { "bytes" };
            let _ = write!(out, " ({} {unit})", b.len());
            (out.into(), false)
        }
        // A kind core adds later is flagged, never passed off as NULL.
        _ => ("(unsupported value)".into(), true),
    }
}

/// The text an S3 listing cell shows: the first 256 characters with hidden ones escaped, cut
/// to 256, since keys are store text. NULL and bytes show as [`cell_display`] shows them.
pub fn s3_cell_display(cell: CellRef<'_>) -> (SharedString, bool) {
    match cell {
        CellRef::Text(s) => {
            let head: String = s.chars().take(MAX_TEXT_CHARS).collect();
            let shown: String = display_key(&head).chars().take(MAX_TEXT_CHARS).collect();
            (shown.into(), false)
        }
        CellRef::Null | CellRef::Bytes(_) | _ => cell_display(cell),
    }
}

/// What a staged value shows: text as [`cell_display`] shows it, "NULL" and "DEFAULT" dimmed.
pub fn staged_display(value: &EditValue) -> (SharedString, bool) {
    match value {
        EditValue::Null => ("NULL".into(), true),
        EditValue::Default => ("DEFAULT".into(), true),
        EditValue::Text(s) => cell_display(CellRef::Text(s)),
        EditValue::Bytes(b) => cell_display(CellRef::Bytes(b)),
        _ => ("(unsupported value)".into(), true),
    }
}

/// Whether a column of `type_name` (and Postgres type `pg_oid`, which wins when known)
/// holds numbers, so its cells align right.
pub fn is_numeric(type_name: &str, pg_oid: Option<u32>) -> bool {
    dbento_core::is_numeric_type(type_name, pg_oid)
}

fn numeric_column(col: &ColumnInfo) -> bool {
    is_numeric(col.type_name(), col.pg_type_oid())
}

/// Feeds the kit's table from statement `stmt` of the tab's current run. It holds no rows
/// itself; every call reads the model, so rows arriving later show on the next render.
pub struct ResultsDelegate {
    /// The tab whose results are shown.
    pub model: Entity<TabModel>,
    /// The index into `TabModel::results` of the statement shown.
    pub stmt: usize,
    /// The table's selection, mirrored by the pane because `render_td` cannot read its own state.
    pub selection: TableSelection,
    /// The range grown from the kit's cell with Shift or Ctrl; None while only the kit's
    /// selection applies.
    pub range: Option<GridSelection>,
    /// The open in-cell editor: table row, full table column (data + 1) and its input.
    pub editing: Option<(usize, usize, Entity<InputState>)>,
    /// Draws that input while its cell is out of view.
    pub away: AwayEditor,
    /// Where the last right-click landed, shared with the pane, whose context menu reads it.
    pub menu_target: Rc<Cell<GridTarget>>,
    /// The cell inside the range that the open grid menu acts on, which holds the kit's cursor
    /// until the menu closes, in table indexes.
    pub menu_cell: Option<(usize, usize)>,
    /// The data column whose header divider the pointer is on, painted in the hover colour.
    pub divider_hover: Rc<Cell<Option<usize>>>,
    /// A clone of the table's vertical scroll handle, read where the kit has the table leased.
    pub scroll: ScrollHandle,
    /// The filter row's fields; None draws no filter row.
    pub filter: Option<FilterField>,
}

/// Opens the filter field of a data column.
pub type FieldOpener = Rc<dyn Fn(usize, &mut Window, &mut App)>;

/// What serves the filter row, and which of its fields is open.
pub struct FilterField {
    /// The data column of the open field.
    pub open: Option<usize>,
    /// The one input every field shares, drawn in the open field while it or its
    /// right-click menu has the focus.
    pub input: Entity<InputState>,
    /// Opens a data column's field.
    pub opener: FieldOpener,
    /// Whether the header being drawn still owes the space right of its columns the row's band.
    /// The kit asks for that space in every body row too, which must draw none.
    pub band: bool,
    /// Whether the header being drawn has drawn the open field. It draws only the columns in
    /// view, and the input takes no keys while nothing draws it.
    pub drawn: bool,
}

/// The advance of one monospace character at the grid's font size.
pub const MONO_ADVANCE: f32 = 7.2;
/// The narrowest a data column starts out.
pub const MIN_COL_WIDTH: Pixels = px(48.);
/// The widest a data column starts out.
pub const MAX_COL_WIDTH: Pixels = px(400.);

/// Room the header keeps for the sort arrow: the 12 px icon and its 6 px gap.
const SORT_ROOM: f32 = 18.;

/// A data column's starting width: the wider of the header (name, type at `MONO_ADVANCE` per
/// char, a 6 px gap when a type shows, and `SORT_ROOM`) and the sampled cell text, plus 16 px
/// of padding, clamped to `MIN_COL_WIDTH..=MAX_COL_WIDTH`.
pub fn column_width(name: &str, type_name: &str, cells: usize) -> Pixels {
    column_width_at(name, type_name, cells, px(12.))
}

/// `column_width` with the per-character advance scaled to `font_size` (MONO_ADVANCE is the
/// 12 px advance).
pub fn column_width_at(name: &str, type_name: &str, cells: usize, font_size: Pixels) -> Pixels {
    content_width(name, type_name, cells, advance(font_size)).clamp(MIN_COL_WIDTH, MAX_COL_WIDTH)
}

/// The widest a fitted column grows.
pub const FIT_MAX_WIDTH: Pixels = px(800.);

/// `column_width`'s rule with `FIT_MAX_WIDTH` as the upper bound.
pub fn fit_width(name: &str, type_name: &str, cells: usize) -> Pixels {
    fit_width_at(name, type_name, cells, px(12.))
}

/// `fit_width` with the same scaling.
pub fn fit_width_at(name: &str, type_name: &str, cells: usize, font_size: Pixels) -> Pixels {
    content_width(name, type_name, cells, advance(font_size)).clamp(MIN_COL_WIDTH, FIT_MAX_WIDTH)
}

// Only the character advance follows the font size; the gap, sort room and padding stay fixed.
fn advance(font_size: Pixels) -> f32 {
    MONO_ADVANCE * f32::from(font_size) / 12.
}

/// The unclamped width of a column's header or its widest cell text, padding included.
fn content_width(name: &str, type_name: &str, cells: usize, advance: f32) -> Pixels {
    let chars = name.chars().count() + type_name.chars().count();
    let gap = if type_name.is_empty() { 0. } else { 6. };
    let header = chars as f32 * advance + gap + SORT_ROOM;
    px(header.max(cells as f32 * advance).ceil() + 16.)
}

/// Which data columns of one result the grid shows, and widths the user set for them. The
/// kit knows no hidden column, so the grid's table indexes count only visible columns
/// ("visible"), while selections handed to the rest of the app count every column ("full",
/// data + 1); this maps between the two.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ColumnView {
    names: Vec<String>,
    /// Data columns shown, in order.
    visible: Vec<usize>,
    widths: BTreeMap<usize, Pixels>,
}

impl ColumnView {
    /// Every column of a result with `names` shown at its starting width.
    pub fn new(names: Vec<String>) -> Self {
        let visible = (0..names.len()).collect();
        ColumnView {
            names,
            visible,
            widths: BTreeMap::new(),
        }
    }

    /// The result's column names the view was made for.
    pub fn names(&self) -> &[String] {
        &self.names
    }

    /// Hides data column `data`. False when out of range, already hidden, or the last
    /// visible column.
    pub fn hide(&mut self, data: usize) -> bool {
        match self.visible.iter().position(|&d| d == data) {
            Some(at) if self.visible.len() > 1 => {
                self.visible.remove(at);
                true
            }
            _ => false,
        }
    }

    /// Shows every column again; false when nothing was hidden.
    pub fn show_all(&mut self) -> bool {
        let hidden = self.any_hidden();
        self.visible = (0..self.names.len()).collect();
        hidden
    }

    /// Whether any column is hidden.
    pub fn any_hidden(&self) -> bool {
        self.visible.len() < self.names.len()
    }

    /// The data columns shown, in order.
    pub fn visible(&self) -> &[usize] {
        &self.visible
    }

    /// How many data columns show.
    pub fn visible_count(&self) -> usize {
        self.visible.len()
    }

    /// Visible table index -> data column; None for the gutter (0) and past the end.
    pub fn data_col(&self, ix: usize) -> Option<usize> {
        self.visible.get(ix.checked_sub(1)?).copied()
    }

    /// Data column -> visible table index; None when hidden.
    pub fn table_col(&self, data: usize) -> Option<usize> {
        self.visible
            .iter()
            .position(|&d| d == data)
            .map(|at| at + 1)
    }

    /// Visible-index selection -> full-index selection (data + 1); rows and the gutter unchanged.
    pub fn full_selection(&self, sel: TableSelection) -> TableSelection {
        let full = |ix: usize| match ix {
            0 => 0,
            ix => self.data_col(ix).map_or(ix, |d| d + 1),
        };
        match sel {
            TableSelection::Cell(r, c) => TableSelection::Cell(r, full(c)),
            TableSelection::Column(c) => TableSelection::Column(full(c)),
            other @ (TableSelection::None | TableSelection::Row(_)) => other,
        }
    }

    /// Full-index selection -> visible; None when it names a hidden column.
    pub fn visible_selection(&self, sel: TableSelection) -> Option<TableSelection> {
        let visible = |ix: usize| match ix {
            0 => Some(0),
            ix => self.table_col(ix - 1),
        };
        Some(match sel {
            TableSelection::Cell(r, c) => TableSelection::Cell(r, visible(c)?),
            TableSelection::Column(c) => TableSelection::Column(visible(c)?),
            other @ (TableSelection::None | TableSelection::Row(_)) => other,
        })
    }

    /// Sets data column `data`'s width, overriding its starting width.
    pub fn set_width(&mut self, data: usize, width: Pixels) {
        self.widths.insert(data, width);
    }

    /// The width set for data column `data`, if any.
    pub fn width(&self, data: usize) -> Option<Pixels> {
        self.widths.get(&data).copied()
    }
}

/// The row-number gutter's width: 48 px fits four digits, and each further digit of the
/// run's row cap adds 8 px. No cap is sized as eight digits, since the memory budget, not a
/// row count, bounds it.
pub fn gutter_width(cap: Option<u64>) -> Pixels {
    let digits = cap.unwrap_or(10_000_000).max(1).ilog10() + 1;
    px(48. + 8. * digits.saturating_sub(4) as f32)
}

/// The cell between its staged tint below and its selection mark on top; the cell truncates
/// (clips), so neither layer can be its child. `target` lies beneath them all.
fn layered(
    target: Div,
    under: Option<AnyElement>,
    cell: impl IntoElement,
    overlay: Option<impl IntoElement>,
    edge: Option<AnyElement>,
) -> impl IntoElement {
    div()
        .relative()
        .size_full()
        .child(target)
        .children(under)
        .child(cell)
        .children(overlay)
        .children(edge)
}

/// An absolute layer covering the whole cell, padding included, like the selection mark.
fn cell_layer() -> Div {
    div()
        .absolute()
        .top_0()
        .bottom_0()
        .left(-CELL_PADDING.left)
        .right(-CELL_PADDING.right)
}

/// Whether the cell at table position (`row_ix`, `col_ix`) is inside `sel`, and whether it is
/// the one selected cell, which also gets a ring. The gutter cell stands for its whole row.
pub fn selection_marks(sel: TableSelection, row_ix: usize, col_ix: usize) -> (bool, bool) {
    match sel {
        TableSelection::None => (false, false),
        TableSelection::Row(r) | TableSelection::Cell(r, 0) => (r == row_ix, false),
        TableSelection::Column(c) => (c == col_ix, false),
        TableSelection::Cell(r, c) => (r == row_ix && c == col_ix, r == row_ix && c == col_ix),
    }
}

/// A range selection in visible table indexes (gutter at column 0): the rectangle between
/// `anchor` and `focus`, plus rows added whole. The kit's selected cell sits on `focus`, except
/// on the cell a menu opened inside the range was pinned to (`ResultsDelegate::menu_cell`).
/// A rectangle with an end on the gutter covers whole rows, and so does a lone cell once whole
/// rows join it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GridSelection {
    anchor: (usize, usize),
    focus: (usize, usize),
    extra_rows: BTreeSet<usize>,
    /// The first loaded row that is no part of the rectangle; None takes in every row inside.
    limit: Option<u64>,
}

impl GridSelection {
    /// The rectangle from `anchor` to `focus`, each a (table row, table column).
    pub fn new(anchor: (usize, usize), focus: (usize, usize)) -> Self {
        GridSelection {
            anchor,
            focus,
            extra_rows: BTreeSet::new(),
            limit: None,
        }
    }

    /// Keeps rows that land inside the rectangle later out of it: `placed` is how many loaded rows
    /// the shown order holds now. A limit already set stays; `set_focus` lifts it.
    pub fn limit_to(&mut self, placed: u64) {
        self.limit.get_or_insert(placed);
    }

    /// Whether table row `row`, which shows loaded row `loaded`, landed inside the rectangle after
    /// its limit was set, so only adding it whole selects it.
    pub fn excludes(&self, row: usize, loaded: u64) -> bool {
        self.limit.is_some_and(|limit| loaded >= limit) && !self.extra_rows.contains(&row)
    }

    /// The same selection with every table row where `to` says it went, added rows that are gone
    /// left out; None when an end of the rectangle is gone.
    pub fn map_rows(&self, to: impl Fn(usize) -> Option<usize>) -> Option<Self> {
        Some(GridSelection {
            anchor: (to(self.anchor.0)?, self.anchor.1),
            focus: (to(self.focus.0)?, self.focus.1),
            extra_rows: self.extra_rows.iter().filter_map(|&r| to(r)).collect(),
            limit: self.limit,
        })
    }

    /// Where the range started.
    pub fn anchor(&self) -> (usize, usize) {
        self.anchor
    }

    /// The moving corner, where the kit's cursor sits.
    pub fn focus(&self) -> (usize, usize) {
        self.focus
    }

    /// Moves the moving corner, keeping the anchor and the added rows. The rectangle is made anew,
    /// so it takes in every row now inside it.
    pub fn set_focus(&mut self, focus: (usize, usize)) {
        self.focus = focus;
        self.limit = None;
    }

    /// Adds table row `row` whole, or drops it when it was added.
    pub fn toggle_row(&mut self, row: usize) {
        if !self.extra_rows.remove(&row) {
            self.extra_rows.insert(row);
        }
    }

    /// The rectangle's table columns; None when it covers whole rows.
    pub fn cols(&self) -> Option<RangeInclusive<usize>> {
        let (a, f) = (self.anchor.1, self.focus.1);
        let lone = self.anchor == self.focus && !self.extra_rows.is_empty();
        (a != 0 && f != 0 && !lone).then(|| a.min(f)..=a.max(f))
    }

    fn rect_rows(&self) -> RangeInclusive<usize> {
        let (a, f) = (self.anchor.0, self.focus.0);
        a.min(f)..=a.max(f)
    }

    /// Whether the cell at table (`row`, `col`) is selected; the gutter only on a whole row.
    pub fn contains(&self, row: usize, col: usize) -> bool {
        if self.extra_rows.contains(&row) {
            return true;
        }
        self.rect_rows().contains(&row) && self.cols().is_none_or(|c| c.contains(&col))
    }

    /// Every selected table row, ascending.
    pub fn rows(&self) -> Vec<usize> {
        let mut rows: BTreeSet<usize> = self.rect_rows().collect();
        rows.extend(self.extra_rows.iter().copied());
        rows.into_iter().collect()
    }

    /// How many rows `rows` lists, without listing them.
    pub fn row_count(&self) -> usize {
        let rect = self.rect_rows();
        let outside = self.extra_rows.iter().filter(|r| !rect.contains(r)).count();
        rect.count() + outside
    }
}

/// The data column shown at table column `ix`; `None` for the row-number gutter at 0.
pub fn data_col(ix: usize) -> Option<usize> {
    ix.checked_sub(1)
}

/// `sel` with `inserted` pinned rows removed: a row or cell on an inserted row is None,
/// a loaded one shifts up by `inserted`; a column or no selection is unchanged.
pub fn loaded_selection(sel: TableSelection, inserted: usize) -> Option<TableSelection> {
    match sel {
        TableSelection::Row(r) => Some(TableSelection::Row(r.checked_sub(inserted)?)),
        TableSelection::Cell(r, c) => Some(TableSelection::Cell(r.checked_sub(inserted)?, c)),
        other @ (TableSelection::None | TableSelection::Column(_)) => Some(other),
    }
}

/// Shift+click and Ctrl+click on a cell, ahead of the kit's own click: Shift moves the range's
/// moving corner there, Ctrl adds or drops the cell's row whole. Stopping the mouse down keeps
/// the kit from selecting the cell (or opening an editor on a double click), so the grid takes
/// focus here instead.
fn modifier_click(
    table: &mut TableState<ResultsDelegate>,
    row: usize,
    col: usize,
    modifiers: Modifiers,
    window: &mut Window,
    cx: &mut Context<TableState<ResultsDelegate>>,
) {
    let (shift, ctrl) = (modifiers.shift, modifiers.secondary(cx));
    if !shift && !ctrl {
        return;
    }
    cx.stop_propagation();
    window.focus(&table.focus_handle(cx), cx);
    // The range grows from the kit's cell, a selected row standing for its gutter cell.
    let base = match table.selection() {
        TableSelection::Cell(r, c) => (r, c),
        TableSelection::Row(r) => (r, 0),
        TableSelection::None | TableSelection::Column(_) => (row, col),
    };
    let mut range = table
        .delegate()
        .range
        .clone()
        .unwrap_or_else(|| GridSelection::new(base, base));
    if shift {
        range.set_focus((row, col));
    } else {
        range.toggle_row(row);
    }
    if let Some(store) = table.delegate().store(cx) {
        range.limit_to(store.searched());
    }
    let focus = range.focus();
    table.delegate_mut().range = Some(range);
    // The pane keeps the range on the select event naming its focus.
    if table.selection() != TableSelection::Cell(focus.0, focus.1) {
        table.set_selected_cell(focus.0, focus.1, cx);
    }
    cx.notify();
}

/// A row as the grid drew it. Rows land between frames, and a press is meant for the row that was
/// on screen, whichever table row it is by then.
#[derive(Clone, Copy)]
struct DrawnRow {
    run: u64,
    stmt: usize,
    row: usize,
    /// None for an inserted row, which keeps its table row.
    loaded: Option<u64>,
}

/// Answers a press on the cell at `col` of `drawn`. The kit picks on the release, by a table row
/// that others may have taken since, so the press picks and stops there: a release alone is
/// nothing to the kit.
fn press_cell(
    table: &mut TableState<ResultsDelegate>,
    drawn: Option<DrawnRow>,
    col: usize,
    e: &MouseDownEvent,
    window: &mut Window,
    cx: &mut Context<TableState<ResultsDelegate>>,
) {
    let grid = table.delegate();
    let Some(row) = drawn.and_then(|drawn| grid.row_now(drawn, cx)) else {
        cx.stop_propagation();
        return;
    };
    // The open editor's cell keeps its presses, which place the caret and select text.
    let full = grid.data(col, cx).map_or(0, |data| data + 1);
    if (grid.editing.as_ref()).is_some_and(|(r, c, _)| (*r, *c) == (row, full)) {
        return;
    }
    if e.modifiers.shift || e.modifiers.secondary(cx) {
        modifier_click(table, row, col, e.modifiers, window, cx);
        return;
    }
    cx.stop_propagation();
    window.focus(&table.focus_handle(cx), cx);
    let grid = table.delegate_mut();
    grid.range = None;
    let pinned = grid.menu_cell.take().is_some();
    // As the kit has it: a second click on the picked cell picks its row, a double one opens it.
    let double = e.click_count == 2;
    if !pinned && !double && table.selected_cell() == Some((row, col)) {
        pick_row(table, row, cx);
        return;
    }
    table.set_selected_cell(row, col, cx);
    (table.vertical_scroll_handle).scroll_to_item(row, ScrollStrategy::Center);
    table.scroll_to_col(col, cx);
    if double {
        cx.emit(TableEvent::DoubleClickedCell(row, col));
    }
}

/// Answers a press on `drawn` beside its cells, which picks the whole row.
fn press_row(
    table: &mut TableState<ResultsDelegate>,
    drawn: Option<DrawnRow>,
    window: &mut Window,
    cx: &mut Context<TableState<ResultsDelegate>>,
) {
    let grid = table.delegate();
    let row = drawn.and_then(|drawn| grid.row_now(drawn, cx));
    // A press in the open editor passes its cell and comes here.
    if row.is_some_and(|row| grid.editing.as_ref().is_some_and(|(r, ..)| *r == row)) {
        return;
    }
    cx.stop_propagation();
    window.focus(&table.focus_handle(cx), cx);
    if let Some(row) = row {
        pick_row(table, row, cx);
    }
}

/// Selects table row `row` and brings a cut-off one into view at the edge it is cut off by.
fn pick_row(
    table: &mut TableState<ResultsDelegate>,
    row: usize,
    cx: &mut Context<TableState<ResultsDelegate>>,
) {
    let edge = match table.selected_row() {
        Some(before) if row <= before => ScrollStrategy::Top,
        _ => ScrollStrategy::Bottom,
    };
    table.set_selected_row(row, cx);
    table.vertical_scroll_handle.scroll_to_item(row, edge);
}

/// How far either side of a header boundary the divider takes the hover colour, matching
/// the kit's resize band.
const DIVIDER_REACH: Pixels = px(4.);

impl ResultsDelegate {
    /// How far a header cell's right edge lies past its content: our cell padding and the kit's.
    fn header_edge(cx: &App) -> Pixels {
        let kit_pad = Size::from(settings::active_metrics(cx).grid_row)
            .table_cell_padding()
            .right;
        CELL_PADDING.right + (kit_pad - CELL_PADDING.right).max(px(0.))
    }

    /// The divider on data column `data`'s header edge. It is placed against the cell's right
    /// edge, past the kit's own and our cell padding, and draws one pixel just inside the
    /// kit's resize hairline. A window-level move listener lights it while the pointer is
    /// within the resize band, since the band itself sits above the header and takes no styling.
    fn divider(&self, data: usize, cx: &App) -> impl IntoElement + use<> {
        let offset = Self::header_edge(cx);
        let (idle, lit) = (theme::header_divider(cx), theme::header_divider_hover(cx));
        let hovered = Rc::clone(&self.divider_hover);
        let paint = move |bounds: Bounds<Pixels>, (), window: &mut Window, _: &mut App| {
            let color = if hovered.get() == Some(data) {
                lit
            } else {
                idle
            };
            let line = Bounds::new(bounds.origin, size(px(1.), bounds.size.height));
            window.paint_quad(fill(line, color));
            // The cell clips to itself, so the mask ends at the edge when the edge is in view;
            // only then does the band reach past it, into the next column's half.
            let (edge, mask) = (bounds.right(), window.content_mask().bounds);
            let reach = if mask.right() >= edge - px(0.5) {
                edge + DIVIDER_REACH
            } else {
                mask.right()
            };
            let band = Bounds::from_corners(
                point((edge - DIVIDER_REACH).max(mask.left()), mask.top()),
                point(reach, mask.bottom()),
            );
            // A resize drag keeps its own divider lit, even when the pointer outruns the
            // boundary or crosses another column's band.
            let exit_hovered = Rc::clone(&hovered);
            window.on_mouse_event(move |e: &MouseMoveEvent, phase, window, cx| {
                if !phase.bubble() || cx.has_active_drag() {
                    return;
                }
                let (inside, lit_now) = (band.contains(&e.position), hovered.get() == Some(data));
                if inside != lit_now {
                    hovered.set(inside.then_some(data));
                    window.refresh();
                }
            });
            // Leaving the window sends no move, so the exit itself puts the divider out.
            window.on_mouse_event(move |_: &MouseExitEvent, phase, window, cx| {
                if phase.bubble() && !cx.has_active_drag() && exit_hovered.get() == Some(data) {
                    exit_hovered.set(None);
                    window.refresh();
                }
            });
        };
        div()
            .id(("result-col-divider", data))
            .test_support()
            .absolute()
            .top_0()
            .bottom_0()
            .right(-offset)
            .w(px(2.))
            .child(canvas(|_, _, _| {}, paint).size_full())
    }

    pub(crate) fn store<'a>(&self, cx: &'a App) -> Option<&'a ResultStore> {
        self.model
            .read(cx)
            .results()
            .get(self.stmt)
            .map(|r| &r.store)
    }

    /// The tab's column view of this statement, while it still fits the result.
    fn view<'a>(&self, cx: &'a App) -> Option<&'a ColumnView> {
        self.model.read(cx).column_view(self.stmt)
    }

    /// The data column shown at visible table column `ix`; None for the gutter.
    pub(crate) fn data(&self, ix: usize, cx: &App) -> Option<usize> {
        match self.view(cx) {
            Some(view) => view.data_col(ix),
            None => data_col(ix),
        }
    }

    fn info<'a>(&self, ix: usize, cx: &'a App) -> Option<&'a ColumnInfo> {
        self.store(cx)?.columns().get(self.data(ix, cx)?)
    }

    /// Whether `column` is in the browse table's primary key, and the name of the table its
    /// outgoing key references; both empty off the browse result.
    fn key_marks(&self, column: &str, cx: &App) -> (bool, Option<String>) {
        let model = self.model.read(cx);
        let Some(state) = model
            .browse()
            .filter(|_| self.stmt == 0 && model.browse_result())
        else {
            return (false, None);
        };
        let pk = state
            .target()
            .column(column)
            .is_some_and(|c| c.meta().primary_key().is_some());
        let fk = state
            .foreign_keys()
            .iter()
            .find(|k| {
                k.direction() == FkDirection::Outgoing && k.columns().iter().any(|c| c == column)
            })
            .map(|k| k.referenced().name().to_owned());
        (pk, fk)
    }

    fn numeric(&self, ix: usize, cx: &App) -> bool {
        self.info(ix, cx).is_some_and(numeric_column)
    }

    /// Where table row `row` lives; staging, inserted rows included, covers only the browse
    /// result, `stmt` 0.
    fn grid_row(&self, row: usize, cx: &App) -> GridRow {
        if self.stmt == 0 {
            self.model.read(cx).grid_row(row)
        } else {
            GridRow::Loaded(row as u64)
        }
    }

    /// What a press on table row `row` of the frame being drawn is meant for.
    fn drawn_row(&self, row: usize, cx: &App) -> Option<DrawnRow> {
        let loaded = match self.grid_row(row, cx) {
            GridRow::Loaded(shown) => Some(self.store(cx)?.loaded_row(shown)?),
            GridRow::Inserted(_) => None,
        };
        Some(DrawnRow {
            run: self.model.read(cx).run_id(),
            stmt: self.stmt,
            row,
            loaded,
        })
    }

    /// The table row that shows `drawn` now; None once a run, another result or a filter took it
    /// away.
    fn row_now(&self, drawn: DrawnRow, cx: &App) -> Option<usize> {
        let m = self.model.read(cx);
        if (drawn.run, drawn.stmt) != (m.run_id(), self.stmt) {
            return None;
        }
        let inserted = if self.stmt == 0 {
            m.edits().inserted()
        } else {
            0
        };
        match drawn.loaded {
            Some(loaded) => Some(self.store(cx)?.shown_row(loaded)? as usize + inserted),
            None => Some(drawn.row).filter(|&row| row < inserted),
        }
    }

    /// Whether this statement ran on S3, whose cells are store keys shown escaped; the result
    /// records its engine, so no connection is looked up per cell.
    fn is_s3(&self, cx: &App) -> bool {
        self.model
            .read(cx)
            .results()
            .get(self.stmt)
            .is_some_and(|r| r.engine == Some(Engine::S3))
    }

    /// A staged cell shows its staged value, and an inserted row's unset cell a dimmed DEFAULT.
    fn display(&self, row: usize, ix: usize, cx: &App) -> Option<(SharedString, bool)> {
        let data = self.data(ix, cx)?;
        let store = self.store(cx)?;
        let edits = self.model.read(cx).edits();
        match self.grid_row(row, cx) {
            GridRow::Inserted(n) => {
                store.columns().get(data)?;
                Some(
                    edits
                        .new_cell(n, data)
                        .map_or_else(|| staged_display(&EditValue::Default), staged_display),
                )
            }
            GridRow::Loaded(r) => match edits.cell(r, data).filter(|_| self.stmt == 0) {
                Some(value) => Some(staged_display(value)),
                None => {
                    let shown = if self.is_s3(cx) {
                        s3_cell_display
                    } else {
                        cell_display
                    };
                    store.cell(r, data).map(shown)
                }
            },
        }
    }
}

// Table column 0 is a fixed row-number gutter; every other visible table column `ix` shows
// data column `self.data(ix)`, and its ids, keys and menu targets carry that data index.
impl TableDelegate for ResultsDelegate {
    fn columns_count(&self, cx: &App) -> usize {
        let shown = self.view(cx).map(ColumnView::visible_count);
        self.store(cx)
            .map_or(0, |s| shown.unwrap_or(s.columns().len()) + 1)
    }

    // The pane draws why the grid is empty over it, so the kit's inbox icon stays out.
    fn render_empty(
        &mut self,
        _window: &mut Window,
        _cx: &mut Context<TableState<Self>>,
    ) -> impl IntoElement {
        div()
    }

    fn rows_count(&self, cx: &App) -> usize {
        let inserted = match self.stmt {
            0 => self.model.read(cx).edits().inserted(),
            _ => 0,
        };
        self.store(cx).map_or(0, |s| s.shown() as usize + inserted)
    }

    fn column(&self, col_ix: usize, cx: &App) -> Column {
        let Some(data) = self.data(col_ix, cx) else {
            return Column::new("#", "")
                .paddings(CELL_PADDING)
                .width(gutter_width(self.model.read(cx).run_limits().max_rows))
                .fixed_left()
                .resizable(false)
                .movable(false)
                .text_right();
        };
        let Some(info) = self.info(col_ix, cx) else {
            return Column::new(data.to_string(), "").paddings(CELL_PADDING);
        };
        let cells = self
            .store(cx)
            .and_then(|s| s.sample_chars(data))
            .unwrap_or(0);
        let width = self
            .view(cx)
            .and_then(|v| v.width(data))
            .unwrap_or_else(|| {
                column_width_at(
                    info.name(),
                    info.type_name(),
                    cells,
                    settings::grid_font(cx).1,
                )
            });
        Column::new(data.to_string(), info.name().to_owned())
            .paddings(CELL_PADDING)
            .width(width)
            .when(numeric_column(info), Column::text_right)
    }

    // A double-click on a header border fits the column like "Fit width"; the kit adds the
    // cell padding back and reports the width as it does a drag, so it is recorded the same way.
    fn fit_column(
        &mut self,
        col_ix: usize,
        _window: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) -> Option<Pixels> {
        let data = self.data(col_ix, cx)?;
        let width = self.model.read(cx).fit_width(self.stmt, data, cx)?;
        Some(without_cell_padding(width))
    }

    fn render_th(
        &mut self,
        col_ix: usize,
        window: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) -> impl IntoElement {
        let fields = self.filter_row(cx);
        if col_ix == 0 {
            self.away.start();
        }
        // The gutter is the header's first cell, so it tells the space after the last one.
        if let Some(filter) = self.filter.as_mut().filter(|_| col_ix == 0) {
            filter.band = fields;
            filter.drawn = false;
        }
        let data = self.data(col_ix, cx);
        let open = data.filter(|&data| self.is_live(data, window, cx));
        if let Some(filter) = self.filter.as_mut().filter(|_| open.is_some()) {
            filter.drawn = true;
        }
        let divider = data.map(|data| self.divider(data, cx).into_any_element());
        if !fields {
            return self.name_cell(col_ix, divider, cx);
        }
        // The kit's bottom border lies inside the header's two rows, so the name gives up the
        // pixel and the field gets a whole row.
        let name_height = settings::active_metrics(cx).grid_row - px(1.);
        div()
            .relative()
            .size_full()
            .min_w_0()
            .child(
                div()
                    .w_full()
                    .h(name_height)
                    .child(self.name_cell(col_ix, None, cx)),
            )
            .child(self.filter_cell(col_ix, window, cx))
            // After the field, whose background would cover its lower half.
            .children(divider)
            // Over the divider, which runs where the right side of the border goes.
            .when(open.is_some(), |d| {
                d.child(
                    div()
                        .absolute()
                        .top(name_height + px(1.))
                        .bottom_0()
                        .left(-CELL_PADDING.left)
                        .right(px(1.) - Self::header_edge(cx))
                        .border_1()
                        .border_color(cx.theme().primary),
                )
            })
            .into_any_element()
    }

    fn render_last_empty_col(
        &mut self,
        window: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) -> impl IntoElement {
        let input = self.editing.as_ref().map(|(_, _, input)| input.clone());
        let rest = h_flex()
            .w_3()
            .h_full()
            .flex_shrink_0()
            .children(self.away.element(input));
        let band = (self.filter.as_mut()).is_some_and(|f| std::mem::take(&mut f.band));
        if !band {
            return rest;
        }
        let row = settings::active_metrics(cx).grid_row;
        rest.flex_grow_1()
            .relative()
            .child(
                filter_band(cx)
                    .absolute()
                    .left_0()
                    .right_0()
                    .top(row - px(1.))
                    .h(row),
            )
            .children(self.field_out_of_view(window, cx))
    }

    fn render_tr(
        &mut self,
        row_ix: usize,
        _window: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) -> Stateful<Div> {
        let drawn = self.drawn_row(row_ix, cx);
        // A layer under the cells: its press is over before the kit's row hears of it.
        let beside = div().absolute().inset_0().on_mouse_down(
            MouseButton::Left,
            cx.listener(move |table, _: &MouseDownEvent, window, cx| {
                press_row(table, drawn, window, cx);
            }),
        );
        div().id(("row", row_ix)).child(beside)
    }

    fn render_td(
        &mut self,
        row_ix: usize,
        col_ix: usize,
        _window: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) -> impl IntoElement {
        let (dim, faint) = (theme::dim(cx), theme::faint(cx));
        // A right-click anywhere on the cell, padding included, records it for the pane's
        // menu; it runs before the kit's td handler, which stops propagation.
        // Targets and the editor count every column, hidden ones included.
        let full = self.data(col_ix, cx).map_or(0, |d| d + 1);
        let menu_target = Rc::clone(&self.menu_target);
        let drawn = self.drawn_row(row_ix, cx);
        let target = cell_layer()
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |table, _: &MouseDownEvent, _, cx| {
                    if let Some(row) = drawn.and_then(|d| table.delegate().row_now(d, cx)) {
                        menu_target.set(GridTarget::Cell(row, full));
                    }
                }),
            )
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |table, e: &MouseDownEvent, window, cx| {
                    press_cell(table, drawn, col_ix, e, window, cx);
                }),
            );
        let (mono, mono_size) = settings::grid_font(cx);
        let row_height = settings::active_metrics(cx).grid_row;
        let theme = cx.theme();
        let (mark, ring) = selection_marks(self.selection, row_ix, col_ix);
        let at = self.grid_row(row_ix, cx);
        // A row that landed inside the range later is no part of it; an inserted one never lands.
        let landed_later = |range: &GridSelection| match at {
            GridRow::Loaded(r) => (self.store(cx).and_then(|s| s.loaded_row(r)))
                .is_some_and(|loaded| range.excludes(row_ix, loaded)),
            GridRow::Inserted(_) => false,
        };
        let mark = mark
            || (self.range.as_ref())
                .is_some_and(|r| r.contains(row_ix, col_ix) && !landed_later(r));
        // The mark spans the cell's padding, so it sits in an absolute layer over the cell.
        let overlay = mark.then(|| {
            cell_layer()
                .bg(theme.primary.opacity(0.2))
                .when(ring, |d| d.border_1().border_color(theme.primary))
        });
        // Staging covers only the browse result, statement 0; an inserted row has no loaded
        // row, so only its own mark applies.
        let edits = (self.stmt == 0).then(|| self.model.read(cx).edits());
        let (row, inserted) = match at {
            GridRow::Loaded(r) => (Some(r), None),
            GridRow::Inserted(n) => (None, Some(n)),
        };
        let deleted = edits.zip(row).is_some_and(|(e, r)| e.is_deleted(r));
        let row_mark = edits
            .and_then(|e| match at {
                GridRow::Loaded(r) => e.mark(r),
                GridRow::Inserted(n) => e.new_mark(n),
            })
            .map(SharedString::from);
        let cell = div()
            .size_full()
            .min_w_0()
            .line_height(row_height)
            .truncate()
            .font_family(mono.clone())
            .text_size(mono_size);
        let Some(data) = self.data(col_ix, cx) else {
            let modified = matches!(
                edits.zip(row).and_then(|(e, r)| e.row(r)),
                Some(RowEdit::Update { .. })
            );
            // A staged row gets a bar at the gutter's left edge, a failed one an alert icon
            // beside it whose tooltip and label carry the outcome.
            let bar = (deleted || modified).then(|| {
                let (id, color) = if deleted {
                    (format!("row-deleted-{row_ix}"), theme.danger)
                } else {
                    (format!("row-modified-{row_ix}"), theme.warning)
                };
                cell_layer()
                    .id(SharedString::from(id))
                    .test_support()
                    .right_auto()
                    .w(px(3.))
                    .bg(color)
            });
            let alert = row_mark.map(|text| {
                div()
                    .id(SharedString::from(format!("row-failed-{row_ix}")))
                    .aria_label(text.clone())
                    .test_support()
                    .absolute()
                    .top_0()
                    .bottom_0()
                    .left(px(3.) - CELL_PADDING.left + px(2.))
                    .flex()
                    .items_center()
                    .child(ui::icon(ui::Icons::TriangleAlert, px(12.), theme.danger))
                    .tooltip(move |window, cx| theme::tooltip(text.clone(), window, cx))
            });
            // Loaded rows keep their numbers; an inserted row shows "+" over its tint.
            let (label, tint) = match row {
                Some(r) => (
                    (r + 1).to_string(),
                    deleted.then(|| theme::edit_deleted(cx)),
                ),
                None => ("+".to_owned(), Some(theme::edit_inserted(cx))),
            };
            let under = cell_layer().when_some(tint, |d, c| d.bg(c));
            let under = match inserted {
                Some(_) => under
                    .id(SharedString::from(format!("row-inserted-{row_ix}")))
                    .test_support()
                    .into_any_element(),
                None => under.into_any_element(),
            };
            let number = cell.text_right().text_color(faint).child(label);
            let gutter = div()
                .size_full()
                .child(number)
                .children(bar)
                .children(alert);
            return layered(target, Some(under), gutter, overlay, None).into_any_element();
        };
        // An inserted row's cells get the inserted tint, a deleted row's the deleted tint, and
        // a staged cell the amber pending look, inset 1 px so the cursor ring draws outside it.
        // The pending edge draws above the selection fill, so a selected staged cell stays amber.
        let staged = !deleted
            && inserted.is_none()
            && edits
                .zip(row)
                .is_some_and(|(e, r)| e.cell(r, data).is_some());
        let pending = staged.then(|| theme::edit_pending(cx));
        // A staged cell's tooltip names the value it was loaded with, and after a reload of
        // its conflicting row what the database holds now.
        let was = row.filter(|_| staged).and_then(|r| {
            let (m, at) = (self.model.read(cx), GridRow::Loaded(r));
            let original = m.original_at(at, data)?;
            Some(SharedString::from(was_fresh_text(
                original,
                m.fresh_at(at, data),
            )))
        });
        let under = if inserted.is_some() {
            Some(cell_layer().bg(theme::edit_inserted(cx)).into_any_element())
        } else if deleted {
            Some(cell_layer().bg(theme::edit_deleted(cx)).into_any_element())
        } else {
            pending.map(|p| cell_layer().m(px(1.)).bg(p.fill).into_any_element())
        };
        let edge = pending.map(|pending| {
            cell_layer()
                .id(SharedString::from(format!("cell-modified-{row_ix}-{data}")))
                .test_support()
                .m(px(1.))
                .border_1()
                .border_color(pending.border)
                .into_any_element()
        });
        if let Some((_, _, input)) = self
            .editing
            .as_ref()
            .filter(|(r, c, _)| (*r, *c) == (row_ix, full))
        {
            // The input takes the cell's place with the text where the cell drew it; stopping
            // the click keeps the kit from escalating a click inside it to a row selection.
            let numeric = self.numeric(col_ix, cx);
            let drawn = self.away.drawn();
            let editor = div()
                .id("cell-editor")
                .key_context("CellEditor")
                .test_support()
                .size_full()
                .flex()
                .items_center()
                .on_click(|_, _, cx| cx.stop_propagation())
                .on_prepaint(move |_, _, _| drawn.set(true))
                .child(
                    Input::new(input)
                        .appearance(false)
                        .font_family(mono)
                        .text_size(mono_size)
                        .px_0()
                        .when(numeric, |i| i.text_right()),
                );
            // A click elsewhere takes the keys and the selection, while text that cannot be staged
            // stays here, so the open cell has a mark of its own.
            let ring = cell_layer()
                .id("cell-editor-ring")
                .test_support()
                .border_1()
                .border_color(cx.theme().ring)
                .into_any_element();
            return layered(target, under, editor, overlay, Some(ring)).into_any_element();
        }
        let (text, is_dim) = self.display(row_ix, col_ix, cx).unwrap_or_default();
        let value = cell
            .id(SharedString::from(format!("cell-{row_ix}-{data}")))
            .aria_label(text.clone())
            .test_support()
            .when(self.numeric(col_ix, cx), |d| d.text_right())
            .when(is_dim, |d| d.text_color(dim))
            .when(deleted, |d| d.line_through())
            .when_some(was, |d, was| {
                d.tooltip(move |window, cx| theme::tooltip(was.clone(), window, cx))
            })
            .child(text);
        layered(target, under, value, overlay, edge).into_any_element()
    }

    // The kit asks from prepaint whenever the visible end nears the last row. The model decides
    // what may load; the offset lets it tell a real scroll from a re-render at the same spot.
    fn has_more(&self, cx: &App) -> bool {
        let y = f32::from(self.scroll.offset().y);
        self.model.read(cx).scroll_load_at(self.stmt, y).is_some()
    }

    fn load_more_threshold(&self) -> usize {
        RunnerTuning::default().first_rows as usize
    }

    fn load_more(&mut self, _window: &mut Window, cx: &mut Context<TableState<Self>>) {
        let (stmt, y) = (self.stmt, f32::from(self.scroll.offset().y));
        self.model
            .update(cx, |m, cx| m.load_on_scroll_at(stmt, y, cx));
    }

    fn cell_text(&self, row_ix: usize, col_ix: usize, cx: &App) -> String {
        self.display(row_ix, col_ix, cx)
            .map(|(text, _)| text.to_string())
            .unwrap_or_default()
    }
}

/// The filter row's own background and the hairline over it.
fn filter_band(cx: &App) -> Div {
    div()
        .border_t_1()
        .border_color(cx.theme().border)
        .bg(theme::editor_fill(cx))
}

/// The keys of an open filter field.
fn filter_keys(field: Stateful<Div>) -> Stateful<Div> {
    field
        .key_context("ColumnFilter")
        // The input passes Left and Right on at the ends of its text; bindings of ours would
        // take them from the caret, so they stop here before the grid's cursor moves.
        .on_action(|_: &SelectPrevColumn, _, _| {})
        .on_action(|_: &SelectNextColumn, _, _| {})
}

/// What a filter field is read out as; `pending` is a typed text that is not applied, `applied`
/// the filter an error leaves in force. A field over `loaded` rows says that it searches no more.
fn field_label(
    name: &str,
    loaded: bool,
    text: &str,
    error: Option<FilterTextError>,
    pending: bool,
    applied: Option<&str>,
) -> String {
    let mut label = format!("Filter {name}");
    if loaded {
        label.push_str(" in loaded rows");
    }
    if !text.trim().is_empty() {
        _ = write!(label, ": {text}");
    }
    if let Some(e) = error {
        _ = write!(label, ", {}", field_mistake(e, applied));
    }
    if pending {
        label.push_str(", not applied yet");
    }
    label
}

/// "type a value, still filtered by <=2".
fn field_mistake(error: FilterTextError, applied: Option<&str>) -> String {
    match applied {
        Some(applied) => format!("{error}{}", still_filtered(applied)),
        None => error.to_string(),
    }
}

/// ", still filtered by <=2", after why a text was refused.
pub(crate) fn still_filtered(applied: &str) -> String {
    format!(", still filtered by {}", clip_error(applied))
}

impl ResultsDelegate {
    /// Whether the header shows the filter row: the result has one and the setting is on.
    pub fn filter_row(&self, cx: &App) -> bool {
        self.filter.is_some()
            && self.model.read(cx).can_filter_columns(self.stmt)
            && settings_store::store(cx).is_none_or(|s| s.read(cx).get().column_filters)
    }

    /// Whether data column `data`'s field draws the input: it is open and typing goes to it, or
    /// to the input's right-click menu, which takes the focus but acts on a drawn input only.
    fn is_live(&self, data: usize, window: &Window, cx: &App) -> bool {
        self.filter.as_ref().is_some_and(|f| {
            f.open == Some(data) && f.input.read(cx).has_selection_focus(window, cx)
        })
    }

    /// The input of an open field that no header cell drew, clipped to nothing: it still gets the
    /// keys, and typing scrolls its column back into view.
    fn field_out_of_view(&self, window: &Window, cx: &App) -> Option<AnyElement> {
        let filter = self.filter.as_ref().filter(|f| !f.drawn)?;
        let data = filter.open.filter(|&data| self.is_live(data, window, cx))?;
        let m = self.model.read(cx);
        let (text, error) = m.field_at(self.stmt, data)?;
        let name = m
            .results()
            .get(self.stmt)?
            .store
            .columns()
            .get(data)?
            .name();
        let applied = m.loaded_applied(self.stmt, data);
        let loaded = !m.asks_database(self.stmt);
        let field = filter_keys(div().id(("column-filter-away", data)))
            .role(Role::Group)
            .aria_label(field_label(name, loaded, text, error, false, applied))
            .test_support()
            .absolute()
            .size_0()
            .overflow_hidden()
            .child(
                div()
                    .w(MIN_COL_WIDTH)
                    .h(settings::active_metrics(cx).grid_row)
                    .child(Input::new(&filter.input).appearance(false)),
            );
        Some(field.into_any_element())
    }

    /// The filter row's part of a header cell: the search icon over the row numbers, the live
    /// input in the focused field, plain text in every other, nothing for a locator.
    fn filter_cell(&self, col_ix: usize, window: &Window, cx: &App) -> AnyElement {
        let (mono, size) = settings::grid_font(cx);
        let dim = theme::dim(cx);
        // The band, the focus border and the mouse cover the cell's padding too, so they sit in
        // a layer under the text.
        let layer = filter_band(cx)
            .absolute()
            .top_0()
            .bottom_0()
            .left(-CELL_PADDING.left)
            .right(-Self::header_edge(cx));
        let base = div()
            .relative()
            .w_full()
            .h(settings::active_metrics(cx).grid_row)
            .flex()
            .items_center()
            .font_family(mono.clone())
            .text_size(size);
        let Some(data) = self.data(col_ix, cx) else {
            return base
                .justify_end()
                .child(layer)
                .child(ui::icon(ui::Icons::Search, px(12.), dim))
                .into_any_element();
        };
        let m = self.model.read(cx);
        let field = m.field_at(self.stmt, data);
        let (Some(filter), Some(info), Some((text, error))) =
            (&self.filter, self.info(col_ix, cx), field)
        else {
            return base.child(layer).into_any_element();
        };
        let blank = text.trim().is_empty();
        let live = self.is_live(data, window, cx);
        // The focused field is still being typed in; a mistake has words of its own.
        let pending = error.is_none() && !live && m.field_pending(self.stmt, data);
        let applied = m.loaded_applied(self.stmt, data);
        let loaded = !m.asks_database(self.stmt);
        let label = field_label(info.name(), loaded, text, error, pending, applied);
        let theme = cx.theme();
        // A text still being typed is no mistake yet.
        let color = match error {
            None if pending => dim,
            None => theme.foreground,
            Some(FilterTextError::Unfinished) => dim,
            Some(_) => theme.danger,
        };
        let numeric = numeric_column(info);
        let opener = Rc::clone(&filter.opener);
        let menu_opener = Rc::clone(&filter.opener);
        let menu_target = Rc::clone(&self.menu_target);
        let layer = layer
            .id(("column-filter-area", data))
            .cursor_text()
            // The header around the field would select its column or take the focus.
            .on_mouse_down(MouseButton::Left, move |_, window, cx| {
                if !live {
                    opener(data, window, cx);
                }
                window.prevent_default();
                cx.stop_propagation();
            })
            .on_click(|_, _, cx| cx.stop_propagation())
            // The input's own menu needs a press on the drawn input, so the first one opens the
            // field only.
            .on_mouse_down(MouseButton::Right, move |_, window, cx| {
                menu_target.set(GridTarget::Field);
                if !live {
                    menu_opener(data, window, cx);
                }
            })
            .when(pending, |d| {
                let how = if loaded {
                    "Press Enter to filter the loaded rows"
                } else if blank {
                    "Press Enter to clear"
                } else {
                    "Press Enter to filter"
                };
                d.tooltip(move |window, cx| theme::tooltip(how, window, cx))
            })
            .when_some(error, |d, e| {
                let mistake = SharedString::from(field_mistake(e, applied));
                d.tooltip(move |window, cx| theme::tooltip(mistake.clone(), window, cx))
            })
            .when(error.is_none() && loaded && !pending, |d| {
                let model = self.model.clone();
                let stmt = self.stmt;
                d.tooltip(move |window, cx| {
                    let hint = model.read(cx).loaded_hint(stmt, data);
                    theme::tooltip(hint.unwrap_or_default(), window, cx)
                })
            });
        let content = if live {
            Input::new(&filter.input)
                .appearance(false)
                .font_family(mono)
                .text_size(size)
                .text_color(color)
                .px_0()
                .when(numeric, |i| i.text_right())
                .into_any_element()
        } else {
            div()
                .flex_1()
                .min_w_0()
                .truncate()
                .text_color(color)
                .when(numeric, |d| d.text_right())
                .map(|d| {
                    if pending && blank {
                        // The rows are still filtered by the text that was here.
                        let hint = div().id(("column-filter-hint", data)).test_support();
                        d.child(hint.truncate().child("Enter to clear"))
                    } else {
                        d.child(SharedString::from(text.to_owned()))
                    }
                })
                .into_any_element()
        };
        filter_keys(base.id(("column-filter", data)))
            .role(Role::Group)
            .aria_label(label)
            .test_support()
            .child(layer)
            .child(content)
            .into_any_element()
    }

    /// A header cell's name, type, key and sort marks, with `divider` on its edge. A click sorts.
    fn name_cell(&self, col_ix: usize, divider: Option<AnyElement>, cx: &App) -> AnyElement {
        let dim = theme::dim(cx);
        let (mono, size) = settings::grid_font(cx);
        let theme = cx.theme();
        let (fg, accent) = (theme.foreground, theme.primary);
        let head = div()
            .size_full()
            .min_w_0()
            .flex()
            .items_center()
            .gap_1p5()
            .font_family(mono)
            .text_size(size);
        let Some(data) = self.data(col_ix, cx) else {
            return head.into_any_element();
        };
        let name = self.column(col_ix, cx).name;
        let type_name = self
            .info(col_ix, cx)
            .map(|i| i.type_name().to_owned())
            .filter(|t| !t.is_empty());
        // Some(sorted) where a click sorts instead of selecting: a browse result's sortable
        // column sorts on the server (an unsortable locator such as Postgres xmin keeps the
        // plain header), any other result's column sorts its loaded rows.
        let m = self.model.read(cx);
        let browsing = self.stmt == 0 && m.browse_result();
        let sort = if browsing {
            m.browse()
                .filter(|b| b.target().sortable(name.as_ref()))
                .map(|b| b.sort_of(name.as_ref()))
        } else {
            m.results().get(self.stmt).map(|r| {
                r.store
                    .local_sort()
                    .filter(|&(col, _)| col == data)
                    .map(|(_, descending)| descending)
            })
        };
        let arrow = sort.flatten().map(|descending| {
            let (icon, label) = if descending {
                (ui::Icons::ArrowDown, "descending")
            } else {
                (ui::Icons::ArrowUp, "ascending")
            };
            div()
                .id(("result-sort", data))
                .aria_label(label)
                .test_support()
                .flex_none()
                .child(ui::icon(icon, px(12.), accent))
        });
        // Key markers belong to the browse result's table; a free query's columns carry none.
        let (pk, fk) = self.key_marks(name.as_ref(), cx);
        let key_icon = |id: &'static str, icon, label: SharedString| {
            div()
                .id((id, data))
                .aria_label(label)
                .test_support()
                .flex_none()
                .child(ui::icon(icon, px(12.), dim))
        };
        let pk = pk.then(|| key_icon("result-pk", ui::Icons::KeyRound, "primary key".into()));
        let fk = fk.map(|to| {
            key_icon(
                "result-fk",
                ui::Icons::Link,
                format!("foreign key to {to}").into(),
            )
        });
        let model = self.model.clone();
        let column = name.clone();
        let menu_target = Rc::clone(&self.menu_target);
        head.id(("result-col", data))
            .relative()
            .children(divider)
            // A right-click on the header aims the pane's menu at the whole column.
            .on_mouse_down(MouseButton::Right, move |_, _, _| {
                menu_target.set(GridTarget::Header(data + 1));
            })
            .aria_label(name.clone())
            .test_support()
            .when(self.numeric(col_ix, cx), |d| d.justify_end())
            .children(pk)
            .children(fk)
            // The name keeps its width and the type gives way first in a narrow column.
            .child(
                div()
                    .flex_shrink_0()
                    .max_w_full()
                    .truncate()
                    .font_weight(FontWeight::BOLD)
                    .text_color(fg)
                    .child(name),
            )
            .children(type_name.map(|t| div().min_w_0().truncate().text_color(dim).child(t)))
            .children(arrow)
            // Stopping propagation keeps the kit's column-header click from selecting the column.
            .when(sort.is_some(), |d| {
                let stmt = self.stmt;
                let current = sort.flatten();
                d.cursor_pointer().on_click(move |_, _, cx| {
                    cx.stop_propagation();
                    model.update(cx, |m, cx| {
                        if browsing {
                            m.cycle_sort(&column, cx);
                        } else {
                            // Ascending, then descending, then loaded order, as `next_sort` cycles.
                            let next = match current {
                                None => Some(false),
                                Some(false) => Some(true),
                                Some(true) => None,
                            };
                            m.sort_loaded(stmt, data, next, cx);
                        }
                    });
                })
            })
            .into_any_element()
    }
}
