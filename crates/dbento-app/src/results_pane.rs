//! The results pane: a tab per statement of the run, the grid over the selected result (by
//! default the last with columns), its footer, and the tab's connection or session error.

use std::cell::{Cell, RefCell};
use std::hash::{DefaultHasher, Hash as _, Hasher as _};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use dbento_core::export::{ExportFormat, ExportFormatKind, InsertTarget};
use dbento_core::{
    ColumnInfo, EditValue, Engine, EnvUse, Outcome, RelationKind, RelationRef, Sort, display_key,
    named_source_columns, quote_ident,
};
use gpui_kit::ClipboardItem;
use gpui_kit::actions;
use gpui_kit::assets::IconName;
use gpui_kit::base::ElementExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{EditorState, Input, InputEvent, InputState};
use gpui_kit::component::menu::{ContextMenuExt as _, PopupMenu};
use gpui_kit::component::table::{
    DataTable, TableDelegate as _, TableEvent, TableSelection, TableState,
};
use gpui_kit::component::{ActiveTheme as _, Disableable as _, Icon, Sizable as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, AppContext as _, ClickEvent, Context, Div, Entity, EventEmitter,
    Focusable as _, FontWeight, InteractiveElement, IntoElement, KeyDownEvent, Keystroke,
    ParentElement, Pixels, Render, Role, ScrollHandle, SharedString, StatefulInteractiveElement,
    Styled, Subscription, Task, TestSupportExt, WeakEntity, Window, div, px,
};
use gpui_kit::{DismissEvent, FocusHandle, MouseButton, MouseDownEvent, Point, anchored, deferred};

use crate::browse::{BrowseEvent, and_filter};
use crate::catalog::CatalogQuery;
use crate::confirm::{self, ChoiceStyle};
use crate::copy::{
    CopyBlock, CopyCells, CopyFormat, copy_as, copy_block, insert_refusal, insert_target,
    range_block, selection_block,
};
use crate::export::{
    Done, Rest, chosen_path, export_file_name, export_kind, export_notice, export_rows,
    failed_notice, file_options, whole_export_notice,
};
use crate::export_dialog::{ExportAsk, ExportChoice, ask_export};
use crate::grid::{
    ColumnView, FilterField, GridSelection, ResultsDelegate, data_col, loaded_selection,
};
use crate::grid_menu::{
    GridTarget, MenuEntry, MenuSection, filter_clause, filter_label, insert_table, menu_sections,
};
use crate::keymap::{
    CancelCellEdit, CommitCellEdit, CommitCellEditRight, DeleteRow, EditCell, ExtendDown,
    ExtendEnd, ExtendHome, ExtendLeft, ExtendPageDown, ExtendPageUp, ExtendRight, ExtendUp,
    FilterApply, FilterNext, FilterPrevious, FilterRevert, FilterStay, FilterToGrid, FindInColumn,
    RedoEdit, RunStatement, SaveEdits, SaveQuery, ToggleRowInspector, ToggleValuePanel, UndoEdit,
    VALUE_PANEL_LABEL, chip_keys, keys_for,
};
use crate::link::ConnectFailure;
use crate::open_work::{self, Work};
use crate::plan_view::PlanView;
use crate::query_tab::{notify_after_frame, toolbar_level};
use crate::record::{record_at, record_position};
use crate::record_form::{OpenField, ROWS_CHANGED, RecordForm, held_line, say_dropped};
use crate::result_body::{
    ErrorView, ResultBody, Unloaded, body_subject, changed_rows, code_label, dml_text, empty_text,
    error_copy_text, error_view_timed, jump_target, none_match, result_body,
};
use crate::results::{OwnLimit, ResultStore};
use crate::runner::{PARK_AT_CAP, StatementEnd, StopReason};
use crate::sidebar::Sidebar;
use crate::smooth_scroll::{self, Animator};
use crate::staged::{self, GridRow, pending_label};
use crate::status_bar::{format_elapsed, statement_label};
use crate::tab_model::{
    Aftermath, AutoPause, CapView, CopyKind, CountState, DroppedIn, Expiry, HELD_WRITE, SaveState,
    StatementResult, StopStage, TabModel, raise_target,
};
use crate::{settings, theme, ui};

// How often a counting footer time repaints.
const TICK: Duration = Duration::from_millis(100);

pub use crate::labels::group_digits;

mod column_filter;
mod edited_cell;
mod filter_chip;
mod follow;
mod history_step;

pub use filter_chip::{AddToQuery, filters_text};
use follow::MenuTarget;
pub use follow::{Followed, RowsInView, row_pitch};

/// A row count with thousands separators and the right noun: "1 row", "1,000 rows".
pub fn format_rows(n: u64) -> String {
    format!(
        "{} {}",
        group_digits(n),
        if n == 1 { "row" } else { "rows" }
    )
}

/// What the footer knows about the shown result when it words its rows and count.
pub struct CountFacts<'a> {
    /// Rows the result holds.
    pub loaded: u64,
    /// More rows exist past those loaded.
    pub more: bool,
    /// The result's count.
    pub count: &'a CountState,
    /// A running count's time so far.
    pub elapsed: Duration,
    /// A finished count's end, as `clock_hm` words it.
    pub clock: &'a str,
    /// A browse's `count(*)`, which has no partial figure.
    pub scalar: bool,
    /// A browse with unsaved edits.
    pub staged: bool,
}

/// The footer's row and count texts for one result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CountFooter {
    /// The `footer-rows` text.
    pub rows: String,
    /// The `result-count-progress` text while a count runs.
    pub progress: Option<String>,
    /// The `result-count-total` text once a count ends.
    pub total: Option<String>,
    /// `total` reports a failure and renders in the danger colour.
    pub failed: bool,
}

/// Words the loaded rows beside the count. A total the loaded rows agree with folds into the
/// row text ("1,000 of 25,000 rows"); one they contradict is flagged out of date instead.
pub fn count_footer(f: &CountFacts) -> CountFooter {
    let mut out = CountFooter {
        rows: row_count(f.loaded, f.more),
        progress: None,
        total: None,
        failed: false,
    };
    match f.count {
        CountState::Idle => {}
        CountState::Counting { rows, .. } => {
            let secs = f.elapsed.as_secs();
            out.progress = Some(match f.scalar {
                true => format!("counting \u{b7} {secs} s"),
                false => format!("counting {} \u{b7} {secs} s", format_rows(*rows)),
            });
        }
        CountState::Done {
            rows,
            extra_results,
            stale,
            ..
        } => {
            let (total, loaded) = (*rows, f.loaded);
            if loaded > total || (!f.more && loaded != total) {
                out.total = Some(format!(
                    "count of {} ({}) is out of date",
                    group_digits(total),
                    f.clock
                ));
            } else if !f.more {
                out.rows = format_rows(total);
            } else {
                if loaded < total {
                    out.rows = format!("{} of {}", group_digits(loaded), format_rows(total));
                }
                let mut stamp = format!("counted {}", f.clock);
                if *stale {
                    stamp.push_str(", before your commit");
                }
                if *extra_results > 0 {
                    let noun = if *extra_results == 1 { "set" } else { "sets" };
                    stamp.push_str(&format!(" \u{b7} {extra_results} more result {noun}"));
                }
                if f.staged {
                    stamp.push_str(" \u{b7} unsaved changes not counted");
                }
                out.total = Some(stamp);
            }
        }
        CountState::Cancelled { at_least: 0 } => out.total = Some("count cancelled".into()),
        CountState::Cancelled { at_least } => {
            out.total = Some(format!(
                "count cancelled at {}+ rows",
                group_digits(*at_least)
            ));
        }
        CountState::Failed(why) => {
            out.total = Some(format!("count failed: {why}"));
            out.failed = true;
        }
    }
    out
}

/// `at` as hours and minutes in `tz`: "14:02"; a time jiff cannot hold reads "--:--".
pub fn clock_hm_in(at: SystemTime, tz: &jiff::tz::TimeZone) -> String {
    match jiff::Timestamp::try_from(at) {
        Ok(ts) => ts
            .to_zoned_datetime(tz.clone())
            .strftime("%H:%M")
            .to_string(),
        Err(_) => "--:--".into(),
    }
}

/// `at` as hours and minutes on the local clock.
pub fn clock_hm(at: SystemTime) -> String {
    clock_hm_in(at, &jiff::tz::TimeZone::system())
}

/// A statement's tab and footer text before its first rows: "Running… 3.2 s".
pub fn running_label(elapsed: Duration) -> String {
    format!("Running\u{2026} {:.1} s", elapsed.as_secs_f64())
}

/// The Save button's label: "Saving…" from the moment a save starts until it ends, so
/// the prompt's wait reads as a question rather than as work.
pub fn save_label(state: SaveState) -> &'static str {
    match state {
        SaveState::Idle | SaveState::Prompt => "Save",
        SaveState::Stopping | SaveState::Applying | SaveState::Finishing => "Saving…",
    }
}

/// The row count the tab, footer and status bar all show: "1,000 rows", or "1,000+ rows"
/// when `more` rows exist past those loaded.
pub fn row_count(n: u64, more: bool) -> String {
    match more {
        true => format!("{}+ rows", group_digits(n)),
        false => format_rows(n),
    }
}

/// Whether rows may exist that are not loaded: no end yet, truncated or stopped.
pub fn rest_unsearched(end: Option<&StatementEnd>) -> bool {
    match end {
        None
        | Some(
            StatementEnd::Truncated(_) | StatementEnd::Stopped { .. } | StatementEnd::Failed(_),
        ) => true,
        Some(StatementEnd::Complete(_) | StatementEnd::Skipped | StatementEnd::Planned) => false,
    }
}

/// "1,000 loaded rows".
pub(crate) fn loaded_rows(n: u64) -> String {
    let noun = if n == 1 { "row" } else { "rows" };
    format!("{} loaded {noun}", group_digits(n))
}

// Drawn at every footer level: it is what keeps a count of the loaded rows honest.
const REST_WORDS: &str = ", the rest is not searched";

/// What the column filters left of the `searched` loaded rows: "12 of 1,000 loaded rows match",
/// with ", the rest is not searched" when `rest`.
pub fn match_text(shown: u64, searched: u64, rest: bool) -> String {
    let verb = if searched == 1 { "matches" } else { "match" };
    let rest = if rest { REST_WORDS } else { "" };
    format!("{} {verb}{rest}", match_short(shown, searched))
}

/// [`match_text`] from the first footer level: "12 of 1,000 loaded rows".
pub fn match_short(shown: u64, searched: u64) -> String {
    format!("{} of {}", group_digits(shown), loaded_rows(searched))
}

/// [`match_text`] once the footer is compact, in place of the row count: "12 of 1,000 loaded".
pub fn match_compact(shown: u64, searched: u64) -> String {
    format!(
        "{} of {} loaded",
        group_digits(shown),
        group_digits(searched)
    )
}

/// The rows of a sorted result that wait for their place: "1,000 loaded rows are being sorted in".
pub fn sorting_in_text(waiting: u64) -> String {
    let be = if waiting == 1 { "is" } else { "are" };
    format!("{} {be} being sorted in", loaded_rows(waiting))
}

/// The one phrase for rows past those loaded.
pub const MORE_ROWS: &str = "More rows available";

/// The footer note of an expired browse that Fetch next continues in place.
pub const MORE_ROWS_RELEASED: &str = "More rows available (connection released)";

/// The footer's consumed capacity for a finished statement: "1 capacity unit",
/// "12.5 capacity units", or `None` when the engine reported none.
pub fn capacity_text(end: Option<&StatementEnd>) -> Option<String> {
    let units = match end? {
        StatementEnd::Complete(o) | StatementEnd::Truncated(o) => o.consumed_capacity?,
        StatementEnd::Skipped
        | StatementEnd::Planned
        | StatementEnd::Failed(_)
        | StatementEnd::Stopped { .. } => return None,
    };
    let units = units.to_string();
    let noun = if units == "1" { "unit" } else { "units" };
    Some(format!("{units} capacity {noun}"))
}

/// The tab text of a result with more rows: "1,000+ rows · More rows available".
pub fn more_label(rows: u64) -> String {
    format!("{} \u{b7} {MORE_ROWS}", row_count(rows, true))
}

/// How far the results footer has collapsed to fit: shorter words, then the time and lesser
/// notes move to tooltips and icons, then the buttons lose their words and the group clips.
pub const FOOTER_LEVELS: usize = 3;

/// How far the strip beside the result tabs has collapsed to fit: Save's keys go first, then
/// the edit buttons' words, then the icons close up.
const STRIP_LEVELS: usize = 3;
/// The room the strip leaves the result tabs until its last level: one tab and its row count.
const TABS_ROOM: Pixels = px(150.);
/// An icon-only button's width at the last level of the footer or the strip.
const NARROW_BUTTON: Pixels = px(22.);

/// The `fetch-next` button's shorter text from the first footer level: "Next 1,000".
pub fn fetch_next_short(limit: u64) -> String {
    format!("Next {}", group_digits(limit))
}

/// The `fetch-next` button's text for the run's row limit: "Fetch next 1,000".
pub fn fetch_next_label(limit: u64) -> String {
    format!("Fetch next {}", group_digits(limit))
}

/// The footer time of `stmt`: "first rows in 14 ms" at a first-rows pause, "14 ms active"
/// once a statement that parked reports its time without the wait, else the plain time.
pub fn elapsed_text(m: &TabModel, stmt: usize, now: Instant) -> Option<String> {
    let reported = m
        .results()
        .iter()
        .any(|r| r.stmt == stmt && r.elapsed.is_some());
    if !reported && let Some(t) = m.first_rows_time(stmt) {
        return Some(format!("first rows in {}", format_elapsed(t)));
    }
    let t = format_elapsed(m.elapsed_at(stmt, now)?);
    Some(match m.waited(stmt) {
        true => format!("{t} active"),
        false => t,
    })
}

/// The `run-again` button's text for the limit it re-runs with: "Run again with 10,000".
pub fn run_again_label(limit: u64) -> String {
    format!("Run again with {}", group_digits(limit))
}

/// The `run-again` button's text when the counted `total` fits its limit: "Run again for all 25,000".
pub fn run_again_all_label(total: u64) -> String {
    format!("Run again for all {}", group_digits(total))
}

/// The at-cap `fetch-all` button's text, naming a known total: "Fetch all 25,000".
pub fn fetch_all_label(total: Option<u64>) -> String {
    match total {
        Some(t) => format!("Fetch all {}", group_digits(t)),
        None => "Fetch all".to_owned(),
    }
}

/// The notice a continuation that cannot page by key shows: it re-read the browse from
/// the start and dropped the `rows` already loaded.
pub fn skip_notice(rows: u64) -> String {
    format!(
        "This browse cannot continue by key, so Dbento re-read the table from the start and skipped the {} rows already loaded; rows changed since may repeat or be missed.",
        group_digits(rows)
    )
}

/// A footer fetch button in the kit's link style, so it reads as clickable, with a leading
/// 14 px icon in the link colour `link`. The kit sizes a button's own icon to the button, so
/// icon and text go in as children; a disabled button keeps the kit's dimmed text. From the
/// first footer level it shows `short`, at the last only its icon, both with `label` as tooltip.
fn fetch_button(
    id: &'static str,
    icon: gpui_kit::assets::IconName,
    label: String,
    short: String,
    link: gpui_kit::Hsla,
    disabled: bool,
    level: usize,
) -> Button {
    let color = if disabled { link.opacity(0.5) } else { link };
    let button = ui::accessibility_id(Button::new(id), id)
        .link()
        .xsmall()
        .h(ui::TOOL_HEIGHT)
        .gap_1()
        .disabled(disabled)
        .accessibility_label(label.clone());
    let glyph = |size: f32| ui::icon(icon, px(size), color);
    match level {
        0 => button.child(glyph(14.)).child(label),
        l if l < FOOTER_LEVELS => button.child(glyph(14.)).child(short).tooltip(label),
        _ => button.w(NARROW_BUTTON).child(glyph(16.)).tooltip(label),
    }
}

/// A ghost footer button that reads `label` until the last footer level (`icon_only`), where
/// only `icon` shows, with `label` as its tooltip and accessible name.
fn footer_text_button(
    id: &'static str,
    icon: gpui_kit::assets::IconName,
    label: String,
    icon_only: bool,
    cx: &App,
) -> Button {
    let button = match icon_only {
        false => Button::new(id)
            .ghost()
            .xsmall()
            .h(ui::TOOL_HEIGHT)
            .accessibility_label(label.clone())
            .label(label),
        true => icon_button(id, icon, label.clone(), true, cx)
            .w(NARROW_BUTTON)
            .tooltip(label),
    };
    ui::accessibility_id(button, id)
}

/// The toolbar's icon button in this pane, its glyph faded while it is not `on`.
fn icon_button(
    id: &'static str,
    icon: gpui_kit::assets::IconName,
    label: impl Into<SharedString>,
    on: bool,
    cx: &App,
) -> Button {
    let color = theme::affordance(cx);
    let color = if on { color } else { color.opacity(0.5) };
    ui::tool_button(id, icon, label, color).disabled(!on)
}

/// `button` under a tooltip of `tip` and its `keys`, which the kit button's own cannot show.
fn keyed_tip(
    id: &'static str,
    tip: impl Into<SharedString>,
    keys: Option<SharedString>,
    button: Button,
) -> AnyElement {
    let tip = tip.into();
    div()
        .id(SharedString::from(format!("{id}-tip")))
        .tooltip(move |window, cx| theme::tooltip_keys(tip.clone(), keys.clone(), window, cx))
        .child(button)
        .into_any_element()
}

/// The room the WHERE bar keeps for its text before the chip beside it gives up its words, and
/// the bar its icon.
const WHERE_ROOM: Pixels = px(160.);

/// How far a one-line bar has collapsed to fit, out of `N` levels, with the widths that made
/// it collapse and a hash of the contents they were measured with.
struct Collapse<const N: usize> {
    level: usize,
    needed: [Option<Pixels>; N],
    contents: u64,
}

impl<const N: usize> Collapse<N> {
    fn new() -> Self {
        Self {
            level: 0,
            needed: [None; N],
            contents: 0,
        }
    }

    /// The level to draw `contents` at: the one held, or the top again for new contents.
    fn level_for(&mut self, contents: u64) -> usize {
        if contents != self.contents {
            *self = Self {
                contents,
                ..Self::new()
            };
        }
        self.level
    }

    /// Takes the frame drawn at `level`, `row` wide in `width`; whether the level changed.
    fn fit(&mut self, level: usize, row: Pixels, width: Pixels) -> bool {
        let next = toolbar_level(level, &mut self.needed, row, width);
        std::mem::replace(&mut self.level, next) != next
    }
}

/// A footer note shrunk to a 12 px icon once the footer is compact, keeping its id and
/// carrying `text` as label and tooltip.
fn footer_glyph(
    id: &'static str,
    icon: gpui_kit::assets::IconName,
    text: String,
    color: gpui_kit::Hsla,
) -> AnyElement {
    let tip = text.clone();
    // AT-SPI names a Label by its value, so the session tree reads the note there.
    div()
        .id(id)
        .role(Role::Label)
        .accessibility_id(id)
        .aria_value(text.clone())
        .aria_label(text)
        .test_support()
        .flex_none()
        .child(ui::icon(icon, px(12.), color))
        .tooltip(move |window, cx| theme::tooltip(tip.clone(), window, cx))
        .into_any_element()
}

/// The `raise-limit` button's text for the limit it raises to: "Raise limit to 10,000".
pub fn raise_label(cap: u64) -> String {
    format!("Raise limit to {}", group_digits(cap))
}

/// The footer note for a parked stream closed by `by`; an idle close names `PARK_AT_CAP`.
pub fn expiry_note(by: Expiry) -> String {
    match by {
        Expiry::Idle => format!("Stream closed after {} s", PARK_AT_CAP.as_secs()),
        Expiry::StatementTimeout => "Stream closed: statement timeout".into(),
        Expiry::Released => "Stream closed so another tab could commit".into(),
        Expiry::Superseded => "Stream closed for the export".into(),
        Expiry::Counted => "Stream closed for the count".into(),
        Expiry::Lifetime(d) => format!("Stream closed after {} open", lifetime_text(d)),
        Expiry::Memory => "Loading stopped: open results reached the memory limit".into(),
        Expiry::AutoLoad(OwnLimit::Rows(n)) => format!(
            "Loading stopped at the auto-load limit of {} rows",
            group_digits(n)
        ),
        Expiry::AutoLoad(OwnLimit::Memory) => "Loading stopped at half the memory budget".into(),
    }
}

/// [`expiry_note`] from the first footer level: the cause alone, or that the stream closed.
pub fn expiry_note_short(by: Expiry) -> String {
    match by {
        Expiry::Memory => "Stopped at the memory limit".into(),
        Expiry::AutoLoad(OwnLimit::Rows(n)) => format!("Stopped at {} rows", group_digits(n)),
        Expiry::AutoLoad(OwnLimit::Memory) => "Stopped at half the budget".into(),
        Expiry::Idle
        | Expiry::StatementTimeout
        | Expiry::Released
        | Expiry::Superseded
        | Expiry::Counted
        | Expiry::Lifetime(_) => "Stream closed".into(),
    }
}

/// The `footer-note` tooltip for a close that needs explaining: one by lifetime, by memory or
/// at an auto-load limit.
pub fn expiry_tip(by: Expiry) -> Option<String> {
    match by {
        Expiry::Lifetime(d) => Some(format!(
            "Paused results close after {} so they do not hold the database open. \
             Run again to start over.",
            lifetime_text(d)
        )),
        Expiry::Memory => memory_tip(MemoryStop::Query, false),
        Expiry::AutoLoad(_) => Some(
            "Past this limit, rows load only when asked for before the result goes idle.".into(),
        ),
        Expiry::Idle
        | Expiry::StatementTimeout
        | Expiry::Released
        | Expiry::Superseded
        | Expiry::Counted => None,
    }
}

/// What a result stopped at the total memory limit is, which decides how it loads more.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum MemoryStop {
    /// One statement from the editor.
    Query,
    /// One of several statements from the editor.
    Script,
    /// A browse that continues after its last row.
    Browse,
}

/// The `footer-note` remedy for a memory end of `stop`, as the shared ledger is full or has
/// `room` again; None for a browse with room, which loads on in place without a note.
pub fn memory_tip(stop: MemoryStop, room: bool) -> Option<String> {
    let what = match stop {
        MemoryStop::Query => "query",
        MemoryStop::Script => "script",
        MemoryStop::Browse if room => return None,
        MemoryStop::Browse => {
            return Some(
                "Fetch next loads more now; scrolling loads on once other results are closed \
                 or the limit is raised."
                    .into(),
            );
        }
    };
    Some(match room {
        true => format!("There is room again. Run the {what} again to load more."),
        false => format!(
            "Loading does not resume by itself. Close results in other tabs or raise the limit, \
             then run the {what} again."
        ),
    })
}

/// Whether a close is shown as a warning; one the user caused with a count or export is not.
pub fn expiry_warns(by: Expiry) -> bool {
    match by {
        Expiry::Counted | Expiry::Superseded => false,
        Expiry::Idle
        | Expiry::StatementTimeout
        | Expiry::Released
        | Expiry::Lifetime(_)
        | Expiry::Memory
        | Expiry::AutoLoad(_) => true,
    }
}

/// A lifetime in whole minutes, or in seconds when it is under one.
fn lifetime_text(d: Duration) -> String {
    let secs = d.as_secs();
    if secs >= 60 {
        format!("{} min", secs / 60)
    } else {
        format!("{secs} s")
    }
}

actions!(
    dbento,
    [
        /// Opens Settings on the Results page.
        OpenResultsSettings
    ]
);

/// The footer's `auto-load-paused` text: why reaching the end loads nothing by itself.
pub fn auto_pause_text(p: AutoPause) -> String {
    match p {
        AutoPause::Rows(n) => format!("Auto-load paused at {} rows", group_digits(n)),
        AutoPause::Memory => "Auto-load paused at half the memory budget".into(),
        AutoPause::LocalSort => "Auto-load paused while sorted locally".into(),
        AutoPause::LocalFilter => "Auto-load paused while columns are filtered".into(),
        AutoPause::Total { held, cap } => format!(
            "Auto-load paused: open results hold {} of the {} limit for all results. \
             Close results in other tabs or raise the limit.",
            crate::objects::size_words(held),
            crate::objects::size_words(cap)
        ),
    }
}

/// [`auto_pause_text`] from the first footer level; the total pause still names its limit.
pub fn auto_pause_short(p: AutoPause) -> String {
    match p {
        AutoPause::Total { cap, .. } => format!(
            "Paused at the {} memory limit",
            crate::objects::size_words(cap)
        ),
        AutoPause::Rows(_) | AutoPause::Memory | AutoPause::LocalSort | AutoPause::LocalFilter => {
            "auto-load paused".into()
        }
    }
}

/// [`auto_pause_text`] once the footer is compact, where only the total pause keeps words,
/// until the last level: "Paused at 1.0 GiB". The other pauses are icons there, so they have none.
pub fn auto_pause_compact(p: AutoPause) -> Option<String> {
    match p {
        AutoPause::Total { cap, .. } => {
            Some(format!("Paused at {}", crate::objects::size_words(cap)))
        }
        AutoPause::Rows(_) | AutoPause::Memory | AutoPause::LocalSort | AutoPause::LocalFilter => {
            None
        }
    }
}

