//! A filter Dbento will not run never shows the table without it: the tab says why, keeps the
//! text to correct, and loads once it is corrected or cleared.
use crate::support::{
    Fx, Opened, exec, fixture, init_tokio, label_of, launched, present, ready, spec, wait_idle,
    wait_real,
};
use dbento_app::browse::BrowseEvent;
use dbento_app::tab_model::{Fence, TabModel};
use dbento_core::{Browse, RelationKind, RelationRef, Sort};
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{AppContext as _, Entity, TestAppContext};

const T: &str = "CREATE TABLE a(id INTEGER PRIMARY KEY, name TEXT); \
                 CREATE TABLE b(id INTEGER PRIMARY KEY, a_id INTEGER REFERENCES a(id)); \
                 INSERT INTO a VALUES (1, 'x'), (2, 'y'); INSERT INTO b VALUES (1, 1), (2, 2);";
const B: &str = "SELECT *\nFROM main.b\nORDER BY id ASC";
const REFUSED: [(&str, &str); 4] = [
    (
        "name = 'x",
        "the filter leaves a comment or quoted text open",
    ),
    (
        "name = 'x\0'",
        "the filter leaves a comment or quoted text open",
    ),
    (
        "id = 1) OR (1 = 1",
        "the filter closes a parenthesis it did not open",
    ),
    (
        "id = 1; SELECT 2",
        "the filter must stay inside one statement",
    ),
];

fn on_b(cx: &mut TestAppContext) -> Opened {
    let o = launched(cx, T, "");
    o.open_relation(cx, "b", RelationKind::Table);
    o.wait_browse(cx, B);
    o
}

fn follow(cx: &mut TestAppContext, o: &Opened, rel: &str, filter: &str) {
    let (shell, rel) = (o.shell.clone(), RelationRef::new("main", rel));
    let opened = cx
        .update_window(o.win, |_, w, cx| {
            shell.update(cx, |s, cx| {
                s.open_filtered("lite", &rel, filter.to_owned(), w, cx)
            })
        })
        .unwrap();
    assert!(opened, "the follow opens");
}

fn filter_text(cx: &mut TestAppContext, o: &Opened) -> String {
    o.shell.read_with(cx, |s, cx| {
        let pane = s.tab().unwrap().read(cx).results_pane().read(cx);
        pane.filter_input().read(cx).value().to_string()
    })
}

/// Types `text` into the WHERE bar in place of what stands there, and applies it.
fn enter(cx: &mut TestAppContext, o: &Opened, text: &str) {
    let input = o.shell.read_with(cx, |s, cx| {
        let pane = s.tab().unwrap().read(cx).results_pane().read(cx);
        pane.filter_input().clone()
    });
    cx.update_window(o.win, |_, w, cx| {
        input.update(cx, |s, cx| s.set_value(text.to_owned(), w, cx));
        input.update(cx, |s, cx| s.focus(w, cx));
        w.press("enter", cx);
    })
    .unwrap();
}

/// The active tab refused `filter` with `error`: no rows, the text kept, the reason shown.
fn assert_refused(cx: &mut TestAppContext, o: &Opened, filter: &str, error: &str) {
    let m = o.model(cx);
    // Either outcome settles: the refusal, or the wrong run of the plain select.
    wait_real(cx, "the refusal or a run", |cx| {
        m.read_with(cx, |m, _| {
            !m.running()
                && m.target_pending().is_none()
                && (m.filter_error().is_some()
                    || m.results().first().is_some_and(|r| r.store.end().is_some()))
        })
    });
    m.read_with(cx, |m, _| {
        assert!(m.results().is_empty(), "{filter:?}: no rows show");
        assert_eq!(m.filter_error(), Some(error), "{filter:?}");
    });
    assert!(present(cx, o.win, "browse-filter"), "{filter:?}: the bar");
    assert_eq!(
        label_of(cx, o.win, "browse-filter-error").as_deref(),
        Some(error),
        "{filter:?}"
    );
    assert_eq!(filter_text(cx, o), filter, "the text stays to correct");
}

