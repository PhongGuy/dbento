//! The AI page of Settings: what an AI client may tune about its own MCP limits in the open
//! workspace. Its rows come from the settings table like every page's; the page draws inside
//! the dialog's scrolling body and never scrolls on its own.

use std::sync::Arc;

use dbento_core::{Limit, PolicyEdit, TuningLogEntry, WorkspacePolicy};
use gpui_kit::base::actions::Confirm;
use gpui_kit::component::button::Button;
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::input::{InputEvent, InputState, NumberInput};
use gpui_kit::component::{ActiveTheme as _, Disableable as _, Sizable as _, h_flex, v_flex};
use gpui_kit::{
    AnyElement, AnyWindowHandle, App, AppContext as _, Context, Entity, Focusable as _,
    InteractiveElement as _, IntoElement as _, ParentElement as _, Role, SharedString,
    StatefulInteractiveElement as _, Styled as _, Subscription, Task, TestSupportExt as _, Window,
    div, px,
};

use super::SettingsView;
use crate::ai_settings::{self, AiEditError, AiPageContext, EditQueue, QueuedEdit, Stamped};
use crate::crash::writes::InFlight;
use crate::quit_save::report;
use crate::settings_index::SettingEntry;
use crate::theme;
use crate::ui::{self, Icons, Notice, NoticeKind};

// The safeguards no policy can loosen: an id fragment and the sentence the row reads.
const SAFETY: [(&str, &str); 4] = [
    (
        "readonly",
        "AI queries run in a read-only session. Always on.",
    ),
    (
        "approval",
        "Every write or DDL statement needs your approval in Dbento. Always on.",
    ),
    (
        "hidden",
        "Columns hidden from the AI stay hidden. Always on.",
    ),
    (
        "login",
        "Connections with an AI login always use it. Always on.",
    ),
];

// The limits with a ceiling, in `Limit::ALL` order, and the name each one's row shows.
const CEILINGS: [(Limit, &str); 4] = [
    (Limit::DefaultRows, "Default rows"),
    (Limit::MaxRows, "Max rows"),
    (Limit::ByteBudget, "Byte budget"),
    (Limit::CellCut, "Cell cut"),
];

/// Where the workspace's saved entry stands; only `Ready` lets a control write.
enum PolicyState {
    Loading,
    Ready(WorkspacePolicy),
    Unreadable(String),
}

/// The change log as last read; it never feeds the policy, only the page's text.
enum LogState {
    Loading,
    Read(Vec<TuningLogEntry>),
    Failed(String),
}

/// Whether the next showing may put the saved value in a field.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Refill {
    /// Only while it has no focus and nothing new is typed in it.
    Idle,
    /// Also while it has focus, unless something new is typed in it.
    Untyped,
    /// Whatever it holds.
    Always,
}

/// One ceiling's field and what it stands for.
struct CeilingField {
    limit: Limit,
    input: Entity<InputState>,
    /// The ceiling whose text the field last showed, or the one last committed from it; text
    /// that still reads as it is not an edit. `None` while the field shows none.
    shown: Option<u64>,
    /// The text the field was last given or last committed; any other is newer typing.
    text: SharedString,
    refill: Refill,
}

impl CeilingField {
    fn typed(&self, cx: &App) -> bool {
        self.input.read(cx).value() != self.text
    }

    // What its text asks for, when that is an edit: it parses to something other than what the
    // field showed. A hand-written 70001 bytes shows as 68.4 KiB, and passing through that field
    // must not save the rounded number.
    fn edit(&self, cx: &App) -> Option<PolicyEdit> {
        let read = |text: &str| ai_settings::parse_ceiling(self.limit, text);
        let showed = read(&ai_settings::show_ceiling(self.limit, self.shown?))?;
        let value = read(&self.input.read(cx).value())?;
        (value != showed).then_some(PolicyEdit::Ceiling(self.limit, value))
    }
}

