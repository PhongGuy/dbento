//! A table whose column filters cannot be applied never shows without them, with no WHERE text
//! set: the tab waits, names the column and loads once they fit or are cleared.
use crate::support::{Fx, exec, fixture, init_tokio, ready, spec, wait_real};
use dbento_app::browse::BrowseEvent;
use dbento_app::runner::Event;
use dbento_app::tab_model::{Discard, Fence, TabModel};
use dbento_core::{
    Browse, ColumnFilter, Engine, ExplainMode, ExplainRequest, RelationRef, Sort, explain_request,
};
use gpui_kit::{AppContext as _, Entity, TestAppContext};
use std::cell::Cell;
use std::rc::Rc;

const T: &str = "CREATE TABLE a(id INTEGER PRIMARY KEY, name TEXT); \
                 CREATE TABLE b(id INTEGER PRIMARY KEY, a_id INTEGER); \
                 INSERT INTO a VALUES (1, 'x'), (2, 'y'); INSERT INTO b VALUES (1, 1);";
const PLAIN: &str = "SELECT * FROM a";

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
fn rel(name: &str) -> RelationRef {
    RelationRef::new("main", name)
}
fn only(column: &str, text: &str) -> Browse {
    Browse::default().with_columns(vec![ColumnFilter::new(column, text)])
}
fn rows(cx: &mut TestAppContext, m: &Entity<TabModel>, want: u64) {
    wait_real(cx, "the rows", |cx| {
        m.read_with(cx, |m, _| {
            !m.running()
                && m.browse_result()
                && m.results()[0].store.end().is_some()
                && m.results()[0].store.rows() == want
        })
    });
}
/// `a` waits with `reason` and all of `browse`, and shows no rows.
fn held(cx: &mut TestAppContext, m: &Entity<TabModel>, browse: &Browse, reason: &str) {
    // Either outcome settles: the refusal, or a wrong run.
    wait_real(cx, "the refusal or a run", |cx| {
        m.read_with(cx, |m, _| {
            !m.running() && (m.filter_error().is_some() || !m.results().is_empty())
        })
    });
    m.read_with(cx, |m, _| {
        assert_eq!(m.filter_error(), Some(reason), "why it waits");
        assert!(m.results().is_empty(), "no rows show");
        assert_eq!(m.deferred_target(), Some(&rel("a")), "the table waits");
        assert_eq!(
            m.browse_settings().as_ref(),
            Some(browse),
            "every filter stays"
        );
        assert_eq!(m.column_filters(), browse.columns, "every column");
    });
}

#[gpui_kit::test]
fn a_misfit_on_landing_holds_the_table_and_names_the_column(cx: &mut TestAppContext) {
    let fx = fixture(T, "");
    let number = "the filter on id: this column holds numbers (typed: abc)";
    let mut both = only("id", "abc");
    both.filter = Some("id = 1) OR (1 = 1".into());
    for (browse, reason) in [
        (only("id", "abc"), number),
        (only("gone", "x"), "no column gone to filter (typed: x)"),
        // The column is blamed before the WHERE text.
        (both, number),
    ] {
        let m = model(cx, &fx);
        m.update(cx, |m, cx| {
            m.load_target_browse(rel("a"), browse.clone(), cx)
        });
        held(cx, &m, &browse, reason);
        // Run asks again rather than running the tab's plain text.
        assert!(m.update(cx, |m, cx| m.request_run(PLAIN.into(), cx)));
        held(cx, &m, &browse, reason);
        assert!(m.update(cx, |m, cx| m.replace_filters("", Vec::new(), cx)));
        rows(cx, &m, 2);
    }
}