/// The `footer-note` tooltip: the note and its `remedy` at every level, so a cut note still
/// reads whole; without a remedy the bare note, only when its text is `cut` or shortened.
pub fn note_tip(note: &str, remedy: Option<&str>, cut: bool) -> Option<String> {
    match remedy {
        Some(remedy) => Some(format!("{note}\n{remedy}")),
        None => cut.then(|| note.to_owned()),
    }
}

/// What a result tab shows beside its number.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResultMark {
    /// Finished or streaming: the rows collected so far.
    Rows(u64),
    /// A completed statement without columns: what it changed, as the body's `dml_text`.
    Changed(String),
    /// The statement failed.
    Failed,
    /// The statement waits on its confirmation question.
    Waiting,
    /// These rows are loaded and more exist: paused, parked at its cap or truncated.
    More(u64),
    /// The statement never ran: its run stopped at its confirmation.
    Skipped,
    /// Stopped before its end: these rows are loaded and the rest were never read. None when the
    /// statement has no columns, so no rows to miss.
    Stopped(Option<u64>),
    /// A Stop dropped its later rows: [`kept_rows`].
    Kept(String),
    /// It ended, then settling it failed: what it had reported, in words.
    FailedLate(String),
}

/// The mark for `r`, given the statement waiting on its question and whether more rows
/// exist past those it loaded.
pub fn result_mark(r: &StatementResult, asking: Option<usize>, more: bool) -> ResultMark {
    if asking == Some(r.stmt) {
        ResultMark::Waiting
    } else if matches!(r.after, Aftermath::Failed(_)) {
        ResultMark::FailedLate(reported_text(r))
    } else if matches!(r.store.end(), Some(StatementEnd::Failed(_))) {
        ResultMark::Failed
    } else if matches!(r.store.end(), Some(StatementEnd::Skipped)) {
        ResultMark::Skipped
    } else if stopped(r) {
        ResultMark::Stopped((!r.store.columns().is_empty()).then(|| r.store.received()))
    } else if let Some(kept) = kept_rows(r) {
        ResultMark::Kept(kept)
    } else if more {
        ResultMark::More(r.store.received())
    } else if let Some(StatementEnd::Complete(o)) = r.store.end()
        && r.store.columns().is_empty()
    {
        ResultMark::Changed(dml_text(r.engine, &r.sql, o.rows_affected))
    } else {
        ResultMark::Rows(r.store.received())
    }
}

/// Whether `r` ended before its last row, so its loaded rows are never its whole count.
pub fn stopped(r: &StatementResult) -> bool {
    matches!(r.store.end(), Some(StatementEnd::Stopped { .. }))
}

/// The footer note for a completed `sql`: its count as [`changed_rows`] words it, "any changes
/// were rolled back", or both joined by ", "; None when neither applies.
pub fn outcome_note(engine: Option<Engine>, sql: &str, o: &Outcome) -> Option<String> {
    let affected = o.rows_affected.map(|n| changed_rows(engine, sql, n));
    let rolled_back = o
        .rolled_back
        .then(|| "any changes were rolled back".to_owned());
    match (affected, rolled_back) {
        (Some(a), Some(r)) => Some(format!("{a}, {r}")),
        (a, r) => a.or(r),
    }
}

/// What `r` had reported before a late failure: its rows, or without columns what it changed.
fn reported_text(r: &StatementResult) -> String {
    match r.store.end() {
        Some(StatementEnd::Complete(o)) if r.store.columns().is_empty() => {
            dml_text(r.engine, &r.sql, o.rows_affected)
        }
        Some(StatementEnd::Stopped { .. }) if r.store.columns().is_empty() => "stopped".into(),
        Some(StatementEnd::Complete(_)) => row_count(r.store.received(), false),
        _ => row_count(r.store.received(), true),
    }
}

/// The rows of a result whose later ones a Stop dropped: "2,048 of 5,000 rows", or "2,048+ rows"
/// when nobody counted them. None for any other result.
pub fn kept_rows(r: &StatementResult) -> Option<String> {
    let Aftermath::Dropped { returned, .. } = r.after else {
        return None;
    };
    let kept = r.store.rows();
    Some(match returned {
        Some(all) => format!("{} of {}", group_digits(kept), format_rows(all)),
        None => row_count(kept, true),
    })
}

/// What the footer says of a result whose later rows a Stop dropped, and the shorter words it
/// collapses to. It tells that the statement ran, never that its changes were saved.
pub fn dropped_note(r: &StatementResult) -> Option<(String, String)> {
    let Aftermath::Dropped { returned, block } = r.after else {
        return None;
    };
    let kept = r.store.rows();
    let Some(all) = returned else {
        return Some((
            format!(
                "Only the first {} were kept; the Stop dropped the rest.",
                format_rows(kept)
            ),
            "later rows dropped".to_owned(),
        ));
    };
    let (ran, short) = match block {
        DroppedIn::Alone => (
            "The statement finished before the Stop took effect.",
            "finished before the Stop",
        ),
        DroppedIn::Block => (
            "The statement ran to its end and is not yet committed.",
            "ran, not yet committed",
        ),
        DroppedIn::Unclear => ("The statement ran to its end.", "ran to its end"),
    };
    Some((
        format!(
            "{ran} Only the first {} of its {} were kept.",
            group_digits(kept),
            format_rows(all)
        ),
        short.to_owned(),
    ))
}

/// What the footer says while a stopped write reads on, and the shorter words it collapses to.
pub fn stop_stage_note(stage: StopStage) -> (String, String) {
    let (text, short) = match stage {
        StopStage::Waiting => (
            "Stopping: waiting for the statement to end",
            "Stopping: waiting for its end",
        ),
        StopStage::Discarding => (
            "Stopping: discarding remaining rows",
            "Stopping: discarding rows",
        ),
        StopStage::Overdue {
            open: true,
            certain: true,
        } => (
            "Still reading this result to keep the open transaction. \
             Stop again to end it now; this may lose the transaction.",
            "Still reading. Stop again may lose the transaction",
        ),
        StopStage::Overdue { open: true, .. } => (
            "Still reading this result to keep the open transaction. \
             Stop again to end it now; its changes may or may not be saved.",
            "Still reading. Stop again to end it now",
        ),
        StopStage::Overdue { open: false, .. } => (
            "Still reading this result to keep a transaction that may be open. \
             Stop again to end it now; its changes may or may not be saved.",
            "Still reading. Stop again to end it now",
        ),
    };
    (text.to_owned(), short.to_owned())
}

/// How a stopped statement reads, with what `after` knows of the write it cut.
fn stopped_text(after: &Aftermath) -> &'static str {
    match after {
        Aftermath::Plain | Aftermath::Dropped { .. } | Aftermath::Failed(_) => "stopped",
        Aftermath::Held => "stopped, may be in the open transaction",
        Aftermath::NotSaved => "stopped, nothing saved",
        Aftermath::Unsure(_) => "stopped, may or may not have been saved",
    }
}

/// One line describing how a statement ended, or "running" while it has not.
pub fn summary(r: &StatementResult) -> String {
    let outcome = |o: &Outcome| match o.rows_affected {
        Some(n) => changed_rows(r.engine, &r.sql, n),
        None => format_rows(o.rows),
    };
    if let Aftermath::Failed(message) = &r.after {
        return format!("{}, then failed: {message}", reported_text(r));
    }
    let unsure = matches!(r.after, Aftermath::Unsure(_));
    match r.store.end() {
        Some(StatementEnd::Complete(o)) => outcome(o),
        Some(StatementEnd::Truncated(o)) => kept_rows(r).unwrap_or_else(|| row_count(o.rows, true)),
        Some(StatementEnd::Skipped) => "skipped".into(),
        Some(StatementEnd::Planned) => "plan".into(),
        Some(StatementEnd::Failed(e)) if unsure || r.after == Aftermath::NotSaved => {
            r.after.failure_text(e, r.engine)
        }
        Some(StatementEnd::Failed(e)) => e.to_string(),
        Some(StatementEnd::Stopped {
            reason: StopReason::Lost,
            ..
        }) => match unsure {
            true => "session stopped, may or may not have been saved".into(),
            false => "session stopped".into(),
        },
        Some(StatementEnd::Stopped {
            reason: StopReason::Closed,
            ..
        }) if !unsure => "closing".into(),
        Some(StatementEnd::Stopped {
            rows,
            reason: StopReason::MemoryBudget,
        }) => format!("{} (memory budget)", format_rows(*rows)),
        // Without columns there are no rows to count, so a "0 rows" would read as if some were lost.
        Some(StatementEnd::Stopped { rows: 0, .. }) if r.store.columns().is_empty() => {
            stopped_text(&r.after).to_owned()
        }
        Some(StatementEnd::Stopped { rows, .. }) => {
            format!("{} ({})", format_rows(*rows), stopped_text(&r.after))
        }
        None => "running".into(),
    }
}

/// The index of the last open result that has columns, which is the one the grid shows.
pub fn shown(results: &[StatementResult]) -> Option<usize> {
    results
        .iter()
        .rposition(|r| !r.closed && !r.store.columns().is_empty())
}

/// The result the grid shows: `selected` when it indexes an open one, else the first open failed
/// one, so a script that stopped on an error opens on it, else [`shown`].
pub fn displayed(results: &[StatementResult], selected: Option<usize>) -> Option<usize> {
    let failed =
        |r: &StatementResult| !r.closed && matches!(r.store.end(), Some(StatementEnd::Failed(_)));
    selected
        .filter(|&ix| results.get(ix).is_some_and(|r| !r.closed))
        .or_else(|| results.iter().position(failed))
        .or_else(|| shown(results))
}

/// Whether a key-down types into a selected cell: a `key_char` that is not a control
/// character, and no Ctrl, Alt, platform or function modifier (Shift allowed).
pub fn types_into_cell(keystroke: &Keystroke) -> bool {
    let m = &keystroke.modifiers;
    !(m.control || m.alt || m.platform || m.function)
        && keystroke
            .key_char
            .as_deref()
            .is_some_and(|c| !c.is_empty() && !c.chars().any(char::is_control))
}

/// A request from the read-only note to open its table in a browse tab.
pub struct OpenTable(pub RelationRef);

/// A request from the connect error to open the tab's session again.
pub struct RetryConnect;

/// The pane switched which result it shows, so the toolbar's Count re-reads its target.
pub struct ShownChanged;

/// Asks the owner to close these results, by index, since only it knows what else holds them.
pub struct CloseResults(pub Vec<usize>);

/// A request from the connect error to edit the tab's connection.
pub struct EditConnection;

/// A request from the connect error to allow these refused environment secrets their new
/// targets; the list is the one the error showed, never recomputed.
pub struct RetargetEnv(pub Vec<EnvUse>);

/// The note an edit attempt on a free query result raises; `source` is the one relation the
/// result's SQL reads, offered to open once the catalog says it is a table.
struct ReadonlyNote {
    source: Option<(Engine, RelationRef)>,
    /// Re-renders as the explorer's catalog loads the source's schema.
    _catalog: Option<Subscription>,
}

/// One cell of a result: the statement, the row behind the table row and the data column.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CursorCell {
    /// The result's statement index.
    pub stmt: usize,
    /// The loaded or inserted row.
    pub row: GridRow,
    /// The data column, past hidden ones.
    pub col: usize,
}

/// What the pane shows of the displayed result: the grid, or one row as a form.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ResultView {
    /// Every row in the grid.
    #[default]
    Grid,
    /// One row as a Name / Value form.
    Record,
    /// An explain's plan, chosen by the displayed result rather than set.
    Plan,
}

/// An edit-strip icon button's name and the keys its tooltip shows; None for another id.
pub fn strip_tip(id: &str, cx: &App) -> Option<(&'static str, Option<SharedString>)> {
    match id {
        "edit-strip-duplicate" => Some(("Duplicate row", None)),
        "edit-strip-delete" => Some(("Delete row", keys_for(&DeleteRow, cx))),
        "undo-edits" => Some(("Undo", keys_for(&UndoEdit, cx))),
        "redo-edits" => Some(("Redo", keys_for(&RedoEdit, cx))),
        "save-edits" => Some(("Save", keys_for(&SaveEdits, cx))),
        _ => None,
    }
}

/// Which edit-strip buttons apply now; all false off an editable browse result.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct StripActions {
    /// Add an empty inserted row.
    pub add: bool,
    /// Copy the selected row as an inserted one.
    pub duplicate: bool,
    /// Delete the selected row, or drop it when inserted.
    pub delete: bool,
    /// Step the staged edits back.
    pub undo: bool,
    /// Step them forward again.
    pub redo: bool,
    /// Drop every staged edit.
    pub revert: bool,
    /// Save the staged edits.
    pub save: bool,
}

impl StripActions {
    /// The field behind strip button `id`; None for any other id.
    pub fn enabled(&self, id: &str) -> Option<bool> {
        Some(match id {
            "edit-strip-add" => self.add,
            "edit-strip-duplicate" => self.duplicate,
            "edit-strip-delete" => self.delete,
            "undo-edits" => self.undo,
            "redo-edits" => self.redo,
            "revert-edits" => self.revert,
            "save-edits" => self.save,
            _ => return None,
        })
    }
}

/// Where a Shift key moves the grid range's moving corner.
#[derive(Debug, Clone, Copy)]
enum Extend {
    Up,
    Down,
    Left,
    Right,
    PageUp,
    PageDown,
    Home,
    End,
}

/// The data columns `view` shows, in order; None when it hides nothing, as with no view.
fn visible_cols(view: Option<&ColumnView>) -> Option<&[usize]> {
    view.filter(|v| v.any_hidden()).map(ColumnView::visible)
}

/// An open grid menu: the menu, where it opened, the focus to restore and its dismiss watch.
type GridPopup = (
    Entity<PopupMenu>,
    Point<Pixels>,
    Option<FocusHandle>,
    Subscription,
);

/// The pane under a query tab's editor.
pub struct ResultsPane {
    model: Entity<TabModel>,
    table: Entity<TableState<ResultsDelegate>>,
    /// The result tab the user picked in this run; `None` follows [`shown`].
    selected: Option<usize>,
    /// The fresh run, result index, column count and whether it has rows the table's columns were
    /// built for. A further page is a run of its own but leaves the rows, so `run_id` would not do.
    built: Option<(u64, usize, usize, bool)>,
    /// The column view the table's columns were built with.
    built_view: Option<ColumnView>,
    /// The shown result's local sort when the grid last drew it.
    built_sort: Option<(usize, bool)>,
    /// The filter the shown rows followed at the last sync.
    built_mark: Option<u64>,
    /// The model's count of fresh runs when the grid last placed itself for one.
    built_fresh: u64,
    /// The table's vertical scroll handle, which the wheel layer eases notches into.
    scroll_handle: ScrollHandle,
    /// The eased motion of wheel notches over the grid, shared with the layer.
    wheel: Rc<RefCell<Animator>>,
    /// The browse tab's WHERE text; it always shows the applied filter after a browse run.
    filter: Entity<InputState>,
    /// The pane's tab is the one on screen.
    shown: bool,
    /// What stood in the WHERE bar when a browse run was asked for, and the run before it.
    typed_where: Option<(u64, String)>,
    /// The input every field of the filter row shares; the delegate says which one is open.
    filter_field: Entity<InputState>,
    /// The field to open again once the run it asked for shows its rows.
    field_return: Option<column_filter::FieldReturn>,
    /// The field whose Enter was refused over loaded rows.
    refused_field: Option<column_filter::RefusedField>,
    /// The cell, row and table column, that Down in a field marked while the field's text was
    /// still to change the rows; None once they changed or a field opens.
    left_to: Option<(usize, usize)>,
    /// The shown rows every row the pane holds is a position among.
    seen: follow::Seen,
    /// The selection as rows that landed moved it, until the table's event for it arrives.
    followed: Option<TableSelection>,
    /// How many rows the grid drew last.
    drawn: Cell<usize>,
    /// Whether the shown result's fields asked the database at the last sync.
    built_browses: bool,
    /// Takes the keys while neither the grid nor the WHERE bar can.
    keys: FocusHandle,
    /// The in-cell editor's input, reused by every edit; the delegate says where it is open.
    cell_editor: Entity<InputState>,
    /// The open editor's table row and full table column (data + 1).
    editing: Option<(usize, usize)>,
    /// The open cell's column name, and its text as it opened, so one left as it was holds nothing.
    cell_opened: (String, SharedString),
    /// The inserted-row count `sync` last saw; a change moves every loaded row.
    inserted: usize,
    /// Where the last right-click on the grid landed: a cell, a header or below the rows.
    menu_target: Rc<Cell<GridTarget>>,
    /// The open grid menu, where it opened, and its dismiss subscription.
    grid_popup: Option<GridPopup>,
    // The run and result whose tab the last right-click landed on.
    tab_menu_target: Option<(u64, usize)>,
    /// Grid or record view of the displayed result; never Plan, which follows the result.
    view: ResultView,
    /// The plan view of the displayed plan result, keyed by run, result and whether it has output.
    plan: Option<(PlanKey, Entity<PlanView>)>,
    // The shell's dock state, mirrored so the footer's inspector toggle can show it.
    inspector_open: bool,
    // Likewise for the value panel, drawn by the toolbar's toggle.
    value_panel_open: bool,
    // The run id current when a hop asked for a landed row to be selected, and which row.
    select_single: Option<(u64, Option<usize>)>,
    /// The record view's form; it keeps its row while the grid shows.
    record: Entity<RecordForm>,
    /// Other forms over this pane's model (the inspector's); a save stages their open field
    /// and history steps wait for it, as for `record`.
    attached: Vec<(WeakEntity<RecordForm>, Subscription)>,
    /// Shown after an edit attempt on a result that is not the browse result.
    readonly: Option<ReadonlyNote>,
    /// The explorer and this tab's connection name, whose catalog says what a relation is.
    catalog: Option<(WeakEntity<Sidebar>, String)>,
    /// The tab's editor, whose text decides whether Jump to error still applies.
    editor: Option<(WeakEntity<EditorState>, Subscription)>,
    /// Repaints the footer's time while a Fetch or continuation is loading.
    tick: Option<Task<()>>,
    footer: Collapse<FOOTER_LEVELS>,
    strip: Collapse<STRIP_LEVELS>,
    where_bar: Collapse<1>,
    _observe: Subscription,
    _mirror: Subscription,
    _filter: [Subscription; 2],
}

impl ResultsPane {
    /// A pane over `model`'s results, following them as they change.
    pub fn new(model: Entity<TabModel>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let menu_target = Rc::<Cell<_>>::default();
        let filter_field = Self::new_filter_field(window, cx);
        let delegate = ResultsDelegate {
            model: model.clone(),
            stmt: 0,
            selection: Default::default(),
            range: None,
            editing: None,
            away: Default::default(),
            menu_target: Rc::clone(&menu_target),
            menu_cell: None,
            divider_hover: Default::default(),
            scroll: ScrollHandle::new(),
            filter: Some(FilterField {
                open: None,
                input: filter_field.clone(),
                opener: Self::field_opener(cx.weak_entity()),
                band: false,
                drawn: false,
            }),
        };
        let table = cx.new(|cx| {
            TableState::new(delegate, window, cx)
                .sortable(false)
                .col_movable(false)
                .cell_selectable(true)
                .row_header(false)
        });
        let observe = cx.observe_in(&model, window, |this, _, window, cx| this.sync(window, cx));
        // Selection events carry no payload we need; the table's own value is mirrored into
        // the delegate so cells can paint it even when the pointer is elsewhere.
        let mirror = cx.subscribe_in(
            &table,
            window,
            |this, table, event: &TableEvent, window, cx| {
                this.follow_edit(event, window, cx);
                if let TableEvent::ColumnWidthsChanged(widths) = event {
                    this.record_widths(widths, cx);
                }
                if matches!(
                    event,
                    TableEvent::SelectRow(_)
                        | TableEvent::SelectColumn(_)
                        | TableEvent::SelectCell(..)
                        | TableEvent::ClearSelection
                ) {
                    // The kit scrolls to a selected row only when it is out of view, so a wheel ease
                    // still running would carry the new selection off screen: stop it where it is.
                    // A selection that only moved with its row goes along with the ease.
                    let now = table.read(cx).selection();
                    let followed = this.followed.take_if(|sel| *sel == now).is_some();
                    if !followed {
                        this.wheel.borrow_mut().cancel();
                    }
                    // The gutter header selects column 0, which copies nothing, so it marks nothing.
                    let sel = match now {
                        TableSelection::Column(0) => TableSelection::None,
                        other @ (TableSelection::None
                        | TableSelection::Row(_)
                        | TableSelection::Column(_)
                        | TableSelection::Cell(..)) => other,
                    };
                    // Only the select event naming the range's own corner keeps it; any other
                    // click, arrow or clear collapses the grid back to the kit's selection.
                    // A menu opened inside the range pins the cursor to its cell, keeping the range.
                    let pinned = table.read(cx).delegate().menu_cell;
                    let keep = followed
                        || matches!(*event, TableEvent::SelectCell(row, col)
                        if pinned == Some((row, col))
                            || this.range(cx).is_some_and(|r| r.focus() == (row, col)));
                    this.table.update(cx, |t, cx| {
                        t.delegate_mut().selection = sel;
                        if !keep {
                            t.delegate_mut().range = None;
                        }
                        cx.notify();
                    });
                }
            },
        );
        // Enter applies the typed filter; every browse run then writes the applied filter
        // back, so text typed without Enter never lingers beside rows it did not select. A
        // refused filter stands in the bar to be corrected, wherever it came from.
        let filter = cx.new(|cx| InputState::new(window, cx).placeholder("filter rows"));
        let enter = cx.subscribe_in(&filter, window, |this, _, e: &InputEvent, window, cx| {
            match e {
                InputEvent::PressEnter { .. } => this.run_filters(window, cx),
                // The clear X follows whether there is text.
                InputEvent::Change => cx.notify(),
                InputEvent::Focus | InputEvent::Blur => {}
            }
        });
        let applied = cx.subscribe_in(&model, window, |this, _, e: &BrowseEvent, window, cx| {
            if matches!(
                e,
                BrowseEvent::Refused(_) | BrowseEvent::Cleared | BrowseEvent::Unavailable(_)
            ) {
                this.forget_field();
            }
            match e {
                BrowseEvent::Run(_) => {
                    let run = this.model.read(cx).run_id();
                    this.typed_where = Some((run, this.filter.read(cx).value().to_string()));
                    this.reset_filter(window, cx);
                    // The tab hears of the run after this pane, so whether it starts shows later.
                    cx.defer_in(window, |this, window, cx| this.run_announced(window, cx));
                }
                // Typed text already stands there, and writing it again would move the caret.
                BrowseEvent::Refused(text) if this.filter.read(cx).value() != text.as_str() => {
                    this.filter
                        .update(cx, |s, cx| s.set_value(text.clone(), window, cx));
                }
                // With no run since, the one asked for was given up: its text is typed again.
                BrowseEvent::Stayed => {
                    let m = this.model.read(cx);
                    let (run, browses) = (m.run_id(), m.browse().is_some());
                    let typed = this.typed_where.take();
                    if let Some((_, text)) = typed.filter(|(at, _)| *at == run && browses) {
                        this.filter
                            .update(cx, |s, cx| s.set_value(text, window, cx));
                    }
                }
                BrowseEvent::Refused(_)
                | BrowseEvent::Cleared
                | BrowseEvent::Unavailable(_)
                | BrowseEvent::Committed { .. }
                | BrowseEvent::Skipped { .. } => {}
            }
        });
        let cell_editor = cx.new(|cx| InputState::new(window, cx));
        cx.subscribe(&cell_editor, |this, _, e: &InputEvent, cx| {
            if matches!(e, InputEvent::Change) {
                this.show_edited_cell(cx);
            }
        })
        .detach();
        let scroll_handle = table
            .read(cx)
            .vertical_scroll_handle
            .0
            .borrow()
            .base_handle
            .clone();
        table.update(cx, |t, _| t.delegate_mut().scroll = scroll_handle.clone());
        let record = cx.new(|cx| RecordForm::new(model.clone(), window, cx));
        let (built_fresh, _) = model.read(cx).fresh_run();
        let mut pane = ResultsPane {
            model,
            table,
            selected: None,
            built: None,
            built_view: None,
            built_sort: None,
            built_mark: None,
            built_fresh,
            scroll_handle,
            wheel: Rc::default(),
            filter,
            shown: true,
            typed_where: None,
            filter_field,
            field_return: None,
            refused_field: None,
            left_to: None,
            seen: Default::default(),
            followed: None,
            drawn: Default::default(),
            built_browses: false,
            keys: cx.focus_handle(),
            cell_editor,
            editing: None,
            cell_opened: Default::default(),
            inserted: 0,
            menu_target,
            tab_menu_target: None,
            grid_popup: None,
            view: ResultView::Grid,
            plan: None,
            inspector_open: false,
            value_panel_open: false,
            select_single: None,
            record,
            attached: Vec::new(),
            readonly: None,
            catalog: None,
            editor: None,
            tick: None,
            footer: Collapse::new(),
            strip: Collapse::new(),
            where_bar: Collapse::new(),
            _observe: observe,
            _mirror: mirror,
            _filter: [enter, applied],
        };
        pane.settle_on_return(window, cx);
        pane.sync(window, cx);
        pane
    }

    /// The grid's table state.
    pub fn table(&self) -> &Entity<TableState<ResultsDelegate>> {
        &self.table
    }

    /// Plan while the displayed result is an explain that is pending or ended with its
    /// plan; else the grid or record view.
    pub fn view(&self) -> ResultView {
        if self.plan.is_some() {
            ResultView::Plan
        } else {
            self.view
        }
    }

