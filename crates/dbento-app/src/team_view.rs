//! What the app shows of a team sync: the status-bar chip with its retry, the panel listing why
//! the server refused a push, the banner of any other failure, the question before many files are
//! deleted or emptied for the team, a row per saved version of a conflicted file, the question about
//! files that a rule kept here until it went, and a quiet row per reason files stay on this machine.

use std::collections::HashSet;
use std::path::Path;

use dbento_core::{
    ConflictKind, HeldBack, LeftOut, LeftOutWhy, OpenConflict, Refusal, SubmoduleMove,
    SubmoduleThere, SyncError, SyncState, display_key,
};
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::scroll::ScrollbarAxis;
use gpui_kit::component::{ActiveTheme as _, Sizable as _, h_flex, v_flex};
use gpui_kit::{
    AnyElement, App, ClipboardItem, ElementId, Entity, Hsla, InteractiveElement as _, IntoElement,
    ParentElement as _, Role, StatefulInteractiveElement as _, Styled as _, TestSupportExt as _,
    Window, px,
};

use crate::confirm::{Ask, Choice, ask};
use crate::explorer::part_id;
use crate::scroll::ScrollArea as _;
use crate::shell::Shell;
use crate::team::{TeamSession, TeamView};
use crate::team_dialog::TeamDialogMode;
use crate::ui::Icons;
use crate::update_banner::{banner_row, label};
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
    let files: HashSet<&str> = view.conflicts.iter().map(|c| c.path.as_str()).collect();
    #[allow(
        clippy::wildcard_enum_match_arm,
        reason = "SyncState is non_exhaustive; a state added later reads as a plain sync"
    )]
    match &view.state {
        SyncState::Synced | SyncState::ReadOnly if !files.is_empty() => match files.len() {
            1 => "Conflict in 1 file".to_owned(),
            n => format!("Conflicts in {n} files"),
        },
        SyncState::Synced if view.waiting => "Not synced yet".to_owned(),
        SyncState::Synced => {
            let left = view.left_out.iter().map(|left| left.paths.len());
            let held = view.held_back.iter().map(|held| held.paths().len());
            match left.chain(held).sum::<usize>() {
                0 => "Synced".to_owned(),
                n => format!("Synced, {n} only here"),
            }
        }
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
        SyncState::Failed(_) => "Sync failed".to_owned(),
        SyncState::Unconfirmed(asked) if asked.only_deletes() => "Confirm deletes".to_owned(),
        SyncState::Unconfirmed(_) => "Confirm changes".to_owned(),
        SyncState::BackBlocked { .. } => "Files in the way".to_owned(),
        _ => "Syncing".to_owned(),
    }
}

/// How many reasons files stay on this machine the tooltip names.
const TOLD: usize = 3;

