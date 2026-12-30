//! Rows picked before a filter changed are not written, copied, shown or acted on after it.
use crate::support::loaded_filter::{narrow, queried};
use crate::support::{self, Opened, click_id, label_of, present, wait_real};
use crate::value_panel::{press, select};
use dbento_app::results_pane::ResultsPane;
use dbento_app::tab_model::TabModel;
use dbento_core::RelationRef;
use gpui_kit::component::table::TableSelection;
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{AppContext as _, ClipboardItem, TestAppContext};

const CHANGED: &str = "Export failed: the result changed while choosing the file";

#[gpui_kit::test]
fn a_filter_that_lands_closes_the_open_grid_menu(cx: &mut TestAppContext) {
    let o = queried(cx);
    let m = o.model(cx);
    cx.update_window(o.win, |_, w, cx| w.right_click("cell-1-0", cx))
        .unwrap();
    assert!(present(cx, o.win, "grid-menu-copy-csv"));
    m.update(cx, |m, cx| assert!(m.type_loaded(0, 1, "ann", cx)));
    assert!(present(cx, o.win, "grid-menu-copy-csv"), "no row moved yet");
    m.update(cx, |m, cx| m.apply_loaded(0, cx));
    assert!(!present(cx, o.win, "grid-menu-copy-csv"), "its row did");
}

#[gpui_kit::test]
fn a_filter_changed_in_the_format_dialog_refuses_the_export(cx: &mut TestAppContext) {
    let o = queried(cx);
    let m = o.model(cx);
    narrow(cx, &m, 0, 1, "ann");
    click_id(cx, o.win, "result-export");
    narrow(cx, &m, 0, 1, "bob");
    click_id(cx, o.win, "export-save");
    assert!(!cx.did_prompt_for_new_path(), "no file is asked for");
    assert_eq!(
        label_of(cx, o.win, "notice").as_deref(),
        Some(CHANGED),
        "it is refused"
    );
}

/// Exports with the filter changed by `change` while the file is being chosen.
fn export_over(cx: &mut TestAppContext, change: impl FnOnce(&mut TestAppContext, &Opened)) {
    let o = queried(cx);
    let m = o.model(cx);
    narrow(cx, &m, 0, 1, "ann");
    click_id(cx, o.win, "result-export");
    click_id(cx, o.win, "export-save");
    change(cx, &o);
    let out = o.files.path().join("rows.csv");
    let target = out.clone();
    cx.simulate_new_path_selection(move |_| Some(target));
    wait_real(cx, "the notice", |cx| present(cx, o.win, "notice"));
    assert_eq!(
        label_of(cx, o.win, "notice").as_deref(),
        Some(CHANGED),
        "it is refused"
    );
    assert!(!out.exists(), "nothing is written");
}

#[gpui_kit::test]
fn a_filter_changed_in_the_file_dialog_refuses_the_export(cx: &mut TestAppContext) {
    export_over(cx, |cx, o| {
        let m = o.model(cx);
        narrow(cx, &m, 0, 1, "bob");
    });
}

#[gpui_kit::test]
fn a_filter_cleared_in_the_file_dialog_refuses_the_export(cx: &mut TestAppContext) {
    export_over(cx, |cx, o| {
        o.model(cx)
            .update(cx, |m, cx| m.clear_loaded_filters(0, cx));
    });
}

