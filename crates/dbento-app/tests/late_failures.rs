//! A failure while saving a value or closing the window is told at once and names what it is
//! about, and text that cannot be written keeps the window open.
use std::path::PathBuf;

use async_channel::Sender;

use crate::at_stake::{act, asked, closed};
use crate::snippet_store::write_snippet;
use crate::support::{
    Opened, click_id, files_changed, fixture, label_of, opened, present, rewrite, wait_real,
};
use crate::value_panel::{browsing_v, press, select};
use dbento_app::app::AppPaths;
use dbento_app::drafts::Drafts;
use dbento_app::open_work::{self, Hold, ImportStage, Work};
use dbento_app::shell::{QUIT_CAP, TXN_END_CAP};
use dbento_core::Engine;
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{AppContext as _, TestAppContext, VisualTestContext};

/// What is told of the failed save: the notice, or the line under the value.
fn told(cx: &mut TestAppContext, o: &Opened) -> (Option<String>, Option<String>) {
    wait_real(cx, "the failure", |cx| {
        present(cx, o.win, "notice") || present(cx, o.win, "value-panel-error")
    });
    let notice = label_of(cx, o.win, "notice");
    (notice, label_of(cx, o.win, "value-panel-error"))
}
fn choose(cx: &mut TestAppContext, to: PathBuf) {
    cx.simulate_new_path_selection(move |_| Some(to));
}

#[gpui_kit::test]
fn a_save_of_a_changed_result_is_told_by_the_values_name(cx: &mut TestAppContext) {
    let o = browsing_v(cx, "");
    select(cx, &o, 1, 2);
    press(cx, &o, "value-panel-save-file");
    select(cx, &o, 0, 3);
    o.run(cx, "SELECT 1 AS a, 2 AS b, 3 AS c, 4 AS d");
    o.idle(cx);
    let out = o.files.path().join("photo.png");
    choose(cx, out.clone());
    let says = "The result changed while choosing the file (pic, Row 2)";
    assert_eq!(told(cx, &o), (Some(says.into()), None));
    assert!(!out.exists());
}

#[gpui_kit::test]
fn a_failed_write_is_told_where_its_cell_is_shown(cx: &mut TestAppContext) {
    // The panel moves while the file is chosen, and in the second round comes back.
    for back in [false, true] {
        let o = browsing_v(cx, "");
        let out = o.files.path().join("photo.png");
        std::fs::create_dir(&out).unwrap();
        select(cx, &o, 1, 2);
        press(cx, &o, "value-panel-save-file");
        select(cx, &o, 0, 3);
        if back {
            select(cx, &o, 1, 2);
        }
        choose(cx, out);
        let (notice, line) = told(cx, &o);
        assert_eq!((notice.is_none(), line.is_some()), (back, back));
        let says = notice.or(line).unwrap();
        assert!(says.starts_with("Could not save the file: "), "{says}");
        assert_eq!(says.ends_with(" (pic, Row 2)"), !back, "{says}");
    }
}

#[gpui_kit::test]
fn a_result_sorted_while_choosing_the_file_saves_no_other_value(cx: &mut TestAppContext) {
    let o = browsing_v(cx, "");
    o.run(cx, "SELECT 'b' AS s UNION ALL SELECT 'a'");
    o.idle(cx);
    select(cx, &o, 0, 0);
    press(cx, &o, "value-panel-save-file");
    let sorted = (o.model(cx)).update(cx, |m, cx| m.sort_loaded(0, 0, Some(false), cx));
    let sorted_up = (o.model(cx)).update(cx, |m, cx| m.sort_loaded(0, 0, Some(true), cx));
    assert!(sorted && sorted_up);
    cx.run_until_parked();
    let out = o.files.path().join("s.txt");
    choose(cx, out.clone());
    let says = "The result changed while choosing the file (s, Row 1)";
    assert_eq!(told(cx, &o), (Some(says.into()), None));
    assert!(!out.exists());
}

