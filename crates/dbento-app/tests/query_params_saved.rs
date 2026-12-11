//! Remembered values follow a tab to the file it is saved as.
use crate::query_params::{first, key, prompt, type_text};
use crate::support::{click_id, opened, present, wait_real};
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{AppContext as _, TestAppContext};

#[gpui_kit::test]
fn values_follow_the_tab_to_its_saved_file(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    o.run(cx, "SELECT :n AS v");
    prompt(cx, &o);
    type_text(cx, &o, "7");
    click_id(cx, o.win, "params-run");
    o.idle(cx);
    let e = o
        .shell
        .read_with(cx, |s, cx| s.tab().unwrap().read(cx).editor().clone());
    cx.update_window(o.win, |_, w, cx| {
        e.update(cx, |e, cx| e.focus(w, cx));
        w.press("ctrl-s", cx);
    })
    .unwrap();
    wait_real(cx, "the name dialog", |cx| present(cx, o.win, "save-name"));
    cx.update_window(o.win, |_, w, cx| {
        w.press("ctrl-a", cx);
        w.input("q", cx);
    })
    .unwrap();
    click_id(cx, o.win, "save-ok");
    let file = o.fx.dir.path().join("queries/lite/q.sql");
    wait_real(cx, "the file", |_| file.exists());
    for _ in 0..2 {
        // Each pass re-saves the bound file first: moving a key onto itself keeps its values.
        cx.update_window(o.win, |_, w, cx| {
            e.update(cx, |e, cx| e.focus(w, cx));
            w.press("ctrl-s", cx);
        })
        .unwrap();
        cx.run_until_parked();
        o.run(cx, "SELECT :n AS v");
        prompt(cx, &o);
        key(cx, &o, "enter");
        o.idle(cx);
        assert_eq!(
            first(cx, &o),
            Some(Some("7".into())),
            "the saved file's key holds the tab's values"
        );
    }
}