    /// Whether the shell's row inspector shows, as the footer toggle draws it.
    pub fn inspector_open(&self) -> bool {
        self.inspector_open
    }

    /// Records the shell's inspector state for the footer toggle.
    pub fn set_inspector_open(&mut self, open: bool, cx: &mut Context<Self>) {
        if self.inspector_open != open {
            self.inspector_open = open;
            cx.notify();
        }
    }

    /// Whether the shell's value panel shows, as the toolbar toggle draws it.
    pub fn value_panel_open(&self) -> bool {
        self.value_panel_open
    }

    /// Records the shell's value panel state for the toolbar toggle.
    pub fn set_value_panel_open(&mut self, open: bool, cx: &mut Context<Self>) {
        if self.value_panel_open != open {
            self.value_panel_open = open;
            cx.notify();
        }
    }

    /// Asks for the next run's statement 0 to select its row once it ends with exactly one.
    pub fn select_single_landed(&mut self, cx: &App) {
        self.select_landed(None, cx);
    }

    /// Asks for the next run's statement 0 to select table row `row` once it stops, when it
    /// holds that row; None selects a lone row as `select_single_landed` does.
    pub fn select_landed(&mut self, row: Option<usize>, cx: &App) {
        self.select_single = Some((self.model.read(cx).run_id(), row));
    }

    /// Selects no row for a hop whose table did not open.
    pub fn forget_landed(&mut self) {
        self.select_single = None;
    }

    /// The record view's form.
    pub fn record_form(&self) -> &Entity<RecordForm> {
        &self.record
    }

    /// Record starts on the grid's selected row (0 when none) and finishes an open cell editor; one
    /// that stays open keeps the grid, where it is drawn.
    pub fn set_view(&mut self, view: ResultView, window: &mut Window, cx: &mut Context<Self>) {
        // The active view stays as it is, on its row; Plan is never set, only shown.
        if view == self.view || view == ResultView::Plan {
            return;
        }
        if !self.finish_edit(true, false, window, cx) {
            return;
        }
        self.close_filter_field(window, cx);
        self.record.update(cx, |f, cx| f.stage_open(window, cx));
        match view {
            ResultView::Record => {
                self.close_grid_menu(window, cx);
                let row = self.grid_row_selected(cx).unwrap_or(0);
                let stmt = displayed(self.model.read(cx).results(), self.selected).unwrap_or(0);
                self.record
                    .update(cx, |f, cx| f.show(stmt, row, window, cx));
                self.record.update(cx, |f, cx| f.take_keys(window, cx));
            }
            // The grid comes back on the record's row, in the column it was on.
            ResultView::Grid => {
                let (stmt, row) = self.record.read(cx).shown();
                if row < self.record_rows(stmt, cx) {
                    self.select_grid_row(row, cx);
                }
                self.table.read(cx).focus_handle(cx).focus(window, cx);
            }
            ResultView::Plan => {}
        }
        self.view = view;
        cx.notify();
    }

    /// The index of the result the pane shows, if any. A pick made in an earlier run is
    /// ignored even before `sync` clears it, so a frame drawn first never indexes a new run by it.
    pub fn displayed(&self, cx: &App) -> Option<usize> {
        let m = self.model.read(cx);
        let current = self.built.is_some_and(|(run, ..)| run == m.fresh_run().0);
        displayed(m.results(), self.selected.filter(|_| current))
    }

    /// The index of the result the body and footer describe, which `displayed` leaves out when it
    /// has no columns, as a write's.
    pub fn subject(&self, cx: &App) -> Option<usize> {
        let m = self.model.read(cx);
        let current = self.built.is_some_and(|(run, ..)| run == m.fresh_run().0);
        body_subject(m.results(), self.selected.filter(|_| current))
    }

    /// The record view's row, or the grid selection's row.
    pub fn current_row(&self, cx: &App) -> Option<usize> {
        match self.view {
            ResultView::Record => {
                let (stmt, row) = self.record.read(cx).shown();
                (self.now_at(row, cx)).filter(|&row| row < self.record_rows(stmt, cx))
            }
            // The kit's selection is not bounded by the rows shown.
            ResultView::Grid => {
                let stmt = self.table.read(cx).delegate().stmt;
                self.grid_row_selected(cx)
                    .and_then(|row| self.now_at(row, cx))
                    .filter(|&row| row < self.record_rows(stmt, cx))
            }
            ResultView::Plan => None,
        }
    }

    /// The grid's selected cell: the shown result, the row behind the table row and the data
    /// column past hidden ones; None outside the Grid view, on the gutter, or past the rows.
    pub fn cursor_cell(&self, cx: &App) -> Option<CursorCell> {
        if self.view() != ResultView::Grid {
            return None;
        }
        let stmt = self.table.read(cx).delegate().stmt;
        if self.displayed(cx) != Some(stmt) {
            return None;
        }
        let TableSelection::Cell(row, col) = self.selection(cx) else {
            return None;
        };
        let col = data_col(col)?;
        let row = self.now_at(row, cx)?;
        let m = self.model.read(cx);
        let store = &m.open_result(stmt)?.store;
        let row = record_at(m, stmt, row);
        let exists = match row {
            GridRow::Loaded(r) => r < store.shown(),
            GridRow::Inserted(ix) => ix < m.edits().inserted(),
        };
        (exists && col < store.columns().len()).then_some(CursorCell { stmt, row, col })
    }

    /// Selects table row `row` in the grid (after `sync`); in the Record view it also becomes
    /// the form's row.
    pub fn select_row(&mut self, row: usize, window: &mut Window, cx: &mut Context<Self>) {
        // A just-changed inserted-row count would clear the selection made here; sync first.
        self.sync(window, cx);
        self.table.update(cx, |t, cx| t.set_selected_row(row, cx));
        if self.view == ResultView::Record {
            let stmt = self.displayed(cx).unwrap_or(0);
            self.record
                .update(cx, |f, cx| f.show(stmt, row, window, cx));
        }
    }

    /// Moves the record view by `delta` rows within the displayed result and selects that row
    /// in the grid; false at either end, or while the open field's text cannot be staged.
    pub fn step_record(
        &mut self,
        delta: isize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let (stmt, row) = self.record.read(cx).shown();
        let Some(next) = row
            .checked_add_signed(delta)
            .filter(|&r| r < self.record_rows(stmt, cx))
        else {
            return false;
        };
        let shows = self
            .record
            .update(cx, |f, cx| f.show(stmt, next, window, cx));
        if shows {
            self.select_grid_row(next, cx);
        }
        shows
    }

    // Selects table row `row`, keeping a cell selection's column so the cell stays selected
    // (and its status line shown) rather than widening to the whole row.
    fn select_grid_row(&mut self, row: usize, cx: &mut Context<Self>) {
        self.table.update(cx, |t, cx| match t.selection() {
            TableSelection::Cell(r, _) if r == row => {}
            TableSelection::Cell(_, col) => t.set_selected_cell(row, col, cx),
            TableSelection::None | TableSelection::Row(_) | TableSelection::Column(_) => {
                t.set_selected_row(row, cx)
            }
        });
    }

    /// The table row of the grid's row or cell selection.
    fn grid_row_selected(&self, cx: &App) -> Option<usize> {
        match self.table.read(cx).selection() {
            TableSelection::Row(r) | TableSelection::Cell(r, _) => Some(r),
            TableSelection::None | TableSelection::Column(_) => None,
        }
    }

