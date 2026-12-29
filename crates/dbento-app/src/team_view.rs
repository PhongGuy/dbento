//! What the app shows of a team sync: the status-bar chip with its retry, and the panel
//! listing why the server refused a push, the question before many files are deleted for the
//! team, and a banner per conflicted file.

use std::collections::HashSet;

use dbento_core::{ConflictKind, OpenConflict, Refusal, SyncError, SyncState};
use gpui_kit::component::button::Button;
use gpui_kit::component::{ActiveTheme as _, Sizable as _, h_flex, v_flex};
use gpui_kit::{
    AnyElement, App, ElementId, Entity, InteractiveElement as _, IntoElement, ParentElement as _,
    Role, StatefulInteractiveElement as _, Styled as _, TestSupportExt as _, px,
};

use crate::explorer::part_id;
use crate::shell::Shell;
use crate::team::{TeamSession, TeamView};
use crate::team_dialog::TeamDialogMode;
use crate::update_banner::label;
use crate::{theme, ui};

/// The chip's text for `view`; "Connecting" before the sync has reported.
pub fn chip_label(view: Option<&TeamView>) -> String {
    let Some(view) = view else {
        return "Connecting".to_owned();
    };
    // Where saves pile up locally, the chip says how many have not reached the server.
    let with_unsent = |word: &str| match view.unpushed {
        0 => word.to_owned(),
        n => format!("{word}, {n} not sent"),
    };
    #[allow(
        clippy::wildcard_enum_match_arm,
        reason = "SyncState is non_exhaustive; a state added later reads as a plain sync"
    )]
    match &view.state {
        SyncState::Synced => "Synced".to_owned(),
        SyncState::Committing => "Saving".to_owned(),
        SyncState::Pulling => "Pulling".to_owned(),
        SyncState::Pushing => "Pushing".to_owned(),
        SyncState::Offline => with_unsent("Offline"),
        SyncState::ReadOnly if view.note.is_some() => "Read only, not following".to_owned(),
        SyncState::ReadOnly => "Read only".to_owned(),
        SyncState::SignedOut => with_unsent("Signed out"),
        SyncState::GitMissing => "Git not found".to_owned(),
        SyncState::Busy => "Busy".to_owned(),
        SyncState::Refused(_) => "Push refused".to_owned(),
        SyncState::Conflicted(open) => {
            let files: HashSet<&str> = open.iter().map(|c| c.path.as_str()).collect();
            match files.len() {
                1 => "Conflict in 1 file".to_owned(),
                n => format!("Conflicts in {n} files"),
            }
        }
        SyncState::Failed(_) => "Sync failed".to_owned(),
        SyncState::Unconfirmed(_) => "Confirm deletes".to_owned(),
        SyncState::BackBlocked { .. } => "Files in the way".to_owned(),
        _ => "Syncing".to_owned(),
    }
}

/// The chip's tooltip: a failure's reason, the open question, or why a read-only folder is not
/// following.
pub fn chip_detail(view: &TeamView) -> Option<String> {
    #[allow(
        clippy::wildcard_enum_match_arm,
        reason = "only three states carry a detail; every other one has none"
    )]
    match &view.state {
        SyncState::Failed(why) => Some(why.clone()),
        SyncState::Unconfirmed(asked) => Some(asked.to_string()),
        SyncState::ReadOnly => view.note.clone(),
        _ => None,
    }
}

/// The signed-out chip's tooltip when the server did not revoke the old token.
pub const NOT_REVOKED: &str = "Signed out here, but the server did not revoke the old session token. Revoke it on the server.";

/// The chip's tooltip: chip_detail, or while signed out the sign-out's revoke note.
pub fn chip_tooltip(view: Option<&TeamView>, revoke_note: Option<&str>) -> Option<String> {
    let view = view?;
    if view.state == SyncState::SignedOut {
        revoke_note.map(str::to_owned)
    } else {
        chip_detail(view)
    }
}

/// Whether a retry can help: the server, the lock or git may be back, or the failure passed.
pub fn retry_offered(state: &SyncState) -> bool {
    matches!(
        state,
        SyncState::Offline | SyncState::Busy | SyncState::Failed(_) | SyncState::GitMissing
    )
}

