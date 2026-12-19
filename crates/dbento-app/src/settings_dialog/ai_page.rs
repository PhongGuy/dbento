//! The AI page of Settings: what an AI client may tune about its own MCP limits in the open
//! workspace. Its rows come from the settings table like every page's; the page draws inside
//! the dialog's scrolling body and never scrolls on its own.

use gpui_kit::component::v_flex;
use gpui_kit::{
    AnyElement, App, InteractiveElement as _, IntoElement as _, ParentElement as _, Role,
    SharedString, StatefulInteractiveElement as _, Styled as _, TestSupportExt as _, div, px,
};

use super::SettingsView;
use crate::ai_settings::AiPageContext;
use crate::settings_index::SettingEntry;
use crate::theme;
use crate::ui::{self, Icons};

// The safeguards no policy can loosen: an id fragment and the sentence the row reads.
const SAFETY: [(&str, &str); 4] = [
    (
        "readonly",
        "AI queries always run in a read-only session. Always on.",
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

/// The AI page's state: the workspace it works on, if one is open.
pub(super) struct AiPage {
    context: Option<AiPageContext>,
}

impl AiPage {
    pub(super) fn new(context: Option<AiPageContext>) -> AiPage {
        AiPage { context }
    }

    // A page over no workspace has nothing to tune; only the fixed safeguards show.
    fn has_workspace(&self) -> bool {
        self.context.as_ref().and_then(AiPageContext::dir).is_some()
    }
}

impl SettingsView {
    // An `ai-*` row: its label and description, with the safeguards listed under the safety row.
    pub(super) fn ai_row(&self, entry: &SettingEntry, narrow: bool, cx: &App) -> AnyElement {
        let row = Self::row(entry, div(), narrow, cx);
        if entry.key != "ai-safety" {
            return row;
        }
        v_flex()
            .child(row)
            .children(
                SAFETY
                    .iter()
                    .map(|(part, says)| safety_line(part, says, cx)),
            )
            .into_any_element()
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