    /// The tab's column view of the shown result, while it fits that result.
    fn column_view<'a>(&self, cx: &'a App) -> Option<&'a ColumnView> {
        let stmt = self.table.read(cx).delegate().stmt;
        self.model.read(cx).column_view(stmt)
    }

    /// The kit's selection, which counts visible columns, in full column indexes.
    fn selection(&self, cx: &App) -> TableSelection {
        let sel = self.table.read(cx).selection();
        self.column_view(cx).map_or(sel, |v| v.full_selection(sel))
    }

    /// The grid's range, while one is grown past the kit's selection.
    fn range<'a>(&self, cx: &'a App) -> Option<&'a GridSelection> {
        self.table.read(cx).delegate().range.as_ref()
    }

    /// How many rows the grid's range covers; 1 with no range.
    pub fn selected_rows(&self, cx: &App) -> usize {
        self.range(cx).map_or(1, GridSelection::row_count)
    }

    /// Moves the range's moving corner by `step`, growing it from the kit's cell or row
    /// the first time; the far corner stays where the range began.
    fn extend(&mut self, step: Extend, cx: &mut Context<Self>) {
        let table = self.table.read(cx);
        let (rows, cols) = (
            table.delegate().rows_count(cx),
            table.delegate().columns_count(cx),
        );
        let base = match table.selection() {
            TableSelection::Cell(r, c) => (r, c),
            TableSelection::Row(r) => (r, 0),
            TableSelection::None | TableSelection::Column(_) => return,
        };
        if rows == 0 || cols < 2 {
            return;
        }
        let page = table.visible_range().rows().len().max(1);
        let mut range = table
            .delegate()
            .range
            .clone()
            .unwrap_or_else(|| GridSelection::new(base, base));
        let (row, col) = range.focus();
        let (last_row, last_col) = (rows - 1, cols - 1);
        // A range begun on the gutter stays there until a key moves it right.
        let first_col = col.min(1);
        let next = match step {
            Extend::Up => (row.saturating_sub(1), col),
            Extend::Down => ((row + 1).min(last_row), col),
            Extend::Left => (row, col.saturating_sub(1).max(first_col)),
            Extend::Right => (row, (col + 1).min(last_col)),
            Extend::PageUp => (row.saturating_sub(page), col),
            Extend::PageDown => ((row + page).min(last_row), col),
            Extend::Home => (0, col),
            Extend::End => (last_row, col),
        };
        range.set_focus(next);
        if let Some(store) = table.delegate().store(cx) {
            range.limit_to(store.searched());
        }
        self.table.update(cx, |t, cx| {
            t.delegate_mut().range = Some(range);
            if t.selection() != TableSelection::Cell(next.0, next.1) {
                t.set_selected_cell(next.0, next.1, cx);
            }
            t.scroll_to_row(next.0, cx);
            t.scroll_to_col(next.1, cx);
            cx.notify();
        });
    }

    /// The full column (data + 1) at visible table column `ix`.
    fn full_col(&self, ix: usize, cx: &App) -> usize {
        self.column_view(cx)
            .and_then(|v| v.data_col(ix))
            .map_or(ix, |data| data + 1)
    }

    /// The visible table column of full column `col`; None when it is hidden.
    fn table_col(&self, col: usize, cx: &App) -> Option<usize> {
        match (data_col(col), self.column_view(cx)) {
            (Some(data), Some(view)) => view.table_col(data),
            _ => Some(col),
        }
    }

    /// Records the widths a column drag left, as the kit reports them (visible order, gutter
    /// first), keeping only those that differ from what the delegate gave.
    fn record_widths(&mut self, widths: &[Pixels], cx: &mut Context<Self>) {
        let table = self.table.read(cx);
        let stmt = table.delegate().stmt;
        let changed: Vec<_> = widths
            .iter()
            .enumerate()
            .skip(1)
            .filter(|&(ix, &w)| table.delegate().column(ix, cx).width != w)
            .map(|(ix, &w)| (self.full_col(ix, cx) - 1, w))
            .collect();
        self.model
            .update(cx, |m, cx| m.set_column_widths(stmt, &changed, cx));
    }

    /// The rows the grid shows for result `stmt`: the loaded ones the column filters leave, plus
    /// inserted on the browse result.
    fn record_rows(&self, stmt: usize, cx: &App) -> usize {
        let m = self.model.read(cx);
        let inserted = if stmt == 0 && m.browse_result() {
            m.edits().inserted()
        } else {
            0
        };
        m.results()
            .get(stmt)
            .map_or(0, |r| r.store.shown() as usize + inserted)
    }

    /// The in-cell editor's input.
    pub fn cell_editor(&self) -> &Entity<InputState> {
        &self.cell_editor
    }

    /// (table row, data column) of the open editor; the table row is the result row when
    /// nothing is inserted.
    pub fn editing(&self) -> Option<(u64, usize)> {
        let (row, col) = self.editing?;
        Some((row as u64, data_col(col)?))
    }

    /// Opens the editor on table cell (row, full col) with `cell_edit_text`, selected and
    /// focused; false when the cell cannot be edited or its column is hidden.
    pub fn begin_edit(
        &mut self,
        row: usize,
        col: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(data) = data_col(col).filter(|_| self.table_col(col, cx).is_some()) else {
            return false;
        };
        // Edits are keyed to the browse result, which is always result 0.
        if self.table.read(cx).delegate().stmt != 0 {
            return false;
        }
        let m = self.model.read(cx);
        let Some(text) = m.cell_text_at(m.grid_row(row), data) else {
            return false;
        };
        let column = m.results()[0].store.columns().get(data);
        let name = column.map_or_else(String::new, |c| display_key(c.name()));
        if !self.finish_edit(true, false, window, cx) {
            return false;
        }
        let opened = self.cell_editor.update(cx, |s, cx| {
            s.set_value(text, window, cx);
            s.focus(window, cx);
            s.select_all(window, cx);
            s.value()
        });
        self.cell_opened = (name, opened);
        self.set_editing(Some((row, col)), cx);
        true
    }

    fn held_notice(&self) -> String {
        let name = &self.cell_opened.0;
        format!(
            "The text typed in \"{name}\" cannot be staged now. Press Escape in the grid to drop it."
        )
    }

    /// Closes the editor, staging its text when `stage`; `right` then selects the next cell.
    /// Changed text that cannot be staged keeps it open with a notice. Returns whether it closed.
    pub fn finish_edit(
        &mut self,
        stage: bool,
        right: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some((row, col)) = self.editing else {
            return true;
        };
        if stage && self.held_cell(cx).is_some() {
            let text = self.held_notice();
            let kind = ui::NoticeKind::Warning;
            ui::notice(window, cx, ui::Notice { text, kind });
            return false;
        }
        // Cleared first, so the selection events below no longer see an open editor.
        self.set_editing(None, cx);
        // What it asks for is done.
        ui::end_notice(self.held_notice(), window, cx);
        if stage && let Some(data) = data_col(col) {
            let text = self.cell_editor.read(cx).value().to_string();
            self.model.update(cx, |m, cx| {
                let at = m.grid_row(row);
                m.stage_text(at, data, &text, cx)
            });
        }
        let table = self.table.clone();
        table.read(cx).focus_handle(cx).focus(window, cx);
        // The next cell to the right is the next visible one.
        if right && let Some(ix) = self.table_col(col, cx) {
            table.update(cx, |t, cx| {
                if ix + 1 < t.delegate().columns_count(cx) {
                    t.set_selected_cell(row, ix + 1, cx);
                }
            });
        }
        true
    }

    /// Marks the selection's rows deleted, every row of a range as one undo step.
    pub fn delete_selected(&mut self, cx: &mut Context<Self>) -> bool {
        if let Some(rows) = self.range(cx).map(GridSelection::rows) {
            return self.model.update(cx, |m, cx| {
                let at: Vec<_> = rows.into_iter().map(|r| m.grid_row(r)).collect();
                m.delete_rows(&at, cx)
            });
        }
        let row = match self.table.read(cx).selection() {
            TableSelection::Row(r) | TableSelection::Cell(r, _) => r,
            TableSelection::None | TableSelection::Column(_) => return false,
        };
        self.model.update(cx, |m, cx| {
            let at = m.grid_row(row);
            m.delete_at(at, cx)
        })
    }

    /// The table (row, col) of a row or cell selection on a loaded or inserted row of the
    /// browse result; a row selection reports its first data column.
    fn strip_cell(&self, cx: &App) -> Option<(usize, usize)> {
        let m = self.model.read(cx);
        if self.table.read(cx).delegate().stmt != 0 || !m.browse_result() {
            return None;
        }
        let (row, col) = match self.selection(cx) {
            TableSelection::Row(r) => (r, 1),
            TableSelection::Cell(r, c) => (r, c),
            TableSelection::None | TableSelection::Column(_) => return None,
        };
        let live = match m.grid_row(row) {
            GridRow::Loaded(r) => r < m.results()[0].store.shown(),
            GridRow::Inserted(ix) => ix < m.edits().inserted(),
        };
        live.then_some((row, col))
    }

    /// `was_fresh_text` of the grid-selected cell when it is staged on a loaded row of the
    /// browse result, or `fresh_text(Gone)` on a deleted row a reload found gone.
    pub fn was_text(&self, cx: &App) -> Option<String> {
        let TableSelection::Cell(row, col) = self.selection(cx) else {
            return None;
        };
        if self.table.read(cx).delegate().stmt != 0 {
            return None;
        }
        let m = self.model.read(cx);
        let (GridRow::Loaded(r), Some(data)) = (m.grid_row(row), data_col(col)) else {
            return None;
        };
        let at = GridRow::Loaded(r);
        // A conflicting delete stages no cell; what the reload found is all there is to say.
        if m.edits().is_deleted(r) && m.row_gone(at) {
            return Some(staged::fresh_text(staged::Fresh::Gone));
        }
        m.edits().cell(r, data)?;
        let original = m.original_at(at, data)?;
        Some(staged::was_fresh_text(original, m.fresh_at(at, data)))
    }

    /// What the edit strip's buttons may do now: row edits on an editable tab with no save
    /// running, history steps only while no editor is open, Revert and Save with edits staged.
    pub fn strip_actions(&self, cx: &App) -> StripActions {
        let m = self.model.read(cx);
        let idle = m.editable() && m.save_state() == SaveState::Idle;
        let at = self
            .strip_cell(cx)
            .filter(|_| idle)
            .map(|(row, _)| m.grid_row(row));
        let open = self.any_editor_open(cx);
        StripActions {
            add: idle,
            duplicate: at.is_some(),
            delete: at.is_some_and(|at| match at {
                GridRow::Loaded(r) => !m.edits().is_deleted(r),
                GridRow::Inserted(_) => true,
            }),
            undo: m.can_undo() && !open,
            redo: m.can_redo() && !open,
            revert: !m.edits().is_empty() && m.save_state() == SaveState::Idle,
            // An open editor's text is staged by the click, so it may be all there is to save.
            save: m.can_save() || (open && m.save_ready()),
        }
    }

    /// Records the editor's place on the pane and in the delegate, which renders it.
    fn set_editing(&mut self, at: Option<(usize, usize)>, cx: &mut Context<Self>) {
        self.editing = at;
        self.note_cell(at.is_some(), cx);
        let input = self.cell_editor.clone();
        self.table.update(cx, |t, cx| {
            t.delegate_mut().editing = at.map(|(r, c)| (r, c, input));
            if at.is_some() {
                t.delegate_mut().range = None;
            }
            cx.notify();
        });
        cx.notify();
    }

    /// Opens the editor on a double-clicked cell, and stages an open one when another cell
    /// or row is selected. The kit escalates a click on the selected cell to its row, so a
    /// selection of the editing row itself leaves the editor open.
    fn follow_edit(&mut self, event: &TableEvent, window: &mut Window, cx: &mut Context<Self>) {
        #[allow(
            clippy::wildcard_enum_match_arm,
            reason = "TableEvent has too many variants to list; the rest share one arm"
        )]
        match *event {
            // The kit's events carry visible columns; the editor counts every column.
            TableEvent::DoubleClickedCell(row, col) => {
                let col = self.full_col(col, cx);
                if !self.begin_edit(row, col, window, cx) {
                    self.refuse_edit(cx);
                }
            }
            TableEvent::SelectCell(row, col)
                if self
                    .editing
                    .is_some_and(|at| at != (row, self.full_col(col, cx))) =>
            {
                self.finish_edit(true, false, window, cx);
            }
            TableEvent::SelectRow(row) if self.editing.is_some_and(|(r, _)| r != row) => {
                self.finish_edit(true, false, window, cx);
            }
            _ => {}
        }
    }

    /// Lets the read-only note ask `sidebar`'s catalog, for connection `conn`, whether the
    /// relation a query reads is a table.
    pub fn set_catalog(&mut self, sidebar: WeakEntity<Sidebar>, conn: String) {
        self.catalog = Some((sidebar, conn));
    }

    /// Follows `editor` so Jump to error lands in it, and re-renders as it is typed in.
    pub fn attach_editor(&mut self, editor: &Entity<EditorState>, cx: &mut Context<Self>) {
        let observe = cx.observe(editor, |_, _, cx| cx.notify());
        self.editor = Some((editor.downgrade(), observe));
    }

    /// The subject's error position in the editor, while the editor still holds its SQL.
    fn jump_offset(&self, cx: &App) -> Option<usize> {
        let editor = self.editor.as_ref()?.0.upgrade()?;
        let results = self.model.read(cx).results();
        let r = &results[body_subject(results, self.selected)?];
        jump_target(&editor.read(cx).value(), r)
    }

    /// Puts the editor's caret on the subject's error and focuses it.
    fn jump_to_error(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (Some(at), Some(editor)) = (
            self.jump_offset(cx),
            self.editor.as_ref().and_then(|(e, _)| e.upgrade()),
        ) else {
            return;
        };
        editor.update(cx, |e, cx| {
            e.set_selected_range(at..at, cx);
            e.focus(window, cx);
        });
    }

    /// After an edit attempt that opened nothing: on a free query result, shows the note that
    /// query results are read-only, offering the table when the SQL reads exactly one.
    fn refuse_edit(&mut self, cx: &mut Context<Self>) {
        let m = self.model.read(cx);
        if m.browse_result() {
            return;
        }
        let stmt = self.table.read(cx).delegate().stmt;
        let source = crate::grid_menu::sql_source(m, stmt);
        let sidebar = self
            .catalog
            .as_ref()
            .and_then(|(s, c)| Some((s.upgrade()?, c.clone())));
        let wait = source
            .as_ref()
            .zip(sidebar)
            .map(|((_, rel), (sidebar, conn))| {
                let schema = rel.schema().to_owned();
                sidebar.update(cx, |s, cx| {
                    s.ensure_loaded(&conn, &[CatalogQuery::Relations { schema }], cx)
                });
                cx.observe(&sidebar, |_, _, cx| cx.notify())
            });
        self.readonly = Some(ReadonlyNote {
            source,
            _catalog: wait,
        });
        cx.notify();
    }

    /// The table the note offers: its source as the catalog names it, when that is a table.
    /// SQLite matches names without regard to case, as the database does.
    fn offer(&self, cx: &App) -> Option<RelationRef> {
        let (engine, rel) = self.readonly.as_ref()?.source.as_ref()?;
        let (sidebar, conn) = self.catalog.as_ref()?;
        let sidebar = sidebar.upgrade()?;
        let tree = sidebar.read(cx).tree();
        let items = tree.relations(conn, rel.schema())?.items();
        let found = items.iter().find(|r| r.name() == rel.name()).or_else(|| {
            (*engine == Engine::Sqlite)
                .then(|| {
                    items
                        .iter()
                        .find(|r| r.name().eq_ignore_ascii_case(rel.name()))
                })
                .flatten()
        })?;
        (found.kind() == RelationKind::Table).then(|| RelationRef::new(rel.schema(), found.name()))
    }

    /// A printable key on a selected data cell opens its editor holding that text, caret at
    /// the end, and keeps the platform from inserting it a second time.
    fn type_to_edit(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        // An open editor and a filter field take their own keys.
        if self.editing.is_some()
            || self.filter_focused(window, cx)
            || !types_into_cell(&event.keystroke)
        {
            return;
        }
        let TableSelection::Cell(row, col) = self.selection(cx) else {
            return;
        };
        let Some(text) = event.keystroke.key_char.clone().filter(|_| col > 0) else {
            return;
        };
        cx.stop_propagation();
        if self.begin_edit(row, col, window, cx) {
            // A single-line set_value leaves the caret after the text, unselected.
            self.cell_editor
                .update(cx, |s, cx| s.set_value(text, window, cx));
        } else {
            self.refuse_edit(cx);
        }
    }

    /// Tab in the cell editor: stages it, then opens the next editable cell to the right in
    /// the same row; with none, the selection just moves right as the editor closes.
    fn commit_right(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some((row, col)) = self.editing else {
            return;
        };
        if !self.finish_edit(true, false, window, cx) {
            return;
        }
        let count = self.table.read(cx).delegate().columns_count(cx);
        // Steps run over visible columns, while the editor opens on full ones. Only the final
        // cell is selected: a passing selection would stage the new editor.
        let Some(ix) = self.table_col(col, cx) else {
            return;
        };
        let opened = (ix + 1..count).find(|&next| {
            let full = self.full_col(next, cx);
            self.begin_edit(row, full, window, cx)
        });
        if let Some(next) = opened.or((ix + 1 < count).then_some(ix + 1)) {
            self.table
                .update(cx, |t, cx| t.set_selected_cell(row, next, cx));
        }
    }

    /// Registers another form over this pane's model, such as the inspector's; dropped
    /// forms fall away on their own.
    pub fn attach_form(&mut self, form: &Entity<RecordForm>, cx: &mut Context<Self>) {
        self.attached.retain(|(f, _)| f.upgrade().is_some());
        // Only an opened or closed field changes the pane (its Undo and Redo buttons), so the
        // form's every row change does not re-render the grid.
        let mut open = form.read(cx).editing().is_some();
        let observe = cx.observe(form, move |_, form, cx| {
            let now = form.read(cx).editing().is_some();
            if now != open {
                open = now;
                cx.notify();
            }
        });
        self.attached.push((form.downgrade(), observe));
    }

    /// Every form over this pane's model: the record view's, then the attached ones.
    fn forms(&self) -> impl Iterator<Item = Entity<RecordForm>> + '_ {
        std::iter::once(self.record.clone())
            .chain(self.attached.iter().filter_map(|(f, _)| f.upgrade()))
    }

    /// Stages the open cell editor and every form's open field: what a save starts with.
    pub fn stage_open_editors(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.finish_edit(true, false, window, cx);
        for form in self.forms().collect::<Vec<_>>() {
            form.update(cx, |f, cx| f.stage_open(window, cx));
        }
    }

    /// As [`Self::stage_open_editors`], but a field whose text cannot be staged stays open;
    /// returns each such field.
    pub fn settle_editors(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<OpenField> {
        let cell = self.held_cell(cx);
        if cell.is_none() {
            self.close_cell(true, window, cx);
        }
        let forms: Vec<_> = self.forms().collect();
        let fields =
            (forms.iter()).filter_map(|form| form.update(cx, |f, cx| f.settle(window, cx)));
        cell.into_iter().chain(fields).collect()
    }

    /// Whether the cell editor or any form's field is open; history steps wait for it.
    fn any_editor_open(&self, cx: &App) -> bool {
        self.editing.is_some() || self.forms().any(|f| f.read(cx).editing().is_some())
    }

    /// Ctrl+S in the pane: stages an open cell or field editor, then saves the staged edits,
    /// or with none staged hands the keys back to Save Query.
    pub fn save_edits(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.stage_open_editors(window, cx);
        if self.model.read(cx).edits().is_empty() {
            window.dispatch_action(Box::new(SaveQuery), cx);
        } else {
            self.model.update(cx, |m, cx| m.save(cx));
        }
    }

    /// The browse filter's input.
    pub fn filter_input(&self) -> &Entity<InputState> {
        &self.filter
    }

    /// Returns the pane to how it stood before any run once the model dropped its results:
    /// the grid view, with the deferred filter back in its input. Focus is left where it is.
    pub fn reset_dropped(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.view = ResultView::Grid;
        self.reset_filter(window, cx);
        cx.notify();
    }

    /// Puts the applied (or deferred) filter back into the filter input, dropping text typed
    /// over it, and the open field's text back to what the model holds for it.
    pub fn reset_filter(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let text = self
            .model
            .read(cx)
            .browse_settings()
            .and_then(|b| b.filter)
            .unwrap_or_default();
        self.filter
            .update(cx, |s, cx| s.set_value(text, window, cx));
        self.reset_field(window, cx);
    }

    // While a load counts, one pending repaint at a time keeps the footer's time moving.
    fn keep_ticking(&mut self, cx: &mut Context<Self>) {
        if !self.model.read(cx).ticking() {
            self.tick = None;
        } else if self.tick.is_none() {
            self.tick = Some(cx.spawn(async move |this, cx| {
                cx.background_executor().timer(TICK).await;
                let _ = this.update(cx, |this, cx| {
                    this.tick = None;
                    cx.notify();
                });
            }));
        }
    }

    /// Empties the filter and re-runs the browse without one.
    fn clear_filter(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.filter.update(cx, |s, cx| s.set_value("", window, cx));
        self.model.update(cx, |m, cx| m.apply_filter("", cx));
    }

    /// Whether the WHERE row shows: on a browse, and on a table waiting for Run.
    fn shows_filter(&self, cx: &App) -> bool {
        let m = self.model.read(cx);
        m.browse().is_some() || m.deferred_target().is_some()
    }

    /// The WHERE row of a browse tab, with the column filters' chip at its end and the refused
    /// filters' error under it.
    fn render_where_bar(&mut self, cx: &mut Context<Self>) -> AnyElement {
        // The bar gives its text room by shortening the chip, whose count sets how much it takes.
        let filters = self.model.read(cx).column_filters().len();
        let level = self.where_bar.level_for(filters as u64);
        let input_width = Rc::new(Cell::new(None));
        let measured = Rc::clone(&input_width);
        let pane = cx.entity().downgrade();
        let dim = theme::dim(cx);
        let theme = cx.theme();
        let (border, accent, muted) = (theme.border, theme.primary, theme.muted_foreground);
        let (mono, mono_size, raised) = (
            theme.mono_font_family.clone(),
            theme.mono_font_size,
            theme.popover,
        );
        let error = self.model.read(cx).filter_error().map(|e| {
            let remedy = self.remove_misfits_button(cx);
            column_filter::refusal_strip("browse-filter-error", e.to_owned(), remedy, cx)
        });
        let row = div()
            .id("browse-filter")
            .test_support()
            .flex()
            .flex_none()
            .items_center()
            .map(|d| {
                if level > 0 {
                    d.gap_1().px_2()
                } else {
                    d.gap_2().px_3()
                }
            })
            .h(px(32.))
            .bg(raised)
            .border_b_1()
            .border_color(border)
            .when(level == 0, |d| {
                d.child(ui::icon(ui::Icons::Funnel, px(14.), dim))
            })
            .child(
                div()
                    .id("browse-filter-where")
                    .aria_label("WHERE")
                    .test_support()
                    .flex_none()
                    .font_family(mono.clone())
                    .text_size(mono_size)
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(accent)
                    .child("WHERE"),
            )
            .child(
                div()
                    .id("browse-filter-input")
                    .test_support()
                    .flex_1()
                    .min_w_0()
                    .on_prepaint(move |bounds, _, _| measured.set(Some(bounds.size.width)))
                    .child(
                        // Borderless, in the grid's mono, so the bar reads as one raised strip.
                        Input::new(&self.filter)
                            .appearance(false)
                            .font_family(mono)
                            .text_size(mono_size),
                    ),
            )
            // Clearing an empty filter does nothing, so the X shows only once there is text.
            .when(!self.filter.read(cx).value().is_empty(), |d| {
                d.child(
                    Button::new("browse-filter-clear")
                        .ghost()
                        .xsmall()
                        .child(ui::icon(ui::Icons::X, px(12.), muted))
                        .tooltip("Clear filter")
                        .on_click(cx.listener(|this, _, window, cx| this.clear_filter(window, cx))),
                )
            })
            .children(self.column_filters_chip(level > 0, cx))
            // The input prepaints first, so what the rest takes is known with the row's width.
            .on_prepaint(move |bounds, _, cx| {
                let Some(input) = input_width.get() else {
                    return;
                };
                let width = bounds.size.width;
                let _ = pane.update(cx, |p, cx| {
                    if p.where_bar.fit(level, width - input + WHERE_ROOM, width) {
                        notify_after_frame(cx.entity().downgrade(), cx);
                    }
                });
            });
        div()
            .flex()
            .flex_col()
            .flex_none()
            .child(row)
            .children(error)
            .into_any_element()
    }

    /// Copies the grid's selection to the clipboard and returns the text, or `None` (leaving
    /// the clipboard alone) when nothing copyable is selected. Inserted rows have no loaded
    /// values, so a selection on one copies nothing.
    pub fn copy_selection(&mut self, cx: &mut Context<Self>) -> Option<String> {
        self.copy_selection_as(&CopyFormat::Tsv, false, cx)
    }

    /// `copy_selection` in `format`, with a header line for TSV and CSV when `headers`.
    fn copy_selection_as(
        &mut self,
        format: &CopyFormat,
        headers: bool,
        cx: &mut Context<Self>,
    ) -> Option<String> {
        let mut placed = None;
        let text = match self.range(cx) {
            Some(_) => {
                let (store, block) = self.selected_block(&mut placed, cx)?;
                copy_block(store, &block, format, headers)
            }
            None => {
                let (store, sel) = self.loaded_store(&mut placed, cx)?;
                copy_as(store, sel, format, headers)?
            }
        };
        cx.write_to_clipboard(ClipboardItem::new_string(text.clone()));
        Some(text)
    }

    /// The shown result's store and the selection on its loaded rows; inserted rows have none. A
    /// column takes in the rows that wait for their place in a sort, on a copy kept in `placed`.
    fn loaded_store<'a>(
        &self,
        placed: &'a mut Option<ResultStore>,
        cx: &'a App,
    ) -> Option<(&'a ResultStore, TableSelection)> {
        let stmt = self.table.read(cx).delegate().stmt;
        let m = self.model.read(cx);
        let inserted = if stmt == 0 { m.edits().inserted() } else { 0 };
        let store = &m.open_result(stmt)?.store;
        let sel = loaded_selection(self.selection(cx), inserted)?;
        if matches!(sel, TableSelection::Column(_)) && store.unplaced() > 0 {
            let copy = placed.insert(store.snapshot());
            copy.place_waiting();
            return Some((copy, sel));
        }
        Some((store, sel))
    }

    /// Copies the selection as INSERTs into its result's single table, each column under the
    /// table column it reads and the rest left out. Postgres names those through the session,
    /// so that copy lands once it answers; a result kept from before a connection switch or
    /// reconnect keeps its own column names. A notice says why nothing was copied.
    pub fn copy_selection_as_insert(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let stmt = self.table.read(cx).delegate().stmt;
        let mark = filter_mark(self.model.read(cx), stmt);
        self.with_insert_columns(
            stmt,
            window,
            cx,
            move |p, engine, table, names, window, cx| {
                // The copy reads the grid's selection, which another shown result does not hold
                // and which names other rows once the filter changed.
                let same = filter_mark(p.model.read(cx), stmt) == mark;
                if same && p.table.read(cx).delegate().stmt == stmt {
                    p.finish_insert_copy(engine, table, names, window, cx);
                }
            },
            insert_copy_failed,
        );
    }

    /// Resolves which table column each of result `stmt`'s columns writes, as Copy as INSERT does:
    /// at once from `named_source_columns` or the epoch rule, else through `model.source_columns`.
    /// After every await, and before calling `then` or `failed`, it re-checks that the run id is
    /// still the one it started with; if not, it drops the request silently, a failed answer
    /// included. A failed answer for the current run calls `failed`.
    fn with_insert_columns(
        &mut self,
        stmt: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
        then: impl FnOnce(
            &mut Self,
            Engine,
            RelationRef,
            Vec<Option<String>>,
            &mut Window,
            &mut Context<Self>,
        ) + 'static,
        failed: impl FnOnce(&str, &mut Window, &mut App) + 'static,
    ) {
        let m = self.model.read(cx);
        let Some((engine, table)) = insert_table(m, stmt) else {
            return;
        };
        let Some(result) = m.open_result(stmt) else {
            return;
        };
        let columns: Arc<[ColumnInfo]> = result.store.columns().into();
        let run = m.run_id();
        // Only the session the result ran on can name its sources: another connection's
        // catalog reads the same OIDs as other tables, so the result's own labels stand.
        let names = named_source_columns(&table, &columns).or_else(|| {
            (result.epoch != m.epoch())
                .then(|| columns.iter().map(|c| Some(c.name().to_owned())).collect())
        });
        if let Some(names) = names {
            then(self, engine, table, names, window, cx);
            return;
        }
        let asked = self
            .model
            .update(cx, |m, cx| m.source_columns(table.clone(), columns, cx));
        let answer = match asked {
            Ok(answer) => answer,
            Err(e) => return failed(&e, window, cx),
        };
        cx.spawn_in(window, async move |this, cx| {
            // The runner drops a request that meets a run in progress, which is also the only
            // time it answers for a replaced run, so the re-check below silences that answer.
            let named =
                (answer.recv().await).unwrap_or_else(|_| Err("wait for the run to finish".into()));
            let _ = this.update_in(cx, |p, window, cx| {
                let m = p.model.read(cx);
                if m.run_id() != run || m.open_result(stmt).is_none() {
                    return;
                }
                match named {
                    Ok(names) => then(p, engine, table, names, window, cx),
                    Err(e) => failed(&e, window, cx),
                }
            });
        })
        .detach();
    }

    /// Copies the selection into `table` with result columns written as `columns` names them;
    /// a selection with no column of the table, or holding a value with no SQL literal, gives a
    /// notice instead.
    fn finish_insert_copy(
        &mut self,
        engine: Engine,
        table: RelationRef,
        columns: Vec<Option<String>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let format = CopyFormat::Insert {
            engine,
            table,
            columns,
        };
        // The checks read the same cells the text does, and a value with no literal refuses
        // the whole copy rather than leave rows out of it.
        let mut placed = None;
        let Some((store, block)) = self.selected_block(&mut placed, cx) else {
            return;
        };
        match insert_refusal(store, &block, &format) {
            Some(reason) => {
                let text = format!("Nothing copied as SQL INSERT: {reason}");
                ui::notice(
                    window,
                    cx,
                    ui::Notice {
                        text,
                        kind: ui::NoticeKind::Warning,
                    },
                );
            }
            None => {
                let text = copy_block(store, &block, &format, false);
                cx.write_to_clipboard(ClipboardItem::new_string(text));
            }
        }
    }

    /// The shown result's store and the loaded cells the grid's range, or else the kit's
    /// selection, covers; `placed` as for `loaded_store`.
    fn selected_block<'a>(
        &self,
        placed: &'a mut Option<ResultStore>,
        cx: &'a App,
    ) -> Option<(&'a ResultStore, CopyBlock)> {
        let Some(range) = self.range(cx) else {
            let (store, sel) = self.loaded_store(placed, cx)?;
            return Some((store, selection_block(store, sel)?));
        };
        let stmt = self.table.read(cx).delegate().stmt;
        let m = self.model.read(cx);
        let inserted = if stmt == 0 { m.edits().inserted() } else { 0 };
        let store = &m.open_result(stmt)?.store;
        Some((
            store,
            range_block(store, range, self.column_view(cx), inserted)?,
        ))
    }

    /// Asks which rows and format, then for a file in the workspace folder, and writes result
    /// `stmt` there in the format the file's extension asks for (`export::export_kind`, else the
    /// picked one); a `.sql` file names its INSERT columns as Copy as INSERT does first. The
    /// loaded rows are written as they are shown; the whole result runs the statement again through
    /// the tab model, whose strip shows progress. A notice says how it went.
    fn export_result(&mut self, stmt: usize, window: &mut Window, cx: &mut Context<Self>) {
        let m = self.model.read(cx);
        let Some(loaded_rows) = m
            .open_result(stmt)
            .filter(|r| !r.store.columns().is_empty())
            // Rows that still wait for their place in a sort are written too.
            .map(|r| r.store.shown() + r.store.unplaced())
        else {
            return;
        };
        let insert = insert_table(m, stmt).is_some_and(|(e, _)| InsertTarget::supports(e));
        let picked = Picked::new(m, stmt);
        let ask = ExportAsk {
            insert,
            initial: ExportFormatKind::Csv,
            loaded_rows,
            filtered: picked.mark.is_some(),
            whole: m.whole_export(stmt),
        };
        let answer = ask_export(ask, window, cx);
        cx.spawn_in(window, async move |this, cx| {
            // Closing the format dialog unanswered exports nothing and says nothing.
            let Ok(choice) = answer.recv().await else {
                return;
            };
            let _ = this.update_in(cx, |p, window, cx| {
                if !picked.holds(p.model.read(cx), choice.whole) {
                    return warn(CHANGED_WHILE_CHOOSING.to_owned(), window, cx);
                }
                if choice.kind != ExportFormatKind::Insert {
                    return p.save_export(picked, choice, None, window, cx);
                }
                // INSERT names its columns before the file is asked for, so a result that maps
                // none says so without a dialog; a run replacing it meanwhile drops it silently.
                p.with_insert_columns(
                    stmt,
                    window,
                    cx,
                    move |p, engine, relation, columns, window, cx| {
                        let target = insert_target(engine, &relation);
                        match InsertTarget::new(engine, relation, columns) {
                            Some(t) => p.save_export(picked, choice, Some(t), window, cx),
                            None => warn(
                                format!(
                                    "Nothing exported: no column of the result comes from {target}"
                                ),
                                window,
                                cx,
                            ),
                        }
                    },
                    |reason, window, cx| warn(format!("Export failed: {reason}"), window, cx),
                );
            });
        })
        .detach();
    }

    /// Asks where to save the `picked` result, suggesting a name for the chosen kind,
    /// then exports the chosen rows in the format the chosen name's extension gives, else that
    /// kind. A name that asks for INSERT uses `insert` when it was resolved already, else
    /// resolves it now.
    fn save_export(
        &mut self,
        picked: Picked,
        choice: ExportChoice,
        insert: Option<InsertTarget>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let ExportChoice {
            kind,
            whole,
            escape_formulas: escape,
        } = choice;
        let m = self.model.read(cx);
        // Naming the columns of an INSERT took a while, so no file is asked for in vain.
        if !picked.holds(m, whole) {
            return warn(CHANGED_WHILE_CHOOSING.to_owned(), window, cx);
        }
        let table = insert_table(m, picked.stmt).map(|(_, t)| t.name().to_owned());
        let name = export_file_name(table.as_deref(), kind);
        let reply = cx.prompt_for_new_path(m.spec().workspace.dir(), Some(&name));
        cx.spawn_in(window, async move |this, cx| {
            // A dialog that fails says so, like a failed write; a cancelled one says nothing.
            let path = match chosen_path(reply.await) {
                Ok(Some(path)) => path,
                Ok(None) => return,
                Err(text) => {
                    let _ = this.update_in(cx, |_, window, cx| warn(text, window, cx));
                    return;
                }
            };
            let _ = this.update_in(cx, |p, window, cx| {
                let format = match ExportFormat::from_kind(export_kind(kind, &path)) {
                    Some(format) => format,
                    None => match insert {
                        Some(target) => ExportFormat::Insert(target),
                        None => return p.export_as_insert(picked, path, whole, window, cx),
                    },
                };
                if whole {
                    p.export_whole(picked, path, format, escape, window, cx);
                } else {
                    p.export_loaded(picked, path, format, escape, window, cx);
                }
            });
        })
        .detach();
    }

    /// Exports the `picked` result to `path` as SQL INSERT into its single table, once its
    /// columns are named. A run or filter that replaced its rows while the dialog was open fails it
    /// as it fails every format, and so does a filter that changes while the columns are named; a
    /// run that starts then drops it silently, as Copy as INSERT does. A result with no table, or
    /// none of its columns, says so.
    fn export_as_insert(
        &mut self,
        picked: Picked,
        path: PathBuf,
        whole: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let stmt = picked.stmt;
        let m = self.model.read(cx);
        if !picked.holds(m, whole) {
            return warn(CHANGED_WHILE_CHOOSING.to_owned(), window, cx);
        }
        let file = file_label(&path);
        if insert_table(m, stmt).is_none() {
            let text = format!(
                "Nothing exported: {file} asks for SQL INSERT, but this result has no single table to insert into"
            );
            return warn(text, window, cx);
        }
        let failed_file = file.clone();
        self.with_insert_columns(
            stmt,
            window,
            cx,
            move |p, engine, table, columns, window, cx| {
                let target = insert_target(engine, &table);
                match InsertTarget::new(engine, table, columns) {
                    Some(t) => {
                        let format = ExportFormat::Insert(t);
                        if whole {
                            p.export_whole(picked, path, format, false, window, cx);
                        } else {
                            p.export_loaded(picked, path, format, false, window, cx);
                        }
                    }
                    None => warn(
                        format!("Nothing exported: no column of the result comes from {target}"),
                        window,
                        cx,
                    ),
                }
            },
            move |reason, window, cx| warn(failed_notice(0, &failed_file, reason), window, cx),
        );
    }

    /// Starts the whole-result export of the `picked` result to `path` as `format`; the
    /// strip then shows its progress and `sync` its notice. A result that can no longer run
    /// again (its session closed, another export started) says so instead.
    fn export_whole(
        &mut self,
        picked: Picked,
        path: PathBuf,
        format: ExportFormat,
        escape_formulas: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let file = file_label(&path);
        let stmt = picked.stmt;
        let m = self.model.read(cx);
        if !picked.holds(m, true) {
            return warn(CHANGED_WHILE_CHOOSING.to_owned(), window, cx);
        }
        let engine = m.whole_export(stmt).map(|w| w.engine);
        let started = engine.is_some_and(|engine| {
            let options = file_options(engine, escape_formulas);
            self.model
                .update(cx, |m, cx| m.start_export(stmt, format, path, options, cx))
        });
        if !started {
            let text = format!(
                "Export failed: the whole result can no longer run again; {file} was not changed"
            );
            warn(text, window, cx);
        }
    }

    /// Writes a snapshot of the `picked` result's shown rows to `path` as `format` off the main
    /// thread, so a large result never stalls the window; a run or filter that replaced the rows
    /// since they were picked fails it.
    fn export_loaded(
        &mut self,
        picked: Picked,
        path: PathBuf,
        format: ExportFormat,
        escape_formulas: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let file = file_label(&path);
        // A parked stream can Fetch all; a cut-short end or rows still arriving leave rows out too.
        let stmt = picked.stmt;
        let m = self.model.read(cx);
        let Some(store) = m
            .open_result(stmt)
            .filter(|_| picked.holds(m, false))
            .map(|r| &r.store)
        else {
            return warn(CHANGED_WHILE_CHOOSING.to_owned(), window, cx);
        };
        let rest = match (m.cap_view(stmt), store.end()) {
            (Some(CapView::Parked { .. }), _) => Rest::Fetchable,
            (_, None | Some(StatementEnd::Truncated(_))) => Rest::Withheld,
            // The footer says that the filters did not search it, so this does too.
            (_, end) if store.is_filtered() && rest_unsearched(end) => Rest::Withheld,
            _ => Rest::None,
        };
        let whole = m.whole_export(stmt).is_some();
        let left_out = store
            .is_filtered()
            .then(|| store.searched() - store.shown());
        let unsearched = store.untested();
        let mut store = store.snapshot();
        let records = m.spec().temp_records();
        let held = open_work::hold(Work::LoadedExport(file.clone()), |_| true, window, cx);
        cx.spawn_in(window, async move |_, cx| {
            let written = cx
                .background_spawn(async move {
                    if store.unplaced() > 0 {
                        store.place_waiting();
                    }
                    export_rows(&store, &format, &path, escape_formulas, records.as_ref())
                })
                .await;
            drop(held);
            let notice = match written {
                Ok(w) => {
                    let done = Done {
                        rows: w.rows,
                        rest,
                        whole,
                        sheet_full: w.sheet_full,
                        cells_cut: w.cells_cut,
                        left_out,
                        unsearched,
                    };
                    let complete =
                        rest == Rest::None && unsearched == 0 && !w.sheet_full && w.cells_cut == 0;
                    ui::Notice {
                        text: export_notice(&done, &file),
                        kind: if complete {
                            ui::NoticeKind::Success
                        } else {
                            ui::NoticeKind::Warning
                        },
                    }
                }
                Err(f) => ui::Notice {
                    text: f.notice(&file),
                    kind: ui::NoticeKind::Warning,
                },
            };
            // Told by the window, since the tab may have closed while the file was written.
            let _ = cx.update(|window, cx| ui::notice(window, cx, notice));
        })
        .detach();
    }

    /// Capture-phase mouse down on the grid: clears the menu target, and on a right-click
    /// opens the grid menu once the cell and header handlers have aimed it.
    fn grid_mouse_down(&mut self, e: &MouseDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        self.menu_target.set(GridTarget::Below);
        if e.button != MouseButton::Right {
            return;
        }
        // The kit's table menus own the bubble phase and build an empty, focus-taking menu a
        // defer later, so ours opens two defers out and takes focus last.
        // A menu opened over an open one restores what the first saved, never the dead menu.
        let open = self.grid_popup.as_ref().filter(|(menu, ..)| {
            let focus = menu.focus_handle(cx);
            focus.is_focused(window) || focus.contains_focused(window, cx)
        });
        let prior = match open {
            Some((_, _, saved, _)) => saved.clone(),
            None => window.focused(cx),
        };
        let at = e.position;
        let weak = cx.entity().downgrade();
        window.defer(cx, move |window, cx| {
            window.defer(cx, move |window, cx| {
                Self::show_grid_menu(weak, at, prior, window, cx);
            });
        });
    }

    /// Ends a menu's pin inside the range: the cursor goes back to the range's moving corner,
    /// unless a click has since moved it or dropped the range.
    fn unpin_menu_cell(&mut self, cx: &mut Context<Self>) {
        self.table.update(cx, |t, cx| {
            let Some(pin) = t.delegate_mut().menu_cell.take() else {
                return;
            };
            let focus = t.delegate().range.as_ref().map(GridSelection::focus);
            if let Some((row, col)) = focus.filter(|_| t.selected_cell() == Some(pin)) {
                t.set_selected_cell(row, col, cx);
            }
        });
    }

    /// Drops the grid menu, handing focus back to where it came from if the menu held it.
    fn close_grid_menu(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some((menu, _, prior, _)) = self.grid_popup.take() else {
            return;
        };
        self.unpin_menu_cell(cx);
        let focus = menu.focus_handle(cx);
        let held = focus.is_focused(window) || focus.contains_focused(window, cx);
        if let Some(prior) = prior.filter(|_| held) {
            window.focus(&prior, cx);
        }
        cx.notify();
    }

    /// Builds the grid menu for the current target outside any pane borrow (the builder
    /// reads the pane) and shows it at `at`, restoring `prior` focus on a plain dismiss.
    fn show_grid_menu(
        weak: WeakEntity<Self>,
        at: Point<Pixels>,
        prior: Option<FocusHandle>,
        window: &mut Window,
        cx: &mut App,
    ) {
        let menu = PopupMenu::build(window, cx, {
            let weak = weak.clone();
            move |menu, window, cx| grid_menu(menu, &weak, window, cx)
        });
        if menu.read(cx).is_empty() {
            return;
        }
        let _ = weak.update(cx, |p, cx| {
            let saved = prior.clone();
            let sub = cx.subscribe_in(
                &menu,
                window,
                move |p, menu, _: &DismissEvent, window, cx| {
                    if p.grid_popup.as_ref().is_some_and(|(m, ..)| m == menu) {
                        p.grid_popup = None;
                        p.unpin_menu_cell(cx);
                    }
                    let lost =
                        window.focused(cx).is_none() || menu.focus_handle(cx).is_focused(window);
                    if let (true, Some(prior)) = (lost, prior.as_ref()) {
                        window.focus(prior, cx);
                    }
                    cx.notify();
                },
            );
            menu.focus_handle(cx).focus(window, cx);
            p.grid_popup = Some((menu, at, saved, sub));
            cx.notify();
        });
    }

    /// Opens the context menu where the right-click landed: selects that cell or column and
    /// returns the target with the menu's sections (`menu_sections`).
    fn open_menu(&mut self, cx: &mut Context<Self>) -> (MenuTarget, Vec<MenuSection>) {
        let grid = self.menu_target.get();
        let target = self.menu_on(grid, cx);
        // The target counts every column; the kit selects by visible ones.
        match grid {
            GridTarget::Cell(row, col) => {
                // The cursor moves to the clicked cell so it alone is outlined; inside the range
                // it is pinned there, keeping the range, until the menu closes.
                if let Some(ix) = self.table_col(col, cx) {
                    let excluded = |r: &GridSelection| {
                        (self.loaded_at(row, cx)).is_some_and(|loaded| r.excludes(row, loaded))
                    };
                    let inside =
                        (self.range(cx)).is_some_and(|r| r.contains(row, ix) && !excluded(r));
                    self.table.update(cx, |t, cx| {
                        let d = t.delegate_mut();
                        if inside {
                            d.menu_cell = Some((row, ix));
                        } else {
                            // Dropped here, not on the select event, so the menu sees no range.
                            d.range = None;
                        }
                        t.set_selected_cell(row, ix, cx);
                    });
                }
            }
            GridTarget::Header(col) => {
                if let Some(ix) = self.table_col(col, cx) {
                    self.table.update(cx, |t, cx| {
                        t.delegate_mut().range = None;
                        t.set_selected_col(ix, cx);
                    });
                }
            }
            GridTarget::Field | GridTarget::Below => {}
        }
        let stmt = self.table.read(cx).delegate().stmt;
        (target, menu_sections(self.model.read(cx), stmt, grid, cx))
    }

    /// Runs menu item `id` on `target`, wherever its row is by now, after staging an open editor;
    /// nothing runs once a re-run, a sort, a filter or a changed inserted-row count has put other
    /// rows under the open menu.
    fn menu_action(
        &mut self,
        id: &str,
        target: MenuTarget,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // The pin goes back to the range's corner, so both have to be where the rows are now.
        self.follow_rows(window, cx);
        self.unpin_menu_cell(cx);
        // A cell whose text cannot be staged stays open; an entry that would drop it asks.
        if self.held_cell(cx).is_none() {
            self.finish_edit(true, false, window, cx);
        }
        let Some(grid) = self.menu_now_on(target, cx) else {
            return;
        };
        if let GridTarget::Header(col) = grid {
            if let Some(data) = data_col(col) {
                self.header_action(id, data, window, cx);
            }
            if id.starts_with("header-menu-") {
                return;
            }
        }
        // A cell filter ANDs onto the applied filter, never onto unapplied WHERE-bar text,
        // and runs through the discard guard.
        if id.starts_with("grid-menu-filter-") {
            let m = self.model.read(cx);
            let stmt = self.table.read(cx).delegate().stmt;
            if let Some(clause) = filter_clause(m, stmt, grid, id) {
                let applied = m
                    .browse()
                    .map(|b| (b.target().engine(), b.browse().filter.clone()));
                if let Some(filter) = applied
                    .and_then(|(engine, applied)| and_filter(engine, applied.as_deref(), &clause))
                {
                    self.model.update(cx, |m, cx| m.apply_filter(&filter, cx));
                }
            }
            return;
        }
        let target = match grid {
            GridTarget::Cell(row, col) => Some((row, col)),
            GridTarget::Header(_) | GridTarget::Field | GridTarget::Below => None,
        };
        let at = target.map(|(row, _)| self.model.read(cx).grid_row(row));
        let col = target.and_then(|(_, col)| data_col(col));
        let model = self.model.clone();
        match id {
            // Deferred past the menu's dismiss, which would focus the grid over the editor.
            "grid-menu-edit" => {
                if let Some((row, col)) = target {
                    cx.defer_in(window, move |this, window, cx| {
                        this.begin_edit(row, col, window, cx);
                    });
                }
            }
            "grid-menu-set-null" => {
                if let (Some(at), Some(col)) = (at, col) {
                    model.update(cx, |m, cx| m.set_value(at, col, EditValue::Null, cx));
                }
            }
            "grid-menu-set-default" => {
                if let (Some(at), Some(col)) = (at, col) {
                    model.update(cx, |m, cx| m.set_value(at, col, EditValue::Default, cx));
                }
            }
            "grid-menu-add-row" => {
                let ix = model.update(cx, |m, cx| m.add_row(cx));
                self.select_inserted(ix, window, cx);
            }
            "grid-menu-duplicate-row" => {
                let ix = at.and_then(|at| model.update(cx, |m, cx| m.duplicate_row(at, cx)));
                self.select_inserted(ix, window, cx);
            }
            // A right-click inside the range kept it, so Delete acts on all of its rows.
            "grid-menu-delete-row" => {
                if self.range(cx).is_some() {
                    self.delete_selected(cx);
                } else if let Some(at) = at {
                    model.update(cx, |m, cx| m.delete_at(at, cx));
                }
            }
            "grid-menu-revert-row" => {
                if let Some(at) = at {
                    model.update(cx, |m, cx| m.revert_row(at, cx));
                }
            }
            // The format copies act on the selection `open_menu` made at the target.
            "grid-menu-copy" => {
                self.copy_selection(cx);
            }
            "grid-menu-copy-headers" => {
                self.copy_selection_as(&CopyFormat::Tsv, true, cx);
            }
            "grid-menu-copy-csv" => {
                self.copy_selection_as(&CopyFormat::Csv, true, cx);
            }
            "grid-menu-copy-json" => {
                self.copy_selection_as(&CopyFormat::Json, false, cx);
            }
            "grid-menu-copy-markdown" => {
                self.copy_selection_as(&CopyFormat::Markdown, false, cx);
            }
            "grid-menu-copy-sql" => self.copy_selection_as_insert(window, cx),
            "grid-menu-export" => {
                let stmt = self.table.read(cx).delegate().stmt;
                self.export_result(stmt, window, cx);
            }
            copy => {
                let kind = match copy {
                    "grid-menu-copy-insert" => CopyKind::Insert,
                    "grid-menu-copy-update" => CopyKind::Update,
                    "grid-menu-copy-delete" => CopyKind::Delete,
                    _ => return,
                };
                if let Some(text) = at.and_then(|at| model.read(cx).copy_query(at, kind)) {
                    cx.write_to_clipboard(ClipboardItem::new_string(text));
                }
            }
        }
    }

    /// Runs header item `id` on data column `data` of the shown result: a browse sorts on the
    /// server through the discard guard, any other result sorts its loaded rows.
    fn header_action(
        &mut self,
        id: &str,
        data: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let stmt = self.table.read(cx).delegate().stmt;
        let m = self.model.read(cx);
        let Some(name) = m
            .results()
            .get(stmt)
            .and_then(|r| r.store.columns().get(data))
            .map(|c| c.name().to_owned())
        else {
            return;
        };
        let browse = stmt == 0 && m.browse_result();
        let sort = match id {
            "header-menu-sort-asc" => Some(Some(false)),
            "header-menu-sort-desc" => Some(Some(true)),
            "header-menu-sort-clear" => Some(None),
            _ => None,
        };
        if let Some(sort) = sort {
            self.model.update(cx, |m, cx| {
                if browse {
                    m.set_sort(sort.map(|d| Sort::new(name, d)), cx);
                } else {
                    m.sort_loaded(stmt, data, sort, cx);
                }
            });
            return;
        }
        match id {
            "header-menu-copy-name" => cx.write_to_clipboard(ClipboardItem::new_string(name)),
            "header-menu-hide" => {
                self.model.update(cx, |m, cx| m.hide_column(stmt, data, cx));
            }
            "header-menu-show-all" => {
                self.model.update(cx, |m, cx| m.show_all_columns(stmt, cx));
            }
            "header-menu-fit" => {
                self.model.update(cx, |m, cx| m.fit_column(stmt, data, cx));
            }
            // Prefilled over the applied filter, not run; deferred past the menu's dismiss,
            // which would focus the grid over the input.
            "header-menu-filter" if browse => {
                let spec = m.spec();
                let Some(engine) = spec
                    .workspace
                    .connection(&spec.connection)
                    .map(|c| c.engine())
                else {
                    return;
                };
                let applied = m.browse().and_then(|b| b.browse().filter.clone());
                let clause = format!("{} = ", quote_ident(engine, &name));
                let Some(text) = and_filter(engine, applied.as_deref(), &clause) else {
                    return;
                };
                // The caret goes after the new clause, in front of a commented filter.
                let caret = if text.starts_with(&clause) {
                    clause.len()
                } else {
                    text.len()
                };
                cx.defer_in(window, move |this, window, cx| {
                    this.filter.update(cx, |s, cx| {
                        s.set_value(text, window, cx);
                        s.focus(window, cx);
                        s.set_selected_range(caret..caret, cx);
                    });
                });
            }
            _ => {}
        }
    }

    /// Selects inserted row `ix`'s first settable cell. `sync` runs first, since its later
    /// run on the new inserted count would otherwise clear this selection.
    fn select_inserted(&mut self, ix: Option<usize>, window: &mut Window, cx: &mut Context<Self>) {
        let Some(ix) = ix else { return };
        self.sync(window, cx);
        let m = self.model.read(cx);
        let columns = m.results().first().map_or(0, |r| r.store.columns().len());
        let col = (0..columns)
            .find(|&c| {
                m.settable(GridRow::Inserted(ix), c).is_some()
                    && self.table_col(c + 1, cx).is_some()
            })
            .unwrap_or(0);
        let col = self.table_col(col + 1, cx).unwrap_or(1);
        self.table
            .update(cx, |t, cx| t.set_selected_cell(ix, col, cx));
    }

    /// Shows result `ix` in the grid until the next run.
    fn select(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.selected = Some(ix);
        self.sync(window, cx);
        cx.emit(ShownChanged);
    }

    /// Closes the results `which`. One that may not close stays and is named in a notice with the
    /// reason; one holding staged edits asks first. `drafts` says that the value panel holds an
    /// unapplied draft, which can only sit on the first result.
    pub fn close_results(
        &mut self,
        which: &[usize],
        drafts: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // What is still being typed belongs to the first result's edits, so the question counts
        // it. A field that will not stage keeps its text and its result.
        let mut typing = false;
        if which.contains(&0) && !drafts && self.model.read(cx).close_refusal(0).is_none() {
            self.stage_open_editors(window, cx);
            typing = self.any_editor_open(cx);
        }
        let mut kept = Vec::new();
        for &ix in which {
            let m = self.model.read(cx);
            let Some(r) = m.open_result(ix) else { continue };
            let draft = (ix == 0 && (drafts || typing)).then_some("unsaved value edits");
            match draft.or_else(|| m.close_refusal(ix)) {
                Some(why) => kept.push(format!("{} ({why})", result_name(ix, r))),
                None => {
                    self.model.update(cx, |m, cx| m.close_result(ix, cx));
                }
            }
        }
        if let Some(kept) = ui::and_list(&kept) {
            let kind = ui::NoticeKind::Info;
            let text = format!("Kept {kept}.");
            ui::notice(window, cx, ui::Notice { text, kind });
        }
    }

    /// Closes every form's field editor unstaged: after rows shift or a new result lands, its
    /// row would address different data.
    fn drop_record_edit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        for form in self.forms().collect::<Vec<_>>() {
            form.update(cx, |f, cx| f.drop_moved(window, cx));
        }
    }

    /// Closes the editor without staging, and says `why` when its text had changed. The dropped input
    /// is no longer rendered, so the grid takes its focus back, or arrows, F2, Delete and Ctrl+S
    /// would reach nothing.
    fn drop_editor(&mut self, why: &str, window: &mut Window, cx: &mut Context<Self>) {
        let editor_focused = self
            .cell_editor
            .read(cx)
            .focus_handle(cx)
            .is_focused(window);
        if self.editing.take().is_none() {
            return;
        }
        if self.cell_editor.read(cx).value() != self.cell_opened.1 {
            say_dropped(&self.cell_opened.0, why, window, cx);
        }
        self.note_cell(false, cx);
        if editor_focused {
            self.table.read(cx).focus_handle(cx).focus(window, cx);
        }
    }

    /// Rebuilds the table's columns only when a different result (or a result's columns)
    /// becomes the displayed one; new rows need just a render, since row counts are read live.
    /// A change in the inserted-row count shifts every loaded row, so it drops the editor and
    /// the selection.
    fn sync(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.follow_rows(window, cx);
        let inserted = self.model.read(cx).edits().inserted();
        if inserted != self.inserted {
            self.drop_record_edit(window, cx);
            self.follow_record_row(self.inserted, inserted, window, cx);
            self.inserted = inserted;
            self.drop_editor(ROWS_CHANGED, window, cx);
            self.table.update(cx, |t, cx| {
                t.delegate_mut().selection = TableSelection::None;
                t.delegate_mut().range = None;
                t.delegate_mut().editing = None;
                t.clear_selection(cx);
            });
        }
        // A fresh run starts at the top: left at the old offset, its first page would read as
        // scrolled to the end and load a second. A commit's re-run keeps its place instead, and
        // marks that offset as already loaded from. Stopping the ease ends motion either way.
        let (fresh, keeps) = self.model.read(cx).fresh_run();
        let restarted = fresh != self.built_fresh && !keeps;
        if fresh != self.built_fresh {
            self.built_fresh = fresh;
            self.wheel.borrow_mut().cancel();
            let Point { x, y } = self.scroll_handle.offset();
            if keeps {
                self.model.update(cx, |m, _| m.set_auto_y(f32::from(y)));
            } else {
                self.scroll_handle.set_offset(Point { x, y: px(0.) });
            }
        }
        let m = self.model.read(cx);
        // A pick belongs to the run it was made in; a new run falls back to `shown`.
        if self.built.is_some_and(|(run, ..)| run != fresh) {
            self.selected = None;
        }
        // A picked result that was closed gives way to the next open one, else the one before it.
        let closed = |ix: &usize| m.results().get(*ix).is_some_and(|r| r.closed);
        if let Some(ix) = self.selected.filter(closed) {
            let open = |ix: &usize| m.open_result(*ix).is_some();
            let right = (ix..m.results().len()).find(open);
            self.selected = right.or_else(|| (0..ix).rev().find(open));
            cx.emit(ShownChanged);
        }
        // The inspector gives way to the record view, so a hidden pane may not stay on it.
        if self.model.read(cx).pane_closed() && self.view != ResultView::Grid {
            self.view = ResultView::Grid;
            cx.notify();
        }
        let m = self.model.read(cx);
        // Rows arriving flips the last field once, which re-sizes columns from the first batch.
        let key = displayed(m.results(), self.selected).map(|ix| {
            let store = &m.results()[ix].store;
            (fresh, ix, store.columns().len(), store.rows() > 0)
        });
        // The menu acts on the run and result it opened over, so either changing closes it.
        let result = |k: Option<(u64, usize, usize, bool)>| k.map(|(run, ix, ..)| (run, ix));
        let switched = result(key) != result(self.built);
        if switched {
            self.close_grid_menu(window, cx);
            self.close_filter_field(window, cx);
            // Results share one scroll offset, so a switched-to result has not scrolled: mark
            // the offset it lands on as loaded from.
            let y = f32::from(self.scroll_handle.offset().y);
            self.model.update(cx, |m, _| m.set_auto_y(y));
        }
        if key != self.built {
            self.built = key;
            // The note belongs to the result it was raised on; a run or another result drops it.
            self.readonly = None;
            self.drop_editor(ROWS_CHANGED, window, cx);
            self.drop_record_edit(window, cx);
            let stmt = key.map_or(usize::MAX, |(_, ix, ..)| ix);
            self.table.update(cx, |t, cx| {
                t.delegate_mut().stmt = stmt;
                // The kit keeps its selection across a refresh; a new result starts unselected.
                t.delegate_mut().selection = TableSelection::None;
                t.delegate_mut().range = None;
                t.delegate_mut().editing = None;
                t.clear_selection(cx);
                t.refresh(cx);
            });
        }
        // Editing the SQL can end the browse without a run. Its fields then turn into ones over the
        // loaded rows, so a text typed for the database may not go on in the open one.
        let browses = key.is_some_and(|(_, ix, ..)| self.model.read(cx).asks_database(ix));
        let turned = std::mem::replace(&mut self.built_browses, browses) != browses;
        // A result that fails after its first rows shows its error in the grid's place.
        let drawn = self.draws_grid(cx) && self.table.read(cx).delegate().filter_row(cx);
        if turned || !drawn {
            self.close_filter_field(window, cx);
        }
        // A hidden, shown, fitted or dragged column rebuilds the kit's columns; a changed set of
        // visible columns also moves what each selected index means, so it drops the selection.
        let view = self.column_view(cx).cloned();
        if view != self.built_view {
            let moved = visible_cols(view.as_ref()) != visible_cols(self.built_view.as_ref());
            self.built_view = view;
            if moved {
                let open = self.open_filter_column(cx);
                if open.is_some_and(|col| self.table_col(col + 1, cx).is_none()) {
                    self.close_filter_field(window, cx);
                }
                self.forget_hidden_refusal(cx);
                self.drop_editor("the shown columns changed", window, cx);
            }
            self.table.update(cx, |t, cx| {
                if moved {
                    t.delegate_mut().selection = TableSelection::None;
                    t.delegate_mut().range = None;
                    t.delegate_mut().editing = None;
                    t.clear_selection(cx);
                }
                t.refresh(cx);
            });
        }
        // A local sort reorders the rows under an index-based selection, so it drops it.
        let sort = key.and_then(|(_, ix, ..)| self.model.read(cx).results()[ix].store.local_sort());
        if sort != self.built_sort {
            self.built_sort = sort;
            self.close_grid_menu(window, cx);
            self.drop_editor(ROWS_CHANGED, window, cx);
            self.drop_record_edit(window, cx);
            self.table.update(cx, |t, cx| {
                t.delegate_mut().selection = TableSelection::None;
                t.delegate_mut().range = None;
                t.delegate_mut().editing = None;
                t.clear_selection(cx);
            });
        }
        // Another filter shows other rows: nothing picked among the rows before may act on them,
        // and the grid has not scrolled. A switched-to result starts clean above.
        let mark = key.and_then(|(_, ix, ..)| filter_mark(self.model.read(cx), ix));
        let refiltered = std::mem::replace(&mut self.built_mark, mark) != mark && !switched;
        if refiltered {
            let marked = self.table.read(cx).selection();
            let left_to = self.left_to.take();
            let left_to = left_to.filter(|&(row, col)| marked == TableSelection::Cell(row, col));
            self.close_grid_menu(window, cx);
            self.drop_editor(ROWS_CHANGED, window, cx);
            self.drop_record_edit(window, cx);
            self.table.update(cx, |t, cx| {
                t.delegate_mut().selection = TableSelection::None;
                t.delegate_mut().range = None;
                t.delegate_mut().editing = None;
                t.clear_selection(cx);
            });
            // The text Down applied shows other rows, so its cell is marked again from the top.
            if let Some((_, col)) = left_to {
                self.mark_left(0, col, cx);
            }
            let y = f32::from(self.scroll_handle.offset().y);
            self.model.update(cx, |m, _| m.hold_auto_load(y));
        }
        self.note_rows(cx);
        // The record view follows the displayed result and stays on one of its rows.
        if self.view == ResultView::Record {
            let stmt = key.map_or(0, |(_, ix, ..)| ix);
            let (_, row) = self.record.read(cx).shown();
            let row = if restarted || refiltered { 0 } else { row };
            let rows = self.record_rows(stmt, cx);
            let row = if rows > 0 { row.min(rows - 1) } else { row };
            self.record
                .update(cx, |f, cx| f.show(stmt, row, window, cx));
        }
        self.sync_plan(window, cx);
        // A finished whole-result export says how it went once; taking the end does not notify.
        if let Some(end) = self.model.update(cx, |m, _| m.take_export_end()) {
            let (text, plain) = whole_export_notice(&end);
            let kind = if plain {
                ui::NoticeKind::Success
            } else {
                ui::NoticeKind::Warning
            };
            ui::notice(window, cx, ui::Notice { text, kind });
        }
        if self.view() != ResultView::Grid {
            self.close_grid_menu(window, cx);
        }
        // A hop's mark waits for a later run's statement 0 to stop, then selects a lone row.
        let m = self.model.read(cx);
        let landed = self
            .select_single
            .filter(|&(run, _)| m.run_id() != run && !m.running());
        if let Some((_, row)) = landed {
            let rows = m.results().first().map_or(0, |r| r.store.shown());
            self.select_single = None;
            match row {
                Some(row) if (row as u64) < rows => self.select_row(row, window, cx),
                None if rows == 1 => self.select_row(0, window, cx),
                _ => {}
            }
        }
        self.return_to_field(window, cx);
        self.settle_focus(window, cx);
        cx.notify();
    }

    /// Builds the plan view when the body's result is a pending or planned explain, again when
    /// its output lands, and drops it for any other result.
    fn sync_plan(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let m = self.model.read(cx);
        let results = m.results();
        let subject = body_subject(results, self.selected).and_then(|ix| {
            let r = &results[ix];
            let plan = r.plan.as_ref()?;
            matches!(r.store.end(), None | Some(StatementEnd::Planned)).then_some((ix, plan))
        });
        let Some((ix, plan)) = subject else {
            self.plan = None;
            return;
        };
        let waiting = m.confirm().is_some_and(|p| p.stmt == results[ix].stmt);
        let key = PlanKey {
            run: m.run_id(),
            ix,
            has_output: plan.output.is_some(),
            waiting,
        };
        if self.plan.as_ref().is_some_and(|(k, _)| *k == key) {
            return;
        }
        let plan = plan.clone();
        let view = cx.new(|cx| PlanView::new(&plan, window, cx).waiting(waiting));
        self.plan = Some((key, view));
    }

    /// Keeps the record view on its grid row when the inserted-row count goes from `old` to
    /// `new`, or on table row 0 when that row is gone (an inserted row undone or reverted).
    fn follow_record_row(
        &mut self,
        old: usize,
        new: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (stmt, row) = self.record.read(cx).shown();
        if self.view != ResultView::Record || stmt != 0 || !self.model.read(cx).browse_result() {
            return;
        }
        let row = match staged::grid_row(row, old) {
            GridRow::Inserted(ix) if ix >= new => 0,
            at @ (GridRow::Inserted(_) | GridRow::Loaded(_)) => at.table_row(new),
        };
        self.record
            .update(cx, |f, cx| f.show(stmt, row, window, cx));
    }
}

