//! The results area's buttons are as tall as the query toolbar's, and stay whole and apart in
//! the smallest window.
use crate::support::{
    MANY, Opened, click_id, exec, label_of, launched, opened, present, wait_idle, wait_real,
};
use dbento_app::results_pane::{ResultView, ResultsPane};
use dbento_app::runner::{Event, ParkEnd};
use dbento_core::{Browse, ColumnFilter, RelationKind, RelationRef};
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{AppContext as _, Bounds, Entity, Focusable as _, Pixels, TestAppContext, px, size};

const T: &str = "CREATE TABLE t(id INTEGER PRIMARY KEY, name TEXT); \
                 INSERT INTO t VALUES (1, 'b'), (2, 'a');";
const HUGE: &str = "WITH RECURSIVE r(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM r WHERE x < 2000000000) SELECT x FROM r";
const STRIP: [&str; 10] = [
    "result-export",
    "result-value-panel",
    "edit-strip-add",
    "edit-strip-duplicate",
    "edit-strip-delete",
    "undo-edits",
    "redo-edits",
    "pending-changes",
    "revert-edits",
    "save-edits",
];
const FOOTER: [&str; 12] = [
    "footer-rows",
    "auto-load-paused",
    "fetch-next",
    "fetch-all",
    "auto-pause-raise-limit",
    "footer-read-only",
    "record-position",
    "record-prev",
    "record-next",
    "column-filters-toggle",
    "inspector-toggle",
    "row-view-expand",
];

fn pane(cx: &mut TestAppContext, o: &Opened) -> Entity<ResultsPane> {
    o.shell
        .read_with(cx, |s, cx| s.tab().unwrap().read(cx).results_pane().clone())
}
fn resize(cx: &mut TestAppContext, o: &Opened, w: f32, h: f32) {
    cx.simulate_window_resize(o.win, size(px(w), px(h)));
    for _ in 0..6 {
        cx.update_window(o.win, |_, w, cx| w.render_frame(cx))
            .unwrap();
        cx.run_until_parked();
    }
}
fn bounds(cx: &mut TestAppContext, o: &Opened, id: &'static str) -> Option<Bounds<Pixels>> {
    cx.run_until_parked();
    cx.update_window(o.win, |_, w, cx| {
        w.render_frame(cx);
        w.try_find(id).map(|e| e.bounds())
    })
    .unwrap()
}
/// Asserts each of `ids` is as tall as the toolbar's Run, and square when `square`.
#[track_caller]
fn tall(cx: &mut TestAppContext, o: &Opened, square: bool, ids: &[&'static str]) {
    let run = bounds(cx, o, "run").expect("Run").size.height;
    assert_eq!(run, px(28.), "Run's own height");
    let wrong: Vec<_> = ids
        .iter()
        .filter_map(|id| {
            let b = bounds(cx, o, id).unwrap_or_else(|| panic!("{id} is not shown"));
            let fits = b.size.height == run && (!square || b.size.width == run);
            (!fits).then(|| format!("{id} is {:?}", b.size))
        })
        .collect();
    assert!(wrong.is_empty(), "{wrong:#?}");
}
/// Asserts the shown ones of `ids` sit whole inside `row`, apart and in order.
#[track_caller]
fn whole_and_apart(cx: &mut TestAppContext, o: &Opened, row: &'static str, ids: &[&'static str]) {
    let outer = bounds(cx, o, row).unwrap_or_else(|| panic!("{row} is not shown"));
    let shown: Vec<_> = ids
        .iter()
        .filter_map(|id| Some((*id, bounds(cx, o, id)?)))
        .collect();
    let line: Vec<_> = shown
        .iter()
        .map(|(id, b)| {
            format!(
                "{id} {:.1}..{:.1}",
                f32::from(b.left()),
                f32::from(b.right())
            )
        })
        .collect();
    println!("{row} {outer:?}: {line:#?}");
    for (id, b) in &shown {
        assert!(
            b.left() >= outer.left() - px(0.5)
                && b.right() <= outer.right() + px(0.5)
                && b.top() >= outer.top() - px(0.5)
                && b.bottom() <= outer.bottom() + px(0.5),
            "{id} {b:?} is clipped by {row} {outer:?}: {line:#?}"
        );
    }
    for pair in shown.windows(2) {
        assert!(
            pair[1].1.left() >= pair[0].1.right() - px(0.5),
            "{} overlaps {}: {line:#?}",
            pair[1].0,
            pair[0].0
        );
    }
}
fn browse(cx: &mut TestAppContext, extra: &str) -> Opened {
    let o = launched(cx, T, extra);
    o.open_relation(cx, "t", RelationKind::Table);
    o.wait_browse(cx, "SELECT *\nFROM main.t\nORDER BY id ASC");
    o
}
/// Selects the first row's name and stages an edit of it, so every strip button is enabled
/// but Redo.
fn staged(cx: &mut TestAppContext) -> Opened {
    let o = browse(cx, "");
    let table = pane(cx, &o).read_with(cx, |p, _| p.table().clone());
    cx.update_window(o.win, |_, w, cx| {
        table.update(cx, |t, cx| t.set_selected_cell(0, 2, cx));
        table.read(cx).focus_handle(cx).focus(w, cx);
    })
    .unwrap();
    let m = o.model(cx);
    let staged = m.update(cx, |m, cx| m.stage_cell(0, 1, "z", cx));
    assert!(staged, "the cell stages");
    cx.run_until_parked();
    o
}
fn parked(cx: &mut TestAppContext, extra: &str, sql: &str) -> Opened {
    let o = opened(cx, "", extra, 0);
    let m = o.model(cx);
    m.update(cx, |m, _| m.set_max_rows(Some(1_000)));
    o.run(cx, sql);
    wait_real(cx, "the park at the cap", |cx| {
        m.read_with(cx, |m, _| m.parked_at_cap().is_some())
    });
    o
}
/// Ends the park of `o` as `by` would.
fn end_park(cx: &mut TestAppContext, o: &Opened, by: ParkEnd) {
    let m = o.model(cx);
    m.update(cx, |m, cx| {
        let run_id = m.run_id();
        m.apply(Event::ParkExpired { run_id, by });
        m.cancel();
        cx.notify();
    });
    wait_real(cx, "the end", |cx| {
        m.read_with(cx, |m, _| {
            !m.running() && m.results().last().is_some_and(|r| r.store.end().is_some())
        })
    });
}
fn cap_at(cx: &mut TestAppContext, o: &Opened, cap: Option<u64>) {
    o.model(cx).update(cx, |m, cx| {
        m.set_total_cap(cap);
        cx.notify();
    });
    cx.run_until_parked();
}