/// `team-status` (ui::chip, named by its label, tooltip from chip_tooltip) and, when
/// retry_offered, a `team-status-retry` button that calls `TeamSession::retry`. While signed
/// out, clicking the chip opens the sign-in dialog for the binding's account.
pub fn chip(shell: &Entity<Shell>, session: &Entity<TeamSession>, cx: &App) -> AnyElement {
    let view = session.read(cx).view();
    let says = chip_label(view);
    let detail = chip_tooltip(view, session.read(cx).revoke_note());
    let retry = view.is_some_and(|v| retry_offered(&v.state));
    let signed_out = view.is_some_and(|v| v.state == SyncState::SignedOut);
    let mut chip = ui::chip_base(cx)
        .id("team-status")
        .aria_label(says.clone())
        .child(says);
    if let Some(detail) = detail {
        chip = chip.tooltip(move |window, cx| theme::tooltip(detail.clone(), window, cx));
    }
    if signed_out {
        let record = session.read(cx).record();
        let mode = TeamDialogMode::SignIn {
            server: record.server.clone(),
            username: record.username.clone(),
        };
        let shell = shell.clone();
        chip = chip.cursor_pointer().on_click(move |_, window, cx| {
            shell.update(cx, |s, cx| s.open_team_dialog(mode.clone(), window, cx));
        });
    }
    let retry = retry.then(|| {
        let session = session.clone();
        ui::secondary(Button::new("team-status-retry"))
            .xsmall()
            .label("Retry")
            .on_click(move |_, _, cx| session.read(cx).retry())
    });
    h_flex()
        .flex_none()
        .gap_1()
        .child(chip.test_support())
        .children(retry)
        .into_any_element()
}

/// The panel's heading: a refusal of findings asks for fixes; a server failure only reports.
pub fn refusal_title(refusal: &Refusal) -> &'static str {
    if refusal.is_server_error() {
        "The server could not take the push:"
    } else {
        "The server refused the push. Fix these and save:"
    }
}

/// While the state is Refused: `team-refusal` (Role::Alert), a title `team-refusal-title`,
/// one label per `Refusal::rows()` entry in order with id `part_id("team-refusal-row", "<ix>")`,
/// and `team-refusal-retry` calling `TeamSession::retry`. None otherwise.
pub fn refusal_panel(session: &Entity<TeamSession>, cx: &App) -> Option<AnyElement> {
    let SyncState::Refused(refusal) = &session.read(cx).view()?.state else {
        return None;
    };
    let fg = cx.theme().foreground;
    let rows = refusal
        .rows()
        .into_iter()
        .enumerate()
        .map(|(ix, row)| label(part_id("team-refusal-row", &ix.to_string()), row, fg));
    let session = session.clone();
    let retry = ui::secondary(Button::new("team-refusal-retry"))
        .small()
        .label("Retry")
        .on_click(move |_, _, cx| session.read(cx).retry());
    let panel = h_flex()
        .id("team-refusal")
        .role(Role::Alert)
        .test_support()
        .min_h(px(32.))
        .py_1()
        .flex_none()
        .items_start()
        .gap_2()
        .px_3()
        .border_b_1()
        .border_color(cx.theme().border)
        .bg(cx.theme().secondary)
        .text_sm()
        .child(
            v_flex()
                .flex_1()
                .min_w_0()
                .gap_0p5()
                .child(label(
                    "team-refusal-title",
                    refusal_title(refusal).to_owned(),
                    cx.theme().danger,
                ))
                .children(rows),
        )
        .child(retry);
    Some(panel.into_any_element())
}

/// While missing files wait for the viewer: `team-deletes` (Role::Alert) with what is said as
/// `team-deletes-text`. The question has its answers `team-deletes-back` and
/// `team-deletes-confirm`; a bring back that was blocked has `team-deletes-retry`. None otherwise.
pub fn deletes_banner(session: &Entity<TeamSession>, cx: &App) -> Option<AnyElement> {
    let bring_back = |id: &'static str, says: &'static str| {
        let team = session.clone();
        ui::secondary(Button::new(id))
            .small()
            .label(says)
            .on_click(move |_, _, cx| team.read(cx).bring_back())
    };
    #[allow(
        clippy::wildcard_enum_match_arm,
        reason = "only these two states wait for the viewer over missing files"
    )]
    let (says, buttons) = match &session.read(cx).view()?.state {
        SyncState::Unconfirmed(asked) => {
            let back = if asked.missing() == 1 {
                "Bring it back"
            } else {
                "Bring them back"
            };
            // The yes is to the question on screen, not to whatever is missing by then.
            let (team, files) = (session.clone(), asked.clone());
            let confirm = ui::secondary(Button::new("team-deletes-confirm"))
                .small()
                .label(if asked.paths().is_empty() {
                    "Sync anyway"
                } else {
                    "Delete for everyone"
                })
                .on_click(move |_, _, cx| team.read(cx).delete_for_everyone(&files));
            let back = bring_back("team-deletes-back", back);
            (asked.to_string(), vec![back, confirm])
        }
        SyncState::BackBlocked { paths } => {
            let blocked = SyncError::BackBlocked {
                paths: paths.clone(),
            };
            let retry = bring_back("team-deletes-retry", "Try again");
            (blocked.to_string(), vec![retry])
        }
        _ => return None,
    };
    let theme = cx.theme();
    let banner = h_flex()
        .id("team-deletes")
        .role(Role::Alert)
        .test_support()
        .min_h(px(32.))
        .py_1()
        .flex_none()
        .items_start()
        .gap_2()
        .px_3()
        .border_b_1()
        .border_color(theme.border)
        .bg(theme.secondary)
        .text_sm()
        // The text takes the room the buttons leave and wraps there.
        .child(v_flex().flex_1().min_w_0().child(label(
            "team-deletes-text",
            says,
            theme.foreground,
        )))
        .child(h_flex().flex_none().gap_2().children(buttons));
    Some(banner.into_any_element())
}