fn rows(cx: &mut TestAppContext, m: &Entity<TabModel>, want: u64) {
    wait_real(cx, "the rows", |cx| {
        m.read_with(cx, |m, _| {
            !m.running()
                && m.browse().is_some()
                && m.results()
                    .first()
                    .is_some_and(|r| r.store.end().is_some() && r.store.rows() == want)
        })
    });
}

#[gpui_kit::test]
fn a_followed_filter_that_is_refused_shows_why_and_no_rows(cx: &mut TestAppContext) {
    for (filter, error) in REFUSED {
        let o = on_b(cx);
        follow(cx, &o, "a", filter);
        assert_refused(cx, &o, filter, error);
        // Run asks again rather than running the tab's plain select.
        cx.update_window(o.win, |_, w, cx| w.click("run-all", cx))
            .unwrap();
        assert_refused(cx, &o, filter, error);
        enter(cx, &o, "id = 1");
        let m = o.model(cx);
        rows(cx, &m, 1);
        assert!(!present(cx, o.win, "browse-filter-error"), "{filter:?}");
    }
}

#[gpui_kit::test]
fn a_refused_filter_can_be_cleared_to_load_the_whole_table(cx: &mut TestAppContext) {
    let o = on_b(cx);
    follow(cx, &o, "a", "id = 1) OR (1 = 1");
    assert_refused(cx, &o, REFUSED[2].0, REFUSED[2].1);
    enter(cx, &o, "");
    let m = o.model(cx);
    rows(cx, &m, 2);
}

#[gpui_kit::test]
fn a_refused_hop_leaves_no_rows_of_the_table_before(cx: &mut TestAppContext) {
    let o = on_b(cx);
    follow(cx, &o, "a", "id = 1");
    let m = o.model(cx);
    rows(cx, &m, 1);
    follow(cx, &o, "b", "a_id = 1; SELECT 2");
    assert_refused(cx, &o, "a_id = 1; SELECT 2", REFUSED[3].1);
}

#[gpui_kit::test]
fn a_refused_hop_within_the_table_keeps_the_applied_rows_and_shows_the_text(
    cx: &mut TestAppContext,
) {
    let o = on_b(cx);
    follow(cx, &o, "a", "id = 1");
    let m = o.model(cx);
    rows(cx, &m, 1);
    follow(cx, &o, "a", REFUSED[2].0);
    cx.run_until_parked();
    m.read_with(cx, |m, _| {
        assert_eq!(m.filter_error(), Some(REFUSED[2].1));
        assert_eq!(m.results()[0].store.rows(), 1, "still the filtered row");
    });
    assert_eq!(filter_text(cx, &o), REFUSED[2].0);
}

#[gpui_kit::test]
fn a_refused_hop_brings_a_closed_pane_back_to_say_why(cx: &mut TestAppContext) {
    for table in ["a", "b"] {
        let o = on_b(cx);
        // The first link opens the preview that the next one loads into.
        follow(cx, &o, "a", "id = 1");
        let m = o.model(cx);
        rows(cx, &m, 1);
        assert!(m.update(cx, |m, cx| m.close_result(0, cx) && m.pane_closed()));
        cx.run_until_parked();
        assert!(
            !present(cx, o.win, "browse-filter"),
            "the editor has the page"
        );
        follow(cx, &o, table, REFUSED[2].0);
        wait_real(cx, "the refusal", |cx| {
            m.read_with(cx, |m, _| m.filter_error().is_some())
        });
        cx.run_until_parked();
        assert_eq!(
            label_of(cx, o.win, "browse-filter-error").as_deref(),
            Some(REFUSED[2].1),
            "{table}"
        );
        assert_eq!(filter_text(cx, &o), REFUSED[2].0, "{table}");
    }
}