/// The AI page's state: the workspace it works on, if one is open, and its saved entry.
pub(super) struct AiPage {
    context: Option<AiPageContext>,
    window: AnyWindowHandle,
    state: PolicyState,
    /// The last failed save, kept until an edit succeeds.
    error: Option<String>,
    /// The disk-order stamp of the newest result shown; an older one arriving later is stale.
    applied: u64,
    load: Option<Task<()>>,
    /// One field per entry of `CEILINGS`; empty with no workspace open.
    ceilings: Vec<CeilingField>,
    /// This page's edits that have not run yet, shared with the jobs that run them.
    queue: Arc<EditQueue>,
    /// The id and change of each edit whose result has not come back, in the order made.
    pending: Vec<(u64, PolicyEdit)>,
    /// The id of the newest edit.
    last_edit: u64,
    /// The sentence naming the production connections, fixed when the dialog opened.
    production: String,
    log: LogState,
    /// The log read in flight; a newer read replaces and so cancels it.
    log_load: Option<Task<()>>,
    /// The zone log times and the last reset are shown in, read once when the dialog opened.
    tz: jiff::tz::TimeZone,
}

impl AiPage {
    pub(super) fn new(
        context: Option<AiPageContext>,
        window: &mut Window,
        cx: &mut Context<SettingsView>,
    ) -> AiPage {
        let has_workspace = context.as_ref().and_then(AiPageContext::dir).is_some();
        // No min or max: the core clamps a ceiling, and the field echoes what it saved.
        let ceilings = if has_workspace {
            CEILINGS
                .iter()
                .map(|&(limit, _)| CeilingField {
                    limit,
                    input: cx.new(|cx| InputState::new(window, cx)),
                    shown: None,
                    text: SharedString::default(),
                    refill: Refill::Idle,
                })
                .collect()
        } else {
            Vec::new()
        };
        let names = context
            .as_ref()
            .map_or_else(Vec::new, AiPageContext::production);
        // With no production connections there are no databases to speak of either.
        let production = if names.is_empty() {
            format!("{}.", ai_settings::production_text(&names))
        } else {
            format!(
                "Tighten only: {}. Their databases are tighten-only too.",
                ai_settings::production_text(&names)
            )
        };
        let queue = Arc::<EditQueue>::default();
        if let Some(context) = &context {
            ai_settings::finish_at_quit(&queue, context, cx);
        }
        AiPage {
            context,
            window: window.window_handle(),
            state: PolicyState::Loading,
            error: None,
            applied: 0,
            load: None,
            ceilings,
            queue,
            pending: Vec::new(),
            last_edit: 0,
            production,
            log: LogState::Loading,
            log_load: None,
            tz: jiff::tz::TimeZone::system(),
        }
    }

    // A ceiling field commits when the user is done with it: on Enter, on blur and when its page
    // goes. The file has no watcher, so the page reads it afresh whenever its window comes to the
    // front.
    pub(super) fn subscribe(
        &self,
        window: &mut Window,
        cx: &mut Context<SettingsView>,
    ) -> Vec<Subscription> {
        let front = cx.observe_window_activation(window, |this, window, cx| {
            if window.is_window_active() {
                this.ai_load(window, cx);
            }
        });
        self.ceilings
            .iter()
            .map(|field| {
                let limit = field.limit;
                cx.subscribe_in(
                    &field.input,
                    window,
                    move |this, _, e: &InputEvent, window, cx| {
                        if matches!(e, InputEvent::PressEnter { .. } | InputEvent::Blur) {
                            this.ai_commit_ceiling(limit, window, cx);
                        }
                    },
                )
            })
            .chain([front])
            .collect()
    }

    pub(super) fn ceiling_input(&self, limit: Limit) -> Option<Entity<InputState>> {
        let mut fields = self.ceilings.iter();
        fields.find(|f| f.limit == limit).map(|f| f.input.clone())
    }

    fn field_mut(&mut self, limit: Limit) -> Option<&mut CeilingField> {
        self.ceilings.iter_mut().find(|f| f.limit == limit)
    }

    // The entry as the user has it before them: what was read, with this page's own edits still
    // on their way, and for each ceiling what its field showed. `None` until the entry is read.
    fn seen(&self) -> Option<WorkspacePolicy> {
        let PolicyState::Ready(entry) = &self.state else {
            return None;
        };
        let on_the_way = self.pending.iter().map(|&(_, edit)| edit);
        let shown = (self.ceilings.iter())
            .filter_map(|f| f.shown.map(|value| PolicyEdit::Ceiling(f.limit, value)));
        Some(
            on_the_way
                .chain(shown)
                .fold(entry.clone(), |seen, edit| seen.with(edit)),
        )
    }

    // The ceilings whose field holds text that is not committed.
    fn typed(&self, cx: &App) -> Vec<Limit> {
        let typed = self.ceilings.iter().filter(|f| f.typed(cx));
        typed.map(|f| f.limit).collect()
    }

