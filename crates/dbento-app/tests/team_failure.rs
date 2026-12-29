//! The failure banner: why the last sync failed, in view until one ends well, with its Retry.
use std::time::SystemTime;

use dbento_app::team::TeamView;
use dbento_core::{SyncFailure, SyncState};
use gpui_kit::{AppContext as _, ElementId, TestAppContext};

use crate::scroll_layout::{bounds, wheel};
use crate::support::team::{
    TeamFx, TeamStarted, show, team_fx, team_started, touch, view_of, wait_view, write,
};
use crate::support::{centred_banner, click_id, label_of, present, wait_real};

const A: &str = "queries/a.sql";

fn synced(cx: &mut TestAppContext) -> (TeamFx, TeamStarted) {
    let fx = team_fx("write");
    let s = team_started(cx, &fx);
    wait_view(cx, &s, "synced", |v| v.state == SyncState::Synced);
    (fx, s)
}

/// A sync in `state` whose last failure was `why`.
fn failed(state: SyncState, why: &str) -> TeamView {
    TeamView {
        failed: Some(SyncFailure::new(SystemTime::now(), why)),
        ..TeamView::new(state)
    }
}

fn text(cx: &mut TestAppContext, s: &TeamStarted) -> Option<String> {
    label_of(cx, s.win, "team-failure-text")
}

fn button(cx: &mut TestAppContext, s: &TeamStarted) -> Option<String> {
    label_of(cx, s.win, "team-failure-retry")
}

#[gpui_kit::test]
fn a_sync_that_fails_says_why_until_a_retry_goes_well(cx: &mut TestAppContext) {
    let (fx, s) = synced(cx);
    assert!(!present(cx, s.win, "team-failure"), "nothing failed yet");
    fx.origin.git(&fx.ws, &["checkout", "-q", "-b", "mine"]);
    write(&fx.ws, A, "select 2;\n");
    touch(cx, &s);
    wait_view(cx, &s, "failed", |v| {
        matches!(v.state, SyncState::Failed(_))
    });
    assert_eq!(
        text(cx, &s).as_deref(),
        Some(
            "Sync failed: This folder is on branch mine. Switch back to main in git, then sync \
             again. Nothing was synced."
        )
    );
    assert_eq!(
        label_of(cx, s.win, "team-status").as_deref(),
        Some("Sync failed")
    );
    assert!(!present(cx, s.win, "team-status-retry"), "one Retry");
    assert_eq!(button(cx, &s).as_deref(), Some("Retry"));
    fx.origin.git(&fx.ws, &["checkout", "-q", "main"]);
    click_id(cx, s.win, "team-failure-retry");
    wait_view(cx, &s, "synced", |v| v.state == SyncState::Synced);
    assert!(!present(cx, s.win, "team-failure"), "the banner stayed");
    assert_eq!(fx.origin_show(A).as_deref(), Some("select 2;\n"));
}

#[gpui_kit::test]
fn the_reason_stays_whatever_the_sync_does_next(cx: &mut TestAppContext) {
    let (_fx, s) = synced(cx);
    for state in [
        SyncState::Pulling,
        SyncState::Offline,
        SyncState::Busy,
        SyncState::SignedOut,
        SyncState::GitMissing,
    ] {
        show(cx, &s, failed(state.clone(), "boom"));
        assert_eq!(
            text(cx, &s).as_deref(),
            Some("Sync failed: boom"),
            "{state:?}"
        );
        assert_eq!(button(cx, &s).as_deref(), Some("Retry"), "{state:?}");
    }
}

#[gpui_kit::test]
fn a_failure_that_is_over_can_be_dismissed(cx: &mut TestAppContext) {
    let (_fx, s) = synced(cx);
    show(cx, &s, failed(SyncState::Synced, "files were put back"));
    assert_eq!(button(cx, &s).as_deref(), Some("Dismiss"));
    assert_eq!(text(cx, &s).as_deref(), Some("files were put back"));
    assert_eq!(
        label_of(cx, s.win, "team-status").as_deref(),
        Some("Synced")
    );
    click_id(cx, s.win, "team-failure-retry");
    wait_real(cx, "the banner to go", |cx| {
        !present(cx, s.win, "team-failure")
    });
    let mut ro = failed(SyncState::ReadOnly, "local edits overlap the server's");
    ro.note = Some("local edits overlap the server's".into());
    show(cx, &s, ro);
    assert_eq!(
        button(cx, &s).as_deref(),
        Some("Retry"),
        "a folder that is not following is not well"
    );
}

