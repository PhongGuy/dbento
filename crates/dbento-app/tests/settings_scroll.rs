//! The load-on-scroll setting drives every tab's switch: tabs already open and tabs opened later.
use crate::support::{MANY, opened, wait_real};
use dbento_app::settings::Settings;
use dbento_app::settings_store;
use dbento_app::tab_model::ScrollLoad;
use gpui_kit::{AppContext as _, TestAppContext};

fn set(cx: &mut TestAppContext, f: impl FnOnce(&mut Settings)) {
    let store = cx.update(|cx| settings_store::store(cx)).unwrap();
    store.update(cx, |s, cx| s.change(cx, f));
    cx.run_until_parked();
}

#[gpui_kit::test]
fn the_setting_reaches_open_and_new_tabs(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    let first = o.model(cx);
    first.update(cx, |m, _| m.set_max_rows(Some(1_000)));
    o.run(cx, MANY);
    wait_real(cx, "the park", |cx| {
        first.read_with(cx, |m, _| m.parked_at_cap().is_some())
    });
    assert_eq!(
        first.read_with(cx, |m, _| m.scroll_load(0)),
        Some(ScrollLoad::Fetch),
        "on by default"
    );
    set(cx, |s| s.load_on_scroll = false);
    first.read_with(cx, |m, _| {
        assert!(!m.load_on_scroll_enabled());
        assert_eq!(m.scroll_load(0), None, "off: only the buttons load more");
    });
    cx.update_window(o.win, |_, w, cx| {
        o.shell.update(cx, |s, cx| s.new_tab(w, cx))
    })
    .unwrap();
    cx.run_until_parked();
    assert_eq!(o.shell.read_with(cx, |s, _| s.tabs().len()), 2);
    let second = o.model(cx);
    assert!(
        !second.read_with(cx, |m, _| m.load_on_scroll_enabled()),
        "a new tab takes the setting"
    );
    set(cx, |s| s.load_on_scroll = true);
    assert!(first.read_with(cx, |m, _| m.load_on_scroll_enabled()));
    assert!(second.read_with(cx, |m, _| m.load_on_scroll_enabled()));
}