/// The banner line for conflicted `path`: where the server's side and mine each went.
pub fn conflict_text(path: &str, kind: ConflictKind) -> String {
    #[allow(
        clippy::wildcard_enum_match_arm,
        reason = "ConflictKind is non_exhaustive; a kind added later reads as both changed"
    )]
    match kind {
        ConflictKind::DeletedLocally => format!(
            "{path} was deleted here and changed on the server. The server's version is back."
        ),
        ConflictKind::DeletedRemotely => {
            format!("{path} was deleted on the server and changed here. Yours is saved.")
        }
        _ => format!(
            "{path} changed here and on the server. The server's version is open; yours is saved."
        ),
    }
}

/// The key of the `at`th of the `open` conflicts for `part_id`: its path, and for an older version
/// of a path its code too, so that a row keeps its id while others come and go.
pub fn conflict_key(open: &[OpenConflict], at: usize) -> String {
    let conflict = &open[at];
    if open[..at].iter().any(|c| c.path == conflict.path) {
        format!("{}#{}", conflict.path, conflict.code)
    } else {
        conflict.path.clone()
    }
}

/// One row per open conflict while the state is Conflicted, all keyed by [`conflict_key`] with
/// `part_id`: row `team-conflict`, text `team-conflict-text`, buttons `team-conflict-reload`,
/// `team-conflict-keep`, `team-conflict-compare`.
pub fn conflict_banners(
    shell: &Entity<Shell>,
    session: &Entity<TeamSession>,
    cx: &App,
) -> Vec<AnyElement> {
    let open = session.read(cx).conflicts();
    let theme = cx.theme();
    open.iter()
        .enumerate()
        .map(|(at, conflict)| {
            let path = conflict_key(open, at);
            // Reload keeps the server's file already on disk and drops the saved copy; Keep
            // mine puts the copy back and pushes it. Either way the settle rereads open tabs.
            let reload = {
                let (session, conflict) = (session.clone(), conflict.clone());
                button(part_id("team-conflict-reload", &path), "Reload")
                    .on_click(move |_, _, cx| session.read(cx).take_theirs(&conflict))
            };
            let keep = {
                let (session, conflict) = (session.clone(), conflict.clone());
                button(part_id("team-conflict-keep", &path), "Keep mine")
                    .on_click(move |_, _, cx| session.read(cx).keep_mine(&conflict))
            };
            let compare = {
                let (shell, conflict) = (shell.clone(), conflict.clone());
                button(part_id("team-conflict-compare", &path), "Compare").on_click(
                    move |_, window, cx| {
                        let conflict = conflict.clone();
                        shell.update(cx, |s, cx| s.ask_team_compare(conflict, window, cx));
                    },
                )
            };
            h_flex()
                .id(part_id("team-conflict", &path))
                .role(Role::Status)
                .test_support()
                // A narrow window wraps the row onto more lines instead of clipping its actions.
                .min_h(px(32.))
                .py_1()
                .flex_wrap()
                .flex_none()
                .gap_2()
                .px_3()
                .border_b_1()
                .border_color(theme.border)
                .bg(theme.secondary)
                .text_sm()
                .child(label(
                    part_id("team-conflict-text", &path),
                    conflict_text(&conflict.path, conflict.kind),
                    theme.foreground,
                ))
                .child(reload)
                .child(compare)
                .child(keep)
                .into_any_element()
        })
        .collect()
}

fn button(id: ElementId, text: &'static str) -> Button {
    ui::secondary(Button::new(id)).small().label(text)
}