#[gpui_kit::test]
fn a_results_icon_buttons_are_the_toolbars_size(cx: &mut TestAppContext) {
    let o = opened(cx, T, "", 0);
    o.run(cx, "SELECT * FROM t");
    o.idle(cx);
    resize(cx, &o, 1_280., 800.);
    tall(
        cx,
        &o,
        true,
        &[
            "result-export",
            "result-value-panel",
            "inspector-toggle",
            "row-view-expand",
        ],
    );
    for id in ["inspector-toggle-icon", "row-view-expand-icon"] {
        let b = bounds(cx, &o, id).unwrap().size;
        assert_eq!((b.width, b.height), (px(16.), px(16.)), "{id}");
    }
    click_id(cx, o.win, "row-view-expand");
    assert_eq!(
        pane(cx, &o).read_with(cx, |p, _| p.view()),
        ResultView::Record
    );
    tall(cx, &o, true, &["record-prev", "record-next"]);
}

#[gpui_kit::test]
fn a_paused_results_footer_buttons_are_as_tall_as_run(cx: &mut TestAppContext) {
    let o = parked(cx, "read_only = true", HUGE);
    resize(cx, &o, 1_440., 900.);
    tall(cx, &o, false, &["fetch-next", "fetch-all"]);
    cap_at(cx, &o, Some(1));
    tall(cx, &o, false, &["auto-pause-raise-limit"]);
    cap_at(cx, &o, None);
    click_id(cx, o.win, "count");
    wait_real(cx, "the running count", |cx| {
        present(cx, o.win, "result-count-cancel")
    });
    tall(cx, &o, false, &["result-count-cancel"]);
    click_id(cx, o.win, "result-count-cancel");
    wait_real(cx, "the cancel", |cx| {
        !present(cx, o.win, "result-count-cancel")
    });
    click_id(cx, o.win, "result-export");
    click_id(cx, o.win, "export-scope-whole");
    click_id(cx, o.win, "export-format-csv");
    let out = o.files.path().join("huge.csv");
    click_id(cx, o.win, "export-save");
    cx.simulate_new_path_selection(move |_| Some(out));
    wait_real(cx, "progress", |cx| present(cx, o.win, "export-cancel"));
    tall(cx, &o, false, &["export-cancel"]);
    click_id(cx, o.win, "export-cancel");
    wait_real(cx, "the export's end", |cx| {
        !present(cx, o.win, "export-cancel")
    });
}

