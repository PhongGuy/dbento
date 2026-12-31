//! The approvals panel: MCP requests waiting for an answer, this session's decisions with what
//! became of them, and the command that connects an AI client to the workspace.

use std::collections::HashMap;
use std::path::PathBuf;
use std::time::SystemTime;

use dbento_core::{ApprovalRequest, Decision, GrantState, display_sql};
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::scroll::ScrollbarAxis;
use gpui_kit::component::{ActiveTheme as _, Sizable as _, h_flex, v_flex};
use gpui_kit::{
    ClipboardItem, Context, ElementId, EventEmitter, InteractiveElement, IntoElement,
    ParentElement, Render, SharedString, StatefulInteractiveElement as _, Styled, TestSupportExt,
    Window, div, px,
};

use crate::approvals::{CliPath, Countdown, cli_hint, connect_command, countdown};
use crate::import_data::one_line;
use crate::scroll::ScrollArea as _;
use crate::status_bar::first_line;
use crate::{theme, ui};

/// What the approvals panel asks of the shell.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApprovalsPanelEvent {
    /// Close the dock.
    Close,
}

impl EventEmitter<ApprovalsPanelEvent> for ApprovalsPanel {}

/// What became of a request decided in this session.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// The user denied it.
    Denied,
    /// The user approved it; the grant's last reading.
    Granted(GrantState),
    /// The AI stopped waiting before an answer landed, so the request closed.
    NoResponse,
}

impl Outcome {
    /// The outcome a fresh `decision` starts with.
    /// The outcome a fresh `decision` starts with; None for a decision this build does not
    /// know, which must not read as either answer.
    pub fn of(decision: Decision) -> Option<Outcome> {
        match decision {
            Decision::Approve => Some(Outcome::Granted(GrantState::Waiting)),
            Decision::Deny => Some(Outcome::Denied),
            _ => None,
        }
    }
}

/// A request this session answered, with its outcome.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Decided {
    /// The request as filed.
    pub request: ApprovalRequest,
    /// What became of it.
    pub outcome: Outcome,
}

impl Decided {
    /// `request` with `outcome`.
    pub fn new(request: ApprovalRequest, outcome: Outcome) -> Self {
        Decided { request, outcome }
    }
}

/// The approvals dock: a view of what its owner last set.
pub struct ApprovalsPanel {
    pending: Vec<ApprovalRequest>,
    // When the AI call waiting on a pending filing (id and time) gives up.
    deadlines: HashMap<(String, SystemTime), SystemTime>,
    decided: Vec<Decided>,
    workspace: Option<PathBuf>,
    cli: CliPath,
}

impl ApprovalsPanel {
    /// An empty panel naming `CliPath::current()`.
    pub fn new(cx: &mut Context<Self>) -> Self {
        Self::with_cli(CliPath::current(), cx)
    }

    /// An empty panel naming `cli`.
    pub fn with_cli(cli: CliPath, _cx: &mut Context<Self>) -> Self {
        ApprovalsPanel {
            pending: Vec::new(),
            deadlines: HashMap::new(),
            decided: Vec::new(),
            workspace: None,
            cli,
        }
    }

    /// Shows `pending` oldest first, `decided` newest first, and the connect command for
    /// `workspace` when there is one; the same lists again leave the panel undrawn.
    pub fn set(
        &mut self,
        pending: Vec<ApprovalRequest>,
        decided: Vec<Decided>,
        workspace: Option<PathBuf>,
        cx: &mut Context<Self>,
    ) {
        if (&self.pending, &self.decided, &self.workspace) == (&pending, &decided, &workspace) {
            return;
        }
        (self.pending, self.decided, self.workspace) = (pending, decided, workspace);
        cx.notify();
    }

    /// Deadlines keyed by filing (`r.id()`, `r.time()`), so a row never shows another row's
    /// time when `set` and this arrive at different polls; redraws while any is set.
    pub fn set_deadlines(
        &mut self,
        deadlines: HashMap<(String, SystemTime), SystemTime>,
        cx: &mut Context<Self>,
    ) {
        // The time left is painted from the clock, so a set deadline repaints every poll.
        let changed = self.deadlines != deadlines;
        self.deadlines = deadlines;
        if changed || !self.deadlines.is_empty() {
            cx.notify();
        }
    }

    // A pending row's text: its summary, plus the time its waiting AI call has left.
    fn pending_label(&self, r: &ApprovalRequest, now: SystemTime) -> String {
        let text = summary(r);
        let key = (r.id().to_owned(), r.time());
        match self.deadlines.get(&key).map(|until| countdown(*until, now)) {
            Some(Countdown::Left(left)) => format!("{text} \u{b7} AI waiting {left}"),
            Some(Countdown::Done) => format!("{text} \u{b7} closing"),
            None => text,
        }
    }
}

/// The word a decided row ends with.
fn outcome_word(o: Outcome) -> &'static str {
    match o {
        Outcome::Denied => "denied",
        Outcome::NoResponse => "no response",
        Outcome::Granted(GrantState::Waiting) => "waiting for the AI",
        Outcome::Granted(GrantState::Started) => "started, no outcome yet",
        Outcome::Granted(GrantState::Ran) => "ran",
        Outcome::Granted(GrantState::Failed) => "failed",
        Outcome::Granted(GrantState::NotRun) => "not run (approval spent)",
        Outcome::Granted(_) => "expired",
    }
}