impl ResultsPane {
    /// Why the grid is empty, over its body: just below a header of height `header` when the
    /// result has columns, else centred, with the button that clears what hides the rows. Read
    /// out as it changes unless the footer `counted` the hidden rows, which says it already.
    fn empty_overlay(
        &self,
        text: String,
        header: Option<Pixels>,
        clears: Option<Clears>,
        counted: bool,
        cx: &Context<Self>,
    ) -> AnyElement {
        let clear = clears.map(|clears| {
            let label = match clears {
                Clears::Browse => "Clear filter",
                Clears::Loaded(_) => "Clear column filters",
            };
            Button::new("result-clear-filter")
                .ghost()
                .xsmall()
                .h(ui::TOOL_HEIGHT)
                .label(label)
                .accessibility_label(label)
                .on_click(cx.listener(move |this, e, window, cx| match clears {
                    Clears::Browse => this.clear_all_filters(e, window, cx),
                    Clears::Loaded(stmt) => this.clear_loaded(stmt, e, window, cx),
                }))
        });
        div()
            .absolute()
            .left_0()
            .right_0()
            .bottom_0()
            .top(header.unwrap_or(px(0.)))
            .flex()
            .flex_col()
            .items_center()
            .gap_2()
            .px_3()
            .when(header.is_some(), |d| d.pt_4())
            .when(header.is_none(), |d| d.justify_center())
            .text_sm()
            .text_color(theme::dim(cx))
            .child(
                message_text(text.clone())
                    .id("result-empty")
                    .map(|d| match counted {
                        true => d.role(Role::Label).aria_value(text.clone()),
                        false => d.role(Role::Status),
                    })
                    .aria_label(text)
                    .test_support(),
            )
            .children(clear)
            .into_any_element()
    }