/// A tab model that runs what its browse asks, as the tab does, and a plain text without one.
fn model(cx: &mut TestAppContext, fx: &Fx) -> Entity<TabModel> {
    init_tokio(cx);
    let m = cx.new(|_| TabModel::new(spec(fx, "lite")));
    cx.update(|cx| {
        cx.subscribe(&m, |m, e: &BrowseEvent, cx| {
            let sql = match e {
                BrowseEvent::Run(sql) => sql.clone(),
                BrowseEvent::Unavailable(_) => "SELECT 'plain'".to_owned(),
                BrowseEvent::Cleared
                | BrowseEvent::Refused(_)
                | BrowseEvent::Stayed
                | BrowseEvent::Committed { .. }
                | BrowseEvent::Skipped { .. } => return,
            };
            m.update(cx, |m, cx| m.run(sql, cx));
        })
        .detach();
    });
    m
}

#[gpui_kit::test]
fn a_refused_load_under_staged_edits_leaves_the_tab_as_it_was(cx: &mut TestAppContext) {
    let fx = fixture(T, "");
    let m = ready(cx, &fx, "a");
    assert!(m.update(cx, |m, cx| m.apply_filter("id = 1", cx)));
    rows(cx, &m, 1);
    assert!(m.update(cx, |m, cx| m.stage_cell(0, 1, "z", cx)), "stages");
    m.update(cx, |m, cx| {
        m.load_target_filtered(RelationRef::new("main", "b"), Some("id = 'x".into()), cx)
    });
    wait_real(cx, "the refusal", |cx| {
        m.read_with(cx, |m, _| m.notice().is_some())
    });
    let on_a = |m: &TabModel| {
        assert_eq!(m.browse().unwrap().target().relation().name(), "a");
        assert!(m.deferred_target().is_none(), "one table at a time");
        assert_eq!(m.filter_error(), None);
        let settings = m.browse_settings().and_then(|b| b.filter);
        assert_eq!(settings.as_deref(), Some("id = 1"));
    };
    m.read_with(cx, |m, _| {
        let want = "b did not open: the filter leaves a comment or quoted text open";
        assert_eq!(m.notice(), Some(want));
        assert_eq!(m.edits().len(), 1, "the edit stays");
        on_a(m);
    });
    assert!(m.update(cx, |m, cx| m.undo(cx)), "undo");
    m.read_with(cx, |m, _| on_a(m));
    // Dropped and run again, the tab pairs a with a's own filter.
    m.update(cx, |m, cx| {
        assert!(m.drop_results(cx), "nothing refuses the drop");
        assert_eq!(m.deferred_target(), Some(&RelationRef::new("main", "a")));
        assert!(m.request_run("SELECT * FROM a".into(), cx));
    });
    rows(cx, &m, 1);
}

// A cell staged between the hop and its refusal: the shell has renamed the tab by then.
#[gpui_kit::test]
fn a_refused_hop_gives_a_staged_tab_its_title_and_text_back(cx: &mut TestAppContext) {
    let o = on_b(cx);
    follow(cx, &o, "a", "id = 1");
    let m = o.model(cx);
    rows(cx, &m, 1);
    let state = |cx: &mut TestAppContext| {
        o.shell.read_with(cx, |s, cx| {
            let t = s.tab().unwrap().read(cx);
            (t.title(), t.origin().cloned(), t.sql(cx))
        })
    };
    let before = state(cx);
    let (shell, b) = (o.shell.clone(), RelationRef::new("main", "b"));
    cx.update_window(o.win, |_, w, cx| {
        shell.update(cx, |s, cx| {
            s.open_filtered("lite", &b, "id = 'x".into(), w, cx)
        });
        assert!(m.update(cx, |m, cx| m.stage_cell(0, 1, "z", cx)), "stages");
    })
    .unwrap();
    wait_real(cx, "the refusal", |cx| {
        m.read_with(cx, |m, _| m.notice().is_some())
    });
    assert_eq!(state(cx), before);
    assert_eq!(filter_text(cx, &o), "id = 1", "the bar is unchanged");
}

/// Loads `a` under `filter` on a tab of `fx`, with Run pressed again before the table lands.
fn run_twice(cx: &mut TestAppContext, fx: &Fx, filter: &str) -> Entity<TabModel> {
    let m = model(cx, fx);
    m.update(cx, |m, cx| {
        let browse = Browse::new(Some(filter.into()), None);
        m.defer_target(RelationRef::new("main", "a"), browse, cx);
        assert!(m.request_run("SELECT * FROM a".into(), cx), "the load");
        assert!(m.request_run("SELECT * FROM a".into(), cx), "still loading");
        m.run("SELECT * FROM a".into(), cx);
        assert!(!m.running(), "the plain text never starts");
    });
    m
}