/// An import into `table` whose Commit was sent and has no answer yet.
fn sent(cx: &mut TestAppContext, o: &Opened, table: &str) -> (Hold, Sender<bool>) {
    let (table, stage) = (table.to_owned(), ImportStage::Waiting);
    let work = Work::Import { table, stage };
    let hold = cx
        .update_window(o.win, |_, w, cx| open_work::hold(work, |_| true, w, cx))
        .unwrap();
    let answer = hold.commit_sent();
    (hold, answer)
}
fn close(cx: &mut TestAppContext, o: &Opened) {
    act(cx, o.win, &o.shell, |s, w, cx| s.title_close(w, cx));
}

#[gpui_kit::test]
fn a_failed_commit_is_told_beside_a_silent_one(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    let (_silent, _never) = sent(cx, &o, "quiet");
    let (failed, answer) = sent(cx, &o, "bad");
    close(cx, &o);
    assert!(!present(cx, o.win, "save-error-ok"), "it waits");
    answer.try_send(false).unwrap();
    drop(failed);
    cx.run_until_parked();
    assert_eq!(
        label_of(cx, o.win, "confirm-detail").as_deref(),
        Some("Closing Dbento did not go ahead. The import into bad did not confirm its Commit."),
        "told without waiting for the other"
    );
    click_id(cx, o.win, "save-error-ok");
    assert!(!closed(cx), "the window stays");
    // The next close starts over and still waits for the silent one.
    close(cx, &o);
    assert!(!closed(cx));
    assert_eq!(
        label_of(cx, o.win, "notice").as_deref(),
        Some("Dbento closes once the import into quiet is committed.")
    );
    cx.executor().advance_clock(TXN_END_CAP);
    wait_real(cx, "the error", |cx| present(cx, o.win, "save-error-ok"));
    let says = label_of(cx, o.win, "confirm-detail").unwrap();
    assert!(
        says.contains("import into quiet was not answered"),
        "{says}"
    );
}

const TYPED: &str = "SELECT 'typed late'";
const LATE: &str = "Dbento could not save the text in Query 1, typed while the sessions closed. \
                    Closing now loses it.";

fn drafts(o: &Opened) -> PathBuf {
    AppPaths::in_dir(o.files.path()).drafts
}
/// A file where the drafts folder goes makes every draft write fail; `mend` takes it away.
fn break_drafts(o: &Opened) {
    let _ = std::fs::remove_dir_all(drafts(o));
    std::fs::write(drafts(o), "").unwrap();
}
fn mend(o: &Opened) {
    std::fs::remove_file(drafts(o)).unwrap();
}
/// Closes, types while the sessions close with the drafts broken, and closes again when `twice`.
fn typed_late(cx: &mut TestAppContext, twice: bool) -> Opened {
    let o = opened(cx, "", "", 0);
    let shell = o.shell.clone();
    cx.update_window(o.win, |_, w, cx| {
        shell.update(cx, |s, cx| {
            assert!(!s.request_close(w, cx), "the open tab holds the window");
            let tab = s.tab().unwrap().clone();
            tab.update(cx, |t, cx| t.set_sql(TYPED, w, cx));
            break_drafts(&o);
            if twice {
                assert!(!s.request_close(w, cx), "the text holds the window");
            }
        })
    })
    .unwrap();
    wait_real(cx, "the question or the end", |cx| {
        closed(cx) || present(cx, o.win, "discard-keep")
    });
    assert!(!closed(cx), "the window stays");
    o
}

#[gpui_kit::test]
fn late_text_that_cannot_be_written_is_asked_about(cx: &mut TestAppContext) {
    for twice in [false, true] {
        let o = typed_late(cx, twice);
        assert_eq!(asked(cx, o.win).as_deref(), Some(LATE), "twice: {twice}");
        let button = |cx: &mut TestAppContext, id| label_of(cx, o.win, id).unwrap();
        assert_eq!(button(cx, "discard-keep"), "Keep open");
        assert_eq!(button(cx, "discard-close"), "Close anyway");
        assert!(!VisualTestContext::from_window(o.win, cx).simulate_close());
        assert_eq!(asked(cx, o.win).as_deref(), Some(LATE), "still the one");
        click_id(cx, o.win, "discard-close");
        assert!(closed(cx), "Close anyway ends it, twice: {twice}");
    }
}

