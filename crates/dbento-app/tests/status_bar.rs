use crate::support;
use crate::support::{MANY, click_id, label_of, opened, present, wait_real};
use dbento_app::results_pane::format_rows;
use dbento_app::runner::Event;
use dbento_app::status_bar::format_elapsed;
use dbento_app::txn::COMMIT_UNCONFIRMED;
use dbento_core::{ColumnInfo, Writes};
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{AppContext as _, TestAppContext, px};
use std::sync::Arc;
use std::time::Duration;

#[test]
fn elapsed_reads_naturally() {
    assert_eq!(format_rows(1000), "1,000 rows"); // the bar reuses the pane's formatting
    assert_eq!(format_elapsed(Duration::ZERO), "0 ms");
    assert_eq!(format_elapsed(Duration::from_millis(999)), "999 ms");
    assert_eq!(format_elapsed(Duration::from_millis(1250)), "1.25 s");
}
#[gpui_kit::test]
fn the_bar_shows_rows_elapsed_and_truncation(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    assert!(
        label_of(cx, o.win, "status-connection")
            .unwrap()
            .starts_with("lite")
    );
    o.model(cx).update(cx, |m, _| m.set_max_rows(Some(1_000)));
    o.run(cx, MANY);
    o.idle(cx);
    // A read cut by its cap parks there; Stop ends it truncated with its rows.
    let m = o.model(cx);
    m.update(cx, |m, _| m.cancel());
    wait_real(cx, "the stop", |cx| {
        m.read_with(cx, |m, _| m.results()[0].store.end().is_some())
    });
    assert_eq!(
        label_of(cx, o.win, "status-rows").as_deref(),
        Some("1,000+ rows")
    );
    assert_eq!(
        label_of(cx, o.win, "status-truncated").as_deref(),
        Some("truncated at 1,000 rows")
    );
    let elapsed = label_of(cx, o.win, "footer-elapsed").unwrap();
    // A statement that parked at its cap shows its time without the wait.
    assert!(
        elapsed.ends_with(" ms active") || elapsed.ends_with(" s active"),
        "{elapsed}"
    );
    o.run(cx, "SELECT 1");
    o.idle(cx);
    assert_eq!(label_of(cx, o.win, "status-rows").as_deref(), Some("1 row"));
    assert!(!present(cx, o.win, "status-truncated"));
}
#[gpui_kit::test]
fn a_failed_connect_shows_the_message_and_its_hint(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 1);
    o.run(cx, "SELECT 1");
    o.idle(cx);
    let message = label_of(cx, o.win, "connect-error-message").expect("a message");
    assert!(message.contains("DBENTO_SECRET_NOPG"), "{message}");
    assert!(
        label_of(cx, o.win, "status-connection")
            .unwrap()
            .starts_with("nopg")
    );
}
#[gpui_kit::test]
fn a_stopped_session_says_so_and_the_next_run_recovers(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    o.run(cx, "SELECT 1");
    o.idle(cx);
    let m = o.model(cx);
    m.update(cx, |m, cx| {
        m.apply(Event::Stopped {
            message: "session stopped".into(),
        });
        cx.notify();
    });
    assert_eq!(
        label_of(cx, o.win, "result-message").as_deref(),
        Some("session stopped")
    );
    o.run(cx, "SELECT 5");
    o.idle(cx);
    assert!(!present(cx, o.win, "result-message"));
    assert_eq!(label_of(cx, o.win, "cell-0-0").as_deref(), Some("5"));
}
#[gpui_kit::test]
fn a_narrow_window_keeps_every_figure_inside_the_bar(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    o.model(cx).update(cx, |m, _| m.set_max_rows(Some(1_000)));
    o.run(cx, MANY);
    o.idle(cx);
    // A read cut by its cap parks there; Stop ends it truncated with its rows.
    let m = o.model(cx);
    m.update(cx, |m, _| m.cancel());
    wait_real(cx, "the stop", |cx| {
        m.read_with(cx, |m, _| m.results()[0].store.end().is_some())
    });
    cx.simulate_window_resize(
        o.win,
        gpui_kit::size(gpui_kit::px(520.), gpui_kit::px(600.)),
    );
    assert!(present(cx, o.win, "status-truncated"));
    cx.update_window(o.win, |_, w, cx| {
        w.render_frame(cx);
        let bar = w.find("status-bar").bounds();
        for id in ["status-connection", "status-rows", "status-truncated"] {
            let b = w.find(id).bounds();
            assert!(
                b.right() <= bar.right() && b.size.width > gpui_kit::px(0.),
                "{id} {b:?} outside {bar:?}"
            );
        }
    })
    .unwrap();
}
/// A production tab after a truncated read, with `notice` as its session note.
fn noticed(cx: &mut TestAppContext, notice: &str) -> support::Opened {
    let o = opened(cx, "", "color = \"red\"", 0);
    o.model(cx).update(cx, |m, _| m.set_max_rows(Some(1_000)));
    o.run(cx, MANY);
    o.idle(cx);
    let m = o.model(cx);
    m.update(cx, |m, _| m.cancel());
    wait_real(cx, "the stop", |cx| {
        m.read_with(cx, |m, _| m.results()[0].store.end().is_some())
    });
    let reason = notice.to_owned();
    m.update(cx, |m, cx| {
        m.apply(Event::Disconnected { reason });
        cx.notify();
    });
    o
}
/// The bounds of the bar, the connection chip, the notice and the PRODUCTION chip at `width`.
fn chips_at(
    cx: &mut TestAppContext,
    o: &support::Opened,
    width: f32,
) -> [gpui_kit::Bounds<gpui_kit::Pixels>; 4] {
    cx.simulate_window_resize(o.win, gpui_kit::size(px(width), px(600.)));
    cx.run_until_parked();
    cx.update_window(o.win, |_, w, cx| {
        w.render_frame(cx);
        [
            "status-bar",
            "status-connection",
            "status-session",
            "status-production",
        ]
        .map(|id| w.find(id).bounds())
    })
    .unwrap()
}
#[gpui_kit::test]
fn a_long_notice_leaves_the_connection_and_production_chips_visible(cx: &mut TestAppContext) {
    let o = noticed(cx, COMMIT_UNCONFIRMED);
    let whole = chips_at(cx, &o, 1600.)[3].size.width;
    for width in [900., 480.] {
        let [bar, connection, notice, production] = chips_at(cx, &o, width);
        assert!(
            production.left() >= bar.left() && production.right() <= bar.right(),
            "at {width} production {production:?} leaves {bar:?}"
        );
        assert_eq!(production.size.width, whole, "at {width} production shrank");
        assert!(
            notice.right() <= production.left() && notice.size.width >= px(100.),
            "at {width} the notice {notice:?} meets {production:?}"
        );
        assert!(
            connection.left() >= bar.left()
                && connection.right() <= notice.left()
                && connection.size.width >= px(60.),
            "at {width} the connection {connection:?} meets {notice:?}"
        );
    }
    assert_eq!(
        label_of(cx, o.win, "status-session").as_deref(),
        Some(COMMIT_UNCONFIRMED),
        "assistive tech still hears it whole"
    );
}
#[gpui_kit::test]
fn a_notices_tooltip_holds_its_whole_text(cx: &mut TestAppContext) {
    let o = noticed(cx, COMMIT_UNCONFIRMED);
    chips_at(cx, &o, 480.);
    support::hover(cx, o.win, "status-session");
    // Tooltips show after a hover delay.
    cx.executor().advance_clock(Duration::from_secs(2));
    cx.run_until_parked();
    assert_eq!(
        label_of(cx, o.win, "tooltip-text").as_deref(),
        Some(COMMIT_UNCONFIRMED)
    );
}
#[gpui_kit::test]
fn a_short_notice_keeps_its_full_width_beside_the_rest(cx: &mut TestAppContext) {
    let o = noticed(cx, "cancelled");
    let wide = chips_at(cx, &o, 1600.);
    let narrow = chips_at(cx, &o, 700.);
    assert_eq!(narrow[2].size.width, wide[2].size.width, "the notice");
    assert_eq!(narrow[3].size.width, wide[3].size.width, "PRODUCTION");
}
#[gpui_kit::test]
fn the_dot_shows_a_colour_inherited_from_the_folder(cx: &mut TestAppContext) {
    let o = opened(
        cx,
        "",
        "folder = \"Prod/EU\"\n[folders.\"Prod\"]\ncolor = \"red\"",
        0,
    );
    assert_eq!(label_of(cx, o.win, "status-color").as_deref(), Some("red"));
}
#[gpui_kit::test]
fn with_no_tab_the_bar_says_no_connection_and_ready(cx: &mut TestAppContext) {
    let s = support::started(cx, support::TREE);
    assert_eq!(
        label_of(cx, s.win, "status-connection").as_deref(),
        Some("No connection")
    );
    assert_eq!(
        label_of(cx, s.win, "status-session").as_deref(),
        Some("Ready")
    );
}
#[gpui_kit::test]
fn the_bar_is_28_px_and_its_connection_is_a_22_px_chip(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    cx.update_window(o.win, |_, w, cx| {
        w.render_frame(cx);
        assert_eq!(w.find("status-bar").bounds().size.height, px(28.));
        assert_eq!(w.find("status-connection").bounds().size.height, px(22.));
    })
    .unwrap();
}
#[gpui_kit::test]
fn a_later_failure_hides_the_earlier_statements_rows(cx: &mut TestAppContext) {
    let o = opened(cx, "CREATE TABLE t(x);", "", 0);
    o.run(cx, "SELECT x FROM t; SELECT nope FROM t");
    o.idle(cx);
    assert!(!present(cx, o.win, "status-rows"));
}
#[gpui_kit::test]
fn the_bar_describes_the_result_the_grid_shows(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    o.model(cx).update(cx, |m, _| m.set_max_rows(Some(1_000)));
    o.run(cx, &format!("{MANY};\nSELECT nope"));
    o.idle(cx);
    // The grid opens on the failure, so the bar names it and borrows nothing from result 1.
    assert!(
        label_of(cx, o.win, "status-statement").as_deref() == Some("SELECT nope"),
        "the failure is the subject"
    );
    assert!(
        !present(cx, o.win, "status-truncated"),
        "no chip of result 1"
    );
    assert!(!present(cx, o.win, "status-rows"), "a failure has no rows");
    click_id(cx, o.win, ("statement-result", 0usize));
    assert_eq!(
        label_of(cx, o.win, "status-statement"),
        Some(format!("{MANY};")),
        "the picked result is the subject"
    );
    assert!(present(cx, o.win, "status-rows"), "its rows are counted");
    assert_eq!(
        label_of(cx, o.win, "status-truncated").as_deref(),
        Some("truncated at 1,000 rows")
    );
    click_id(cx, o.win, ("statement-result", 1usize));
    assert_eq!(
        label_of(cx, o.win, "status-statement").as_deref(),
        Some("SELECT nope"),
        "back on the failure"
    );
    assert!(
        !present(cx, o.win, "status-truncated"),
        "the chip follows the pick"
    );
}
#[gpui_kit::test]
fn a_pick_from_an_earlier_run_does_not_steer_the_bar(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    o.run(cx, "SELECT 1;\nSELECT 2");
    o.idle(cx);
    click_id(cx, o.win, ("statement-result", 0usize));
    assert_eq!(
        label_of(cx, o.win, "status-statement").as_deref(),
        Some("SELECT 1;"),
        "the bar describes the picked result"
    );
    let model = o.model(cx);
    let pane = o
        .shell
        .read_with(cx, |s, cx| s.tab().unwrap().read(cx).results_pane().clone());
    assert_eq!(
        pane.read_with(cx, |p, cx| p.displayed(cx)),
        Some(0),
        "a pick in its own run is the displayed result"
    );
    let columns: Arc<[ColumnInfo]> =
        model.read_with(cx, |m, _| m.results()[0].store.columns().into());
    // Start a new run and land both its results, then draw a frame inside the same update,
    // before the pane's observer has synced and dropped the old pick: only the guard in
    // `displayed` keeps the bar off the old run's index.
    let sql = ["SELECT 3", "SELECT 4"];
    let stale_frame = cx
        .update_window(o.win, |_, w, cx| {
            model.update(cx, |m, cx| {
                m.run(sql.join(";\n"), cx);
                for (stmt, text) in sql.iter().enumerate() {
                    m.apply(Event::StatementStarted {
                        run_id: m.run_id(),
                        stmt,
                        sql: (*text).to_owned(),
                        columns: Arc::clone(&columns),
                        writes: Writes::No,
                    });
                }
            });
            let displayed = pane.read(cx).displayed(cx);
            w.render_frame(cx);
            let label = w
                .try_find("status-statement")
                .and_then(|e| e.label().map(str::to_owned));
            (displayed, label)
        })
        .unwrap();
    assert_eq!(
        stale_frame,
        (Some(1), Some("SELECT 4".to_owned())),
        "a frame drawn before the pane syncs ignores the old pick"
    );
    o.idle(cx);
    assert_eq!(
        label_of(cx, o.win, "status-statement").as_deref(),
        Some("SELECT 4"),
        "the new run shows its last result, not the old pick"
    );
}