#[gpui_kit::test]
fn run_pressed_twice_never_starts_the_plain_text(cx: &mut TestAppContext) {
    let fx = fixture(T, "");
    let m = run_twice(cx, &fx, "id = 1");
    rows(cx, &m, 1);
    let m = run_twice(cx, &fx, "id = 1; SELECT 2");
    wait_real(cx, "the refusal", |cx| {
        m.read_with(cx, |m, _| m.filter_error().is_some())
    });
    m.read_with(cx, |m, _| {
        assert!(!m.running(), "the tab is idle");
        assert!(m.results().is_empty(), "no rows show");
    });
    assert!(m.update(cx, |m, cx| m.apply_filter("id = 2", cx)));
    rows(cx, &m, 1);
}

#[gpui_kit::test]
fn a_stopped_load_keeps_its_filter_for_the_next_run(cx: &mut TestAppContext) {
    let o = on_b(cx);
    let (shell, rel) = (o.shell.clone(), RelationRef::new("main", "a"));
    // Stopped in the same update, before the description can land.
    cx.update_window(o.win, |_, w, cx| {
        shell.update(cx, |s, cx| {
            s.open_filtered("lite", &rel, "id = 1".into(), w, cx)
        });
        let tab = shell.read(cx).tab().unwrap().clone();
        tab.update(cx, |t, cx| t.cancel(cx));
    })
    .unwrap();
    assert_refused(cx, &o, "id = 1", "stopped before the table loaded");
    cx.update_window(o.win, |_, w, cx| w.click("run-all", cx))
        .unwrap();
    let m = o.model(cx);
    rows(cx, &m, 1);
}

#[gpui_kit::test]
fn a_fence_over_a_queued_load_keeps_its_filter(cx: &mut TestAppContext) {
    let fx = fixture(T, "");
    let m = model(cx, &fx);
    m.update(cx, |m, cx| {
        m.run("SELECT 1".into(), cx);
        m.load_target_filtered(RelationRef::new("main", "a"), Some("id = 1".into()), cx);
        m.set_fence(Some(Fence::Gone), cx);
    });
    wait_real(cx, "the reason", |cx| {
        m.read_with(cx, |m, _| m.filter_error().is_some())
    });
    m.update(cx, |m, cx| {
        let want = "the connection changed before the table loaded";
        assert_eq!(m.filter_error(), Some(want));
        assert!(!m.running() && m.results().is_empty(), "no rows show");
        m.set_fence(None, cx);
        assert!(m.request_run("SELECT * FROM a".into(), cx));
    });
    rows(cx, &m, 1);
}

#[gpui_kit::test]
fn a_filter_whose_table_is_gone_waits_with_the_reason(cx: &mut TestAppContext) {
    let fx = fixture(T, "");
    let m = model(cx, &fx);
    let rel = RelationRef::new("main", "gone");
    m.update(cx, |m, cx| {
        m.load_target_filtered(rel.clone(), Some("id = 1".into()), cx)
    });
    wait_real(cx, "the reason", |cx| {
        m.read_with(cx, |m, _| m.filter_error().is_some())
    });
    m.read_with(cx, |m, _| {
        assert_eq!(m.filter_error(), Some("no table or view main.gone"));
        assert_eq!(m.deferred_target(), Some(&rel));
        assert!(m.results().is_empty(), "nothing ran");
    });
    // Without the filter the plain query is the honest answer again.
    assert!(m.update(cx, |m, cx| m.apply_filter("", cx)));
    wait_real(cx, "the plain query", |cx| {
        m.read_with(cx, |m, _| !m.running() && !m.results().is_empty())
    });
}

