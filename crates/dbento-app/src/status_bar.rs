//! The window's foot: the open tab's connection, the shown result's row count and whether
//! the row limit cut the result short. Run timing shows in the result footer instead.

use std::time::Duration;

use dbento_core::{Engine, QueryLanguage};
use gpui_kit::base::ObservedElement;
use gpui_kit::component::ActiveTheme as _;
use gpui_kit::{
    AnyElement, App, Div, Hsla, InteractiveElement, IntoElement, ParentElement, Pixels, Stateful,
    StatefulInteractiveElement, Styled, TestSupportExt, div, px,
};

use crate::link::LinkState;
use crate::query_tab::QueryTab;
use crate::results_pane::{
    MORE_ROWS, MORE_ROWS_RELEASED, format_rows, kept_rows, row_count, stopped,
};
use crate::row_color::tag_mark;
use crate::run_target::line_ends;
use crate::runner::{StatementEnd, StopReason};
use crate::sidebar::color_name;
use crate::tab_model::{Aftermath, CapView, StatementResult, TabModel};
use crate::{theme, ui};

/// The status bar's height at the window's foot.
pub(crate) const STATUS_HEIGHT: Pixels = px(28.);
// The width the left side keeps beside a long note.
const LEFT_MIN: Pixels = px(120.);
// The width the connection chip keeps: its colour and the start of its name.
const CONNECTION_MIN: Pixels = px(80.);
// Below this window width the version leaves its room to the figures.
const VERSION_FROM: Pixels = px(900.);

/// A duration as people read it: "12 ms" under a second, else "1.25 s".
pub fn format_elapsed(d: Duration) -> String {
    if d < Duration::from_secs(1) {
        format!("{} ms", d.as_millis())
    } else {
        format!("{:.2} s", d.as_secs_f64())
    }
}

/// The first non-blank line of `text`, trimmed; None when every line is blank.
pub fn first_line(text: &str) -> Option<&str> {
    text.lines().map(str::trim).find(|l| !l.is_empty())
}

/// The line that names a statement: its first line once leading blank lines and comments
/// in `engine`'s language are skipped (Postgres's when None); a statement of comments alone
/// keeps its first non-blank line, and blank text gives "".
pub fn statement_label(sql: &str, engine: Option<Engine>) -> String {
    let engine = engine.unwrap_or(Engine::Postgres);
    let language = engine.capabilities().language;
    let marker = language.line_comment();
    // Redis commands have no block comment; every other language takes /* */.
    let blocks = language != QueryLanguage::RedisCommands;
    let mut rest = sql;
    loop {
        rest = rest.trim_start();
        if let Some(m) = marker.filter(|m| rest.starts_with(m)) {
            rest = rest[m.len()..]
                .split_once(line_ends(engine))
                .map_or("", |(_, after)| after);
        } else if blocks && let Some(body) = rest.strip_prefix("/*") {
            rest = body.split_once("*/").map_or("", |(_, after)| after);
        } else {
            break;
        }
    }
    first_line(rest)
        .or_else(|| first_line(sql))
        .unwrap_or_default()
        .to_owned()
}

/// The status bar's statement segment: the statement's [`statement_label`]; for a
/// statement with no SQL that failed (one that failed to prepare), the error's text; else "".
pub fn statement_text(r: &StatementResult) -> String {
    let label = statement_label(&r.sql, r.engine);
    if !label.is_empty() {
        return label;
    }
    match r.store.end() {
        Some(StatementEnd::Failed(e)) => e.to_string(),
        _ => String::new(),
    }
}

/// The `status-truncated` text for a result that ended as `end` with cap state `cap`.
/// Parked at the cap it says more rows are available (a Fetch next raised the cap, so it
/// names no limit), and while a fetch streams past it
/// there is none; after a park it names how the stream closed; else a truncated result
/// holds its run's cap and a budget stop names the budget.
pub fn truncation_text(end: Option<&StatementEnd>, cap: Option<CapView>) -> Option<String> {
    match (cap, end) {
        (Some(CapView::Fetching), _) => None,
        (Some(CapView::Parked { .. }), _) => Some(MORE_ROWS.to_owned()),
        (Some(CapView::Ended { expired: Some(_) }), Some(StatementEnd::Truncated(o))) => Some(
            format!("truncated at {} (stream closed)", format_rows(o.rows)),
        ),
        (
            Some(CapView::Ended { .. }),
            Some(StatementEnd::Stopped {
                rows,
                reason: StopReason::Lost,
            }),
        ) => Some(format!("connection lost at {}", format_rows(*rows))),
        (_, Some(StatementEnd::Truncated(o))) => {
            Some(format!("truncated at {}", format_rows(o.rows)))
        }
        (
            _,
            Some(StatementEnd::Stopped {
                rows,
                reason: StopReason::MemoryBudget,
            }),
        ) => Some(format!("memory budget reached at {}", format_rows(*rows))),
        _ => None,
    }
}