    /// The session's failure to open in place of the empty grid: what failed, the error, its
    /// fix when known, Allow new target for refused environment secrets, and Retry and Edit
    /// connection, styled as the statement error is.
    fn connect_error_body(
        &self,
        connection: &str,
        f: &ConnectFailure,
        cx: &Context<Self>,
    ) -> AnyElement {
        let (dim, theme) = (theme::dim(cx), cx.theme());
        let (danger, fg) = (theme.danger, theme.foreground);
        let button = |id: &'static str, icon: IconName, text: &'static str| {
            ui::accessibility_id(Button::new(id), id)
                .outline()
                .xsmall()
                .h(ui::TOOL_HEIGHT)
                .icon(icon)
                .label(text)
        };
        div()
            .size_full()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap_2()
            .p_3()
            .overflow_hidden()
            .text_sm()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(ui::icon(ui::Icons::CircleX, px(16.), danger))
                    .child(
                        value_label("connect-error", format!("Can't connect to {connection}"))
                            .text_color(danger)
                            .font_weight(FontWeight::SEMIBOLD),
                    ),
            )
            .child(
                value_label("connect-error-message", f.message.clone())
                    .max_w(px(640.))
                    .text_color(fg),
            )
            .children(f.fix.clone().map(|fix| {
                value_label("connect-error-hint", fix)
                    .max_w(px(640.))
                    .text_color(dim)
            }))
            .child(
                div()
                    .flex()
                    .gap_2()
                    .pt_1()
                    .when(!f.retarget.is_empty(), |el| {
                        let uses = f.retarget.clone();
                        el.child(
                            button(
                                "connect-error-retarget",
                                ui::Icons::ShieldCheck,
                                "Allow new target",
                            )
                            .on_click(
                                cx.listener(move |_, _, _, cx| cx.emit(RetargetEnv(uses.clone()))),
                            ),
                        )
                    })
                    .child(
                        button("connect-error-retry", ui::Icons::RotateCw, "Retry")
                            .on_click(cx.listener(|_, _, _, cx| cx.emit(RetryConnect))),
                    )
                    .child(
                        button("connect-error-edit", ui::Icons::Settings, "Edit connection")
                            .on_click(cx.listener(|_, _, _, cx| cx.emit(EditConnection))),
                    ),
            )
            .into_any_element()
    }

    /// The failed statement's error in place of the grid: heading and code, message,
    /// detail, hint and statement, with Copy and (given a position) Jump to error.
    /// The code is labelled by `engine`, the one the statement ran on.
    fn error_body(&self, v: ErrorView, engine: Option<Engine>, cx: &Context<Self>) -> AnyElement {
        let (dim, theme) = (theme::dim(cx), cx.theme());
        let (danger, fg, border) = (theme.danger, theme.foreground, theme.border);
        let (mono, mono_size) = (theme.mono_font_family.clone(), theme.mono_font_size);
        let label = value_label;
        let code = code_label(engine, &v);
        let line = |id: &'static str, name: &'static str, text: Option<String>| {
            text.map(|t| {
                div()
                    .flex()
                    .gap_2()
                    .child(div().flex_none().text_color(dim).child(name))
                    .child(label(id, t).min_w_0())
            })
        };
        let copy_text = error_copy_text(&v);
        let jump = v.position.map(|_| {
            ui::accessibility_id(Button::new("result-error-jump"), "result-error-jump")
                .ghost()
                .xsmall()
                .h(ui::TOOL_HEIGHT)
                .label("Jump to error")
                .disabled(self.jump_offset(cx).is_none())
                .on_click(cx.listener(|this, _, window, cx| this.jump_to_error(window, cx)))
        });
        div()
            .size_full()
            .flex()
            .flex_col()
            .gap_2()
            .p_3()
            .overflow_hidden()
            .text_sm()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(ui::icon(ui::Icons::CircleX, px(16.), danger))
                    .child(
                        label("result-error", "Query failed".into())
                            .text_color(danger)
                            .font_weight(FontWeight::SEMIBOLD),
                    )
                    .children(code.map(|c| {
                        label("result-error-code", c)
                            .font_family(mono.clone())
                            .text_size(mono_size)
                            .text_color(dim)
                    }))
                    .child(div().flex_1())
                    .child(
                        ui::accessibility_id(Button::new("result-error-copy"), "result-error-copy")
                            .ghost()
                            .xsmall()
                            .h(ui::TOOL_HEIGHT)
                            .icon(ui::Icons::Copy)
                            .label("Copy")
                            .on_click(move |_, _, cx| {
                                cx.write_to_clipboard(ClipboardItem::new_string(copy_text.clone()))
                            }),
                    )
                    .children(jump),
            )
            .child(label("result-error-message", v.message.clone()).text_color(fg))
            .children(line("result-error-detail", "Detail", v.detail.clone()))
            .children(line("result-error-hint", "Hint", v.hint.clone()))
            .child(
                label("result-error-sql", v.sql.clone())
                    .p_2()
                    .border_1()
                    .border_color(border)
                    .rounded_md()
                    .font_family(mono)
                    .text_size(mono_size)
                    .text_color(dim),
            )
            .into_any_element()
    }

    /// The edit strip at the statement list's right end on a browse tab: why editing is
    /// blocked, or Row, Duplicate, Delete, Undo, Redo, the staged count, Revert and Save,
    /// each disabled by `strip_actions` when it does not apply. A table tab on an engine
    /// that cannot edit rows shows only its read-only chip. A higher strip `level` gives up
    /// words for icons with tooltips.
    fn edit_strip(&self, level: usize, cx: &Context<Self>) -> Option<AnyElement> {
        let m = self.model.read(cx);
        let strip = div()
            .id("edit-strip")
            .test_support()
            .flex()
            .flex_none()
            .items_center()
            .gap_1()
            .px_2();
        if let Some(text) = m.not_editable() {
            let tip = SharedString::from(text.to_owned());
            let chip = ui::chip("browse-not-editable", tip.clone(), cx)
                .text_color(theme::dim(cx))
                .tooltip(move |window, cx| theme::tooltip(tip.clone(), window, cx));
            return Some(strip.child(chip).into_any_element());
        }
        m.browse()?;
        if let Some(block) = m.edit_block() {
            let chip =
                ui::chip("browse-not-editable", block.reason(), cx).text_color(theme::dim(cx));
            return Some(strip.child(chip).into_any_element());
        }
        let can = self.strip_actions(cx);
        let (n, state) = (m.edits().len(), m.save_state());
        let (bare, narrow) = (level >= 2, level >= STRIP_LEVELS);
        let revert_model = self.model.clone();
        // Row edits run the grid menu's own actions on the selected row.
        let row_action = |menu: &'static str| {
            cx.listener(move |this, _: &gpui_kit::ClickEvent, window, cx| {
                let grid = this
                    .strip_cell(cx)
                    .map_or(GridTarget::Below, |(r, c)| GridTarget::Cell(r, c));
                let target = this.menu_on(grid, cx);
                this.menu_action(menu, target, window, cx);
            })
        };
        let tool = |id: &'static str, icon, label, on: bool| {
            icon_button(id, icon, label, on, cx).when(narrow, |b| b.w(NARROW_BUTTON))
        };
        // With nothing to save it would be off anyway, so this is not the reason then.
        let save_off = m.save_off().filter(|_| n > 0 || self.any_editor_open(cx));
        let tipped = |id: &'static str, button: Button| {
            let (tip, keys) = match save_off.filter(|_| id == "save-edits") {
                Some(why) => (why, None),
                None => strip_tip(id, cx).unwrap_or(("", None)),
            };
            keyed_tip(id, tip, keys, button)
        };
        let add = match bare {
            true => tool("edit-strip-add", ui::Icons::Plus, "Add row", can.add),
            false => Button::new("edit-strip-add")
                .ghost()
                .xsmall()
                .h(ui::TOOL_HEIGHT)
                .icon(ui::Icons::Plus)
                .label("Row")
                .accessibility_label("Add row")
                .disabled(!can.add),
        };
        let revert = match bare {
            true => {
                tool("revert-edits", ui::Icons::RotateCcw, "Revert", can.revert).tooltip("Revert")
            }
            false => Button::new("revert-edits")
                .ghost()
                .xsmall()
                .h(ui::TOOL_HEIGHT)
                .label("Revert")
                .disabled(!can.revert),
        };
        // Like Ctrl+S, an open editor's text is staged before the save starts.
        let save = Button::new("save-edits")
            .primary()
            .xsmall()
            .h(ui::TOOL_HEIGHT)
            .accessibility_label(save_label(state))
            .disabled(!can.save)
            .on_click(cx.listener(|this, _, window, cx| {
                this.stage_open_editors(window, cx);
                this.model.update(cx, |m, cx| m.save(cx));
            }));
        let save = match level {
            0 => {
                // A disabled Save fades its fill, so its keys take the neutral chip colours
                // menus use.
                let style = if can.save {
                    ChoiceStyle::Primary
                } else {
                    ChoiceStyle::Neutral
                };
                let (text, edge) = confirm::chip_colours(style, cx);
                let keys = keys_for(&SaveEdits, cx);
                let save = save
                    .px_2()
                    .icon(ui::Icons::Save)
                    .label(save_label(state))
                    .children(keys.map(|k| ui::key_chip_colored(chip_keys(&k), text, edge, cx)));
                match save_off {
                    Some(_) => tipped("save-edits", save),
                    None => save.into_any_element(),
                }
            }
            1 => {
                let save = save.px_2().icon(ui::Icons::Save).label(save_label(state));
                tipped("save-edits", save)
            }
            _ => {
                let width = if narrow {
                    NARROW_BUTTON
                } else {
                    ui::TOOL_HEIGHT
                };
                // Without a color of its own the glyph takes the button's text color.
                let glyph = Icon::new(ui::Icons::Save).with_size(px(16.));
                tipped("save-edits", save.p_0().w(width).child(glyph))
            }
        };
        let pending = (n > 0).then(|| {
            let (look, text) = (theme::edit_pending(cx), pending_label(n));
            let tip = SharedString::from(text.clone());
            ui::chip_base(cx)
                .id("pending-changes")
                .aria_label(text.clone())
                .test_support()
                .when(narrow, |d| d.px_0p5())
                .bg(look.fill)
                .border_color(look.border)
                .text_color(look.chip_text)
                .when(bare, |d| {
                    d.tooltip(move |window, cx| theme::tooltip(tip.clone(), window, cx))
                })
                .child(if bare { n.to_string() } else { text })
        });
        Some(
            strip
                .when(narrow, |d| d.gap_0().px_0())
                .child(
                    add.tooltip("Add row")
                        .on_click(row_action("grid-menu-add-row")),
                )
                .child(tipped(
                    "edit-strip-duplicate",
                    tool(
                        "edit-strip-duplicate",
                        ui::Icons::CopyPlus,
                        "Duplicate row",
                        can.duplicate,
                    )
                    .on_click(row_action("grid-menu-duplicate-row")),
                ))
                .child(tipped(
                    "edit-strip-delete",
                    tool(
                        "edit-strip-delete",
                        ui::Icons::Trash,
                        "Delete row",
                        can.delete,
                    )
                    .on_click(row_action("grid-menu-delete-row")),
                ))
                .child(self.history_button(false, can.undo, narrow, cx))
                .child(self.history_button(true, can.redo, narrow, cx))
                .children(pending)
                .child(
                    revert.on_click(move |_, _, cx| {
                        revert_model.update(cx, |m, cx| m.revert_edits(cx))
                    }),
                )
                .child(save)
                .into_any_element(),
        )
    }

    /// The ghost `undo-edits` or (`redo`) `redo-edits` icon button with its keys in the
    /// tooltip; disabled unless `enabled` (`strip_actions`, which waits for open editors), when
    /// the tooltip says which field a step waits for.
    fn history_button(
        &self,
        redo: bool,
        enabled: bool,
        narrow: bool,
        cx: &Context<Self>,
    ) -> AnyElement {
        let (id, icon) = if redo {
            ("redo-edits", ui::Icons::Redo2)
        } else {
            ("undo-edits", ui::Icons::Undo2)
        };
        let (tip, keys) = strip_tip(id, cx).unwrap_or(("", None));
        let button = icon_button(id, icon, tip, enabled, cx)
            .when(narrow, |b| b.w(NARROW_BUTTON))
            .on_click(cx.listener(move |this, _, window, cx| {
                this.step_history(redo, window, cx);
            }));
        match self.step_held(redo, cx) {
            Some(held) => keyed_tip(id, held, None, button),
            None => keyed_tip(id, tip, keys, button),
        }
    }

    /// While a whole-result export runs: its row count so far, only an icon with it as tooltip
    /// when `bare`, and a Cancel that leaves the file unchanged.
    fn export_progress(&self, bare: bool, cx: &Context<Self>) -> Option<AnyElement> {
        let rows = self.model.read(cx).exporting()?;
        let text = format!("Exporting: {}", format_rows(rows));
        let (model, dim) = (self.model.clone(), theme::dim(cx));
        let progress = match bare {
            true => footer_glyph("export-progress", ui::Icons::Download, text, dim),
            false => div()
                .id("export-progress")
                .aria_label(text.clone())
                .test_support()
                .text_xs()
                .text_color(dim)
                .child(text)
                .into_any_element(),
        };
        Some(
            div()
                .flex()
                .flex_none()
                .items_center()
                .gap_1()
                .px_2()
                .child(progress)
                .child(
                    Button::new("export-cancel")
                        .ghost()
                        .xsmall()
                        .h(ui::TOOL_HEIGHT)
                        .label("Cancel")
                        .on_click(move |_, _, cx| model.update(cx, |m, _| m.cancel_export())),
                )
                .into_any_element(),
        )
    }

    /// The footer's row text and count piece for result `ix`: the running count with Cancel,
    /// or the total once one ends. None when the result is gone. From the second footer
    /// `level` the words are an icon with them as tooltip; Cancel keeps its label until the last.
    fn count_strip(
        &self,
        ix: usize,
        level: usize,
        cx: &Context<Self>,
    ) -> Option<(String, Option<AnyElement>)> {
        let m = self.model.read(cx);
        let r = m.results().get(ix)?;
        let (elapsed, clock) = match &r.count {
            CountState::Counting { started, .. } => (started.elapsed(), String::new()),
            CountState::Done { at, .. } => (Duration::ZERO, clock_hm(*at)),
            CountState::Idle | CountState::Cancelled { .. } | CountState::Failed(_) => {
                (Duration::ZERO, String::new())
            }
        };
        let mut words = count_footer(&CountFacts {
            loaded: r.store.received(),
            more: m.more_rows(r.stmt) || stopped(r),
            count: &r.count,
            elapsed,
            clock: &clock,
            scalar: m.browses(),
            staged: m.browses() && !m.edits().is_empty(),
        });
        if let Some(kept) = kept_rows(r) {
            words.rows = kept;
        }
        let dim = theme::dim(cx);
        let (compact, last) = (level >= 2, level >= FOOTER_LEVELS);
        let piece = if let Some(text) = words.progress {
            let model = self.model.clone();
            let progress = match compact {
                true => footer_glyph("result-count-progress", ui::Icons::Hash, text, dim),
                false => div()
                    .id("result-count-progress")
                    .aria_label(text.clone())
                    .test_support()
                    .text_color(dim)
                    .child(text)
                    .into_any_element(),
            };
            let id = "result-count-cancel";
            let cancel = footer_text_button(id, ui::Icons::X, "Cancel".to_owned(), last, cx);
            Some(
                div()
                    .flex()
                    .flex_none()
                    .items_center()
                    .gap_1()
                    .child(progress)
                    .child(
                        cancel.on_click(move |_, _, cx| model.update(cx, |m, _| m.cancel_count())),
                    )
                    .into_any_element(),
            )
        } else {
            words.total.map(|t| {
                let color = if words.failed { cx.theme().danger } else { dim };
                if compact {
                    return footer_glyph("result-count-total", ui::Icons::Hash, t, color);
                }
                div()
                    .id("result-count-total")
                    .aria_label(t.clone())
                    .test_support()
                    .text_color(color)
                    .flex_none()
                    .child(t)
                    .into_any_element()
            })
        };
        Some((words.rows, piece))
    }

    /// The strip's Export button over the displayed result; disabled, like the menu's Export,
    /// while it shows no rows.
    fn export_button(&self, narrow: bool, cx: &Context<Self>) -> AnyElement {
        let stmt = self.displayed(cx);
        let rows = stmt
            .and_then(|ix| self.model.read(cx).results().get(ix))
            .is_some_and(|r| r.store.shown() + r.store.unplaced() > 0);
        icon_button("result-export", ui::Icons::Download, "Export", rows, cx)
            .when(narrow, |b| b.w(NARROW_BUTTON))
            .tooltip("Export")
            .on_click(cx.listener(move |this, _, window, cx| {
                if let Some(stmt) = stmt {
                    this.export_result(stmt, window, cx);
                }
            }))
            .into_any_element()
    }

    /// The strip's value panel toggle: it dispatches the shortcut's action, so the two never
    /// disagree, and its keyed tooltip sits on a wrapper because the kit button takes only text.
    fn value_panel_button(&self, narrow: bool, cx: &App) -> AnyElement {
        div()
            .id("result-value-panel-tip")
            .tooltip(|window, cx| {
                let keys = keys_for(&ToggleValuePanel, cx);
                theme::tooltip_keys(VALUE_PANEL_LABEL, keys, window, cx)
            })
            .child(
                icon_button(
                    "result-value-panel",
                    ui::Icons::FileCode,
                    VALUE_PANEL_LABEL,
                    true,
                    cx,
                )
                .when(narrow, |b| b.w(NARROW_BUTTON))
                .toggled(self.value_panel_open)
                .on_click(|_, window, cx| window.dispatch_action(Box::new(ToggleValuePanel), cx)),
            )
            .into_any_element()
    }

    /// Why the record view shows another row than the one selected in the grid, while an open
    /// field keeps it there.
    fn record_held(&self, cx: &App) -> Option<impl IntoElement + use<>> {
        let form = self.record.read(cx);
        (self.grid_row_selected(cx)).filter(|&row| row != form.shown().1)?;
        Some(held_line("record-held", form.held_text(cx)?))
    }

    /// The record view's footer group: its position, then previous and next; None without
    /// a row to show. At the `last` footer level the position is only its numbers.
    fn record_nav(&self, last: bool, cx: &Context<Self>) -> Option<AnyElement> {
        let (stmt, row) = self.record.read(cx).shown();
        let rows = self.record_rows(stmt, cx);
        if row >= rows {
            return None;
        }
        let m = self.model.read(cx);
        let total = m.results().get(stmt).map_or(0, |r| r.store.shown());
        let at = record_at(m, stmt, row);
        let text = record_position(at, total);
        let shown = match (last, at) {
            (true, GridRow::Loaded(row)) => format!("{}/{total}", row + 1),
            (true, GridRow::Inserted(_)) | (false, _) => text.clone(),
        };
        let dim = theme::dim(cx);
        let step = |id: &'static str, icon, label, delta: isize, can: bool| {
            icon_button(id, icon, label, can, cx)
                .when(last, |b| b.w(NARROW_BUTTON))
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.step_record(delta, window, cx);
                    this.record.update(cx, |f, cx| f.take_keys(window, cx));
                }))
        };
        Some(
            div()
                .flex()
                .flex_none()
                .items_center()
                .when(!last, |d| d.gap_1())
                .child(
                    div()
                        .id("record-position")
                        .aria_label(text.clone())
                        .test_support()
                        .font_family(cx.theme().mono_font_family.clone())
                        .text_size(cx.theme().mono_font_size)
                        .text_color(dim)
                        .child(shown),
                )
                .child(step(
                    "record-prev",
                    ui::Icons::ChevronLeft,
                    "Previous row",
                    -1,
                    row > 0,
                ))
                .child(step(
                    "record-next",
                    ui::Icons::ChevronRight,
                    "Next row",
                    1,
                    row + 1 < rows,
                ))
                .into_any_element(),
        )
    }

    /// The footer's view buttons, each accented while on: `column-filters-toggle` over a grid with
    /// a filter row, until the last level needs its room; `inspector-toggle` for the shell's dock
    /// (keys in its tooltip); `row-view-expand` for the record view.
    fn row_view_buttons(&self, last: bool, cx: &Context<Self>) -> AnyElement {
        let (accent, idle) = (cx.theme().primary, theme::affordance(cx));
        let button = |id: &'static str, icon, label, on: bool| {
            ui::tool_button(id, icon, label, if on { accent } else { idle })
                .when(last, |b| b.w(NARROW_BUTTON))
                .toggled(on)
        };
        let expanded = self.view == ResultView::Record;
        // The kit button takes only a text tooltip, so the keyed one sits on a wrapper.
        let toggle = div()
            .id("inspector-toggle-tip")
            .tooltip(|window, cx| {
                let keys = keys_for(&ToggleRowInspector, cx);
                theme::tooltip_keys("Row inspector", keys, window, cx)
            })
            .child(
                button(
                    "inspector-toggle",
                    ui::Icons::PanelRight,
                    "Row inspector",
                    self.inspector_open,
                )
                .on_click(|_, window, cx| window.dispatch_action(Box::new(ToggleRowInspector), cx)),
            );
        let expand = button(
            "row-view-expand",
            ui::Icons::FileText,
            "Expand row",
            expanded,
        )
        .tooltip(if expanded {
            "Back to grid"
        } else {
            "Expand row"
        })
        .on_click(cx.listener(move |this, _, window, cx| {
            let view = if expanded {
                ResultView::Grid
            } else {
                ResultView::Record
            };
            this.set_view(view, window, cx);
        }));
        div()
            .flex()
            .flex_none()
            .items_center()
            .when(!last, |d| d.gap_1())
            .children((!last).then(|| self.filter_row_toggle(cx)).flatten())
            .child(toggle)
            .child(expand)
            .into_any_element()
    }

    /// The read-only note under the strip, with "Open <table> to edit" when the result's SQL
    /// reads one relation and the catalog says it is a table.
    fn readonly_note(&self, cx: &Context<Self>) -> Option<AnyElement> {
        self.readonly.as_ref()?;
        let dim = theme::dim(cx);
        let border = cx.theme().border;
        let open = self.offer(cx).map(|rel| {
            Button::new("readonly-open")
                .ghost()
                .xsmall()
                .h(ui::TOOL_HEIGHT)
                .label(format!("Open {} to edit", rel.name()))
                .on_click(cx.listener(move |_, _, _, cx| cx.emit(OpenTable(rel.clone()))))
        });
        Some(
            div()
                .id("readonly-note")
                .role(Role::Status)
                .aria_label("Query results are read-only.")
                .test_support()
                .flex()
                .flex_none()
                .items_center()
                .gap_2()
                .px_3()
                .py_0p5()
                .border_b_1()
                .border_color(border)
                .text_xs()
                .text_color(dim)
                .child(ui::icon(ui::Icons::Lock, px(12.), dim))
                .child("Query results are read-only.")
                .children(open)
                .into_any_element(),
        )
    }

    /// Why the last save committed nothing, under the strip; styled like the filter's error.
    /// With conflicting rows it offers to save the rest without them, or to reload them.
    fn edit_banner(&self, cx: &Context<Self>) -> Option<AnyElement> {
        let m = self.model.read(cx);
        let text = m.edit_banner()?.to_owned();
        let conflicts = !m.conflicts().is_empty();
        let reload = conflicts && m.browse().is_some_and(|b| b.target().stable_key());
        let (drop_disabled, reload_disabled) = (!m.can_drop_conflicts(), !m.can_reload_conflicts());
        let refusal = m.save_refusal();
        let (drop_model, reload_model) = (self.model.clone(), self.model.clone());
        // Outlined like the reconnect banner's action: a dialog's secondary fill vanishes on the
        // light pane, while the input-colored border reads as a button in both themes.
        let drop = conflicts.then(|| {
            let button = Button::new("edit-banner-drop")
                .outline()
                .xsmall()
                .h(ui::TOOL_HEIGHT)
                .label("Save the rest, drop conflicting rows")
                .disabled(drop_disabled)
                .on_click(move |_, _, cx| {
                    drop_model.update(cx, |m, cx| m.drop_conflicts(cx));
                });
            match refusal {
                Some(why) => keyed_tip("edit-banner-drop", why, None, button),
                None => button.into_any_element(),
            }
        });
        let reload = reload.then(|| {
            Button::new("edit-banner-reload")
                .outline()
                .xsmall()
                .h(ui::TOOL_HEIGHT)
                .label("Reload these rows")
                .disabled(reload_disabled)
                .on_click(move |_, _, cx| {
                    reload_model.update(cx, |m, cx| m.reload_conflicts(cx));
                })
        });
        let theme = cx.theme();
        let (danger, border) = (theme.danger, theme.border);
        Some(
            div()
                .id("edit-banner")
                .aria_label(text.clone())
                .test_support()
                .flex()
                .flex_none()
                .items_center()
                .gap_2()
                .px_3()
                .py_0p5()
                .border_b_1()
                .border_color(border)
                .child(ui::icon(ui::Icons::CircleX, px(12.), danger))
                .child(div().text_xs().text_color(danger).child(text))
                .children(drop)
                .children(reload)
                .into_any_element(),
        )
    }

    /// Committed rows the filter no longer matches, muted above the grid, the edit banner's layout.
    fn kept_band(&self, cx: &Context<Self>) -> Option<AnyElement> {
        let kept = self.model.read(cx).kept_rows();
        if kept.is_empty() {
            return None;
        }
        let (dim, border) = (theme::dim(cx), cx.theme().border);
        let rows = kept
            .iter()
            .take(staged::KEPT_SHOWN)
            .enumerate()
            .map(|(i, k)| {
                div()
                    .id(("kept-row", i))
                    .aria_label(k.label.clone())
                    .test_support()
                    .text_xs()
                    .text_color(dim)
                    .child(k.label.clone())
            });
        let more = staged::kept_more(kept.len()).map(|text| {
            div()
                .id("kept-more")
                .aria_label(text.clone())
                .test_support()
                .text_xs()
                .text_color(dim)
                .child(text)
        });
        Some(
            div()
                .id("kept-rows")
                .test_support()
                .flex()
                .flex_none()
                .gap_2()
                .px_3()
                .py_1()
                .border_b_1()
                .border_color(border)
                .child(
                    div()
                        .pt(px(2.))
                        .child(ui::icon(ui::Icons::Funnel, px(12.), dim)),
                )
                .child(div().flex().flex_col().children(rows).children(more))
                .into_any_element(),
        )
    }
}