    fn ready(&self) -> bool {
        matches!(self.state, PolicyState::Ready(_))
    }

    // A page over no workspace has nothing to tune; only the fixed safeguards show.
    fn has_workspace(&self) -> bool {
        self.context.as_ref().and_then(AiPageContext::dir).is_some()
    }

    // Takes `stamp` as the newest result shown, or says it is older than one already shown.
    fn newest(&mut self, stamp: u64) -> bool {
        let newer = stamp > self.applied;
        if newer {
            self.applied = stamp;
        }
        newer
    }
}

impl SettingsView {
    /// Reads the workspace's saved entry off the UI thread; a file that cannot be read leaves
    /// the page disabled. Without a workspace there is nothing to read.
    pub(super) fn ai_load(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some((paths, dir)) = self
            .ai
            .context
            .as_ref()
            .and_then(|c| c.dir().map(|d| (c.paths().clone(), d.to_path_buf())))
        else {
            return;
        };
        let job = cx.background_spawn(async move { ai_settings::read_stamped(&paths, &dir) });
        self.ai.load = Some(cx.spawn_in(window, async move |this, cx| {
            let got = job.await;
            let _ = this.update_in(cx, |v, window, cx| {
                if !v.ai.newest(got.stamp) {
                    return;
                }
                v.ai.state = match got.result {
                    Ok(entry) => PolicyState::Ready(entry),
                    Err(e) => PolicyState::Unreadable(ai_settings::clip_error(&e.to_string())),
                };
                v.ai_show_ceilings(window, cx);
                cx.notify();
            });
        }));
    }

    /// Reads this workspace's part of the change log off the UI thread. A failure shows in the
    /// log area only; the policy state is never touched.
    pub(super) fn ai_load_log(&mut self, cx: &mut Context<Self>) {
        let Some((path, dir)) = self.ai.context.as_ref().and_then(|c| {
            c.dir()
                .map(|d| (c.paths().ai_tuning.clone(), d.to_path_buf()))
        }) else {
            return;
        };
        let job = cx.background_spawn(async move { dbento_core::read_tuning_log(&path, &dir) });
        self.ai.log_load = Some(cx.spawn(async move |this, cx| {
            let got = job.await;
            let _ = this.update(cx, |v, cx| {
                v.ai.log = match got {
                    Ok(entries) => LogState::Read(entries),
                    Err(e) => LogState::Failed(ai_settings::clip_error(&e.to_string())),
                };
                cx.notify();
            });
        }));
    }

    /// Makes `edit` to the workspace's entry in the file on disk, on the background executor and
    /// after this page's earlier edits. A failure shows inline and as a toast, the toast also
    /// when the dialog has closed meanwhile and on stderr once the window has, then re-reads what
    /// the file holds. A ceiling's field takes the saved value even while it has focus.
    pub(super) fn ai_edit(
        &mut self,
        edit: PolicyEdit,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some((paths, dir)) = self
            .ai
            .context
            .as_ref()
            .and_then(|c| c.dir().map(|d| (c.paths().clone(), d.to_path_buf())))
        else {
            return;
        };
        if !self.ai_queue(edit, cx) {
            return;
        }
        let queue = Arc::clone(&self.ai.queue);
        // Counted from here on, so a crash waits for a limit that was clicked.
        let in_flight = InFlight::start();
        let job = cx.background_spawn(async move {
            let _in_flight = in_flight;
            queue.run_next(&paths, &dir)
        });
        cx.spawn_in(window, async move |this, cx| {
            let Some((ran, got)) = job.await else {
                return;
            };
            let failed = got.result.as_ref().err().map(ToString::to_string);
            let shown = this.update_in(cx, |v, window, cx| v.ai_edited(ran, got, window, cx));
            // With the dialog closed the window can still show it, and stderr once that is gone.
            if let (Err(_), Some(text)) = (shown, failed)
                && cx
                    .update(|window, cx| warn(text.clone(), window, cx))
                    .is_err()
            {
                report(&text);
            }
        })
        .detach();
    }