#[gpui_kit::test]
fn an_ended_results_footer_buttons_are_as_tall_as_run(cx: &mut TestAppContext) {
    for (sql, by, id) in [
        (MANY.to_owned(), ParkEnd::Idle, "run-again"),
        (MANY.to_owned(), ParkEnd::Memory, "memory-run-again"),
        (format!("SELECT 1;\n{MANY}"), ParkEnd::Idle, "raise-limit"),
    ] {
        let o = parked(cx, "read_only = true", &sql);
        end_park(cx, &o, by);
        for w in [1_440., 480.] {
            resize(cx, &o, w, 800.);
            tall(cx, &o, false, &[id]);
        }
    }
}

#[gpui_kit::test]
fn the_edit_strips_buttons_are_as_tall_as_run(cx: &mut TestAppContext) {
    let o = staged(cx);
    resize(cx, &o, 1_280., 800.);
    tall(
        cx,
        &o,
        true,
        &[
            "edit-strip-duplicate",
            "edit-strip-delete",
            "undo-edits",
            "redo-edits",
        ],
    );
    tall(
        cx,
        &o,
        false,
        &["edit-strip-add", "revert-edits", "save-edits"],
    );
    whole_and_apart(cx, &o, "statement-list", &STRIP);
}

#[gpui_kit::test]
fn the_notice_and_error_buttons_are_as_tall_as_run(cx: &mut TestAppContext) {
    let o = opened(cx, T, "", 0);
    o.run(cx, "SELECT nope_col FROM t");
    o.idle(cx);
    tall(cx, &o, false, &["result-error-copy", "result-error-jump"]);
    o.run(cx, "SELECT * FROM t");
    o.idle(cx);
    cx.update_window(o.win, |_, w, cx| w.double_click("cell-0-1", cx))
        .unwrap();
    wait_real(cx, "the offer", |cx| present(cx, o.win, "readonly-open"));
    tall(cx, &o, false, &["readonly-open"]);

    let o = staged(cx);
    let m = o.model(cx);
    assert!(m.update(cx, |m, cx| m.stage_cell(1, 1, "y", cx)));
    exec(&o.fx, "DELETE FROM t WHERE id = 1");
    assert!(m.update(cx, |m, cx| m.save(cx)));
    wait_idle(cx, &m);
    tall(cx, &o, false, &["edit-banner-drop", "edit-banner-reload"]);

    let o = browse(cx, "");
    o.model(cx)
        .update(cx, |m, cx| m.apply_filter("id > 99", cx));
    wait_real(cx, "the filtered run", |cx| {
        present(cx, o.win, "result-clear-filter")
    });
    tall(cx, &o, false, &["result-clear-filter"]);
    tall(cx, &o, true, &["column-filters-toggle"]);

    let model = o.model(cx);
    let browse = Browse::default().with_columns(vec![ColumnFilter::new("gone", "x")]);
    model.update(cx, |m, cx| {
        m.load_target_browse(RelationRef::new("main", "t"), browse, cx)
    });
    wait_real(cx, "the refusal", |cx| {
        present(cx, o.win, "browse-filter-remove")
    });
    tall(
        cx,
        &o,
        false,
        &["browse-filter-remove", "column-filters-clear"],
    );
}

#[gpui_kit::test]
fn the_edit_strip_stays_whole_in_the_smallest_window(cx: &mut TestAppContext) {
    let o = staged(cx);
    let (min_w, min_h) = dbento_app::app::MIN_WINDOW;
    resize(cx, &o, 1_440., 900.);
    let wide = bounds(cx, &o, "edit-strip").unwrap().size.width;
    for (w, h) in [(900., 600.), (700., 600.), (min_w, min_h)] {
        resize(cx, &o, w, h);
        println!("at {w}x{h}");
        whole_and_apart(cx, &o, "statement-list", &STRIP);
        for id in STRIP {
            assert!(present(cx, o.win, id), "at {w}x{h} {id} is gone");
        }
    }
    // The words the strip gave up still name its buttons.
    for (id, name) in [
        ("edit-strip-add", "Add row"),
        ("pending-changes", "1 pending change"),
        ("revert-edits", "Revert"),
        ("save-edits", "Save"),
    ] {
        assert_eq!(label_of(cx, o.win, id).as_deref(), Some(name), "{id}");
    }
    resize(cx, &o, 1_440., 900.);
    assert_eq!(
        bounds(cx, &o, "edit-strip").unwrap().size.width,
        wide,
        "the words come back"
    );
}