/// The status chip's icon for its statement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatusMark {
    /// The statement failed.
    Failed,
    /// The run is still going.
    Running,
    /// A write waits at its first rows: it has not ended, so it can still fail or be cancelled.
    Paused,
    /// The statement was skipped, or stopped by the user, a new run or a close: neither a
    /// failure nor a success.
    Neutral,
    /// It finished.
    Done,
}

/// The mark for a statement that ended as `end`, while the run is `running` or not.
pub fn status_mark(end: Option<&StatementEnd>, running: bool) -> StatusMark {
    match end {
        Some(
            StatementEnd::Failed(_)
            | StatementEnd::Stopped {
                reason: StopReason::Lost,
                ..
            },
        ) => StatusMark::Failed,
        _ if running => StatusMark::Running,
        Some(
            StatementEnd::Skipped
            | StatementEnd::Stopped {
                reason: StopReason::User | StopReason::NewRun | StopReason::Closed,
                ..
            },
        ) => StatusMark::Neutral,
        _ => StatusMark::Done,
    }
}

/// The mark for `r`, whose late failure outranks the end it first reported. `paused` says that
/// `r` is a write [waiting at its first rows](TabModel::paused_write).
pub fn statement_mark(r: &StatementResult, running: bool, paused: bool) -> StatusMark {
    match r.after {
        Aftermath::Failed(_) => StatusMark::Failed,
        _ if paused => StatusMark::Paused,
        Aftermath::Plain
        | Aftermath::NotSaved
        | Aftermath::Dropped { .. }
        | Aftermath::Held
        | Aftermath::Unsure(_) => status_mark(r.store.end(), running),
    }
}

/// The run's time: the sum of its ended, open statements' times; None until one has ended.
pub fn run_elapsed(results: &[StatementResult]) -> Option<Duration> {
    let mut times = (results.iter().filter(|r| !r.closed))
        .filter_map(|r| r.elapsed)
        .peekable();
    times.peek().is_some().then(|| times.sum())
}