#[gpui_kit::test]
fn every_misfit_is_named_and_remove_keeps_the_rest(cx: &mut TestAppContext) {
    let fx = fixture(T, "");
    let m = model(cx, &fx);
    let mut browse = Browse::default().with_columns(vec![
        ColumnFilter::new("id", "abc"),
        ColumnFilter::new("name", "y"),
        ColumnFilter::new("gone", "x"),
    ]);
    browse.filter = Some("id > 0".into());
    m.update(cx, |m, cx| {
        m.load_target_browse(rel("a"), browse.clone(), cx)
    });
    let reason = "the filter on id: this column holds numbers (typed: abc); \
                  no column gone to filter (typed: x)";
    held(cx, &m, &browse, reason);
    m.update(cx, |m, cx| {
        assert_eq!(m.removable_misfits(), 2);
        assert!(m.remove_misfits(cx));
        assert_eq!((m.removable_misfits(), m.filter_error()), (0, None));
    });
    rows(cx, &m, 1);
    browse.columns = only("name", "y").columns;
    assert_eq!(m.read_with(cx, |m, _| m.browse_settings()), Some(browse));
}

#[gpui_kit::test]
fn a_load_with_only_column_filters_survives_being_cut_short(cx: &mut TestAppContext) {
    let fx = fixture(T, "");
    let browse = only("id", "1");
    for (way, reason) in [
        ("stop", "stopped before the table loaded"),
        ("disconnect", "disconnected before the table loaded"),
        ("fence", "the connection changed before the table loaded"),
    ] {
        let m = model(cx, &fx);
        m.update(cx, |m, cx| {
            m.run("SELECT 1".into(), cx);
            m.load_target_browse(rel("a"), browse.clone(), cx);
            match way {
                "stop" => m.cancel(),
                "disconnect" => drop(m.disconnect(cx)),
                _ => m.set_fence(Some(Fence::Gone), cx),
            }
        });
        held(cx, &m, &browse, reason);
        m.update(cx, |m, cx| {
            m.set_fence(None, cx);
            // Nothing was checked against the table, so there is nothing to remove.
            assert!(m.removable_misfits() == 0 && !m.remove_misfits(cx), "{way}");
            assert!(m.request_run(PLAIN.into(), cx), "{way}");
        });
        rows(cx, &m, 1);
    }
}

#[gpui_kit::test]
fn run_while_the_table_loads_never_starts_the_plain_text(cx: &mut TestAppContext) {
    let fx = fixture(T, "");
    let m = model(cx, &fx);
    m.update(cx, |m, cx| {
        m.defer_target(rel("a"), only("id", "1"), cx);
        assert!(m.request_run(PLAIN.into(), cx), "the load");
        assert!(m.request_run(PLAIN.into(), cx), "still loading");
        m.run(PLAIN.into(), cx);
        assert!(!m.running(), "the plain text never starts");
    });
    rows(cx, &m, 1);
}

#[gpui_kit::test]
fn enter_on_a_waiting_table_keeps_its_column_filters(cx: &mut TestAppContext) {
    let fx = fixture(T, "");
    let m = model(cx, &fx);
    m.update(cx, |m, cx| {
        m.defer_target(rel("a"), only("name", "y"), cx);
        assert!(m.apply_filter("id > 0", cx));
    });
    rows(cx, &m, 1);
    m.read_with(cx, |m, _| {
        assert_eq!(m.column_filters(), only("name", "y").columns)
    });
}

#[gpui_kit::test]
fn dropped_results_come_back_filtered(cx: &mut TestAppContext) {
    let fx = fixture(T, "");
    let m = ready(cx, &fx, "a");
    assert!(m.update(cx, |m, cx| m.replace_filters(
        "",
        only("name", "x").columns,
        cx
    )));
    rows(cx, &m, 1);
    m.update(cx, |m, cx| {
        assert!(m.drop_results(cx));
        assert_eq!(m.column_filters(), only("name", "x").columns);
        assert!(m.request_run(PLAIN.into(), cx));
    });
    rows(cx, &m, 1);
}