/// Starts a save and draws `frames` frames before any effect or event can run, returning each
/// frame's right edges of the strip, Revert and Save, and Save's width.
fn frames_of_a_save(cx: &mut TestAppContext, o: &Opened, frames: usize) -> Vec<[Pixels; 4]> {
    let m = o.model(cx);
    cx.update_window(o.win, |_, w, cx| {
        assert!(m.update(cx, |m, cx| m.save(cx)), "the save starts");
        (0..frames)
            .map(|_| {
                w.render_frame(cx);
                let at = |id| {
                    w.try_find(id)
                        .expect("the strip shows its buttons")
                        .bounds()
                };
                let save = at("save-edits");
                [
                    at("statement-list").right(),
                    at("revert-edits").right(),
                    save.right(),
                    save.size.width,
                ]
            })
            .collect()
    })
    .unwrap()
}

#[gpui_kit::test]
fn a_save_leaves_a_collapsed_edit_strip_whole(cx: &mut TestAppContext) {
    let o = staged(cx);
    resize(cx, &o, 480., 600.);
    let before = bounds(cx, &o, "save-edits").unwrap().size.width;
    let [edge, revert, save, width] = frames_of_a_save(cx, &o, 1)[0];
    assert!(
        revert <= edge + px(0.5) && save <= edge + px(0.5),
        "Revert ends at {revert:?} and Save at {save:?}, past {edge:?}"
    );
    assert_eq!(width, before, "Save kept its size");
}

// At the narrowest window that still shows the word Save, only "Saving..." is too long.
#[gpui_kit::test]
fn a_longer_save_label_still_collapses_the_edit_strip(cx: &mut TestAppContext) {
    let o = staged(cx);
    let worded = |cx: &mut TestAppContext, w: f32| {
        resize(cx, &o, w, 600.);
        bounds(cx, &o, "save-edits").unwrap().size.width > px(28.)
    };
    let mut w = 1_200.;
    assert!(worded(cx, w), "the word shows at {w}");
    while worded(cx, w - 2.) {
        w -= 2.;
    }
    assert!(worded(cx, w), "the word comes back at {w}");
    let last = *frames_of_a_save(cx, &o, 4).last().unwrap();
    let [edge, revert, save, width] = last;
    assert!(
        revert <= edge + px(0.5) && save <= edge + px(0.5) && width <= px(28.),
        "at {w} the strip settles at {last:?}"
    );
}

#[gpui_kit::test]
fn the_busiest_footer_stays_whole_in_the_smallest_window(cx: &mut TestAppContext) {
    let o = parked(cx, "read_only = true", MANY);
    cap_at(cx, &o, Some(1));
    let (min_w, min_h) = dbento_app::app::MIN_WINDOW;
    for (w, h) in [(1_440., 900.), (900., 600.), (min_w, min_h)] {
        resize(cx, &o, w, h);
        println!("at {w}x{h}");
        whole_and_apart(cx, &o, "result-footer", &FOOTER);
    }
    let items = bounds(cx, &o, "footer-items").unwrap();
    for id in ["footer-rows", "auto-load-paused"] {
        let b = bounds(cx, &o, id).unwrap();
        assert!(
            b.right() <= items.right() + px(0.5),
            "{id} {b:?} is cut by {items:?}"
        );
    }
}

// The record view adds its position and steps to the fullest footer; the texts give way, the
// buttons do not.
#[gpui_kit::test]
fn a_record_views_footer_keeps_its_buttons_whole_in_the_smallest_window(cx: &mut TestAppContext) {
    let o = parked(cx, "read_only = true", MANY);
    cap_at(cx, &o, Some(1));
    click_id(cx, o.win, "row-view-expand");
    let (min_w, min_h) = dbento_app::app::MIN_WINDOW;
    for (w, h) in [(1_440., 900.), (min_w, min_h)] {
        resize(cx, &o, w, h);
        whole_and_apart(cx, &o, "result-footer", &FOOTER[2..]);
        assert_eq!(
            label_of(cx, o.win, "record-position").as_deref(),
            Some("Row 1 of 1000"),
            "at {w}x{h}"
        );
    }
}
