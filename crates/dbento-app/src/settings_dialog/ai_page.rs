//! The AI page of Settings: what an AI client may tune about its own MCP limits in the open
//! workspace. Its rows come from the settings table like every page's; the page draws inside
//! the dialog's scrolling body and never scrolls on its own.

use dbento_core::{AiTuningPolicy, WorkspacePolicy};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::{ActiveTheme as _, Disableable as _, v_flex};
use gpui_kit::{
    AnyElement, App, AppContext as _, Context, InteractiveElement as _, IntoElement as _,
    ParentElement as _, Role, SharedString, StatefulInteractiveElement as _, Styled as _, Task,
    TestSupportExt as _, Window, div, px,
};

use super::SettingsView;
use crate::ai_settings::{self, AiPageContext};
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

/// Where the workspace's saved entry stands; only `Ready` lets a control write.
enum PolicyState {
    Loading,
    Ready(WorkspacePolicy),
    Unreadable(String),
}

/// The AI page's state: the workspace it works on, if one is open, and its saved entry.
pub(super) struct AiPage {
    context: Option<AiPageContext>,
    state: PolicyState,
    /// The last failed save, kept until an edit succeeds.
    error: Option<String>,
    /// Numbers every load and edit in issue order, so a result older than one already shown
    /// is dropped instead of showing a stale entry.
    issued: u64,
    applied: u64,
    load: Option<Task<()>>,
}

impl AiPage {
    pub(super) fn new(context: Option<AiPageContext>) -> AiPage {
        AiPage {
            context,
            state: PolicyState::Loading,
            error: None,
            issued: 0,
            applied: 0,
            load: None,
        }
    }

    // A page over no workspace has nothing to tune; only the fixed safeguards show.
    fn has_workspace(&self) -> bool {
        self.context.as_ref().and_then(AiPageContext::dir).is_some()
    }
}

impl SettingsView {
    /// Reads the workspace's saved entry off the UI thread; a file that cannot be read leaves
    /// the page disabled. Without a workspace there is nothing to read.
    pub(super) fn ai_load(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some((path, dir)) = self.ai.context.as_ref().and_then(|c| {
            c.dir()
                .map(|d| (c.paths().ai_policy.clone(), d.to_path_buf()))
        }) else {
            return;
        };
        self.ai.issued += 1;
        let n = self.ai.issued;
        let job = cx.background_spawn(async move {
            AiTuningPolicy::read(&path)
                .map(|p| p.workspace(&dir))
                .map_err(|e| e.to_string())
        });
        self.ai.load = Some(cx.spawn_in(window, async move |this, cx| {
            let got = job.await;
            let _ = this.update(cx, |v, cx| {
                if n < v.ai.applied {
                    return;
                }
                v.ai.applied = n;
                v.ai.state = match got {
                    Ok(entry) => PolicyState::Ready(entry),
                    Err(e) => PolicyState::Unreadable(e),
                };
                cx.notify();
            });
        }));
    }

    /// Applies `f` to the workspace's entry as a delta of the file on disk, on the background
    /// executor. A failure shows inline and as a toast, then re-reads what the file holds.
    pub(super) fn ai_edit(
        &mut self,
        f: impl FnOnce(&mut WorkspacePolicy) + Send + 'static,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !matches!(self.ai.state, PolicyState::Ready(_)) {
            return;
        }
        let Some((paths, dir)) = self
            .ai
            .context
            .as_ref()
            .and_then(|c| c.dir().map(|d| (c.paths().clone(), d.to_path_buf())))
        else {
            return;
        };
        self.ai.issued += 1;
        let n = self.ai.issued;
        let job = cx.background_spawn(async move {
            ai_settings::edit(&paths, &dir, f).map_err(|e| e.to_string())
        });
        cx.spawn_in(window, async move |this, cx| {
            let got = job.await;
            let _ = this.update_in(cx, |v, window, cx| match got {
                Ok(entry) => {
                    if n < v.ai.applied {
                        return;
                    }
                    v.ai.applied = n;
                    v.ai.state = PolicyState::Ready(entry);
                    v.ai.error = None;
                    cx.notify();
                }
                Err(e) => {
                    let text = format!("The AI settings were not saved: {e}");
                    v.ai.error = Some(text.clone());
                    ui::notice(
                        window,
                        cx,
                        Notice {
                            text,
                            kind: NoticeKind::Warning,
                        },
                    );
                    v.ai_load(window, cx);
                    cx.notify();
                }
            });
        })
        .detach();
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
            _ => Self::row_with(entry, div(), None, narrow, cx),
        }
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
                view.update(cx, |v, cx| {
                    v.ai_edit(move |e| e.set_enabled(on), window, cx)
                });
            })
            .into_any_element()
    }

    // Why the page cannot save, or why the last save failed, under the switch.
    fn ai_status(&self, cx: &App) -> Option<AnyElement> {
        let unreadable = match &self.ai.state {
            PolicyState::Unreadable(e) => Some(format!(
                "ai_policy.json could not be read: {e}. Fix or delete the file; nothing is saved until then."
            )),
            PolicyState::Loading | PolicyState::Ready(_) => None,
        };
        let lines: Vec<AnyElement> = [
            ("settings-ai-unreadable", unreadable),
            ("settings-ai-error", self.ai.error.clone()),
        ]
        .into_iter()
        .filter_map(|(id, says)| says.map(|says| status_line(id, says, cx)))
        .collect();
        (!lines.is_empty()).then(|| v_flex().gap_1().children(lines).into_any_element())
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