#[gpui_kit::test]
fn a_refusal_opens_a_closed_pane(cx: &mut TestAppContext) {
    let fx = fixture(T, "");
    let m = ready(cx, &fx, "a");
    let close = |cx: &mut TestAppContext| {
        assert!(m.update(cx, |m, cx| m.close_result(0, cx) && m.pane_closed()));
    };
    m.update(cx, |m, cx| m.set_column_draft("id", "abc", cx));
    close(cx);
    assert_eq!(
        m.read_with(cx, |m, _| m.column_field("id").0.to_owned()),
        "",
        "no field holds it"
    );
    // Within the table, and on the way to another one.
    let gone = only("gone", "x");
    assert!(!m.update(cx, |m, cx| m.replace_filters("", gone.columns.clone(), cx)));
    m.read_with(cx, |m, _| {
        assert_eq!(
            m.filter_error(),
            Some("no column gone to filter (typed: x)")
        );
        assert!(!m.pane_closed(), "the pane has the reason to show");
    });
    assert!(m.update(cx, |m, cx| m.apply_filter("", cx)));
    rows(cx, &m, 2);
    close(cx);
    m.update(cx, |m, cx| m.load_target_browse(rel("b"), gone, cx));
    wait_real(cx, "the refusal", |cx| {
        m.read_with(cx, |m, _| m.filter_error().is_some())
    });
    m.read_with(cx, |m, _| {
        assert!(!m.pane_closed() && m.results().is_empty())
    });
}

#[gpui_kit::test]
fn a_misfit_under_staged_edits_leaves_the_tab_on_its_table(cx: &mut TestAppContext) {
    let fx = fixture(T, "");
    let m = ready(cx, &fx, "a");
    assert!(m.update(cx, |m, cx| m.replace_filters(
        "",
        only("id", "1").columns,
        cx
    )));
    rows(cx, &m, 1);
    assert!(m.update(cx, |m, cx| m.stage_cell(0, 1, "z", cx)), "stages");
    m.update(cx, |m, cx| {
        m.load_target_browse(rel("b"), only("gone", "x"), cx)
    });
    wait_real(cx, "the refusal", |cx| {
        m.read_with(cx, |m, _| m.notice().is_some())
    });
    m.read_with(cx, |m, _| {
        assert_eq!(
            m.notice(),
            Some("b did not open: no column gone to filter (typed: x)")
        );
        assert_eq!(m.browse().unwrap().target().relation(), &rel("a"));
        assert_eq!(m.browse_settings(), Some(only("id", "1")));
        assert_eq!(m.edits().len(), 1, "the edit stays");
    });
}

#[gpui_kit::test]
fn a_reload_after_the_filtered_column_went_holds_the_table(cx: &mut TestAppContext) {
    let fx = fixture(T, "");
    let m = model(cx, &fx);
    let browse = only("name", "x");
    m.update(cx, |m, cx| {
        m.load_target_browse(rel("a"), browse.clone(), cx)
    });
    rows(cx, &m, 1);
    exec(&fx, "ALTER TABLE a DROP COLUMN name");
    m.update(cx, |m, cx| {
        m.load_target_browse(rel("a"), browse.clone(), cx)
    });
    wait_real(cx, "the refusal", |cx| {
        m.read_with(cx, |m, _| m.filter_error().is_some())
    });
    held(cx, &m, &browse, "no column name to filter (typed: x)");
}

#[gpui_kit::test]
fn filters_applied_while_the_table_reloads_survive_its_landing(cx: &mut TestAppContext) {
    let fx = fixture(T, "");
    let m = ready(cx, &fx, "a");
    let x = only("name", "x").columns;
    m.update(cx, |m, cx| {
        m.load_target_browse(rel("a"), Browse::default(), cx);
        assert!(m.replace_filters("", x.clone(), cx));
    });
    wait_real(cx, "the reload", |cx| {
        m.read_with(cx, |m, _| m.target_pending().is_none() && !m.running())
    });
    m.read_with(cx, |m, _| assert_eq!(m.column_filters(), x));
    rows(cx, &m, 1);
}

/// `model`, whose browse runs ask about staged edits as the tab's do.
fn asking(cx: &mut TestAppContext, fx: &Fx) -> Entity<TabModel> {
    init_tokio(cx);
    let m = cx.new(|_| TabModel::new(spec(fx, "lite")));
    cx.update(|cx| {
        cx.subscribe(&m, |m, e: &BrowseEvent, cx| {
            if let BrowseEvent::Run(sql) = e {
                let sql = sql.clone();
                m.update(cx, |m, cx| m.request_run(sql, cx));
            }
        })
        .detach();
    });
    m
}