/// The bar for the open tab and its model, as chips on the frame: the connection and the
/// last statement on the left, the session note and the production flag on the right.
/// Without a tab it reads `idle`, the explorer's selected connection, as "name · state" (else
/// "No connection") and "Ready". The tab's display config gives the colour and its session
/// config the name and target. `closing` says the window is waiting for the sessions to close.
/// `team`, the team chip in a bound folder or a file session's badge, leads the right side, and the
/// app's version ends it in a window `width` wide enough to spare the room.
pub fn status_bar(
    tab: Option<(&QueryTab, &TabModel)>,
    idle: Option<(&str, &LinkState)>,
    closing: bool,
    team: Option<AnyElement>,
    width: Pixels,
    cx: &App,
) -> impl IntoElement + use<> {
    let dim = theme::dim(cx);
    let theme = cx.theme();
    let (danger, warning, success, frame) =
        (theme.danger, theme.warning, theme.success, theme.background);
    let (mono, mono_size) = (theme.mono_font_family.clone(), theme.mono_font_size);
    let figure = |id: &'static str, text: String| {
        div()
            .id(id)
            .aria_label(text.clone())
            .test_support()
            .flex_none()
            .whitespace_nowrap()
            .font_family(mono.clone())
            .text_size(mono_size)
            .child(text)
    };
    // The left side gives way first, down to `LEFT_MIN`: its statement, then its connection, and
    // past that its figures are clipped. Only then does the right side shrink, by its note alone.
    let mut left = div()
        .flex()
        .items_center()
        .gap_1p5()
        .flex_1()
        .min_w(LEFT_MIN)
        .overflow_hidden();
    let version = (width >= VERSION_FROM).then(|| {
        let text = concat!("v", env!("CARGO_PKG_VERSION"));
        div()
            .id("status-version")
            .aria_label(text)
            .test_support()
            .flex_none()
            .whitespace_nowrap()
            .text_color(dim)
            .tooltip(|window, cx| {
                theme::tooltip(concat!("Dbento ", env!("CARGO_PKG_VERSION")), window, cx)
            })
            .child(text)
    });
    let mut right = div()
        .flex()
        .min_w_0()
        .items_center()
        .gap_1p5()
        .children(team);
    let Some((tab, model)) = tab else {
        let text = idle.map_or("No connection".to_owned(), |(name, link)| {
            format!("{name} \u{B7} {}", link.word())
        });
        let none = ui::chip("status-connection", text, cx).text_color(dim);
        return bar(frame).child(left.child(none)).child(
            right
                .child(ui::chip("status-session", "Ready", cx))
                .children(version),
        );
    };
    let (conn, session) = (tab.conn(), tab.session_conn());
    let label = format!("{} \u{B7} {}", session.name(), session.display_target());
    let mut connection = ui::chip_base(cx)
        .id("status-connection")
        .aria_label(label.clone())
        .test_support()
        .min_w(CONNECTION_MIN);
    connection.style().flex_shrink = Some(0.01);
    if let Some(color) = conn.effective_color() {
        connection = connection.child(
            tag_mark(Some(color))
                .id("status-color")
                .aria_label(color_name(color))
                .test_support(),
        );
    }
    left = left.child(connection.child(div().min_w_0().truncate().child(label)));
    // Where a USE took the session, beside the configured connection it no longer matches.
    if let Some(text) = model.current_database() {
        left = left.child(
            ui::chip("status-database", text.to_owned(), cx)
                .flex_none()
                .border_color(warning)
                .text_color(warning),
        );
    }
    let results = model.results();
    // Every chip describes the one result the grid shows, else what ran last.
    let pane = tab.results_pane().read(cx);
    let subject = pane
        .displayed(cx)
        .or_else(|| results.iter().rposition(|r| !r.closed))
        .map(|ix| &results[ix]);
    if let Some(r) = subject {
        // Once the user ends the wait the write runs on, though its pause still stands.
        let paused = model.paused_write() == Some(r.stmt);
        let waits = paused && !model.ending_pause();
        let running = model.running() || (paused && !waits);
        let (icon, color, word) = match statement_mark(r, running, waits) {
            StatusMark::Failed => (ui::Icons::CircleX, danger, "failed"),
            StatusMark::Running => (ui::Icons::Clock, dim, "running"),
            StatusMark::Paused => (ui::Icons::CirclePause, warning, "paused"),
            StatusMark::Neutral => (ui::Icons::CircleStop, dim, "not finished"),
            StatusMark::Done => (ui::Icons::CircleCheck, success, "done"),
        };
        let mark = div()
            .id("status-mark")
            .aria_label(word)
            .test_support()
            .flex_none()
            .child(ui::icon(icon, px(12.), color));
        let mut last = ui::chip_base(cx)
            .gap_2()
            .flex_shrink(1.)
            .min_w_0()
            .child(mark)
            .child(
                div()
                    .id("status-statement")
                    .aria_label(statement_text(r))
                    .test_support()
                    .min_w_0()
                    .truncate()
                    .font_family(mono.clone())
                    .text_size(mono_size)
                    .text_color(dim)
                    .child(statement_text(r)),
            );
        // Before its first rows a running statement has nothing to count yet.
        if !r.store.columns().is_empty() {
            let rows = match model.awaiting_rows(r.stmt) {
                Some(_) => "Running\u{2026}".to_owned(),
                None => kept_rows(r).unwrap_or_else(|| {
                    row_count(r.store.received(), model.more_rows(r.stmt) || stopped(r))
                }),
            };
            last = last.child(figure("status-rows", rows));
        }
        left = left.child(last);
    }
    if let Some(text) = pane.was_text(cx) {
        left = left.child(
            div()
                .id("status-was")
                .aria_label(text.clone())
                .test_support()
                .min_w_0()
                .truncate()
                .text_color(dim)
                .child(text),
        );
    }
    // A browse that can continue lost nothing, so it reads as more rows, like its footer; a late
    // failure outranks that in both.
    let paused = subject
        .filter(|r| r.stmt == 0 && model.continuation().is_some())
        .filter(|r| !matches!(r.after, Aftermath::Failed(_)))
        .map(|_| MORE_ROWS_RELEASED.to_owned());
    // The footer tells of dropped rows, which no limit cut.
    let limited = subject.filter(|r| !matches!(r.after, Aftermath::Dropped { .. }));
    let cut = truncation_text(
        limited.and_then(|r| r.store.end()),
        limited.and_then(|r| model.cap_view(r.stmt)),
    );
    if let Some(text) = paused {
        left = left.child(ui::chip("status-paused", text, cx).text_color(dim));
    } else if let Some(text) = cut {
        left = left.child(
            ui::chip("status-truncated", text, cx)
                .border_color(warning)
                .text_color(warning),
        );
    }
    // A run's closing or draining outranks its last notice.
    let note = if closing {
        Some("closing sessions")
    } else if model.settling() {
        Some("discarding remaining rows")
    } else {
        model.notice()
    };
    if let Some(text) = note {
        let tip = text.to_owned();
        right = right.child(
            ui::chip_base(cx)
                .id("status-session")
                .aria_label(text.to_owned())
                .test_support()
                .flex_shrink(1.)
                .min_w_0()
                .tooltip(move |window, cx| theme::tooltip(tip.clone(), window, cx))
                .child(div().min_w_0().truncate().child(text.to_owned())),
        );
    }
    if conn.is_production() {
        right = right.child(
            ui::production_chip(cx)
                .id("status-production")
                .test_support(),
        );
    }
    bar(frame).child(left).child(right.children(version))
}

// The 28 px strip on the frame that holds the chips.
fn bar(frame: Hsla) -> ObservedElement<Stateful<Div>> {
    div()
        .id("status-bar")
        .test_support()
        .flex()
        .flex_none()
        .items_center()
        .justify_between()
        .gap_1p5()
        .h(STATUS_HEIGHT)
        .px(px(6.))
        .bg(frame)
        .text_xs()
}