    // Puts `edit` behind the page's others, with what the user sees now; whether there is an
    // entry to edit.
    fn ai_queue(&mut self, edit: PolicyEdit, cx: &mut Context<Self>) -> bool {
        let Some(seen) = self.ai.seen() else {
            return false;
        };
        if let PolicyEdit::Ceiling(limit, _) = edit
            && let Some(field) = self.ai.field_mut(limit)
        {
            field.shown = seen.with(edit).ceiling(limit);
            field.text = field.input.read(cx).value();
        }
        self.ai.last_edit += 1;
        let id = self.ai.last_edit;
        self.ai.pending.push((id, edit));
        self.ai.queue.push(QueuedEdit { id, seen, edit });
        cx.notify();
        true
    }

    // Takes in the result of `ran`. Results count in the order they reached the disk, so one
    // older than what the page shows changes only the field it came from.
    fn ai_edited(
        &mut self,
        ran: QueuedEdit,
        got: Stamped<Result<WorkspacePolicy, AiEditError>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.ai.pending.retain(|&(id, _)| id != ran.id);
        if let PolicyEdit::Ceiling(limit, _) = ran.edit
            && let Some(field) = self.ai.field_mut(limit)
        {
            // A refused text goes whatever became of it; a saved one only while it still stands.
            field.refill = match got.result {
                Ok(_) => Refill::Untyped,
                Err(_) => Refill::Always,
            };
        }
        let newest = self.ai.newest(got.stamp);
        match got.result {
            Ok(entry) => {
                if newest {
                    self.ai.state = PolicyState::Ready(entry);
                    self.ai.error = None;
                }
                self.ai_show_ceilings(window, cx);
            }
            Err(e) => {
                // The user is told that the page shows the current values, so every field does but
                // one typed in since: that keeps its text and is checked by what it showed.
                if e.is_changed() {
                    for field in &mut self.ai.ceilings {
                        if field.refill == Refill::Idle {
                            field.refill = Refill::Untyped;
                        }
                    }
                }
                let text = e.to_string();
                // A failure older than a shown success still toasts, but the newer entry stands
                // and needs no re-read.
                if newest {
                    self.ai.error = Some(text.clone());
                    self.ai_load(window, cx);
                } else {
                    self.ai_show_ceilings(window, cx);
                }
                warn(text, window, cx);
            }
        }
        cx.notify();
    }

    // Text that is no edit gives way to the saved value.
    fn ai_commit_ceiling(&mut self, limit: Limit, window: &mut Window, cx: &mut Context<Self>) {
        if !self.ai.ready() {
            return;
        }
        let Some(field) = self.ai.field_mut(limit) else {
            return;
        };
        if let Some(edit) = field.edit(cx) {
            self.ai_edit(edit, window, cx);
        } else {
            field.text = field.input.read(cx).value();
            field.refill = Refill::Untyped;
            self.ai_show_ceilings(window, cx);
        }
    }

