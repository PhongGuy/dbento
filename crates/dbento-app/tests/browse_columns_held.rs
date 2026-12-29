//! A table whose column filters cannot be applied never shows without them, with no WHERE text
//! set: the tab waits, names the column and loads once they fit or are cleared.
use crate::support::{Fx, exec, fixture, init_tokio, ready, spec, wait_real};
use dbento_app::browse::BrowseEvent;
use dbento_app::tab_model::{Fence, TabModel};
use dbento_core::{Browse, ColumnFilter, RelationRef};
use gpui_kit::{AppContext as _, Entity, TestAppContext};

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