#[gpui_kit::test]
fn keep_open_has_the_focus_and_gives_the_window_back(cx: &mut TestAppContext) {
    let o = typed_late(cx, false);
    asked(cx, o.win);
    cx.update_window(o.win, |_, w, cx| w.press("enter", cx))
        .unwrap();
    cx.run_until_parked();
    assert_eq!(asked(cx, o.win), None);
    assert!(!closed(cx));
    let tab = o.shell.read_with(cx, |s, _| s.tab().unwrap().clone());
    assert_eq!(tab.read_with(cx, |t, cx| t.sql(cx)), TYPED);
    // The tab connects again on its next run, and the explorer on its next load.
    o.run(cx, "SELECT 7");
    o.idle(cx);
    let m = o.model(cx);
    assert!(m.read_with(cx, |m, _| !m.closed() && !m.results().is_empty()));
    // With the disk back the next close keeps the text and asks nothing.
    mend(&o);
    let shell = o.shell.clone();
    cx.update_window(o.win, |_, w, cx| {
        tab.update(cx, |t, cx| t.set_sql(TYPED, w, cx));
        shell.update(cx, |s, cx| s.title_close(w, cx));
    })
    .unwrap();
    wait_real(cx, "the window to close", closed);
    let kept = Drafts::new(drafts(&o)).load(o.fx.ws.dir());
    let kept: Vec<_> = kept.into_iter().map(|d| d.sql).collect();
    assert_eq!(kept, [TYPED]);
}

#[gpui_kit::test]
fn a_wait_that_ends_after_keep_open_closes_nothing(cx: &mut TestAppContext) {
    let o = typed_late(cx, true);
    click_id(cx, o.win, "discard-keep");
    cx.executor().advance_clock(QUIT_CAP);
    cx.run_until_parked();
    assert!(!closed(cx));
    assert_eq!(asked(cx, o.win), None);
}

#[gpui_kit::test]
fn a_switch_that_came_while_closing_opens_after_keep_open(cx: &mut TestAppContext) {
    let (o, other) = (typed_late(cx, false), fixture("", ""));
    mend(&o);
    let dir = other.ws.dir().to_path_buf();
    act(cx, o.win, &o.shell, |s, w, cx| {
        s.switch_workspace(dir, w, cx)
    });
    assert_eq!(asked(cx, o.win).as_deref(), Some(LATE));
    click_id(cx, o.win, "discard-keep");
    let open = o
        .shell
        .read_with(cx, |s, _| s.workspace().unwrap().dir().to_path_buf());
    assert_eq!(open, other.ws.dir());
}

#[gpui_kit::test]
fn files_changed_under_the_late_question_are_read_after_keep_open(cx: &mut TestAppContext) {
    let o = typed_late(cx, false);
    let more = "[connections.aaa]\nengine = \"sqlite\"\npath = \"data/app.db\"\n";
    rewrite(&o.fx, "", more);
    write_snippet(o.fx.dir.path(), "zap.sql", "SELECT 1");
    files_changed(cx, &o);
    let known = |cx: &mut TestAppContext| {
        o.shell.read_with(cx, |s, cx| {
            let set = s.snippet_store().read(cx).set();
            (
                s.workspace().unwrap().connection("aaa").is_some(),
                !set.offers(Engine::Sqlite, "zap", true).is_empty(),
            )
        })
    };
    assert_eq!(known(cx), (false, false), "nothing is read while it closes");
    click_id(cx, o.win, "discard-keep");
    wait_real(cx, "both files", |cx| known(cx) == (true, true));
}

#[gpui_kit::test]
fn text_already_given_up_is_not_asked_about_again(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    let tab = o.shell.read_with(cx, |s, _| s.tab().unwrap().clone());
    break_drafts(&o);
    cx.update_window(o.win, |_, w, cx| {
        tab.update(cx, |t, cx| t.set_sql(TYPED, w, cx))
    })
    .unwrap();
    close(cx, &o);
    let says = asked(cx, o.win).unwrap();
    assert_eq!(says, "1 tab could not be kept as a draft.");
    click_id(cx, o.win, "discard-close");
    wait_real(cx, "the window to close", closed);
}
