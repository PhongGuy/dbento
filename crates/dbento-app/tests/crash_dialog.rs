//! The dialog that shows a crash report before a browser opens.
use crate::crash_notice::{RUN, left, report, seed, window};
use crate::scroll_layout::bounds;
use crate::support::{click_id, label_of, present};
use dbento_app::app::MIN_WINDOW;
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{AnyWindowHandle, AppContext as _, Role, TestAppContext, px, size};

fn long() -> Vec<String> {
    (0..64)
        .map(|n| format!("dbento_app::a::step_{n}"))
        .collect()
}
fn press(cx: &mut TestAppContext, win: AnyWindowHandle, key: &str) {
    cx.update_window(win, |_, w, cx| w.press(key, cx)).unwrap();
    cx.run_until_parked();
}
fn focused(cx: &mut TestAppContext, win: AnyWindowHandle, id: &'static str) -> bool {
    cx.update_window(win, |_, w, cx| {
        w.render_frame(cx);
        w.try_find(id).is_some_and(|e| e.focused() == Some(true))
    })
    .unwrap()
}

#[gpui_kit::test]
fn the_dialog_shows_the_whole_report_before_the_browser(cx: &mut TestAppContext) {
    let files = tempfile::tempdir().unwrap();
    seed(files.path(), RUN, &report(3));
    let win = window(cx, files.path());
    click_id(cx, win, "crash-report");
    assert_eq!(cx.opened_url(), None, "nothing leaves yet");
    let r = report(3);
    assert_eq!(label_of(cx, win, "crash-dialog-text"), Some(r.text()));
    assert_eq!(
        label_of(cx, win, "crash-dialog-sends").as_deref(),
        Some(
            "Your browser sends this text to GitHub to fill in the form. \
             Nothing is posted until you submit it."
        )
    );
    assert!(!present(cx, win, "crash-dialog-cut"));
    assert_eq!(left(files.path()), 2, "the report and its lock");
    click_id(cx, win, "crash-dialog-open");
    assert_eq!(cx.opened_url(), Some(r.issue_url()));
    assert!(!present(cx, win, "crash-dialog"));
    assert!(present(cx, win, "crash-banner"), "the browser may not open");
    assert_eq!(left(files.path()), 0);
    // It can be asked for again, from memory.
    click_id(cx, win, "crash-report");
    assert_eq!(label_of(cx, win, "crash-dialog-text"), Some(r.text()));
}

#[gpui_kit::test]
fn a_link_that_lost_lines_says_so_and_the_copy_has_them(cx: &mut TestAppContext) {
    let files = tempfile::tempdir().unwrap();
    let r = report(3).with_stack(long());
    seed(files.path(), RUN, &r);
    let win = window(cx, files.path());
    click_id(cx, win, "crash-report");
    let cut = r.lines_cut();
    assert!(cut > 1);
    let says = format!("{cut} stack lines did not fit in the link. Copy details has them all.");
    assert_eq!(label_of(cx, win, "crash-dialog-cut"), Some(says));
    assert_eq!(label_of(cx, win, "crash-dialog-text"), Some(r.text()));
    click_id(cx, win, "crash-dialog-copy");
    let copied = cx.read_from_clipboard().and_then(|c| c.text());
    assert_eq!(copied, Some(r.text()));
    assert!(present(cx, win, "crash-dialog"), "it stays for the browser");
    assert_eq!(left(files.path()), 0);
}

#[gpui_kit::test]
fn cancel_and_escape_keep_the_report(cx: &mut TestAppContext) {
    let files = tempfile::tempdir().unwrap();
    seed(files.path(), RUN, &report(3));
    let win = window(cx, files.path());
    for by_key in [false, true] {
        click_id(cx, win, "crash-report");
        assert!(present(cx, win, "crash-dialog"));
        match by_key {
            true => press(cx, win, "escape"),
            false => click_id(cx, win, "crash-dialog-cancel"),
        }
        assert!(!present(cx, win, "crash-dialog"));
        assert!(present(cx, win, "crash-banner"));
        assert_eq!(left(files.path()), 2);
    }
    assert_eq!(cx.opened_url(), None);
}