/// The chip's tooltip: the open question, why a read-only folder is not following, or why files stay
/// on this machine, also where their row is hidden. A failure has its own banner.
pub fn chip_detail(view: &TeamView) -> Option<String> {
    #[allow(
        clippy::wildcard_enum_match_arm,
        reason = "only these states carry a detail; every other one has none"
    )]
    match &view.state {
        SyncState::Unconfirmed(asked) => Some(asked.to_string()),
        SyncState::ReadOnly => view.note.clone(),
        SyncState::Synced if !view.left_out.is_empty() || view.held_back.is_some() => {
            let held = view.held_back.iter().map(ToString::to_string);
            let left = view.left_out.iter().take(TOLD).map(ToString::to_string);
            let more = match view.left_out.len().saturating_sub(TOLD) {
                0 => None,
                1 => Some("and 1 more reason".to_owned()),
                n => Some(format!("and {n} more reasons")),
            };
            Some(held.chain(left).chain(more).collect::<Vec<_>>().join("\n"))
        }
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

/// Whether the chip offers a retry: the server, the lock or git may be back. A failure has its
/// Retry in the banner.
pub fn retry_offered(state: &SyncState) -> bool {
    matches!(
        state,
        SyncState::Offline | SyncState::Busy | SyncState::GitMissing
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

/// While the last failure is a refusal, whatever the state: `team-refusal` (Role::Alert), a title
/// `team-refusal-title`, one label per `Refusal::rows()` entry in order with id
/// `part_id("team-refusal-row", "<ix>")` in the scroll area `team-refusal-rows`, and
/// `team-refusal-retry` calling `TeamSession::retry`. None otherwise.
pub fn refusal_panel(session: &Entity<TeamSession>, cx: &App) -> Option<AnyElement> {
    let refusal = session.read(cx).view()?.failed.as_ref()?.refusal.as_ref()?;
    let fg = cx.theme().foreground;
    let rows = refusal
        .rows()
        .into_iter()
        .enumerate()
        .map(|(ix, row)| label(part_id("team-refusal-row", &ix.to_string()), row, fg));
    let retry = retry_button("team-refusal-retry", "Retry", session);
    let panel = banner_row("team-refusal", cx)
        .role(Role::Alert)
        .test_support()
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
                .child(bounded("team-refusal-rows", rows)),
        )
        .child(retry);
    Some(panel.into_any_element())
}

/// The most of a failure's text a banner shows before it scrolls: five lines, or five rows with the
/// space between them.
const REASON_HEIGHT: f32 = 98.;

/// `lines` as scroll area `id`, at most [`REASON_HEIGHT`] high so the window keeps its room.
fn bounded(id: impl Into<ElementId>, lines: impl IntoIterator<Item = AnyElement>) -> AnyElement {
    v_flex()
        .id(id)
        .test_support()
        .flex_none()
        .gap_0p5()
        .pr_3()
        .max_h(px(REASON_HEIGHT))
        .children(lines)
        .scrolls(ScrollbarAxis::Vertical)
        .always_shown()
        .into_any_element()
}

/// A failure's `text` without its empty lines, as label `id` in the scroll area `area`.
fn reason(
    area: impl Into<ElementId>,
    id: impl Into<ElementId>,
    text: &str,
    color: Hsla,
) -> AnyElement {
    let full: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
    bounded(area, [label(id, full.join("\n"), color)])
}

fn retry_button(id: &'static str, says: &'static str, session: &Entity<TeamSession>) -> Button {
    let session = session.clone();
    button(id.into(), says).on_click(move |_, _, cx| session.read(cx).retry())
}

/// While the last failure is no refusal, whatever the state: `team-failure` (Role::Alert) with the
/// reason as `team-failure-text`, and `team-failure-retry` calling `TeamSession::retry`, which only
/// dismisses it once the sync is well again. None otherwise.
pub fn failure_banner(session: &Entity<TeamSession>, cx: &App) -> Option<AnyElement> {
    let view = session.read(cx).view()?;
    let failed = view.failed.as_ref().filter(|f| f.refusal.is_none())?;
    let (text, says) = if failed.look {
        (failed.text.clone(), "Retry")
    } else if view.is_well() {
        (failed.text.clone(), "Dismiss")
    } else {
        (format!("Sync failed: {}", failed.text), "Retry")
    };
    let text = reason(
        "team-failure-reason",
        "team-failure-text",
        &text,
        cx.theme().foreground,
    );
    let banner = banner_row("team-failure", cx)
        .role(Role::Alert)
        .test_support()
        .child(v_flex().flex_1().min_w_0().child(text))
        .child(retry_button("team-failure-retry", says, session));
    Some(banner.into_any_element())
}

/// After a sign-out that failed: `team-sign-out-error` (Role::Alert) with the reason as
/// `team-sign-out-error-text`, and `team-sign-out-error-dismiss`. None otherwise.
pub fn sign_out_banner(session: &Entity<TeamSession>, cx: &App) -> Option<AnyElement> {
    let text = reason(
        "team-sign-out-error-reason",
        "team-sign-out-error-text",
        &format!("Cannot sign out: {}", session.read(cx).sign_out_error()?),
        cx.theme().foreground,
    );
    let session = session.clone();
    let dismiss = button("team-sign-out-error-dismiss".into(), "Dismiss")
        .on_click(move |_, _, cx| session.update(cx, |t, cx| t.set_sign_out_error(None, cx)));
    let banner = banner_row("team-sign-out-error", cx)
        .role(Role::Alert)
        .test_support()
        .child(v_flex().flex_1().min_w_0().child(text))
        .child(dismiss);
    Some(banner.into_any_element())
}

/// While missing or emptied files wait for the viewer: `team-deletes` (Role::Alert) with what is
/// said as `team-deletes-text` and, where that names only some of the files, all of them as
/// `team-deletes-files`, both in the scroll area `team-deletes-reason`. The question has its answers
/// `team-deletes-back` and `team-deletes-confirm`; a bring back that was blocked has
/// `team-deletes-retry`. None otherwise.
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
        reason = "only these two states wait for the viewer over missing or emptied files"
    )]
    let (says, files, buttons) = match &session.read(cx).view()?.state {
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
                .label(if asked.only_deletes() {
                    "Delete for everyone"
                } else {
                    "Sync anyway"
                })
                .on_click(move |_, _, cx| team.read(cx).delete_for_everyone(&files));
            let back = bring_back("team-deletes-back", back);
            let files = asked.is_cut().then(|| asked.list().join("\n"));
            (asked.to_string(), files, vec![back, confirm])
        }
        SyncState::BackBlocked { paths } => {
            let blocked = SyncError::BackBlocked {
                paths: paths.clone(),
            };
            let retry = bring_back("team-deletes-retry", "Try again");
            (blocked.to_string(), None, vec![retry])
        }
        _ => return None,
    };
    let color = cx.theme().foreground;
    let files = files.map(|files| label("team-deletes-files", files, color));
    let lines = [label("team-deletes-text", says, color)]
        .into_iter()
        .chain(files);
    let banner = banner_row("team-deletes", cx)
        .role(Role::Alert)
        .test_support()
        // The text takes the room the buttons leave and wraps there.
        .child(
            v_flex()
                .flex_1()
                .min_w_0()
                .child(bounded("team-deletes-reason", lines)),
        )
        .child(h_flex().flex_none().gap_2().children(buttons));
    Some(banner.into_any_element())
}