    /// Commits what is typed in the ceiling fields, for a dialog about to go: no blur reaches a
    /// field that is no longer drawn.
    pub(crate) fn ai_commit_typed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        for limit in self.ai.typed(cx) {
            self.ai_commit_ceiling(limit, window, cx);
        }
    }

    /// As [`Self::ai_commit_typed`], once the current update has ended.
    pub(super) fn ai_commit_typed_soon(&self, cx: &mut Context<Self>) {
        if self.ai.typed(cx).is_empty() {
            return;
        }
        let (view, window) = (cx.weak_entity(), self.ai.window);
        cx.defer(move |cx| {
            let _ = window.update(cx, |_, window, cx| {
                view.update(cx, |v, cx| v.ai_commit_typed(window, cx))
            });
        });
    }

    /// Queues what is typed in the ceiling fields for the job that finishes the edits at a quit.
    pub(crate) fn ai_queue_typed(&mut self, cx: &mut Context<Self>) {
        let edits: Vec<PolicyEdit> = (self.ai.ceilings.iter())
            .filter(|f| f.typed(cx))
            .filter_map(|f| f.edit(cx))
            .collect();
        for edit in edits {
            self.ai_queue(edit, cx);
        }
    }

    /// Takes back what is typed in the ceiling fields and not committed.
    pub(super) fn ai_take_back(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        for field in &self.ai.ceilings {
            if field.typed(cx) {
                let text = field.text.clone();
                field
                    .input
                    .update(cx, |s, cx| s.set_value(text, window, cx));
            }
        }
    }

    // Each ceiling field shows the saved value as far as its `Refill` lets it, or none from an
    // unreadable file. One with an edit on its way waits for that result. `set_value` emits no
    // change, so this cannot loop.
    fn ai_show_ceilings(&mut self, window: &mut Window, cx: &mut App) {
        let entry = match &self.ai.state {
            PolicyState::Ready(entry) => Some(entry),
            PolicyState::Unreadable(_) => None,
            PolicyState::Loading => return,
        };
        for field in &mut self.ai.ceilings {
            let limit = field.limit;
            let waits = (self.ai.pending.iter())
                .any(|(_, edit)| matches!(edit, PolicyEdit::Ceiling(l, _) if *l == limit));
            let keeps = field.shown.is_some()
                && match field.refill {
                    Refill::Idle => {
                        field.typed(cx) || field.input.focus_handle(cx).is_focused(window)
                    }
                    Refill::Untyped => field.typed(cx),
                    Refill::Always => false,
                };
            if entry.is_some() && (waits || keeps) {
                continue;
            }
            field.shown = entry.and_then(|e| e.ceiling(limit));
            field.refill = Refill::Idle;
            let text: SharedString = (field.shown)
                .map_or_else(String::new, |v| ai_settings::show_ceiling(limit, v))
                .into();
            field.text = text.clone();
            if field.input.read(cx).value() != text {
                field
                    .input
                    .update(cx, |s, cx| s.set_value(text, window, cx));
            }
        }
    }

    // An `ai-*` row: its label and description, with the row's control or sub-lines; rows that
    // edit the policy are empty with no workspace open.
    pub(super) fn ai_row(
        &self,
        entry: &SettingEntry,
        narrow: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        match entry.key {
            "ai-safety" => {
                let below = v_flex()
                    .children(
                        SAFETY
                            .iter()
                            .map(|(part, says)| safety_line(part, says, cx)),
                    )
                    .into_any_element();
                Self::row_with(entry, div(), Some(below), narrow, cx)
            }
            "ai-tuning" if self.ai.has_workspace() => {
                let below = self.ai_status(cx);
                Self::row_with(entry, self.ai_switch(cx), below, narrow, cx)
            }
            "ai-ceilings" if self.ai.has_workspace() => {
                let below = v_flex()
                    .children(CEILINGS.iter().zip(&self.ai.ceilings).map(
                        |(&(limit, name), field)| {
                            self.ceiling_line(limit, name, &field.input, narrow, cx)
                        },
                    ))
                    .into_any_element();
                Self::row_with(entry, div(), Some(below), narrow, cx)
            }
            "ai-locks" if self.ai.has_workspace() => {
                let locks = CEILINGS
                    .iter()
                    .map(|&(limit, name)| (limit, format!("Lock {}", name.to_lowercase())))
                    .chain([(
                        Limit::Timeout,
                        "Lock the timeout (the AI may only shorten it)".to_owned(),
                    )]);
                let below = v_flex()
                    .gap_2()
                    .children(locks.map(|(limit, label)| self.lock_box(limit, label, cx)))
                    .child(production_line(&self.ai.production, cx))
                    .into_any_element();
                Self::row_with(entry, div(), Some(below), narrow, cx)
            }
            "ai-log" if self.ai.has_workspace() => {
                let view = cx.entity();
                let refresh = ui::secondary(Button::new("settings-ai-log-refresh"))
                    .h(px(32.))
                    .flex_none()
                    .label("Refresh")
                    .on_click(move |_, _, cx| view.update(cx, |v, cx| v.ai_load_log(cx)));
                let below = self.ai_log(cx);
                Self::row_with(entry, refresh, Some(below), narrow, cx)
            }
            "ai-reset" if self.ai.has_workspace() => {
                let view = cx.entity();
                let reset = ui::secondary(Button::new("settings-ai-reset"))
                    .h(px(32.))
                    .flex_none()
                    .label("Reset tuned values")
                    .disabled(!self.ai.ready())
                    .on_click(move |_, window, cx| {
                        let now = jiff::Timestamp::now().as_millisecond();
                        let now = u64::try_from(now).unwrap_or_default();
                        view.update(cx, |v, cx| v.ai_edit(PolicyEdit::ResetAt(now), window, cx));
                    });
                let below = self.reset_line(cx);
                Self::row_with(entry, reset, below, narrow, cx)
            }
            _ => Self::row_with(entry, div(), None, narrow, cx),
        }
    }

    // The log as plain rows, newest first; a row from before the last reset is dimmed because
    // it no longer counts. Rendered from parsed entries only, never from the file's text.
    fn ai_log(&self, cx: &App) -> AnyElement {
        let list = v_flex()
            .id("settings-ai-log")
            .role(Role::Group)
            .aria_label("Change log")
            .test_support()
            .gap_1();
        let list = match &self.ai.log {
            LogState::Loading => list,
            LogState::Failed(e) => list.child(status_line(
                "settings-ai-log-error",
                format!("The change log could not be read: {e}"),
                cx,
            )),
            LogState::Read(entries) if entries.is_empty() => {
                let says = "No tuning attempts yet.";
                list.child(
                    div()
                        .id("settings-ai-log-empty")
                        .role(Role::Label)
                        .aria_label(says)
                        .test_support()
                        .text_sm()
                        .text_color(theme::dim(cx))
                        .child(says),
                )
            }
            LogState::Read(entries) => {
                let (Some(ctx), reset_at) = (self.ai.context.as_ref(), self.ai_reset_at()) else {
                    return list.into_any_element();
                };
                list.children(entries.iter().enumerate().map(|(i, entry)| {
                    let row = ai_settings::log_row(ctx, entry, reset_at.unwrap_or(0), &self.ai.tz);
                    let line = div()
                        .id(SharedString::from(format!("settings-ai-log-{i}")))
                        .role(Role::Label)
                        .aria_label(SharedString::from(row.text.clone()))
                        .test_support()
                        .min_w_0()
                        .text_sm();
                    let line = if row.dimmed {
                        line.text_color(theme::dim(cx))
                    } else {
                        line
                    };
                    line.child(row.text)
                }))
            }
        };
        list.into_any_element()
    }

    // The saved entry's last reset, once the entry is read.
    fn ai_reset_at(&self) -> Option<u64> {
        match &self.ai.state {
            PolicyState::Ready(entry) => Some(entry.reset_at()),
            PolicyState::Loading | PolicyState::Unreadable(_) => None,
        }
    }

    // When the tuned values were last voided, under the Reset button.
    fn reset_line(&self, cx: &App) -> Option<AnyElement> {
        let says = match self.ai_reset_at()? {
            0 => "Never reset".to_owned(),
            at => format!("Last reset {}", ai_settings::log_time_in(at, &self.ai.tz)),
        };
        Some(
            div()
                .id("settings-ai-reset-at")
                .role(Role::Label)
                .aria_label(SharedString::from(says.clone()))
                .test_support()
                .text_sm()
                .text_color(theme::dim(cx))
                .child(says)
                .into_any_element(),
        )
    }

    // The tuning switch, checked from the saved entry and inert until that entry is read.
    fn ai_switch(&self, cx: &mut Context<Self>) -> AnyElement {
        // With the edits on their way, so a second quick click undoes the first.
        let entry = self.ai.seen();
        let ready = entry.is_some();
        let on = entry.is_some_and(|e| e.enabled());
        let view = cx.entity();
        Checkbox::new("settings-ai-enabled")
            .label("Let the AI tune its limits")
            .checked(on)
            .disabled(!ready)
            .on_click(move |checked: &bool, window, cx| {
                let on = *checked;
                view.update(cx, |v, cx| v.ai_edit(PolicyEdit::Enabled(on), window, cx));
            })
            .into_any_element()
    }

    // One ceiling: its name, the field, and the range it may take; a narrow window puts the
    // range under the field so it wraps by words. Enter stays in the field rather than
    // reaching the dialog's Confirm, which would close Settings.
    fn ceiling_line(
        &self,
        limit: Limit,
        name: &'static str,
        input: &Entity<InputState>,
        narrow: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let key = limit.policy_key();
        let hint = ai_settings::ceiling_hint(limit);
        // Drawn like the font-size field, so the dialog's number fields match.
        let theme = cx.theme();
        let (border, radius, fill) = (theme.border, theme.radius, theme::editor_fill(cx));
        let field = h_flex()
            .id(SharedString::from(format!("settings-ai-ceiling-{key}")))
            .role(Role::Group)
            .aria_label(name)
            .test_support()
            .on_action(cx.listener(|_, _: &Confirm, _, _| {}))
            .flex_none()
            .w(px(112.))
            .child(
                NumberInput::new(input)
                    .accessibility_label(name)
                    .stepper(false)
                    .disabled(!self.ai.ready())
                    .small()
                    .h(px(32.))
                    .border_color(border)
                    .rounded(radius)
                    .bg(fill),
            );
        let hint = div()
            .id(SharedString::from(format!("settings-ai-hint-{key}")))
            .role(Role::Label)
            .aria_label(SharedString::from(hint.clone()))
            .test_support()
            .min_w_0()
            .text_xs()
            .text_color(theme::dim(cx))
            .child(hint);
        let head = h_flex()
            .gap_3()
            .child(div().w(px(112.)).flex_none().text_sm().child(name))
            .child(field);
        if narrow {
            v_flex()
                .gap_1()
                .py(px(4.))
                .child(head)
                .child(hint)
                .into_any_element()
        } else {
            head.py(px(4.)).child(hint).into_any_element()
        }
    }

    // A lock: the AI may not change `limit` at all while it is checked.
    fn lock_box(&self, limit: Limit, label: String, cx: &mut Context<Self>) -> AnyElement {
        let entry = self.ai.seen();
        let ready = entry.is_some();
        let on = entry.is_some_and(|e| e.locked(limit));
        let view = cx.entity();
        Checkbox::new(SharedString::from(format!(
            "settings-ai-lock-{}",
            limit.policy_key()
        )))
        .label(label.clone())
        .accessibility_label(label)
        .checked(on)
        .disabled(!ready)
        .on_click(move |checked: &bool, window, cx| {
            let on = *checked;
            view.update(cx, |v, cx| {
                v.ai_edit(PolicyEdit::Locked(limit, on), window, cx)
            });
        })
        .into_any_element()
    }

    // Why the page cannot save, or else why the last save failed, under the switch. An
    // unreadable file already explains a failed save, so only one of the two shows.
    fn ai_status(&self, cx: &App) -> Option<AnyElement> {
        match &self.ai.state {
            PolicyState::Unreadable(e) => Some(status_line(
                "settings-ai-unreadable",
                format!(
                    "ai_policy.json could not be read: {e}. Fix or delete the file; nothing is saved until then."
                ),
                cx,
            )),
            PolicyState::Loading | PolicyState::Ready(_) => self
                .ai
                .error
                .clone()
                .map(|says| status_line("settings-ai-error", says, cx)),
        }
    }

    // The note above the AI rows when no workspace is open, so the empty rows explain themselves.
    pub(super) fn ai_page_note(&self, cx: &App) -> Option<AnyElement> {
        let says = "Open a workspace to set what the AI may tune.";
        (!self.ai.has_workspace()).then(|| {
            div()
                .id("settings-ai-no-workspace")
                .role(Role::Label)
                .aria_label(says)
                .test_support()
                .text_sm()
                .text_color(theme::dim(cx))
                .child(says)
                .into_any_element()
        })
    }
}