/// Which table a question holds back, and whether `m` still browses `a` with `on_a`.
fn asks_for_b(m: &TabModel, on_a: &Browse) {
    let action = m.discard_question().map(|q| q.action.clone());
    assert_eq!(action, Some(Discard::Open(rel("b"))), "b's landing asks");
    assert_eq!(m.browse_settings().as_ref(), Some(on_a), "the rows are a's");
    let table = m.browse().unwrap().target().relation();
    assert_eq!(table, &rel("a"), "and so is the table");
}

#[gpui_kit::test]
fn a_question_asked_on_one_table_is_never_answered_on_another(cx: &mut TestAppContext) {
    let fx = fixture(T, "");
    for discard in [true, false] {
        for change in [
            "none", "columns", "where", "cycle", "sort", "run", "explain",
        ] {
            let m = asking(cx, &fx);
            let (on_a, on_b) = (only("name", "x"), only("a_id", "1"));
            m.update(cx, |m, cx| m.load_target_browse(rel("a"), on_a.clone(), cx));
            rows(cx, &m, 1);
            m.update(cx, |m, cx| {
                // A run asked for once b is on its way waits for b, so these two ask before.
                let runs = ["run", "explain"].contains(&change);
                if !runs {
                    m.load_target_browse(rel("b"), on_b.clone(), cx);
                }
                assert!(m.stage_cell(0, 1, "z", cx), "stages");
                let ran = match change {
                    "none" => return,
                    "columns" => {
                        m.set_column_draft("id", "2", cx);
                        m.apply_filters("", cx)
                    }
                    "where" => m.apply_filter("id = 2", cx),
                    "cycle" => m.cycle_sort("id", cx),
                    "sort" => m.set_sort(Some(Sort::new("id", true)), cx),
                    "run" => m.request_run(PLAIN.into(), cx),
                    _ => m.request_explain(explain(), 0, cx),
                };
                assert!(!ran && m.discard_question().is_some(), "{change}: asks");
                if runs {
                    m.load_target_browse(rel("b"), on_b.clone(), cx);
                }
            });
            wait_real(cx, "b lands", |cx| {
                m.read_with(cx, |m, _| {
                    let landed = m.target_pending().is_none();
                    landed && m.discard_question().is_some()
                })
            });
            let q = m.read_with(cx, |m, _| {
                asks_for_b(m, &on_a);
                m.discard_question().unwrap().id
            });
            m.update(cx, |m, cx| m.answer_discard(q, discard, cx));
            if discard {
                rows(cx, &m, 1);
            }
            cx.run_until_parked();
            m.read_with(cx, |m, _| {
                let want = if discard { &on_b } else { &on_a };
                assert_eq!(m.browse_settings().as_ref(), Some(want), "{change}");
                assert_eq!(m.edits().len(), usize::from(!discard), "{change}");
                assert!(m.discard_question().is_none() && m.target_pending().is_none());
                let table = m.browse().unwrap().target().relation().clone();
                assert_eq!(table, rel(if discard { "b" } else { "a" }), "{change}");
            });
        }
    }
}

fn explain() -> ExplainRequest {
    explain_request(Engine::Sqlite, PLAIN, ExplainMode::Plan).unwrap()
}

/// The filters of `a` that a table shown in its place must not keep.
fn on_a() -> [Browse; 2] {
    [only("name", "x"), Browse::new(Some("id = 1".into()), None)]
}

#[gpui_kit::test]
fn a_table_that_fails_to_load_unfiltered_keeps_no_filters(cx: &mut TestAppContext) {
    for table in ["gone", "a"] {
        for browse in on_a() {
            let fx = fixture(T, "");
            let m = model(cx, &fx);
            m.update(cx, |m, cx| m.load_target_browse(rel("a"), browse, cx));
            rows(cx, &m, 1);
            exec(&fx, "DROP TABLE a");
            m.update(cx, |m, cx| m.load_target(rel(table), cx));
            wait_real(cx, "the plain query", |cx| {
                m.read_with(cx, |m, _| {
                    !m.running() && m.results().first().is_some_and(|r| r.sql.contains("plain"))
                })
            });
            m.read_with(cx, |m, _| {
                assert!(m.browse().is_none(), "{table}: a plain result");
                assert_eq!(m.browse_settings(), None, "{table}");
                assert!(m.column_filters().is_empty(), "{table}");
            });
        }
    }
}