/// `team-held-back` (Role::Status), one row for the files that a rule kept here until it went: the
/// question as `team-held-back-text` with `team-held-back-keep` and `team-held-back-share`, which
/// first lists every file, or what the user has just kept, with `team-held-back-hide`. Shared files
/// that are not sent yet are told as `team-unsent-text`, and keep takes them back too. Whatever the
/// sync is doing, it stays, so nothing below moves. None otherwise.
pub fn held_back_row(session: &Entity<TeamSession>, cx: &App) -> Option<AnyElement> {
    let team = session.read(cx);
    let unsent = team.view()?.unsent.as_ref();
    let count = |held: &HeldBack| held.paths().len();
    let on_way = unsent.map_or(0, count);
    let keep = |files: usize| {
        let text = if files == 1 {
            "Keep it here"
        } else {
            "Keep them here"
        };
        let keep = session.clone();
        button("team-held-back-keep".into(), text)
            .on_click(move |_, _, cx| keep.read(cx).keep_here())
    };
    let way = unsent.map(|unsent| {
        label(
            "team-unsent-text",
            unsent.to_string(),
            cx.theme().foreground,
        )
    });
    let (says, buttons) = if let Some(held) = &team.view()?.held_back {
        let share_text = if count(held) == 1 {
            "Share it"
        } else {
            "Share them"
        };
        let keep = keep(count(held) + on_way);
        // The yes is to the files on screen, not to whatever waits by then.
        let (team, files) = (session.clone(), held.clone());
        let share = button("team-held-back-share".into(), share_text)
            .on_click(move |_, window, cx| ask_share(&team, files.clone(), window, cx));
        let says = label(
            "team-held-back-text",
            held.to_string(),
            cx.theme().foreground,
        );
        (Some(says), vec![keep, share])
    } else if on_way > 0 {
        (None, vec![keep(on_way)])
    } else {
        let kept = team.kept_here()?.to_string();
        let hide = session.clone();
        let hide = button("team-held-back-hide".into(), "Hide")
            .accessibility_label("Hide what was kept here")
            .on_click(move |_, _, cx| hide.update(cx, |t, cx| t.hide_kept_here(cx)));
        let says = label("team-held-back-text", kept, theme::dim(cx));
        (Some(says), vec![hide])
    };
    let text = bounded("team-held-back-reason", says.into_iter().chain(way));
    let row = banner_row("team-held-back", cx)
        .role(Role::Status)
        .test_support()
        .child(v_flex().flex_1().min_w_0().child(text))
        .child(h_flex().flex_none().gap_2().children(buttons));
    Some(row.into_any_element())
}