impl Render for ResultsPane {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.keep_ticking(cx);
        // The binding lives on the DataTable context inside this root, so the action bubbles here.
        let (dim, fill) = (theme::dim(cx), theme::editor_fill(cx));
        let pending_text = theme::edit_pending(cx).chip_text;
        let theme = cx.theme();
        let (danger, warning, border, accent) =
            (theme.danger, theme.warning, theme.border, theme.primary);
        let (fg, muted, hover) = (
            theme.foreground,
            theme.muted_foreground,
            theme.secondary_hover,
        );
        let (mono, mono_size) = (theme.mono_font_family.clone(), theme.mono_font_size);
        let where_bar = self.shows_filter(cx).then(|| self.render_where_bar(cx));
        // The staged count matters only by its digits, and a save's changing label not at all, so
        // neither one more edit nor a save makes the strip start over.
        let strip_contents = {
            let m = self.model.read(cx);
            let mut h = DefaultHasher::new();
            (
                m.browse().is_some(),
                m.not_editable(),
                m.edit_block().map(|b| b.reason()),
                m.edits().len().checked_ilog10(),
                m.exporting().is_some(),
            )
                .hash(&mut h);
            h.finish()
        };
        let strip_level = self.strip.level_for(strip_contents);
        let strip_narrow = strip_level >= STRIP_LEVELS;
        let (edit_strip, banner) = (self.edit_strip(strip_level, cx), self.edit_banner(cx));
        let field_error = (self.field_error_line(cx)).or_else(|| self.filter_waits_line(cx));
        let kept = self.kept_band(cx);
        let export = self.export_button(strip_narrow, cx);
        let value_panel = self.value_panel_button(strip_narrow, cx);
        let progress = self.export_progress(strip_level >= 2, cx);
        let readonly = self.readonly_note(cx);
        let m = self.model.read(cx);
        let pending =
            (m.browse().is_some() && !m.edits().is_empty()).then(|| pending_label(m.edits().len()));
        let results = m.results();
        let current = displayed(results, self.selected);
        let asking = m.confirm().map(|p| p.stmt);
        let link = cx.theme().link;
        // Key, object and message tabs hold one result that is the tab, so it has no X.
        let closes =
            m.key_view().is_none() && m.object_view().is_none() && m.message_view().is_none();
        let run = m.run_id();
        // Each tab is named by today's one-line summary; it shows only its number and
        // its mark (`result_mark`), and the tooltip carries the summary and the SQL.
        let open = results.iter().enumerate().filter(|(_, r)| !r.closed);
        let tabs = open.map(|(ix, r)| {
            let mark = result_mark(r, asking, m.more_rows(r.stmt));
            // Until its first rows land, a running statement counts its time, not its rows.
            let running = m.awaiting_rows(r.stmt).map(running_label);
            let text = running.clone().unwrap_or_else(|| match &mark {
                ResultMark::Waiting => "waiting for confirmation".to_owned(),
                ResultMark::More(n) => more_label(*n),
                ResultMark::Rows(_)
                | ResultMark::Changed(_)
                | ResultMark::Failed
                | ResultMark::Skipped
                | ResultMark::Stopped(_)
                | ResultMark::Kept(_)
                | ResultMark::FailedLate(_) => summary(r),
            });
            let sql = statement_label(&r.sql, r.engine);
            let tip: SharedString = match sql.is_empty() {
                false => format!("{text}\n{sql}").into(),
                true => text.clone().into(),
            };
            let active = current == Some(ix);
            let figure = |text: String| {
                div()
                    .font_family(mono.clone())
                    .text_size(mono_size)
                    .text_color(dim)
                    .child(text)
            };
            let count = |n: u64, more: bool| figure(row_count(n, more));
            let word = |w: SharedString| div().text_color(dim).child(w);
            // A plan has no rows to count, so its tab carries only a failure or a wait.
            let shows_mark =
                running.is_some() || r.plan.is_none() || !matches!(mark, ResultMark::Rows(_));
            let mark = match mark {
                _ if running.is_some() => word(text.clone().into()).into_any_element(),
                ResultMark::Rows(n) => count(n, false).into_any_element(),
                ResultMark::Changed(text) => word(text.into()).into_any_element(),
                ResultMark::Failed => {
                    ui::icon(ui::Icons::CircleX, px(14.), danger).into_any_element()
                }
                ResultMark::Waiting => word("waiting".into()).into_any_element(),
                ResultMark::Skipped => word("skipped".into()).into_any_element(),
                ResultMark::More(n) | ResultMark::Stopped(Some(n)) => {
                    count(n, true).into_any_element()
                }
                ResultMark::Stopped(None) => word("stopped".into()).into_any_element(),
                ResultMark::Kept(text) => figure(text).into_any_element(),
                ResultMark::FailedLate(text) => div()
                    .flex()
                    .items_center()
                    .gap_1()
                    .child(ui::icon(ui::Icons::CircleX, px(14.), danger))
                    .child(match r.store.columns().is_empty() {
                        true => word(text.into()),
                        false => figure(text),
                    })
                    .into_any_element(),
            };
            let group = SharedString::from(format!("statement-result-{ix}"));
            let close = closes.then(|| {
                ui::tab_close("result-close", ix, "Close result", group.clone(), true, cx)
                    .tooltip(|window, cx| theme::tooltip("Close result", window, cx))
                    .on_click(cx.listener(move |_, _, _, cx| {
                        cx.stop_propagation();
                        cx.emit(CloseResults(vec![ix]));
                    }))
            });
            div()
                .id(("statement-result", ix))
                .group(group)
                .aria_label(text)
                .test_support()
                .relative()
                .flex()
                .flex_none()
                .items_center()
                .gap_2()
                .h_full()
                .pl_3()
                .map(|d| if closes { d.pr_1() } else { d.pr_3() })
                .text_sm()
                .when(active, |d| {
                    d.bg(fill).text_color(fg).font_weight(FontWeight::SEMIBOLD)
                })
                .when(!active, |d| d.text_color(muted).hover(|s| s.bg(hover)))
                .on_click(cx.listener(move |this, _, window, cx| this.select(ix, window, cx)))
                .when(closes, |d| {
                    d.on_mouse_down(
                        MouseButton::Right,
                        cx.listener(move |this, _, _, _| this.tab_menu_target = Some((run, ix))),
                    )
                    // A middle click closes as the X does, without showing the result.
                    .on_aux_click(cx.listener(
                        move |_, e: &ClickEvent, _, cx| {
                            if e.is_middle_click() {
                                cx.stop_propagation();
                                cx.emit(CloseResults(vec![ix]));
                            }
                        },
                    ))
                })
                .tooltip(move |window, cx| theme::tooltip(tip.clone(), window, cx))
                .child(result_name(ix, r))
                .children(shows_mark.then_some(mark))
                .children(close)
                .when(active, |d| {
                    d.child(
                        div()
                            .absolute()
                            .left_0()
                            .right_0()
                            .bottom_0()
                            .h(px(2.))
                            .bg(accent),
                    )
                })
        });
        // The footer follows the grid; with no grid result it names the last statement, so
        // a failed or write-only run still shows its error or count.
        let body = result_body(results, self.selected);
        let failed = body == ResultBody::Failed;
        let status = match &body {
            ResultBody::Dml(text) => Some(("result-dml", text.clone())),
            ResultBody::Skipped => Some(("result-skipped", "Skipped".to_owned())),
            ResultBody::Stopped(text) => Some(("result-stopped", text.clone())),
            ResultBody::Grid | ResultBody::Failed => None,
        };
        // The empty text never covers rows the user is inserting into an empty table.
        let filter = m.browse().and_then(|b| b.browse().filter.clone());
        // A deferred browse is idle until Run, so it says so rather than staying quiet.
        let waits = m.deferred_target().is_some();
        let busy = m.running() || (m.browses() && !waits);
        let run_keys = keys_for(&RunStatement, cx);
        let unloaded = match (waits, m.filter_error()) {
            (false, _) => Unloaded::No,
            (true, None) => Unloaded::Waiting,
            (true, Some(_)) => Unloaded::Refused,
        };
        let column_filters = m.column_filters().len();
        let empty = empty_text(
            results,
            self.selected,
            busy,
            unloaded,
            filter.as_deref(),
            column_filters,
            run_keys.as_deref(),
        )
        .filter(|_| body == ResultBody::Grid && m.edits().inserted() == 0);
        let grid_row = settings::active_metrics(cx).grid_row;
        let field_row = self.table.read(cx).delegate().filter_row(cx);
        let header_height = grid_row * if field_row { 2. } else { 1. };
        let plan_shown = self.plan.as_ref().map(|(_, v)| v.clone());
        let header_shown = body_subject(results, self.selected)
            .is_some_and(|ix| !results[ix].store.columns().is_empty());
        // Loaded rows that are all hidden come back by clearing what hides them, not the browse.
        let hidden = current.filter(|&ix| none_match(&results[ix].store));
        let clears = match hidden {
            Some(ix) => Some(Clears::Loaded(ix)),
            None if m.any_open()
                && (column_filters > 0 || filter.is_some_and(|f| !f.is_empty())) =>
            {
                Some(Clears::Browse)
            }
            None => None,
        };
        let counted = hidden.is_some();
        // A timeout names the connection's configured limit, read as it stands now.
        let spec = m.spec();
        let timeout = spec
            .workspace
            .connection(&spec.connection)
            .and_then(|c| c.statement_timeout());
        let error = body_subject(results, self.selected)
            .filter(|_| failed)
            .and_then(|ix| Some((error_view_timed(&results[ix], timeout)?, results[ix].engine)));
        if body_subject(results, self.selected).is_none() {
            self.footer.level_for(0);
        }
        let pane = cx.entity().downgrade();
        let strip_pane = pane.clone();
        let strip_width = Rc::new(Cell::new(None));
        let strip_measured = Rc::clone(&strip_width);
        let footer = body_subject(results, self.selected).map(|ix| {
            let r = &results[ix];
            let cap = m.cap_view(r.stmt);
            let expired = match cap {
                Some(CapView::Ended { expired: Some(by) }) => Some(by),
                _ => None,
            };
            // An expired browse continues in place, so its footer offers that instead of a note.
            let continuing = (ix == 0)
                .then(|| m.continuation())
                .flatten()
                .and(m.run_limits().max_rows);
            // A memory end names its cause and says how it loads more, which turns on whether
            // the shared ledger has room again; a browse with room simply loads on, unnamed. An
            // auto-load end names its limit too, but keeps the usual remedies.
            let memory = matches!(expired, Some(Expiry::Memory));
            let room = !m.ledger().is_full();
            let stop = match () {
                _ if continuing.is_some() => MemoryStop::Browse,
                _ if m.ran_script() => MemoryStop::Script,
                _ => MemoryStop::Query,
            };
            let named = expired.filter(|by| {
                matches!(by, Expiry::AutoLoad(_))
                    || (matches!(by, Expiry::Memory) && !(room && stop == MemoryStop::Browse))
            });
            let named_tip = |by: Expiry| match matches!(by, Expiry::Memory) {
                true => memory_tip(stop, room),
                false => expiry_tip(by),
            };
            let stage = m.stop_stage(r.stmt);
            // Each note is its full text, colour, remedy and the shorter words it collapses to.
            let note = match r.store.end() {
                // Rows that did not stay outrank any offer to load more of them.
                _ if let Aftermath::Failed(message) = &r.after => Some((
                    format!("failed afterwards: {message}"),
                    danger,
                    None,
                    Some("failed afterwards".to_owned()),
                )),
                _ if let Some(stage) = stage => {
                    let (text, short) = stop_stage_note(stage);
                    let color = match stage {
                        StopStage::Waiting | StopStage::Discarding => dim,
                        StopStage::Overdue { .. } => warning,
                    };
                    Some((text, color, None, Some(short)))
                }
                _ if r.after == Aftermath::Held => Some((
                    format!("stopped: {HELD_WRITE}"),
                    warning,
                    None,
                    Some(stopped_text(&r.after).to_owned()),
                )),
                _ if let Some((text, short)) = dropped_note(r) => {
                    Some((text, warning, None, Some(short)))
                }
                _ if continuing.is_some() && named.is_none() => Some((
                    MORE_ROWS_RELEASED.to_owned(),
                    dim,
                    None,
                    Some(MORE_ROWS.to_owned()),
                )),
                _ if named.is_some() => named.map(|by| {
                    (
                        expiry_note(by),
                        warning,
                        named_tip(by),
                        Some(expiry_note_short(by)),
                    )
                }),
                Some(StatementEnd::Truncated(_)) if expired.is_some() => expired.map(|by| {
                    let color = if expiry_warns(by) { warning } else { dim };
                    (
                        expiry_note(by),
                        color,
                        expiry_tip(by),
                        Some(expiry_note_short(by)),
                    )
                }),
                Some(StatementEnd::Truncated(o)) => Some((
                    format!("truncated at {}", format_rows(o.rows)),
                    warning,
                    None,
                    None,
                )),
                Some(StatementEnd::Complete(o)) => {
                    outcome_note(r.engine, &r.sql, o).map(|n| (n, dim, None, None))
                }
                Some(StatementEnd::Failed(_)) => Some((summary(r), danger, None, None)),
                Some(StatementEnd::Stopped { .. }) => {
                    let (color, whole) = match &r.after {
                        Aftermath::Unsure(whole) => (warning, Some(whole.clone())),
                        Aftermath::Plain
                        | Aftermath::NotSaved
                        | Aftermath::Dropped { .. }
                        | Aftermath::Held
                        | Aftermath::Failed(_) => (dim, None),
                    };
                    Some((stopped_text(&r.after).to_owned(), color, whole, None))
                }
                _ => None,
            };
            // A failure, a write or a statement that never ran has no rows to count.
            let counts_rows = !failed && status.is_none() && plan_shown.is_none();
            let (shown_rows, searched) = (r.store.shown(), r.store.searched());
            // Rows can wait for their search after the end, too.
            let waiting = r.store.unsearched() > 0;
            let rest = waiting || rest_unsearched(r.store.end());
            // The record view shows a failed result's rows, so there the filter still counts.
            let shows_rows =
                counts_rows || (failed && plan_shown.is_none() && self.view == ResultView::Record);
            let matching = (shows_rows && r.store.rows() > 0 && r.store.is_filtered())
                .then(|| match_text(shown_rows, searched, rest));
            let sorting_in = m.sorting_in(ix).filter(|_| shows_rows);
            // The footer's level holds while its shape does; a new shape measures from the top.
            let mut h = DefaultHasher::new();
            (
                ix,
                r.stmt,
                std::mem::discriminant(&r.count),
                r.store.local_sort(),
            )
                .hash(&mut h);
            // What all results hold changes with every batch of any tab, so it is no part of the
            // shape.
            let pause_kind = m.auto_load_paused(ix).map(|p| match p {
                AutoPause::Total { cap, .. } => AutoPause::Total { held: 0, cap },
                AutoPause::Rows(_)
                | AutoPause::Memory
                | AutoPause::LocalSort
                | AutoPause::LocalFilter => p,
            });
            format!("{pause_kind:?}{cap:?}").hash(&mut h);
            m.ledger().is_full().hash(&mut h);
            r.after.hash(&mut h);
            stage.hash(&mut h);
            // The counts matter only by their digits, or every batch would start the level over.
            matching
                .is_some()
                .then(|| {
                    let digits = (shown_rows.checked_ilog10(), searched.checked_ilog10());
                    let filters = r.store.column_filters().count();
                    (digits, filters, rest)
                })
                .hash(&mut h);
            sorting_in.map(u64::checked_ilog10).hash(&mut h);
            note.as_ref().map(|(text, ..)| text).hash(&mut h);
            (
                self.view == ResultView::Record,
                plan_shown.is_some(),
                self.offers_filter_row(cx),
            )
                .hash(&mut h);
            let level = self.footer.level_for(h.finish());
            let (compact, last) = (level >= 2, level >= FOOTER_LEVELS);
            // A pause for the reason the end already names would repeat the note, so only the
            // note shows: a total pause after a memory end, or an own pause after its auto-load end.
            let pause = m.auto_load_paused(ix).filter(|p| {
                !matches!(
                    (expired, p),
                    (Some(Expiry::Memory), AutoPause::Total { .. })
                        | (
                            Some(Expiry::AutoLoad(OwnLimit::Rows(_))),
                            AutoPause::Rows(_)
                        )
                        | (Some(Expiry::AutoLoad(OwnLimit::Memory)), AutoPause::Memory)
                )
            });
            // Only the total cap is the user's own setting to raise; the other pauses are not.
            let raise_total = ((memory && !room) || matches!(pause, Some(AutoPause::Total { .. })))
                .then(|| {
                    footer_text_button(
                        "auto-pause-raise-limit",
                        ui::Icons::Settings,
                        "Raise limit".to_owned(),
                        last,
                        cx,
                    )
                    .on_click(|_, window, cx| {
                        window.dispatch_action(Box::new(OpenResultsSettings), cx)
                    })
                });
            let auto_paused = pause.map(|p| {
                let text = auto_pause_text(p);
                // The total pause keeps a compact text one level longer than the others.
                let short = match level {
                    0 => None,
                    1 => Some(auto_pause_short(p)),
                    _ => auto_pause_compact(p).filter(|_| !last),
                };
                if compact && short.is_none() {
                    return footer_glyph("auto-load-paused", ui::Icons::CircleStop, text, dim);
                }
                // Shortened, the note keeps its whole sentence as label and tooltip.
                let tip = text.clone();
                div()
                    .id("auto-load-paused")
                    .role(Role::Label)
                    .accessibility_id("auto-load-paused")
                    .aria_value(text.clone())
                    .aria_label(text.clone())
                    .test_support()
                    .flex_none()
                    .text_color(dim)
                    .when(short.is_some(), |d| {
                        d.tooltip(move |window, cx| theme::tooltip(tip.clone(), window, cx))
                    })
                    .child(short.unwrap_or(text))
                    .into_any_element()
            });
            let read_only = (m.read_only() == Some(true)).then(|| {
                // The label keeps the safety word readable when only the lock shows.
                let lock = div()
                    .id("footer-read-only")
                    .aria_label("read-only")
                    .test_support()
                    .flex()
                    .flex_none()
                    .items_center()
                    .gap_1()
                    .text_color(dim)
                    .child(ui::icon(ui::Icons::Lock, px(12.), dim));
                match compact {
                    true => lock.tooltip(|window, cx| theme::tooltip("read-only", window, cx)),
                    false => lock.child("read-only"),
                }
            });
            // At the cap Fetch next and Fetch all continue the stream; a park that expired
            // offers the next row limit for a later run.
            let at_cap = match cap {
                Some(CapView::Parked { .. }) => Some(false),
                Some(CapView::Fetching) => Some(true),
                _ => None,
            };
            let running = m.awaiting_rows(r.stmt).map(running_label);
            let (counted_rows, count) = self.count_strip(ix, level, cx).unwrap_or_default();
            let rows = running.clone().unwrap_or(counted_rows);
            let model = self.model.clone();
            // A first-rows pause fills on to the cap, so Fetch next names the rows left to it.
            let fill = (m.paused() == Some(r.stmt) && stage.is_none()).then(|| {
                let (label, short) = match m.run_limits().max_rows {
                    Some(limit) => {
                        let left = limit.saturating_sub(r.store.rows());
                        (fetch_next_label(left), fetch_next_short(left))
                    }
                    None => ("Fetch all".to_owned(), "All".to_owned()),
                };
                let model = model.clone();
                let filling = m.filling();
                fetch_button(
                    "fetch-next",
                    ui::Icons::ArrowDown,
                    label,
                    short,
                    link,
                    filling,
                    level,
                )
                .on_click(move |_, _, cx| {
                    model.update(cx, |m, cx| {
                        m.fetch_next();
                        cx.notify();
                    })
                })
            });
            let record_shown = self.view() == ResultView::Record;
            let fetch = at_cap.map(|fetching| {
                let next = m.run_limits().max_rows.map(|limit| {
                    let model = model.clone();
                    let (label, short) = (fetch_next_label(limit), fetch_next_short(limit));
                    fetch_button(
                        "fetch-next",
                        ui::Icons::ArrowDown,
                        label,
                        short,
                        link,
                        fetching,
                        level,
                    )
                    .on_click(move |_, _, cx| {
                        model.update(cx, |m, cx| {
                            m.fetch_next();
                            cx.notify();
                        })
                    })
                });
                let model = model.clone();
                let all = fetch_button(
                    "fetch-all",
                    ui::Icons::Rows3,
                    fetch_all_label(m.known_total(ix)),
                    "All".to_owned(),
                    link,
                    fetching,
                    level,
                )
                .on_click(move |_, _, cx| {
                    model.update(cx, |m, cx| {
                        m.fetch_all();
                        cx.notify();
                    })
                });
                div()
                    .flex()
                    .flex_none()
                    .items_center()
                    // The last level keeps the pair clear of the icons beside it, except in the
                    // record view, whose own buttons need that room.
                    .map(|d| match (last, record_shown) {
                        (false, _) => d.gap_1(),
                        (true, false) => d.mx(px(4.)),
                        (true, true) => d,
                    })
                    .children(next)
                    .child(all)
            });
            let resume = continuing.map(|limit| {
                let model = model.clone();
                let (label, short) = (fetch_next_label(limit), fetch_next_short(limit));
                fetch_button(
                    "fetch-next",
                    ui::Icons::ArrowDown,
                    label,
                    short,
                    link,
                    false,
                    level,
                )
                .on_click(move |_, _, cx| {
                    model.update(cx, |m, cx| {
                        m.continue_browse(cx);
                    })
                })
            });
            // With room again a stopped query reruns as it was, only when the user clicks.
            let rerun = (memory && room && m.can_rerun()).then(|| {
                let model = model.clone();
                footer_text_button(
                    "memory-run-again",
                    ui::Icons::RotateCw,
                    "Run again".to_owned(),
                    last,
                    cx,
                )
                .on_click(move |_, _, cx| {
                    model.update(cx, |m, cx| {
                        m.rerun(cx);
                    })
                })
            });
            // A single expired query re-runs with the next limit, or the one holding a counted
            // total, which the label then names; a script only raises it.
            let run_again = m.can_run_again();
            let total = m.known_total(ix);
            let raise = expired
                .filter(|_| continuing.is_none() && !memory)
                .and_then(|_| raise_target(m.max_rows()))
                .filter(|_| matches!(r.store.end(), Some(StatementEnd::Truncated(_))))
                .map(|t| {
                    if run_again {
                        let label = match (m.run_again_target(), total) {
                            (Some(limit), Some(all)) if limit >= all => run_again_all_label(all),
                            (limit, _) => run_again_label(limit.unwrap_or(t)),
                        };
                        return footer_text_button(
                            "run-again",
                            ui::Icons::RotateCw,
                            label,
                            last,
                            cx,
                        )
                        .on_click(move |_, _, cx| {
                            model.update(cx, |m, cx| {
                                m.run_again(cx);
                            })
                        });
                    }
                    footer_text_button("raise-limit", ui::Icons::ArrowUp, raise_label(t), last, cx)
                        .on_click(move |_, _, cx| {
                            model.update(cx, |m, cx| {
                                m.set_max_rows(Some(t));
                                cx.notify();
                            })
                        })
                });
            let record_nav = record_shown.then(|| self.record_nav(last, cx)).flatten();
            let local_sort = r.store.local_sort().and_then(|(col, descending)| {
                let name = r.store.columns().get(col)?.name();
                let way = if descending {
                    "descending"
                } else {
                    "ascending"
                };
                let text = format!("Loaded rows sorted by {name} {way}");
                let (arrow, icon) = match descending {
                    true => ("\u{2193}", ui::Icons::ArrowDown),
                    false => ("\u{2191}", ui::Icons::ArrowUp),
                };
                if compact {
                    return Some(footer_glyph("local-sort", icon, text, dim));
                }
                let shown = match level {
                    0 => text.clone(),
                    _ => format!("sorted by {name} {arrow}"),
                };
                Some(
                    div()
                        .id("local-sort")
                        .role(Role::Status)
                        .aria_label(text)
                        .test_support()
                        .flex_none()
                        .text_color(dim)
                        .child(shown)
                        .into_any_element(),
                )
            });
            let sorting_in = sorting_in.map(|waiting| {
                let text = sorting_in_text(waiting);
                if compact {
                    return footer_glyph("sorting-in", ui::Icons::Rows3, text, dim);
                }
                div()
                    .id("sorting-in")
                    .role(Role::Label)
                    .accessibility_id("sorting-in")
                    .aria_value(text.clone())
                    .aria_label(text.clone())
                    .test_support()
                    .flex_none()
                    .whitespace_nowrap()
                    .text_color(dim)
                    .child(text)
                    .into_any_element()
            });
            // A compact footer moves the time and capacity to the row count's tooltip; without a
            // row count to carry them they stay until the last level.
            let off_line = last || (compact && counts_rows);
            let capacity_words = capacity_text(r.store.end());
            let elapsed_words =
                elapsed_text(m, r.stmt, Instant::now()).filter(|_| running.is_none());
            let moved = compact
                .then(|| {
                    let words: Vec<_> = elapsed_words
                        .iter()
                        .chain(&capacity_words)
                        .cloned()
                        .collect();
                    (!words.is_empty()).then(|| SharedString::from(words.join("\n")))
                })
                .flatten();
            // Beside "12 of 1,000 loaded, the rest is not searched" a compact footer has no room
            // for the row count, so it moves to that text's tooltip with the time.
            let row_count_shown = counts_rows && !(compact && matching.is_some());
            let clear_loaded = matching
                .is_some()
                .then(|| self.loaded_filters_chip(ix, compact, cx))
                .flatten();
            let settled = !m.running() && !waiting;
            let matches = matching.map(|text| {
                let words = match level {
                    0 => match_text(shown_rows, searched, false),
                    1 => match_short(shown_rows, searched),
                    _ => match_compact(shown_rows, searched),
                };
                let mut tip = text.clone();
                if compact && counts_rows {
                    for line in [Some(rows.as_str()), moved.as_deref()]
                        .into_iter()
                        .flatten()
                    {
                        tip = format!("{tip}\n{line}");
                    }
                }
                div()
                    .id("column-filter-matches")
                    // A status is read out as it changes, which a stream would do for every batch.
                    .role(if settled { Role::Status } else { Role::Label })
                    .accessibility_id("column-filter-matches")
                    .aria_value(text.clone())
                    .aria_label(text)
                    .test_support()
                    // On a line of its own it wraps under a large font rather than being cut.
                    .map(|d| match last {
                        true => d.min_w_0().flex_initial().flex_wrap(),
                        false => d.flex_none().whitespace_nowrap(),
                    })
                    .flex()
                    .text_color(fg)
                    .tooltip(move |window, cx| theme::tooltip(tip.clone(), window, cx))
                    .child(words)
                    .when(rest, |d| {
                        let rest = div().id("column-filter-rest").test_support();
                        d.child(rest.child(REST_WORDS))
                    })
            });
            // The last level has no room for both between its buttons, and a cut count would hide
            // how little was searched, so there they get a line of their own.
            let (matches, clear_loaded, own_line) = if last {
                (None, None, matches.map(|count| (count, clear_loaded)))
            } else {
                (matches, clear_loaded, None)
            };
            let capacity = capacity_words.filter(|_| !off_line).map(|t| {
                div()
                    .id("footer-capacity")
                    .aria_label(t.clone())
                    .test_support()
                    .flex_none()
                    .font_family(mono.clone())
                    .text_size(mono_size)
                    .text_color(dim)
                    .child(t)
            });
            // The running text already carries the time.
            let elapsed = elapsed_words.filter(|_| !off_line).map(|t| {
                div()
                    .id("footer-elapsed")
                    .aria_label(t.clone())
                    .test_support()
                    .flex_none()
                    .font_family(mono.clone())
                    .text_size(mono_size)
                    .text_color(dim)
                    .child(t)
            });
            // The row keeps its natural width until the last level, so an overflow shows how
            // much room this level needs; at the last level the left-hand group's texts clip
            // instead, while the action and the lock after them stay whole.
            let fits = Rc::new(Cell::new(None));
            let measured = Rc::clone(&fits);
            // The last level tightens its gaps and padding so the icons beside the row count fit.
            let row = div()
                .flex()
                .items_center()
                .h_full()
                .map(|d| match last {
                    false => d.gap_3().px_3().flex_grow(1.).flex_shrink_0(),
                    true => d.gap_0p5().px_1().flex_1().min_w_0(),
                })
                .child(
                    div()
                        .id("footer-left")
                        .test_support()
                        .flex()
                        .items_center()
                        .map(|d| match last {
                            false => d.gap_3().flex_grow(1.).flex_shrink_0(),
                            true => d.gap_0p5().flex_1().min_w_0(),
                        })
                        .child(
                            div()
                                .id("footer-items")
                                .test_support()
                                .flex()
                                .items_center()
                                .map(|d| match last {
                                    false => d.gap_3().flex_none(),
                                    true => d.gap_1().flex_initial().min_w_0().overflow_hidden(),
                                })
                                .when(row_count_shown, |d| {
                                    d.child(
                                        div()
                                            .flex()
                                            .flex_none()
                                            .items_center()
                                            .gap_1()
                                            // The last level needs the icon's room for buttons.
                                            .when(!last, |d| {
                                                d.child(ui::icon(ui::Icons::Rows3, px(12.), dim))
                                            })
                                            .child(
                                                div()
                                                    .id("footer-rows")
                                                    .role(Role::Label)
                                                    .accessibility_id("footer-rows")
                                                    // AT-SPI names a Label by its value, not its label.
                                                    .aria_value(rows.clone())
                                                    .aria_label(rows.clone())
                                                    .test_support()
                                                    .whitespace_nowrap()
                                                    .when_some(moved.clone(), |d, tip| {
                                                        d.tooltip(move |window, cx| {
                                                            theme::tooltip(tip.clone(), window, cx)
                                                        })
                                                    })
                                                    .child(rows),
                                            ),
                                    )
                                })
                                .children(count)
                                .children(local_sort)
                                .children(sorting_in)
                                .children(matches)
                                // At the last level the edit strip's own count has to do.
                                .children(pending.filter(|_| !last).map(|text| {
                                    div()
                                        .id("footer-pending")
                                        .aria_label(text.clone())
                                        .test_support()
                                        .flex_none()
                                        .text_color(pending_text)
                                        .child(text)
                                }))
                                .children(note.map(|(text, color, remedy, short)| {
                                    let short = short.filter(|_| level >= 1);
                                    let cut = last || short.is_some();
                                    let tip = note_tip(&text, remedy.as_deref(), cut);
                                    // Without a row count the note's tooltip carries the time.
                                    let time = moved.filter(|_| last && !counts_rows);
                                    let tip = match (tip, time) {
                                        (Some(tip), Some(time)) => Some(format!("{tip}\n{time}")),
                                        (tip, _) => tip,
                                    };
                                    div()
                                        .id("footer-note")
                                        .role(Role::Label)
                                        .accessibility_id("footer-note")
                                        .aria_value(text.clone())
                                        .aria_label(text.clone())
                                        .test_support()
                                        .min_w_0()
                                        .truncate()
                                        .text_color(color)
                                        .when_some(tip, |d, tip| {
                                            d.tooltip(move |window, cx| {
                                                theme::tooltip(tip.clone(), window, cx)
                                            })
                                        })
                                        .child(short.unwrap_or(text))
                                }))
                                .children(auto_paused),
                        )
                        // Buttons sit outside the clipped group so they stay whole; only text clips.
                        .children(clear_loaded)
                        .children(fill)
                        .children(fetch)
                        .children(resume)
                        .children(raise_total)
                        .children(rerun)
                        .children(raise)
                        .children(read_only),
                )
                .children(record_nav)
                .when(plan_shown.is_none(), |d| {
                    d.child(self.row_view_buttons(last, cx))
                })
                .children(capacity)
                .children(elapsed)
                .on_prepaint(move |bounds, _, _| measured.set(Some(bounds.size.width)));
            let pane = pane.clone();
            div()
                .id("result-footer")
                .test_support()
                .flex()
                .flex_col()
                .flex_none()
                .overflow_hidden()
                .border_t_1()
                .border_color(border)
                .text_xs()
                .children(own_line.map(|(count, clear)| {
                    div()
                        .flex()
                        .flex_none()
                        .items_center()
                        .gap_1()
                        .min_h(px(28.))
                        .px_1()
                        .child(count)
                        .children(clear)
                }))
                .child(div().flex().flex_none().h(px(31.)).child(row))
                // The row prepaints first, so its width is known when the footer's is.
                .on_prepaint(move |bounds, _, cx| {
                    let Some(row) = fits.get() else { return };
                    let _ = pane.update(cx, |p, cx| {
                        if p.footer.fit(level, row, bounds.size.width) {
                            notify_after_frame(cx.entity().downgrade(), cx);
                        }
                    });
                })
        });
        // A session that never opened fills the empty body with why and how to get past it;
        // the line above the results is left for a session lost under them.
        let failure = m
            .connect_failure()
            .filter(|_| !m.any_open() && !busy)
            .cloned();
        let message = m.error().filter(|_| failure.is_none()).map(|e| {
            div()
                .id("result-message")
                .aria_label(e.to_owned())
                .test_support()
                .px_3()
                .py_1()
                .text_sm()
                .text_color(danger)
                .child(e.to_owned())
        });
        div()
            .size_full()
            .flex()
            .flex_col()
            .min_h_0()
            .key_context("ResultsPane")
            // Esc hides the note; capture sees it before the DataTable's own Cancel handler. With
            // the keys in the grid it then drops the text a click on another cell left open, and
            // only the next one clears the selection.
            .capture_action(
                cx.listener(|this, _: &gpui_kit::base::actions::Cancel, window, cx| {
                    if this.readonly.take().is_some() {
                        cx.notify();
                    } else if this.table.read(cx).focus_handle(cx).is_focused(window)
                        && this.held_cell(cx).is_some()
                    {
                        this.finish_edit(false, false, window, cx);
                        cx.stop_propagation();
                    }
                }),
            )
            .on_action(cx.listener(|this, _: &CopyCells, _, cx| {
                this.copy_selection(cx);
            }))
            .on_action(cx.listener(|this, _: &EditCell, window, cx| {
                // Only a single data cell opens; a row, column or gutter selection does not.
                if let TableSelection::Cell(row, col) = this.selection(cx)
                    && col > 0
                    && !this.begin_edit(row, col, window, cx)
                {
                    this.refuse_edit(cx);
                }
            }))
            .on_action(cx.listener(|this, _: &CommitCellEdit, window, cx| {
                this.finish_edit(true, false, window, cx);
            }))
            .on_action(cx.listener(|this, _: &CommitCellEditRight, window, cx| {
                this.commit_right(window, cx);
            }))
            .on_action(cx.listener(|this, _: &CancelCellEdit, window, cx| {
                this.finish_edit(false, false, window, cx);
            }))
            .on_action(cx.listener(|this, _: &DeleteRow, _, cx| {
                this.delete_selected(cx);
            }))
            .on_action(cx.listener(|this, _: &ExtendUp, _, cx| this.extend(Extend::Up, cx)))
            .on_action(cx.listener(|this, _: &ExtendDown, _, cx| this.extend(Extend::Down, cx)))
            .on_action(cx.listener(|this, _: &ExtendLeft, _, cx| this.extend(Extend::Left, cx)))
            .on_action(cx.listener(|this, _: &ExtendRight, _, cx| this.extend(Extend::Right, cx)))
            .on_action(cx.listener(|this, _: &ExtendPageUp, _, cx| this.extend(Extend::PageUp, cx)))
            .on_action(
                cx.listener(|this, _: &ExtendPageDown, _, cx| this.extend(Extend::PageDown, cx)),
            )
            .on_action(cx.listener(|this, _: &ExtendHome, _, cx| this.extend(Extend::Home, cx)))
            .on_action(cx.listener(|this, _: &ExtendEnd, _, cx| this.extend(Extend::End, cx)))
            .on_action(cx.listener(|this, _: &FindInColumn, window, cx| {
                this.find_in_column(window, cx);
            }))
            .on_action(cx.listener(|this, _: &FilterApply, window, cx| {
                this.run_filters(window, cx);
            }))
            .on_action(cx.listener(|this, _: &FilterNext, window, cx| {
                this.step_filter(true, window, cx);
            }))
            .on_action(cx.listener(|this, _: &FilterPrevious, window, cx| {
                this.step_filter(false, window, cx);
            }))
            .on_action(cx.listener(|this, _: &FilterRevert, window, cx| {
                this.revert_filter(window, cx);
            }))
            .on_action(cx.listener(|this, _: &FilterToGrid, window, cx| {
                this.leave_to_grid(window, cx);
            }))
            .on_action(|_: &FilterStay, _, _| {})
            .on_action(cx.listener(|this, _: &SaveEdits, window, cx| {
                this.save_edits(window, cx);
            }))
            // An open cell or field editor's own Ctrl+Z undoes its typing first.
            .on_action(cx.listener(|this, _: &UndoEdit, window, cx| {
                this.step_history(false, window, cx);
            }))
            .on_action(cx.listener(|this, _: &RedoEdit, window, cx| {
                this.step_history(true, window, cx);
            }))
            // Drawn without a size, so it holds the focus but never takes it from a click.
            .child(
                div()
                    .id("results-focus")
                    .role(Role::Group)
                    .aria_label("Results")
                    .test_support()
                    .track_focus(&self.keys),
            )
            .children(message)
            .when(m.any_open(), |d| {
                d.child(
                    div()
                        .id("statement-list")
                        .test_support()
                        .flex()
                        .flex_none()
                        .items_center()
                        .h(px(32.))
                        .border_b_1()
                        .border_color(border)
                        .child(
                            div()
                                .id("statement-tabs")
                                .flex()
                                .flex_1()
                                .min_w_0()
                                .h_full()
                                .overflow_x_scroll()
                                // The tab under a right-click aims the menu after this.
                                .capture_any_mouse_down(
                                    cx.listener(|this, _, _, _| this.tab_menu_target = None),
                                )
                                .children(tabs)
                                .context_menu({
                                    let weak = cx.entity().downgrade();
                                    move |menu, _, cx| result_menu(menu, &weak, cx)
                                }),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_none()
                                .items_center()
                                .when(!strip_narrow, |d| d.gap_1())
                                .children(progress)
                                // A plan has no rows to export, so the button goes with the grid.
                                .when(plan_shown.is_none(), |d| d.child(export))
                                .child(value_panel)
                                .children(edit_strip)
                                .on_prepaint(move |bounds, _, _| {
                                    strip_measured.set(Some(bounds.size.width))
                                }),
                        )
                        // The buttons prepaint first, so their width is known when the row's is.
                        .on_prepaint(move |bounds, _, cx| {
                            let Some(strip) = strip_width.get() else {
                                return;
                            };
                            let _ = strip_pane.update(cx, |p, cx| {
                                if p.strip
                                    .fit(strip_level, strip + TABS_ROOM, bounds.size.width)
                                {
                                    notify_after_frame(cx.entity().downgrade(), cx);
                                }
                            });
                        }),
                )
            })
            .children(banner)
            .children(readonly)
            .children(where_bar)
            .children(field_error)
            .children(kept)
            .map(|d| match (plan_shown.clone(), self.view) {
                (Some(plan), _) => d.child(div().flex_1().min_h_0().child(plan)),
                (None, ResultView::Record | ResultView::Plan) => {
                    d.children(self.record_held(cx)).child(self.record.clone())
                }
                // The context menu belongs to the grid alone, so the form has none.
                (None, ResultView::Grid) => d.child(
                    div()
                        .id("result-grid")
                        .role(Role::Group)
                        .accessibility_id("result-grid")
                        .test_support()
                        .relative()
                        .flex_1()
                        .min_h_0()
                        .on_key_down(cx.listener(Self::type_to_edit))
                        // Capture clears the target and, on a right-click, schedules our menu;
                        // the cell and header handlers aim it before it is built.
                        .capture_any_mouse_down(cx.listener(Self::grid_mouse_down))
                        .map(|d| match (failure, error, status) {
                            (Some(f), ..) => {
                                d.child(self.connect_error_body(&m.spec().connection, &f, cx))
                            }
                            (None, Some((v, engine)), _) => d.child(self.error_body(v, engine, cx)),
                            (None, None, Some((id, text))) => d.child(status_body(id, text)),
                            // Before any run there are no columns, and the table would draw
                            // only its empty header band, so the hint stands alone.
                            (None, None, None) => d
                                .when(m.any_open(), |d| {
                                    self.drawn
                                        .set(self.table.read(cx).delegate().rows_count(cx));
                                    d.child(smooth_scroll::layer(
                                        self.scroll_handle.clone(),
                                        Rc::clone(&self.wheel),
                                    ))
                                    .child(
                                        DataTable::new(&self.table)
                                            .with_size(grid_row)
                                            // One row is the kit's own default, left as it is.
                                            .when(field_row, |t| t.header_row_height(header_height))
                                            .stripe(true)
                                            .bordered(false),
                                    )
                                })
                                .children(empty.map(|text| {
                                    let header = header_shown.then_some(header_height);
                                    self.empty_overlay(text, header, clears, counted, cx)
                                })),
                        })
                        .children(self.grid_popup.as_ref().map(|(menu, at, ..)| {
                            deferred(
                                anchored()
                                    .position(*at)
                                    .snap_to_window_with_margin(px(8.))
                                    .child(menu.clone()),
                            )
                            .with_priority(gpui_kit::base::POPUP_PRIORITY)
                        })),
                ),
            })
            .children(footer)
    }
}