// A toast that something was not saved.
fn warn(text: String, window: &mut Window, cx: &mut App) {
    let kind = NoticeKind::Warning;
    ui::notice(window, cx, Notice { text, kind });
}

// One always-on safeguard: a lock and its sentence, plain text with nothing to click.
fn safety_line(part: &str, says: &'static str, cx: &App) -> AnyElement {
    let dim = theme::dim(cx);
    div()
        .id(SharedString::from(format!("settings-ai-safety-{part}")))
        .role(Role::Label)
        .aria_label(says)
        .test_support()
        .flex()
        .items_center()
        .gap_2()
        .py(px(6.))
        .text_sm()
        .text_color(dim)
        .child(ui::icon(Icons::Lock, px(12.), dim))
        .child(div().min_w_0().child(says))
        .into_any_element()
}

// The production connections, which the AI may only tighten whatever the locks say.
fn production_line(says: &str, cx: &App) -> AnyElement {
    let says = says.to_owned();
    div()
        .id("settings-ai-production")
        .role(Role::Label)
        .aria_label(SharedString::from(says.clone()))
        .test_support()
        .text_sm()
        .text_color(theme::dim(cx))
        .child(says)
        .into_any_element()
}

// A sentence about the policy file, in the warning colour.
fn status_line(id: &'static str, says: String, cx: &App) -> AnyElement {
    div()
        .id(id)
        .role(Role::Label)
        .aria_label(SharedString::from(says.clone()))
        .test_support()
        .text_sm()
        .text_color(cx.theme().warning)
        .child(says)
        .into_any_element()
}