/// Lists every file of `held`, and shares them with the team once the user agrees.
fn ask_share(session: &Entity<TeamSession>, held: HeldBack, window: &mut Window, cx: &mut App) {
    let paths: Vec<String> = held.paths().iter().map(|path| display_key(path)).collect();
    let title = match paths.len() {
        1 => "Share this file with the team?".to_owned(),
        n => format!("Share these {n} files with the team?"),
    };
    let choice = |id, label: &'static str| Choice {
        id,
        label: label.into(),
        danger: false,
    };
    let reply = ask(
        Ask {
            title: title.into(),
            detail: Some(
                "This cannot be taken back: the team's history keeps what it gets.".into(),
            ),
            sql: Some(paths.join("\n").into()),
            language: "text",
            choices: vec![
                choice("team-share-cancel", "Cancel"),
                choice("team-share-confirm", "Share"),
            ],
            default: 0,
            cancel: 0,
        },
        window,
        cx,
    );
    let team = session.downgrade();
    cx.spawn(async move |cx| {
        if let Ok(1) = reply.recv().await {
            let _ = team.update(cx, |team, _| team.share(&held));
        }
    })
    .detach();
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

/// The banner line for a repository inside the workspace: what became of each side, and the
/// commands that send mine, as no button may touch it.
fn submodule_text(moved: &SubmoduleMove) -> String {
    let path = display_key(&moved.path);
    let short = |id: &str| id.chars().take(7).collect::<String>();
    let yours = moved.yours.as_deref().map(short);
    let what = match (&yours, &moved.there) {
        (Some(_), SubmoduleThere::Commit(_)) => "you and the team moved it to different commits.",
        (Some(_), _) => "you moved it while the team removed or replaced it.",
        (None, _) => "you removed it while the team moved it.",
    };
    let there = match &moved.there {
        SubmoduleThere::Commit(id) if moved.changed => {
            format!("It is at {} now, changed since this conflict", short(id))
        }
        SubmoduleThere::Commit(id) => format!("The team's {} is taken", short(id)),
        SubmoduleThere::File => "A file is there now".to_owned(),
        SubmoduleThere::Folder => "A folder of files is there now".to_owned(),
        SubmoduleThere::Nothing | _ => "Nothing is there now".to_owned(),
    };
    let there = match &yours {
        _ if moved.is_yours() => "Your side is there now".to_owned(),
        Some(yours) => format!("{there}; yours was {yours}"),
        None if moved.is_settled() => {
            format!("{there}, and the repository is removed as you had it")
        }
        None => there,
    };
    let how = if moved.is_yours() {
        "Sync, then press Got it.".to_owned()
    } else if moved.is_settled() {
        "Press Got it.".to_owned()
    } else if let Some(steps) = moved.to_use_yours("git") {
        format!(
            "To use yours, run {} in the workspace folder, sync, then press Got it. The commit \
             also takes whatever else is staged.",
            steps.join(", then ")
        )
    } else {
        let how = match (&moved.yours, &moved.there) {
            (None, _) => "commit its removal with git".to_owned(),
            (Some(id), SubmoduleThere::Commit(_)) => format!("commit {id} for it with git"),
            (Some(id), SubmoduleThere::Nothing) => add_again(id),
            (Some(id), _) => {
                format!("move what is there away and commit that, {}", add_again(id))
            }
        };
        format!("To use yours, {how}, sync, then press Got it.")
    };
    format!("{path} is a git repository inside this one, and {what} {there}. {how}")
}