#[gpui_kit::test]
fn a_failed_unfiltered_load_under_staged_edits_keeps_the_table(cx: &mut TestAppContext) {
    let fx = fixture(T, "");
    for browse in on_a() {
        let m = model(cx, &fx);
        m.update(cx, |m, cx| {
            m.load_target_browse(rel("a"), browse.clone(), cx)
        });
        rows(cx, &m, 1);
        assert!(m.update(cx, |m, cx| m.stage_cell(0, 1, "z", cx)), "stages");
        m.update(cx, |m, cx| m.load_target(rel("gone"), cx));
        wait_real(cx, "the failure", |cx| {
            m.read_with(cx, |m, _| m.target_pending().is_none())
        });
        cx.run_until_parked();
        m.read_with(cx, |m, _| {
            assert_eq!(
                m.notice(),
                Some("gone did not open: no table or view main.gone")
            );
            assert_eq!(m.browse_settings(), Some(browse));
            assert_eq!(m.edits().len(), 1, "the edit stays");
        });
    }
}

#[gpui_kit::test]
fn an_unfiltered_load_cut_short_stays_on_the_table_shown(cx: &mut TestAppContext) {
    let fx = fixture(T, "");
    for table in ["b", "a"] {
        for way in ["stop", "disconnect"] {
            let m = model(cx, &fx);
            let browse = only("name", "x");
            m.update(cx, |m, cx| {
                m.load_target_browse(rel("a"), browse.clone(), cx)
            });
            rows(cx, &m, 1);
            let stayed = Rc::new(Cell::new(false));
            let seen = Rc::clone(&stayed);
            cx.update(|cx| {
                cx.subscribe(&m, move |_, e: &BrowseEvent, _| {
                    seen.set(seen.get() || *e == BrowseEvent::Stayed);
                })
                .detach();
            });
            m.update(cx, |m, cx| {
                m.load_target(rel(table), cx);
                if way == "stop" {
                    m.cancel();
                    m.flush_browse(cx);
                } else {
                    drop(m.disconnect(cx));
                }
            });
            cx.run_until_parked();
            assert!(stayed.get(), "{table} {way}: the tab takes a's text back");
            m.read_with(cx, |m, _| {
                assert_eq!(m.browse_settings(), Some(browse), "{table} {way}");
                assert!(!m.running() && m.target_pending().is_none());
                assert_eq!(m.results()[0].store.rows(), 1, "{table} {way}: a's row");
            });
        }
    }
}

#[gpui_kit::test]
fn run_on_the_way_to_another_table_waits_for_it(cx: &mut TestAppContext) {
    let fx = fixture(T, "");
    for busy in [false, true] {
        let m = model(cx, &fx);
        m.update(cx, |m, cx| {
            m.load_target_browse(rel("a"), only("name", "x"), cx)
        });
        rows(cx, &m, 1);
        m.update(cx, |m, cx| {
            if busy {
                m.run(PLAIN.into(), cx);
            }
            let run = m.run_id();
            m.load_target(rel("b"), cx);
            assert!(m.request_run("SELECT * FROM b".into(), cx), "still loading");
            m.run("SELECT * FROM b".into(), cx);
            assert_eq!(m.run_id(), run, "no plain rows show under a's filters");
        });
        wait_real(cx, "b", |cx| {
            m.read_with(cx, |m, _| {
                m.browse_settings() == Some(Browse::default()) && m.browse_result() && !m.running()
            })
        });
        let on = m.read_with(cx, |m, _| m.browse().unwrap().target().relation().clone());
        assert_eq!(on, rel("b"));
    }
}

#[gpui_kit::test]
fn a_filter_applied_on_the_way_to_another_table_stays_on_this_one(cx: &mut TestAppContext) {
    let fx = fixture(T, "");
    let m = ready(cx, &fx, "a");
    let x = only("name", "x");
    m.update(cx, |m, cx| {
        m.load_target_browse(rel("b"), only("a_id", "1"), cx);
        assert!(m.replace_filters("", x.columns.clone(), cx));
        assert_eq!(m.target_pending(), None, "b is given up");
    });
    rows(cx, &m, 1);
    m.read_with(cx, |m, _| {
        assert_eq!(m.browse().unwrap().target().relation(), &rel("a"));
        assert_eq!(m.browse_settings(), Some(x));
    });
}