#[gpui_kit::test]
fn the_keyboard_reaches_every_button_and_enter_opens_nothing_unasked(cx: &mut TestAppContext) {
    let files = tempfile::tempdir().unwrap();
    seed(files.path(), RUN, &report(3));
    let win = window(cx, files.path());
    // The row is reached by Tab, never by itself.
    let mut tabs = 0;
    while !focused(cx, win, "crash-report") {
        press(cx, win, "tab");
        tabs += 1;
        assert!(tabs < 40, "Tab never reached the row");
    }
    press(cx, win, "enter");
    assert!(present(cx, win, "crash-dialog"));
    let named = [
        ("crash-dialog-copy", "Copy details"),
        ("crash-dialog-cancel", "Cancel"),
        ("crash-dialog-open", "Open GitHub"),
    ];
    for (id, name) in named {
        assert_eq!(label_of(cx, win, id).as_deref(), Some(name));
        let role = cx.update_window(win, |_, w, _| w.find(id).role());
        assert_eq!(role.unwrap(), Some(Role::Button), "{id}");
        let mut tabs = 0;
        while !focused(cx, win, id) {
            press(cx, win, "tab");
            tabs += 1;
            assert!(tabs < 10, "Tab never reached {id}");
        }
        if id == "crash-dialog-copy" {
            press(cx, win, "enter");
            let copied = cx.read_from_clipboard().and_then(|c| c.text());
            assert_eq!(copied, Some(report(3).text()), "Enter copies");
            assert!(present(cx, win, "crash-dialog"), "and closes nothing");
        }
        assert_eq!(cx.opened_url(), None);
    }
    press(cx, win, "enter");
    assert_eq!(cx.opened_url(), Some(report(3).issue_url()));
}

// On Linux a screen reader takes the name of a label from its value.
#[gpui_kit::test]
fn every_text_has_a_value_to_read_out(cx: &mut TestAppContext) {
    let files = tempfile::tempdir().unwrap();
    seed(files.path(), RUN, &report(3).with_stack(long()));
    let win = window(cx, files.path());
    click_id(cx, win, "crash-report");
    for id in [
        "crash-banner-text",
        "crash-dialog-sends",
        "crash-dialog-text",
        "crash-dialog-cut",
    ] {
        let label = label_of(cx, win, id).expect(id);
        let value = cx.update_window(win, |_, w, _| w.find(id).value().map(str::to_owned));
        assert_eq!(value.unwrap(), Some(label), "{id}");
    }
}

#[gpui_kit::test]
fn one_cut_line_is_told_as_one(cx: &mut TestAppContext) {
    let files = tempfile::tempdir().unwrap();
    // The notice in the link takes room too, so only some widths leave out exactly one line.
    let r = (100..140)
        .flat_map(|width| (1..20).map(move |n| vec![format!("a::{}", "a".repeat(width)); n]))
        .map(|stack| report(3).with_stack(stack))
        .find(|r| r.lines_cut() == 1)
        .expect("a stack with one line too many");
    seed(files.path(), RUN, &r);
    let win = window(cx, files.path());
    click_id(cx, win, "crash-report");
    let says = "1 stack line did not fit in the link. Copy details has it.";
    assert_eq!(label_of(cx, win, "crash-dialog-cut").as_deref(), Some(says));
}

#[gpui_kit::test]
fn a_quit_right_after_open_github_still_removes_the_report(cx: &mut TestAppContext) {
    let files = tempfile::tempdir().unwrap();
    seed(files.path(), RUN, &report(3));
    let win = window(cx, files.path());
    click_id(cx, win, "crash-report");
    // No job runs between the click and the quit.
    cx.update_window(win, |_, w, cx| w.click("crash-dialog-open", cx))
        .unwrap();
    assert_eq!(left(files.path()), 2, "the removal has not run");
    cx.quit();
    assert_eq!(left(files.path()), 0);
}

#[gpui_kit::test]
fn the_smallest_window_shows_every_button_and_some_of_the_text(cx: &mut TestAppContext) {
    let files = tempfile::tempdir().unwrap();
    seed(files.path(), RUN, &report(3).with_stack(long()));
    let win = window(cx, files.path());
    click_id(cx, win, "crash-report");
    let (width, height) = MIN_WINDOW;
    cx.simulate_window_resize(win, size(px(width), px(height)));
    let text = bounds(cx, win, "crash-dialog-scroll");
    assert!(text.size.height >= px(40.), "{text:?}");
    let lines = bounds(cx, win, "crash-dialog-text");
    let clear = text.right() - lines.right();
    assert!(clear >= px(12.), "the bar covers the text: {clear:?}");
    let says = bounds(cx, win, "crash-dialog-sends");
    assert!(says.bottom() <= text.top(), "{says:?} {text:?}");
    let cut = bounds(cx, win, "crash-dialog-cut");
    assert!(text.bottom() <= cut.top(), "{text:?} {cut:?}");
    for id in [
        "crash-dialog-copy",
        "crash-dialog-cancel",
        "crash-dialog-open",
    ] {
        let b = bounds(cx, win, id);
        assert!(cut.bottom() <= b.top(), "{id}: {cut:?} {b:?}");
        let inside = b.left() >= px(0.) && b.right() <= px(width) && b.bottom() <= px(height);
        assert!(inside, "{id}: {b:?}");
    }
}