/// The copy waits for the catalog to name the columns; the selection it then reads may by then
/// be on another row.
#[gpui_kit::test]
fn a_copy_as_insert_is_dropped_when_the_filter_changes_meanwhile(cx: &mut TestAppContext) {
    support::init(cx);
    support::init_tokio(cx);
    let rt = cx.update(|cx| dbento_app::tokio_bridge::handle(cx));
    let _enter = rt.enter();
    let (db, _dir, spec) = rt.block_on(support::pg_spec(""));
    rt.block_on(async {
        db.admin()
            .await
            .batch_execute(
                "CREATE TABLE t(a int, b text); INSERT INTO t VALUES (1, 'x'), (2, 'y');",
            )
            .await
            .unwrap()
    });
    let model = cx.new(|_| TabModel::new(spec));
    let m = model.clone();
    let (win, pane) = support::open_window(cx, Default::default(), |window, cx| {
        cx.new(|cx| ResultsPane::new(m, window, cx))
    })
    .unwrap();
    let pick = |cx: &mut TestAppContext| {
        pane.update(cx, |p, cx| {
            p.table()
                .update(cx, |t, cx| t.set_selection(TableSelection::Row(0), cx))
        });
    };
    for (changes, want) in [
        (false, "INSERT INTO public.t (a, b) VALUES (2, 'y');"),
        (true, "before"),
    ] {
        model.update(cx, |m, cx| m.run("SELECT a AS n, b FROM t".into(), cx));
        wait_real(cx, "the run", |cx| model.read_with(cx, |m, _| !m.running()));
        narrow(cx, &model, 0, 1, "y");
        pick(cx);
        cx.write_to_clipboard(ClipboardItem::new_string("before".into()));
        cx.update_window(win, |_, w, cx| {
            pane.update(cx, |p, cx| p.copy_selection_as_insert(w, cx));
            if changes {
                model.update(cx, |m, cx| m.clear_loaded_filters(0, cx));
            }
        })
        .unwrap();
        // The dropped selection must not be what stops the copy.
        pick(cx);
        // The runner answers in order, so this answer comes after the copy's.
        let later = model.update(cx, |m, cx| {
            let columns = m.results()[0].store.columns().into();
            m.source_columns(RelationRef::new("public", "t"), columns, cx)
                .unwrap()
        });
        wait_real(cx, "a later answer", |_| later.try_recv().is_ok());
        cx.run_until_parked();
        let held = cx.read_from_clipboard().and_then(|c| c.text());
        assert_eq!(held.as_deref(), Some(want), "changed meanwhile: {changes}");
    }
}

/// Both filters leave one row, at the same place of the same run and the same loaded count, so
/// only the filter tells the two documents apart.
#[cfg(feature = "mongodb")]
#[gpui_kit::test]
fn the_record_view_shows_the_document_of_the_row_there_now(cx: &mut TestAppContext) {
    use dbento_app::results_pane::ResultView;
    support::init(cx);
    support::init_tokio(cx);
    let rt = cx.update(|cx| dbento_app::tokio_bridge::handle(cx));
    let _enter = rt.enter();
    let db = rt.block_on(dbento_testkit::mongo_db());
    let (_dir, spec) = support::mongo_spec(&db, "");
    let model = cx.new(|_| TabModel::new(spec));
    let m = model.clone();
    let (win, pane) = support::open_window(cx, Default::default(), |window, cx| {
        cx.new(|cx| ResultsPane::new(m, window, cx))
    })
    .unwrap();
    for text in [
        "db.people.insertMany([{_id: 1, name: 'ann'}, {_id: 2, name: 'bob'}])",
        "db.people.find().sort({_id: 1})",
    ] {
        model.update(cx, |m, cx| m.run(text.into(), cx));
        wait_real(cx, "the run", |cx| model.read_with(cx, |m, _| !m.running()));
    }
    narrow(cx, &model, 0, 1, "ann");
    cx.update_window(win, |_, w, cx| {
        pane.update(cx, |p, cx| {
            p.set_view(ResultView::Record, w, cx);
            p.record_form()
                .update(cx, |f, cx| f.set_document_mode(true, cx));
        })
    })
    .unwrap();
    for (name, other) in [("ann", "bob"), ("bob", "ann")] {
        narrow(cx, &model, 0, 1, name);
        let text = label_of(cx, win, "record-document").unwrap();
        assert!(text.contains(name) && !text.contains(other), "{text}");
    }
}

/// The value panel reads the cell again once the file is chosen; by then another row may be there.
#[gpui_kit::test]
fn a_filter_changed_in_the_file_dialog_refuses_the_value(cx: &mut TestAppContext) {
    let o = queried(cx);
    let m = o.model(cx);
    o.shell.update(cx, |s, cx| s.toggle_value_panel(cx));
    narrow(cx, &m, 0, 1, "ann");
    for (change, want) in [(false, Some("Joanna")), (true, None)] {
        select(cx, &o, 1, 1);
        press(cx, &o, "value-panel-save-file");
        if change {
            m.update(cx, |m, cx| m.clear_loaded_filters(0, cx));
            cx.run_until_parked();
        }
        let out = o.files.path().join(format!("value-{change}.txt"));
        let target = out.clone();
        cx.simulate_new_path_selection(move |_| Some(target));
        // A refusal leaves its word in the panel, or with no cell in it, at least no file.
        for _ in 0..50 {
            std::thread::sleep(std::time::Duration::from_millis(10));
            cx.run_until_parked();
        }
        assert_eq!(std::fs::read_to_string(&out).ok().as_deref(), want);
    }
}