#[gpui_kit::test]
fn a_refused_sort_keeps_the_filter_and_the_next_run_goes_without_it(cx: &mut TestAppContext) {
    let fx = fixture(T, "");
    let m = model(cx, &fx);
    let browse = Browse::new(Some("id = 1".into()), Some(Sort::new("nope", false)));
    m.update(cx, |m, cx| {
        m.load_target_browse(RelationRef::new("main", "a"), browse, cx)
    });
    wait_real(cx, "the reason", |cx| {
        m.read_with(cx, |m, _| m.filter_error().is_some())
    });
    m.read_with(cx, |m, _| {
        assert_eq!(m.filter_error(), Some("no column nope to sort by"));
        assert!(m.results().is_empty(), "nothing ran");
    });
    m.update(cx, |m, cx| m.request_run("SELECT * FROM a".into(), cx));
    rows(cx, &m, 1);
}

#[gpui_kit::test]
fn a_conflict_reload_that_cannot_name_its_row_says_so(cx: &mut TestAppContext) {
    // SQLite has no literal for an infinite key.
    let fx = fixture(
        "CREATE TABLE t(id REAL PRIMARY KEY, name TEXT); INSERT INTO t VALUES (9e999, 'a');",
        "",
    );
    let m = ready(cx, &fx, "t");
    assert!(m.update(cx, |m, cx| m.stage_cell(0, 1, "z", cx)), "stages");
    exec(&fx, "DELETE FROM t");
    assert!(m.update(cx, |m, cx| m.save(cx)), "the save starts");
    wait_idle(cx, &m);
    assert!(m.read_with(cx, |m, _| m.can_reload_conflicts()), "conflict");
    assert!(!m.update(cx, |m, cx| m.reload_conflicts(cx)));
    assert_eq!(
        m.read_with(cx, |m, _| m.notice().map(str::to_owned))
            .as_deref(),
        Some("Could not reload: a row's key cannot be written as SQL")
    );
}

/// The load of `a` ended with `reason`, nothing shown, and the next run loads it filtered.
fn held_then_run(cx: &mut TestAppContext, m: &Entity<TabModel>, reason: &str) {
    wait_real(cx, "the reason", |cx| {
        m.read_with(cx, |m, _| m.filter_error().is_some())
    });
    m.update(cx, |m, cx| {
        assert_eq!(m.filter_error(), Some(reason), "why it waits");
        assert!(!m.running() && m.results().is_empty(), "no rows show");
        assert!(m.request_run("SELECT * FROM a".into(), cx), "the next run");
    });
    rows(cx, m, 1);
}

#[gpui_kit::test]
fn a_disconnect_during_a_filtered_load_leaves_it_for_the_next_run(cx: &mut TestAppContext) {
    let fx = fixture(T, "");
    for queued in [false, true] {
        let m = model(cx, &fx);
        m.update(cx, |m, cx| {
            if queued {
                m.run("SELECT 1".into(), cx);
            }
            m.load_target_filtered(RelationRef::new("main", "a"), Some("id = 1".into()), cx);
            let _closing = m.disconnect(cx);
        });
        held_then_run(cx, &m, "disconnected before the table loaded");
    }
}

#[gpui_kit::test]
fn a_disconnect_lands_a_failure_that_waited_for_a_run(cx: &mut TestAppContext) {
    let fx = fixture(T, "");
    let m = model(cx, &fx);
    m.update(cx, |m, cx| {
        m.run("SELECT 1".into(), cx);
        m.load_target_filtered(RelationRef::new("main", "a"), Some("id = 1".into()), cx);
        m.cancel();
        let _closing = m.disconnect(cx);
    });
    held_then_run(cx, &m, "stopped before the table loaded");
}

#[gpui_kit::test]
fn a_stopped_load_that_was_queued_waits_for_the_next_run(cx: &mut TestAppContext) {
    let fx = fixture(T, "");
    let m = model(cx, &fx);
    m.update(cx, |m, cx| {
        m.run("SELECT 1".into(), cx);
        m.load_target_filtered(RelationRef::new("main", "a"), Some("id = 1".into()), cx);
        m.cancel();
    });
    held_then_run(cx, &m, "stopped before the table loaded");
}
