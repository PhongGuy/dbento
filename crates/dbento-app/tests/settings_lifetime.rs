//! The stream lifetime setting reaches each tab's next run, capped on production connections.
use crate::support::{Opened, opened, wait_real};
use dbento_app::runner::DEFAULT_STREAM_LIFE;
use dbento_app::settings::Settings;
use dbento_app::settings_store;
use dbento_app::tab_model::{PRODUCTION_STREAM_LIFE, effective_stream_life};
use gpui_kit::{AppContext as _, TestAppContext};
use std::time::Duration;

fn set(cx: &mut TestAppContext, f: impl FnOnce(&mut Settings)) {
    let store = cx.update(|cx| settings_store::store(cx)).unwrap();
    store.update(cx, |s, cx| s.change(cx, f));
    cx.run_until_parked();
}
/// Runs `SELECT 1` on the active tab and returns the lifetime that run carried.
fn ran(cx: &mut TestAppContext, o: &Opened) -> Option<Duration> {
    let m = o.model(cx);
    o.run(cx, "SELECT 1");
    wait_real(cx, "the run", |cx| m.read_with(cx, |m, _| !m.running()));
    m.read_with(cx, |m, _| m.run_limits().stream_life)
}
fn min(m: u64) -> Option<Duration> {
    Some(Duration::from_secs(60 * m))
}

#[test]
fn production_caps_the_lifetime_at_one_minute() {
    assert_eq!(PRODUCTION_STREAM_LIFE, Duration::from_secs(60));
    assert_eq!(effective_stream_life(min(5), false), min(5));
    assert_eq!(effective_stream_life(None, false), None);
    assert_eq!(effective_stream_life(min(5), true), min(1));
    assert_eq!(
        effective_stream_life(None, true),
        min(1),
        "Never still closes on production"
    );
    let short = Some(Duration::from_secs(30));
    assert_eq!(effective_stream_life(short, true), short);
}

#[gpui_kit::test]
fn the_setting_reaches_the_next_run_of_open_and_new_tabs(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    assert_eq!(ran(cx, &o), Some(DEFAULT_STREAM_LIFE), "2 min by default");
    set(cx, |s| s.stream_lifetime_minutes = 5);
    assert_eq!(ran(cx, &o), min(5));
    set(cx, |s| s.stream_lifetime_minutes = 0);
    assert_eq!(ran(cx, &o), None, "Never");
    cx.update_window(o.win, |_, w, cx| {
        o.shell.update(cx, |s, cx| s.new_tab(w, cx))
    })
    .unwrap();
    cx.run_until_parked();
    assert_eq!(o.shell.read_with(cx, |s, _| s.tabs().len()), 2);
    assert_eq!(
        o.model(cx).read_with(cx, |m, _| m.stream_lifetime()),
        None,
        "a new tab takes the setting"
    );
}

#[gpui_kit::test]
fn a_production_tab_closes_paused_results_within_a_minute(cx: &mut TestAppContext) {
    let o = opened(cx, "", "color = \"red\"", 0);
    assert!(o.model(cx).read_with(cx, |m, _| m.is_production()));
    assert_eq!(ran(cx, &o), min(1));
    set(cx, |s| s.stream_lifetime_minutes = 0);
    assert_eq!(ran(cx, &o), min(1), "Never still closes on production");
}