impl EventEmitter<OpenTable> for ResultsPane {}
impl EventEmitter<RetryConnect> for ResultsPane {}
impl EventEmitter<ShownChanged> for ResultsPane {}
impl EventEmitter<CloseResults> for ResultsPane {}
impl EventEmitter<EditConnection> for ResultsPane {}
impl EventEmitter<RetargetEnv> for ResultsPane {}

/// Text whose label, read by tests and assistive tech, is the shown text, as `footer-rows` is.
fn value_label(id: &'static str, text: String) -> impl IntoElement + Styled + use<> {
    ui::accessibility_id(div().id(id), id)
        .role(Role::Label)
        .aria_value(text.clone())
        .aria_label(text.clone())
        .test_support()
        .child(text)
}

/// `text` centred, wrapping where the pane is narrower than it.
fn message_text(text: String) -> Div {
    div().min_w_0().max_w_full().text_center().child(text)
}

/// A centred status line filling the body, labelled by its text.
fn status_body(id: &'static str, text: String) -> impl IntoElement {
    div()
        .id(id)
        .role(Role::Status)
        .aria_label(text.clone())
        .test_support()
        .size_full()
        .flex()
        .items_center()
        .justify_center()
        .px_3()
        .text_sm()
        .child(message_text(text).id("result-message-text").test_support())
}

/// What the button under an empty grid's text takes away.
#[derive(Clone, Copy)]
enum Clears {
    /// Every filter of the browse, the WHERE text included.
    Browse,
    /// The column filters over the loaded rows of this result.
    Loaded(usize),
}

/// What the plan view was built from; any change rebuilds it.
#[derive(Clone, Copy, PartialEq, Eq)]
struct PlanKey {
    run: u64,
    ix: usize,
    has_output: bool,
    /// Its ANALYZE confirmation is still open.
    waiting: bool,
}

/// The filter the shown rows of result `stmt` follow.
pub(crate) fn filter_mark(m: &TabModel, stmt: usize) -> Option<u64> {
    m.results().get(stmt)?.store.filter_mark()
}

/// The result an export was asked for and the filter its rows followed then.
#[derive(Clone, Copy)]
struct Picked {
    stmt: usize,
    run: u64,
    mark: Option<u64>,
}

impl Picked {
    fn new(m: &TabModel, stmt: usize) -> Self {
        Picked {
            stmt,
            run: m.run_id(),
            mark: filter_mark(m, stmt),
        }
    }

    /// Whether `m` still holds that result and, unless the `whole` one runs again, still shows
    /// the rows that were picked.
    fn holds(self, m: &TabModel, whole: bool) -> bool {
        m.run_id() == self.run
            && m.open_result(self.stmt).is_some()
            && (whole || filter_mark(m, self.stmt) == self.mark)
    }
}

/// The glyph a grid menu item leads with, by its id.
fn grid_menu_icon(id: &str) -> gpui_kit::assets::IconName {
    match id {
        "grid-menu-edit" => ui::Icons::Pencil,
        "grid-menu-set-null" => ui::Icons::Ban,
        "grid-menu-set-default" => ui::Icons::RotateCcw,
        "grid-menu-add-row" => ui::Icons::Plus,
        "grid-menu-duplicate-row" => ui::Icons::CopyPlus,
        "grid-menu-delete-row" => ui::Icons::Trash,
        "grid-menu-revert-row" => ui::Icons::Undo2,
        "grid-menu-export" => ui::Icons::Download,
        "header-menu-sort-asc" => ui::Icons::ArrowUp,
        "header-menu-sort-desc" => ui::Icons::ArrowDown,
        "header-menu-sort-clear" => ui::Icons::RotateCcw,
        "header-menu-show-all" => ui::Icons::Eye,
        "header-menu-hide" => ui::Icons::EyeOff,
        "header-menu-fit" => ui::Icons::Columns3,
        "header-menu-filter"
        | "grid-menu-filter-eq"
        | "grid-menu-filter-ne"
        | "grid-menu-filter-null" => ui::Icons::Funnel,
        _ => ui::Icons::Copy,
    }
}

/// The grid's context menu: its sections apart by separators, and within the Edit section the
/// row actions and the row copies each following one.
fn grid_menu(
    menu: PopupMenu,
    weak: &WeakEntity<ResultsPane>,
    window: &mut Window,
    cx: &mut Context<PopupMenu>,
) -> PopupMenu {
    let Ok((target, sections)) = weak.update(cx, |p, cx| p.open_menu(cx)) else {
        return menu;
    };
    // The kit snaps the menu 8 px inside the window but never shortens it, so a long menu
    // scrolls within the window's height instead of running off its bottom.
    let fit = window.bounds().size.height - px(2. * 8.);
    let mut menu = menu.min_w(px(180.)).max_h(fit).scrollable(true);
    for (s, section) in sections.into_iter().enumerate() {
        if s > 0 {
            menu = menu.separator();
        }
        for (i, entry) in section.entries.into_iter().enumerate() {
            let MenuEntry {
                id,
                label,
                enabled,
                keys,
            } = entry;
            let lead = matches!(id, "grid-menu-add-row" | "grid-menu-copy-insert");
            if lead && i > 0 {
                menu = menu.separator();
            }
            // A cell filter shows the clause it would apply, which only the model knows.
            let clause = id
                .starts_with("grid-menu-filter-")
                .then(|| {
                    weak.update(cx, |p, cx| {
                        let stmt = p.table.read(cx).delegate().stmt;
                        filter_clause(p.model.read(cx), stmt, target.grid, id)
                    })
                    .ok()
                    .flatten()
                })
                .flatten();
            let label: SharedString = clause.map_or(label.into(), |c| filter_label(&c).into());
            // Delete acts on every row of a range the right-click landed in.
            let rows = weak.read_with(cx, |p, cx| p.selected_rows(cx)).unwrap_or(1);
            let label = match id {
                "grid-menu-delete-row" if rows > 1 => format!("Delete {rows} rows").into(),
                _ => label,
            };
            let weak = weak.clone();
            let item = ui::menu_item_if(id, Some(grid_menu_icon(id)), label, keys, enabled, cx)
                .on_click(move |_, window, cx| {
                    let _ = weak.update(cx, |p, cx| p.menu_action(id, target, window, cx));
                });
            menu = menu.item(item);
        }
    }
    menu
}

/// The name on result `ix`'s tab.
fn result_name(ix: usize, r: &StatementResult) -> String {
    match r.plan {
        Some(_) => "Plan".to_owned(),
        None => format!("Result {}", ix + 1),
    }
}

/// The menu of the right-clicked result tab. A new run may replace the results while it is open,
/// and then no row closes anything.
fn result_menu(menu: PopupMenu, weak: &WeakEntity<ResultsPane>, cx: &mut App) -> PopupMenu {
    let Some(pane) = weak.upgrade() else {
        return menu;
    };
    let p = pane.read(cx);
    let m = p.model.read(cx);
    let target = p.tab_menu_target.filter(|&(run, _)| run == m.run_id());
    let Some((run, ix)) = target.filter(|&(_, ix)| m.open_result(ix).is_some()) else {
        return menu;
    };
    let others = m.results().iter().filter(|r| !r.closed).count() > 1;
    let act = |picks: fn(usize, usize) -> bool| {
        let weak = weak.clone();
        move |_: &ClickEvent, _: &mut Window, cx: &mut App| {
            let _ = weak.update(cx, |p, cx| {
                let m = p.model.read(cx);
                if m.run_id() == run {
                    let open = (0..m.results().len()).filter(|&at| m.open_result(at).is_some());
                    let which = open.filter(|&at| picks(at, ix)).collect();
                    cx.emit(CloseResults(which));
                }
            });
        }
    };
    let row = |id, icon, text, on| ui::menu_item_if(id, icon, text, None, on, cx);
    menu.min_w(px(160.))
        .item(
            row("result-menu-close", Some(ui::Icons::X), "Close", true)
                .on_click(act(|at, ix| at == ix)),
        )
        .item(
            row("result-menu-close-others", None, "Close others", others)
                .on_click(act(|at, ix| at != ix)),
        )
        .item(row("result-menu-close-all", None, "Close all", true).on_click(act(|_, _| true)))
}

/// The notice for an export whose result a new run replaced while the save dialog was open.
const CHANGED_WHILE_CHOOSING: &str = "Export failed: the result changed while choosing the file";

/// Shows `text` as a warning notice.
fn warn(text: String, window: &mut Window, cx: &mut App) {
    let kind = ui::NoticeKind::Warning;
    ui::notice(window, cx, ui::Notice { text, kind });
}

/// `path`'s file name for a notice, else the whole path.
pub(crate) fn file_label(path: &Path) -> String {
    path.file_name().map_or_else(
        || path.display().to_string(),
        |f| f.to_string_lossy().into_owned(),
    )
}

/// The notice for a Copy as SQL INSERT whose column names could not be read.
fn insert_copy_failed(reason: &str, window: &mut Window, cx: &mut App) {
    let notice = ui::Notice {
        text: format!("Copy as SQL INSERT failed: {reason}"),
        kind: ui::NoticeKind::Warning,
    };
    ui::notice(window, cx, notice);
}