/// How to have a repository at commit `id` again where the team has none. Without `--force` git
/// refuses while it still has the history of a checkout that was moved away.
fn add_again(id: &str) -> String {
    format!(
        "add the repository again with git submodule add --force, check out {id} in it, commit that"
    )
}

/// The most room, in pixels, that the rows of the conflicts take before they scroll.
pub const CONFLICTS_HEIGHT: f32 = 216.;

/// The most room, in pixels, that the rows of the files left out take before they scroll.
pub const LEFT_OUT_HEIGHT: f32 = 128.;

/// `team-left-out`, which scrolls past [`LEFT_OUT_HEIGHT`], with a row `team-left-out-row` for each
/// reason files stay on this machine: `team-left-out-text` and `team-left-out-hide`, keyed by place
/// with `part_id`. Whatever the sync is doing, they stay, so the window below does. None without any.
pub fn left_out_rows(session: &Entity<TeamSession>, cx: &App) -> Option<AnyElement> {
    let rows: Vec<AnyElement> = session
        .read(cx)
        .left_out()
        .enumerate()
        .map(|(at, left)| {
            let at = at.to_string();
            let (session, why) = (session.clone(), left.why.clone());
            let hide = button(part_id("team-left-out-hide", &at), "Hide")
                .accessibility_label(hide_name(left))
                .on_click(move |_, _, cx| {
                    session.update(cx, |t, cx| t.hide_left_out(why.clone(), cx));
                });
            let text = label(
                part_id("team-left-out-text", &at),
                left.to_string(),
                theme::dim(cx),
            );
            banner_row(part_id("team-left-out-row", &at), cx)
                .role(Role::Status)
                .test_support()
                .child(v_flex().flex_1().min_w_0().child(text))
                .child(hide)
                .into_any_element()
        })
        .collect();
    let list = v_flex()
        .id("team-left-out")
        .test_support()
        .flex_none()
        .max_h(px(LEFT_OUT_HEIGHT));
    (!rows.is_empty()).then(|| {
        list.children(rows)
            .scrolls(ScrollbarAxis::Vertical)
            .into_any_element()
    })
}

/// What the Hide button of `left` is read out as, since there may be several.
fn hide_name(left: &LeftOut) -> String {
    let about = match &left.why {
        LeftOutWhy::Rule { file, pattern, .. } => {
            format!("\"{}\" in {}", display_key(pattern), display_key(file))
        }
        LeftOutWhy::Link => "links".to_owned(),
        LeftOutWhy::Name { pattern } => format!("names like \"{}\"", display_key(pattern)),
        LeftOutWhy::Repository => "git repositories".to_owned(),
        LeftOutWhy::Unreadable => "folders that cannot be read".to_owned(),
        LeftOutWhy::RootRepository { .. }
        | LeftOutWhy::Root(_)
        | LeftOutWhy::Local
        | LeftOutWhy::Behind
        | _ => {
            let first = left.paths.first();
            first.map_or_else(String::new, |path| display_key(path))
        }
    };
    format!("Hide the note about {about}")
}

/// The key of `conflict`'s row for `part_id`. It stands for this version of the path alone, so a
/// row keeps its id while others come and go.
pub fn conflict_key(conflict: &OpenConflict) -> String {
    format!("{}#{}", conflict.path, conflict.code)
}

