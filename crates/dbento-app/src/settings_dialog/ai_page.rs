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
    AnyElement, App, AppContext as _, Context, Entity, Focusable as _, InteractiveElement as _,
    IntoElement as _, ParentElement as _, Role, SharedString, StatefulInteractiveElement as _,
    Styled as _, Subscription, Task, TestSupportExt as _, Window, div, px,
};

use super::SettingsView;
use crate::ai_settings::{self, AiPageContext, EditQueue, QueuedEdit};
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

/// The AI page's state: the workspace it works on, if one is open, and its saved entry.
pub(super) struct AiPage {
    context: Option<AiPageContext>,
    state: PolicyState,
    /// The last failed save, kept until an edit succeeds.
    error: Option<String>,
    /// The disk-order stamp of the newest result shown; an older one arriving later is stale.
    applied: u64,
    load: Option<Task<()>>,
    /// One field per entry of `CEILINGS`; empty with no workspace open.
    ceilings: Vec<Entity<InputState>>,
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
                .map(|_| cx.new(|cx| InputState::new(window, cx)))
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
        AiPage {
            context,
            state: PolicyState::Loading,
            error: None,
            applied: 0,
            load: None,
            ceilings,
            queue: Arc::default(),
            pending: Vec::new(),
            last_edit: 0,
            production,
            log: LogState::Loading,
            log_load: None,
            tz: jiff::tz::TimeZone::system(),
        }
    }

    // A ceiling field commits on Enter or blur only, so a half-typed value is never saved.
    pub(super) fn subscribe(
        &self,
        window: &mut Window,
        cx: &mut Context<SettingsView>,
    ) -> Vec<Subscription> {
        CEILINGS
            .iter()
            .zip(&self.ceilings)
            .map(|(&(limit, _), input)| {
                cx.subscribe_in(input, window, move |this, _, e: &InputEvent, window, cx| {
                    if matches!(e, InputEvent::PressEnter { .. } | InputEvent::Blur) {
                        this.ai_commit_ceiling(limit, window, cx);
                    }
                })
            })
            .collect()
    }

    pub(super) fn ceiling_input(&self, limit: Limit) -> Option<Entity<InputState>> {
        CEILINGS
            .iter()
            .position(|&(l, _)| l == limit)
            .and_then(|ix| self.ceilings.get(ix).cloned())
    }

    // The entry as the user has it before them: what was read, with this page's own edits still
    // on their way. `None` until the entry is read.
    fn seen(&self) -> Option<WorkspacePolicy> {
        let PolicyState::Ready(entry) = &self.state else {
            return None;
        };
        let on_the_way = self.pending.iter().map(|&(_, edit)| edit);
        Some(on_the_way.fold(entry.clone(), |seen, edit| seen.with(edit)))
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
                v.ai_show_ceilings(None, window, cx);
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
    /// after this page's earlier edits. Results apply in the order they reached the disk. A
    /// failure shows inline and as a toast, then re-reads what the file holds. A ceiling's field
    /// takes the saved value even while it has focus.
    pub(super) fn ai_edit(
        &mut self,
        edit: PolicyEdit,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(seen) = self.ai.seen() else {
            return;
        };
        let Some((paths, dir)) = self
            .ai
            .context
            .as_ref()
            .and_then(|c| c.dir().map(|d| (c.paths().clone(), d.to_path_buf())))
        else {
            return;
        };
        self.ai.last_edit += 1;
        let id = self.ai.last_edit;
        self.ai.pending.push((id, edit));
        self.ai.queue.push(QueuedEdit { id, seen, edit });
        let queue = Arc::clone(&self.ai.queue);
        let job = cx.background_spawn(async move { queue.run_next(&paths, &dir) });
        cx.spawn_in(window, async move |this, cx| {
            let Some((ran, got)) = job.await else {
                return;
            };
            let _ = this.update_in(cx, |v, window, cx| {
                v.ai.pending.retain(|&(id, _)| id != ran.id);
                let echo = match ran.edit {
                    PolicyEdit::Ceiling(limit, _) => Some(limit),
                    _ => None,
                };
                let newest = v.ai.newest(got.stamp);
                match got.result {
                    Ok(entry) if newest => {
                        v.ai.state = PolicyState::Ready(entry);
                        v.ai.error = None;
                        v.ai_show_ceilings(echo, window, cx);
                    }
                    Ok(_) => return,
                    Err(e) => {
                        let text = e.to_string();
                        // A failure older than a shown success still toasts, but the newer
                        // entry stands and needs no re-read.
                        if newest {
                            v.ai.error = Some(text.clone());
                            v.ai_load(window, cx);
                        }
                        ui::notice(
                            window,
                            cx,
                            Notice {
                                text,
                                kind: NoticeKind::Warning,
                            },
                        );
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    // A typed ceiling is saved only when it parses and differs from the saved one; otherwise
    // the field goes back to the saved value.
    fn ai_commit_ceiling(&mut self, limit: Limit, window: &mut Window, cx: &mut Context<Self>) {
        let (PolicyState::Ready(entry), Some(input)) =
            (&self.ai.state, self.ai.ceiling_input(limit))
        else {
            return;
        };
        let typed = ai_settings::parse_ceiling(limit, &input.read(cx).value());
        match typed {
            Some(value) if Some(value) != entry.ceiling(limit) => {
                self.ai_edit(PolicyEdit::Ceiling(limit, value), window, cx);
            }
            _ => self.ai_show_ceilings(Some(limit), window, cx),
        }
    }

    // Each ceiling field shows the saved value, except a focused one being typed in; `echo`, the
    // field just committed, takes it anyway. An unreadable file has no saved values, so every
    // field empties. `set_value` emits no change, so this cannot loop.
    fn ai_show_ceilings(&self, echo: Option<Limit>, window: &mut Window, cx: &mut App) {
        let entry = match &self.ai.state {
            PolicyState::Ready(entry) => entry,
            PolicyState::Unreadable(_) => {
                for input in &self.ai.ceilings {
                    if !input.read(cx).value().is_empty() {
                        input.update(cx, |s, cx| s.set_value("", window, cx));
                    }
                }
                return;
            }
            PolicyState::Loading => return,
        };
        for (&(limit, _), input) in CEILINGS.iter().zip(&self.ai.ceilings) {
            let Some(saved) = entry.ceiling(limit) else {
                continue;
            };
            let typing = input.focus_handle(cx).is_focused(window);
            if typing && echo != Some(limit) {
                continue;
            }
            let shown = ai_settings::show_ceiling(limit, saved);
            if *input.read(cx).value() != *shown {
                input.update(cx, |s, cx| s.set_value(shown, window, cx));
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
                        |(&(limit, name), input)| self.ceiling_line(limit, name, input, narrow, cx),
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
        let (on, ready) = match &self.ai.state {
            PolicyState::Ready(entry) => (entry.enabled(), true),
            PolicyState::Loading | PolicyState::Unreadable(_) => (false, false),
        };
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
        let (on, ready) = match &self.ai.state {
            PolicyState::Ready(entry) => (entry.locked(limit), true),
            PolicyState::Loading | PolicyState::Unreadable(_) => (false, false),
        };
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
