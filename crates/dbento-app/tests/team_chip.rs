//! The status-bar team chip: its label per state, its retry, and its absence outside team mode.
use dbento_app::team::TeamView;
use dbento_app::team_view::{chip_detail, chip_label, retry_offered};
use dbento_core::{SyncFailure, SyncState};
use gpui_kit::TestAppContext;

use crate::support::team::{show, start_on, team_fx, team_fx_with, team_started, wait_view};
use crate::support::{click_id, label_of, present};

fn v(state: SyncState, unpushed: u32) -> TeamView {
    TeamView {
        unpushed,
        ..TeamView::new(state)
    }
}

#[test]
fn each_state_has_its_label() {
    assert_eq!(chip_label(None), "Connecting");
    let cases = [
        (v(SyncState::Synced, 0), "Synced"),
        (v(SyncState::Committing, 0), "Saving"),
        (v(SyncState::Pulling, 0), "Pulling"),
        (v(SyncState::Pushing, 0), "Pushing"),
        (v(SyncState::Offline, 0), "Offline"),
        (v(SyncState::Offline, 2), "Offline, 2 not sent"),
        (v(SyncState::ReadOnly, 0), "Read only"),
        (v(SyncState::SignedOut, 0), "Signed out"),
        (v(SyncState::SignedOut, 1), "Signed out, 1 not sent"),
        (v(SyncState::GitMissing, 0), "Git not found"),
        (v(SyncState::Busy, 0), "Busy"),
        (v(SyncState::Failed("boom".into()), 0), "Sync failed"),
    ];
    for (view, want) in cases {
        assert_eq!(chip_label(Some(&view)), want, "{view:?}");
    }
    let why = SyncFailure::new(std::time::SystemTime::UNIX_EPOCH, "put back");
    // The failure has a banner of its own, so the chip says where the sync stands.
    let mut told = v(SyncState::Synced, 0);
    told.failed = Some(why.clone());
    assert_eq!(chip_label(Some(&told)), "Synced");
    assert_eq!(chip_detail(&told), None);
    let mut unsaved = v(SyncState::Synced, 0);
    unsaved.waiting = true;
    assert_eq!(chip_label(Some(&unsaved)), "Not synced yet");
    unsaved.state = SyncState::Offline;
    assert_eq!(chip_label(Some(&unsaved)), "Offline");
    let mut ro = v(SyncState::ReadOnly, 0);
    ro.failed = Some(why);
    ro.note = Some("local edits overlap the server's".into());
    assert_eq!(chip_label(Some(&ro)), "Read only, not following");
    assert_eq!(
        chip_detail(&ro).as_deref(),
        Some("local edits overlap the server's")
    );
    assert_eq!(chip_detail(&v(SyncState::Failed("boom".into()), 0)), None);
    assert_eq!(chip_detail(&v(SyncState::Synced, 0)), None);
}

#[test]
fn the_chip_offers_a_retry_only_where_one_can_help_and_no_banner_has_it() {
    for s in [SyncState::Offline, SyncState::Busy, SyncState::GitMissing] {
        assert!(retry_offered(&s), "{s:?}");
    }
    for s in [
        SyncState::Synced,
        SyncState::Pushing,
        SyncState::SignedOut,
        SyncState::ReadOnly,
        SyncState::Failed("x".into()),
    ] {
        assert!(!retry_offered(&s), "{s:?}");
    }
}

#[gpui_kit::test]
fn a_synced_folder_shows_synced_without_retry(cx: &mut TestAppContext) {
    let fx = team_fx("write");
    let s = team_started(cx, &fx);
    wait_view(cx, &s, "synced", |v| v.state == SyncState::Synced);
    assert_eq!(
        label_of(cx, s.win, "team-status").as_deref(),
        Some("Synced")
    );
    assert!(!present(cx, s.win, "team-status-retry"));
}

#[gpui_kit::test]
fn retry_from_offline_runs_a_cycle_that_lands_synced(cx: &mut TestAppContext) {
    let fx = team_fx("write");
    let s = team_started(cx, &fx);
    wait_view(cx, &s, "synced", |v| v.state == SyncState::Synced);
    show(cx, &s, v(SyncState::Offline, 2));
    assert_eq!(
        label_of(cx, s.win, "team-status").as_deref(),
        Some("Offline, 2 not sent")
    );
    click_id(cx, s.win, "team-status-retry");
    wait_view(cx, &s, "synced again", |v| v.state == SyncState::Synced);
    assert_eq!(
        label_of(cx, s.win, "team-status").as_deref(),
        Some("Synced")
    );
}

#[gpui_kit::test]
fn a_folder_outside_team_mode_has_no_chip(cx: &mut TestAppContext) {
    let fx = team_fx_with("write", false);
    let s = start_on(cx, &fx.ws, Some(fx.hooks()));
    assert!(!present(cx, s.win, "team-status"));
}