// "conn · target · first line of the SQL", the summary both lists lead with.
fn summary(r: &ApprovalRequest) -> String {
    format!(
        "{} \u{b7} {} \u{b7} {}",
        one_line(r.connection()),
        one_line(r.target().display()),
        first_line(&display_sql(r.sql())).unwrap_or_default()
    )
}

impl Render for ApprovalsPanel {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let (fg, chrome, edge, radius) = (
            theme.sidebar_foreground,
            theme.sidebar,
            theme.border,
            theme.radius,
        );
        let (mono, mono_size) = (theme.mono_font_family.clone(), theme.mono_font_size);
        let dim = theme::dim(cx);
        let row = |id: ElementId, label: String| {
            div()
                .id(id)
                .aria_label(SharedString::from(label.clone()))
                .test_support()
                .px_3()
                .py_1()
                .min_w_0()
                .truncate()
                .text_sm()
                .child(label)
        };
        let empty = |text: &'static str| div().px_3().py_1().text_sm().text_color(dim).child(text);
        let now = SystemTime::now();
        let pending: Vec<_> = self
            .pending
            .iter()
            .enumerate()
            .map(|(i, r)| {
                row(("approvals-pending", i).into(), self.pending_label(r, now)).into_any_element()
            })
            .collect();
        let decided: Vec<_> = self
            .decided
            .iter()
            .enumerate()
            .map(|(i, d)| {
                let (text, word) = (summary(&d.request), outcome_word(d.outcome));
                // Only the statement truncates: the outcome word is what the user came to read.
                h_flex()
                    .id(("approvals-decided", i))
                    .aria_label(SharedString::from(format!("{text} \u{b7} {word}")))
                    .test_support()
                    .px_3()
                    .py_1()
                    .gap_1()
                    .text_sm()
                    .child(div().flex_1().min_w_0().truncate().child(text))
                    .child(
                        div()
                            .id(("approvals-decided-word", i))
                            .test_support()
                            .flex_none()
                            .child(format!("\u{b7} {word}")),
                    )
                    .into_any_element()
            })
            .collect();
        // Without buttons to make room for, a section's title wraps instead of losing its end.
        let section = |id: &'static str, title: &'static str| {
            let label = ui::section_label(title, cx).min_w_0();
            ui::header_row(label.id(id).aria_label(title).test_support())
                .h_auto()
                .min_h(px(36.))
        };
        // The command an AI client needs, with a button that copies it.
        let connect = self.workspace.as_deref().map(|dir| {
            let command = connect_command(&self.cli, dir);
            // Inside an AppImage the bare command needs a CLI the user has yet to install.
            let hint = cli_hint(&self.cli).map(|hint| {
                div()
                    .id("approvals-connect-hint")
                    .aria_label(hint)
                    .test_support()
                    .text_xs()
                    .text_color(dim)
                    .whitespace_normal()
                    .child(hint)
            });
            v_flex()
                .gap_1()
                .px_3()
                .pb_3()
                .child(
                    div()
                        .id("approvals-connect")
                        .aria_label(SharedString::from(command.clone()))
                        .test_support()
                        .p_2()
                        .rounded(radius)
                        .border_1()
                        .border_color(edge)
                        .bg(theme::editor_fill(cx))
                        .font_family(mono)
                        .text_size(mono_size)
                        .child(command.clone()),
                )
                .children(hint)
                .child(
                    h_flex().child(div().flex_1()).child(
                        Button::new("approvals-copy")
                            .ghost()
                            .xsmall()
                            .label("Copy")
                            .on_click(move |_, _, cx| {
                                cx.write_to_clipboard(ClipboardItem::new_string(command.clone()));
                            }),
                    ),
                )
        });
        // The dock's own name above its sections, with the X that closes it.
        let title = ui::panel_header("Approvals", cx)
            .id("approvals-title")
            .aria_label("Approvals")
            .test_support()
            .child(
                ui::panel_close("approvals-close", cx)
                    .on_click(cx.listener(|_, _, _, cx| cx.emit(ApprovalsPanelEvent::Close))),
            );
        let no_pending = pending.is_empty().then(|| empty("No requests waiting."));
        let no_decided = decided.is_empty().then(|| empty("No decisions yet."));
        // Only the sections scroll; the title row stays pinned above them like the History dock.
        let body = div()
            .id("approvals-body")
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .child(section("approvals-section-waiting", "Waiting for you"))
            .children(pending)
            .children(no_pending)
            .child(section("approvals-section-session", "This session"))
            .children(decided)
            .children(no_decided)
            .child(section("approvals-section-connect", "Connect an AI client"))
            .children(connect)
            .scrolls(ScrollbarAxis::Vertical);
        div()
            .id("approvals-panel")
            .test_support()
            .size_full()
            .flex()
            .flex_col()
            .overflow_hidden()
            .rounded(radius)
            .border_1()
            .border_color(edge)
            .bg(chrome)
            .text_color(fg)
            .child(title)
            .child(body)
    }
}