/// What the row of the `at`th of the `open` conflicts says, and which version of its file it is when
/// there are several.
fn row_text(open: &[OpenConflict], at: usize) -> String {
    let conflict = &open[at];
    let path = &conflict.path;
    let says = match (conflict.changed, &conflict.copy, &conflict.submodule) {
        (_, _, Some(moved)) => submodule_text(moved),
        (false, _, None) => conflict_text(path, conflict.kind),
        (true, copy, None) => {
            let mine = match copy {
                Some(_) => "your earlier version is saved",
                None => "you deleted it before",
            };
            format!(
                "{path} changed again after this conflict. The newer text is in the folder; {mine}."
            )
        }
    };
    let same = |all: &[OpenConflict]| all.iter().filter(|c| c.path == *path).count();
    let (nth, all) = (same(&open[..=at]), same(open));
    if all == 1 {
        return says;
    }
    let what = match conflict.copy {
        Some(_) => "your saved version",
        None => "version",
    };
    format!("{} ({what} {nth} of {all}).", says.trim_end_matches('.'))
}

/// The button that settles `conflict` and leaves the folder as it is.
pub fn take_theirs_label(conflict: &OpenConflict) -> &'static str {
    if conflict.submodule.is_some() {
        return "Got it";
    }
    match (conflict.changed, &conflict.copy) {
        (false, _) => "Use theirs",
        (true, Some(_)) => "Delete saved version",
        (true, None) => "Keep the file",
    }
}

/// What Compare says over the diff of `conflict`, whose place may be `empty`.
pub fn compare_detail(conflict: &OpenConflict, empty: bool) -> String {
    if empty {
        let mine = match conflict.copy {
            Some(_) => "The lines are those of your version (+).",
            None => "You deleted it before.",
        };
        return format!("Nothing is there now. {mine}");
    }
    if !conflict.changed {
        return "Lines on the server (-) and yours (+).".to_owned();
    }
    let keep = match conflict.copy {
        Some(_) => "replaces the text in the folder",
        None => "deletes the file",
    };
    format!(
        "Lines in the folder now (-) and in your earlier version (+). Keep mine {keep} for the \
         whole team."
    )
}

/// `team-conflicts`, which scrolls past [`CONFLICTS_HEIGHT`], with one row per open conflict
/// whatever the state, all keyed by [`conflict_key`] with `part_id`: row `team-conflict`, texts
/// `team-conflict-text`, `team-conflict-copy` and `team-conflict-why`, buttons
/// `team-conflict-copy-path`, `team-conflict-reload`, `team-conflict-compare`,
/// `team-conflict-both` and `team-conflict-keep`; a repository has the first text, Reload and,
/// while there are any, `team-conflict-copy-commands` alone.
/// None without conflicts.
pub fn conflict_banners(
    shell: &Entity<Shell>,
    session: &Entity<TeamSession>,
    cx: &App,
) -> Option<AnyElement> {
    let open = session.read(cx).conflicts();
    let rows: Vec<AnyElement> = (0..open.len())
        .map(|at| conflict_row(shell, session, open, at, cx))
        .collect();
    let list = v_flex()
        .id("team-conflicts")
        .test_support()
        .flex_none()
        .max_h(px(CONFLICTS_HEIGHT));
    (!rows.is_empty()).then(|| {
        list.children(rows)
            .scrolls(ScrollbarAxis::Vertical)
            .into_any_element()
    })
}