/// Answers the pending load of `a` with `target`, as the runner would.
fn lands(m: &mut TabModel, target: Result<dbento_core::EditTarget, String>) {
    m.apply(Event::Target {
        rel: rel("a"),
        result: target,
        foreign_keys: Vec::new(),
    });
}

/// `a` with enough rows that its unfiltered run pauses on the first of them, reloading while
/// that run is live.
fn reloading(cx: &mut TestAppContext, fx: &Fx) -> Entity<TabModel> {
    let m = model(cx, fx);
    m.update(cx, |m, cx| {
        m.load_target_browse(rel("a"), only("id", "1"), cx)
    });
    rows(cx, &m, 1);
    // The run starts as this update ends, before any answer of the runner is heard.
    m.update(cx, |m, cx| {
        m.load_target_browse(rel("a"), Browse::default(), cx);
        assert!(m.replace_filters("", Vec::new(), cx), "runs unfiltered");
    });
    m.read_with(cx, |m, _| {
        assert!(m.running(), "the unfiltered run is live");
        assert_eq!(m.target_pending(), Some(&rel("a")), "the reload is pending");
    });
    m
}
const LONG_A: &str = "CREATE TABLE a(id INTEGER PRIMARY KEY, name TEXT); \
                      WITH RECURSIVE r(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM r \
                      WHERE x < 5000) INSERT INTO a SELECT x, 'n' || x FROM r;";

#[gpui_kit::test]
fn a_filter_ends_the_unfiltered_run_a_reload_left_live(cx: &mut TestAppContext) {
    let fx = fixture(LONG_A, "");
    for way in ["fails", "stopped", "lands"] {
        let m = reloading(cx, &fx);
        let browse = only("name", "n4321");
        m.update(cx, |m, cx| {
            assert!(m.replace_filters("", browse.columns.clone(), cx));
            match way {
                "fails" => lands(m, Err("the table is gone".into())),
                "stopped" => m.cancel(),
                _ => {}
            }
            m.flush_browse(cx);
        });
        match way {
            "fails" => held(cx, &m, &browse, "the table is gone"),
            "stopped" => held(cx, &m, &browse, "stopped before the table loaded"),
            _ => rows(cx, &m, 1),
        }
    }
}

#[gpui_kit::test]
fn misfits_found_while_a_run_ends_can_still_be_removed(cx: &mut TestAppContext) {
    // The same table without its name, as the reload finds it.
    let other = fixture("CREATE TABLE a(id INTEGER PRIMARY KEY);", "");
    let changed = ready(cx, &other, "a");
    let target = changed.read_with(cx, |m, _| m.browse().unwrap().target().clone());
    let fx = fixture(LONG_A, "");
    let m = reloading(cx, &fx);
    let browse = only("name", "n4321");
    m.update(cx, |m, cx| {
        assert!(m.replace_filters("", browse.columns.clone(), cx));
        lands(m, Ok(target));
        m.flush_browse(cx);
        assert!(m.running(), "the run still ends");
        assert_eq!(m.filter_error(), None, "the refusal waits for it");
    });
    held(cx, &m, &browse, "no column name to filter (typed: n4321)");
    assert_eq!(m.read_with(cx, |m, _| m.removable_misfits()), 1);
}

#[gpui_kit::test]
fn a_sort_applied_while_the_table_reloads_survives_its_landing(cx: &mut TestAppContext) {
    let fx = fixture(T, "");
    let m = ready(cx, &fx, "a");
    m.update(cx, |m, cx| {
        m.load_target_browse(rel("a"), Browse::default(), cx);
        assert!(m.set_sort(Some(Sort::new("id", true)), cx));
    });
    wait_real(cx, "the reload", |cx| {
        m.read_with(cx, |m, _| m.target_pending().is_none() && !m.running())
    });
    let want = Browse::new(None, Some(Sort::new("id", true)));
    assert_eq!(m.read_with(cx, |m, _| m.browse_settings()), Some(want));
}