/// The bounds of `id` at `width`, None while the bar leaves it out.
fn at_width(
    cx: &mut TestAppContext,
    win: gpui_kit::AnyWindowHandle,
    id: &'static str,
    width: f32,
) -> Option<gpui_kit::Bounds<gpui_kit::Pixels>> {
    cx.simulate_window_resize(win, gpui_kit::size(px(width), px(600.)));
    cx.run_until_parked();
    cx.update_window(win, |_, w, cx| {
        w.render_frame(cx);
        w.try_find(id).map(|e| e.bounds())
    })
    .unwrap()
}
#[gpui_kit::test]
fn the_version_ends_a_wide_bar_with_and_without_a_tab(cx: &mut TestAppContext) {
    let version = concat!("v", env!("CARGO_PKG_VERSION"));
    let check = |cx: &mut TestAppContext, win, before: &'static str| {
        let shown = at_width(cx, win, "status-version", 1280.).expect("the version shows");
        assert_eq!(
            label_of(cx, win, "status-version").as_deref(),
            Some(version)
        );
        let bar = at_width(cx, win, "status-bar", 1280.).unwrap();
        let left = at_width(cx, win, before, 1280.).unwrap();
        assert!(left.right() <= shown.left(), "{before} comes first");
        assert!(
            shown.right() <= bar.right() && bar.right() - shown.right() < px(12.),
            "{shown:?} ends {bar:?}"
        );
        assert_eq!(at_width(cx, win, "status-version", 480.), None);
    };
    let s = support::started(cx, support::TREE);
    check(cx, s.win, "status-session");
    let o = opened(cx, "", "color = \"red\"", 0);
    check(cx, o.win, "status-production");
}
#[gpui_kit::test]
fn the_versions_tooltip_names_the_app(cx: &mut TestAppContext) {
    let s = support::started(cx, support::TREE);
    at_width(cx, s.win, "status-version", 1280.);
    support::hover(cx, s.win, "status-version");
    cx.executor().advance_clock(Duration::from_secs(2));
    cx.run_until_parked();
    assert_eq!(
        label_of(cx, s.win, "tooltip-text").as_deref(),
        Some(concat!("Dbento ", env!("CARGO_PKG_VERSION")))
    );
}