fn conflict_row(
    shell: &Entity<Shell>,
    session: &Entity<TeamSession>,
    open: &[OpenConflict],
    at: usize,
    cx: &App,
) -> AnyElement {
    let conflict = &open[at];
    let key = conflict_key(conflict);
    // Every choice settles this version alone, and the settle rereads open tabs.
    let settles = |part, says, choice: fn(&TeamSession, &OpenConflict)| {
        let (session, conflict) = (session.clone(), conflict.clone());
        button(part_id(part, &key), says)
            .on_click(move |_, _, cx| choice(session.read(cx), &conflict))
    };
    let compares = |part, says| {
        let (shell, conflict) = (shell.clone(), conflict.clone());
        button(part_id(part, &key), says).on_click(move |_, window, cx| {
            let conflict = conflict.clone();
            shell.update(cx, |s, cx| s.ask_team_compare(conflict, window, cx));
        })
    };
    // Nothing replaces a text the user was not shown.
    let keep = if conflict.changed {
        compares("team-conflict-keep", "Keep mine")
    } else {
        settles("team-conflict-keep", "Keep mine", |s, c| {
            s.keep_mine(c, None)
        })
    };
    let both = conflict
        .can_keep_both()
        .then(|| settles("team-conflict-both", "Keep both", TeamSession::keep_both));
    let text = label(
        part_id("team-conflict-text", &key),
        row_text(open, at),
        cx.theme().foreground,
    );
    let why = conflict.why.as_deref().map(|why| {
        let (area, id) = ("team-conflict-reason", "team-conflict-why");
        reason(
            part_id(area, &key),
            part_id(id, &key),
            why,
            cx.theme().danger,
        )
    });
    // A repository has no text to show, and only git can put mine back.
    let is_file = conflict.submodule.is_none();
    let copy = is_file.then(|| copy_line(conflict, &key, cx)).flatten();
    let compare = is_file.then(|| compares("team-conflict-compare", "Compare"));
    // The text of a row cannot be selected.
    let commands = conflict
        .submodule
        .as_ref()
        .and_then(|moved| commands_to_copy(moved, session.read(cx).dir()));
    let commands = commands.map(|text| {
        let id = part_id("team-conflict-copy-commands", &key);
        copies(button(id, "Copy commands"), text)
    });
    // The buttons go below the texts where they would leave these too little room.
    banner_row(part_id("team-conflict", &key), cx)
        .role(Role::Status)
        .test_support()
        .child(
            v_flex()
                .flex_1()
                .min_w(px(320.))
                .gap_0p5()
                .child(text)
                .children(copy)
                .children(why),
        )
        .child(
            h_flex()
                .flex_none()
                .gap_2()
                .children(commands)
                .child(settles(
                    "team-conflict-reload",
                    take_theirs_label(conflict),
                    TeamSession::take_theirs,
                ))
                .children(compare)
                .children(both)
                .children(is_file.then_some(keep)),
        )
        .into_any_element()
}

/// The commands that commit my side of `moved` in the workspace `folder` again, one per line, for a
/// shell that is anywhere. `None` when there are none, and for a folder that no quotes make safe
/// in every shell.
pub fn commands_to_copy(moved: &SubmoduleMove, folder: &Path) -> Option<String> {
    let name = dunce::simplified(folder).to_str()?;
    let safe = |c: char| {
        let windows = cfg!(windows) && "\\:".contains(c);
        windows || c.is_alphanumeric() || " _./-".contains(c)
    };
    // A backslash at the end would take the quote after it along.
    if !folder.is_absolute() || !name.chars().all(safe) || name.ends_with('\\') {
        return None;
    }
    let commands = moved.to_use_yours(&format!("git -C \"{name}\""))?;
    Some(commands.join("\n"))
}

/// `button`, which puts `text` on the clipboard.
fn copies(button: Button, text: String) -> Button {
    button
        .icon(Icons::Copy)
        .on_click(move |_, _, cx| cx.write_to_clipboard(ClipboardItem::new_string(text.clone())))
}

/// Where the saved copy is, since the git folder that holds it is hidden, with a button that copies
/// the path.
fn copy_line(conflict: &OpenConflict, key: &str, cx: &App) -> Option<AnyElement> {
    let path = conflict.copy.as_ref()?.display().to_string();
    let says = format!("Your version: {path}");
    let copy = Button::new(part_id("team-conflict-copy-path", key))
        .ghost()
        .xsmall()
        .tooltip("Copy path")
        .accessibility_label("Copy path");
    let line = h_flex()
        .min_w_0()
        .gap_1()
        .text_xs()
        .child(label(
            part_id("team-conflict-copy", key),
            says,
            theme::dim(cx),
        ))
        .child(copies(copy, path));
    Some(line.into_any_element())
}

fn button(id: ElementId, text: &'static str) -> Button {
    ui::secondary(Button::new(id)).small().label(text)
}