#[gpui_kit::test]
fn a_sign_out_that_fails_says_so_until_dismissed(cx: &mut TestAppContext) {
    let (fx, s) = synced(cx);
    // The account cannot be taken out of a file that is a folder.
    std::fs::remove_file(&fx.paths.team).unwrap();
    std::fs::create_dir(&fx.paths.team).unwrap();
    let before = view_of(cx, &s);
    let shell = s.shell.clone();
    cx.update_window(s.win, |_, w, cx| {
        shell.update(cx, |sh, cx| sh.team_sign_out(w, cx))
    })
    .unwrap();
    wait_real(cx, "the reason", |cx| {
        present(cx, s.win, "team-sign-out-error")
    });
    let says = label_of(cx, s.win, "team-sign-out-error-text").unwrap();
    assert!(says.starts_with("Cannot sign out: "), "{says}");
    assert_eq!(view_of(cx, &s), before, "the sync did not fail");
    assert!(!present(cx, s.win, "team-failure"), "the sync did not fail");
    let texts = ["team-sign-out-error-text".into()];
    let buttons = ["team-sign-out-error-dismiss".into()];
    for width in [1280., 560.] {
        centred_banner(cx, s.win, width, "team-sign-out-error", &texts, &buttons);
    }
    // What the sync reports next does not take it away.
    show(cx, &s, TeamView::new(SyncState::Offline));
    assert!(present(cx, s.win, "team-sign-out-error"));
    assert_eq!(
        label_of(cx, s.win, "team-sign-out-error-dismiss").as_deref(),
        Some("Dismiss")
    );
    click_id(cx, s.win, "team-sign-out-error-dismiss");
    assert!(!present(cx, s.win, "team-sign-out-error"));
}

#[gpui_kit::test]
fn the_banner_is_centred_on_one_line_and_wrapped(cx: &mut TestAppContext) {
    let (_fx, s) = synced(cx);
    let texts = ["team-failure-text".into()];
    let buttons = ["team-failure-retry".into()];
    show(cx, &s, failed(SyncState::Offline, "boom"));
    let one = centred_banner(cx, s.win, 1280., "team-failure", &texts, &buttons);
    assert_eq!(one, 32., "one line");
    let long = "the server hung up unexpectedly ".repeat(8);
    show(cx, &s, failed(SyncState::Offline, &long));
    for width in [1280., 560.] {
        let wrapped = centred_banner(cx, s.win, width, "team-failure", &texts, &buttons);
        assert!(wrapped > one, "it wraps at {width}: {wrapped}");
    }
}

/// The error of a server that says much: 60 lines, with an empty one after each.
fn endless() -> String {
    (0..60).map(|n| format!("remote: line {n}\n\n")).collect()
}

/// Checks that banner `row` shows about five lines of a longer text `text` in `area`, that a wheel
/// reaches the rest, and that `button` stays in view beside it.
fn is_bounded(cx: &mut TestAppContext, s: &TeamStarted, [row, area, text, button]: [&str; 4]) {
    let id = |id: &str| ElementId::from(id.to_owned());
    let (row, area, text, button) = (id(row), id(area), id(text), id(button));
    for width in [1280., 560.] {
        let (texts, buttons) = ([area.clone()], [button.clone()]);
        let height = centred_banner(cx, s.win, width, row.clone(), &texts, &buttons);
        assert!((90. ..=115.).contains(&height), "{height} at {width}");
        let whole = bounds(cx, s.win, text.clone());
        let lines = f32::from(whole.size.height) / 18.5;
        assert!((59.5..60.5).contains(&lines), "{lines} lines, none empty");
        wheel(cx, s.win, area.clone(), 0., -40.);
        let moved = whole.top() - bounds(cx, s.win, text.clone()).top();
        assert!(f32::from(moved) > 0., "it scrolls at {width}");
        wheel(cx, s.win, area.clone(), 0., 4000.);
    }
}

#[gpui_kit::test]
fn a_long_reason_scrolls_and_leaves_the_window_its_room(cx: &mut TestAppContext) {
    let (_fx, s) = synced(cx);
    let why = endless();
    show(cx, &s, failed(SyncState::Failed(why.clone()), &why));
    is_bounded(
        cx,
        &s,
        [
            "team-failure",
            "team-failure-reason",
            "team-failure-text",
            "team-failure-retry",
        ],
    );
    show(cx, &s, TeamView::new(SyncState::Synced));
    let session = s.shell.read_with(cx, |sh, _| sh.team().cloned()).unwrap();
    session.update(cx, |t, cx| t.set_sign_out_error(Some(why), cx));
    is_bounded(
        cx,
        &s,
        [
            "team-sign-out-error",
            "team-sign-out-error-reason",
            "team-sign-out-error-text",
            "team-sign-out-error-dismiss",
        ],
    );
}
