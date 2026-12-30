//! Timings of column filters over many loaded rows; run by hand on a release build.
use crate::support::filter::FIELD;
use crate::support::loaded_filter::{rest, shown};
use crate::support::{Opened, batches, click_id, opened, wait_real};
use dbento_app::results::{FilterScan, ResultStore};
use dbento_app::tab_model::FILTER_DEBOUNCE;
use dbento_core::Engine;
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{AppContext as _, TestAppContext};
use std::time::{Duration, Instant};

const ROWS: u64 = 500_000;
const SAMPLES: usize = 40;

/// `rows` rows from `first` on: an id, a text and a JSON document padded with `pad` characters.
fn wide(first: u64, rows: u64, pad: usize) -> String {
    format!(
        "WITH RECURSIVE r(x) AS (SELECT {first} UNION ALL SELECT x + 1 FROM r WHERE x < {last}) \
         SELECT x AS id, 'item ' || (x * 7919 % {ROWS}) AS name, \
         json_object('n', x, 'city', 'town ' || x, 'pad', hex(zeroblob({half}))) AS doc FROM r",
        last = first + rows - 1,
        half = pad / 2,
    )
}
fn ask(s: &mut ResultStore, col: usize, text: &str) -> FilterScan {
    s.set_column_text(col, text, Some(Engine::Sqlite));
    s.filter_scan().expect("another filter than before")
}
fn report(what: &str, mut times: Vec<Duration>) {
    times.sort();
    let at = |part: usize| times[(times.len() * part).div_ceil(100) - 1];
    println!(
        "{what:<44} n {:>3}  p50 {:>9.3?}  p95 {:>9.3?}  max {:>9.3?}",
        times.len(),
        at(50),
        at(95),
        at(100)
    );
}

#[test]
#[ignore = "measurement for the loaded filter scan note"]
fn scan_land_push_and_stop() {
    if cfg!(debug_assertions) {
        panic!("numbers count from a release build only");
    }
    let (columns, loaded) = batches(&wide(1, ROWS, 1_000));
    let mut s = ResultStore::new(columns);
    for b in loaded {
        s.push(b);
    }
    assert_eq!(s.rows(), ROWS);
    // One batch as large as the reader makes them.
    let (_, big) = batches(&wide(1, 1_000, 8_200));
    let big = big.into_iter().max_by_key(|b| b.heap_bytes()).unwrap();
    println!(
        "the large batch: {} rows, {} bytes",
        big.len(),
        big.heap_bytes()
    );

    for sorted in [false, true] {
        if sorted {
            s.sort_local(1, false);
        }
        for (case, col, text, matches) in [
            ("id, none", 0, "=0", 0),
            ("id, few", 0, "<=50", 50),
            ("id, all", 0, "!null", ROWS),
            ("name, few", 1, "item 49999", 11),
            ("doc, few", 2, "town 49999", 11),
        ] {
            let (mut scans, mut lands) = (Vec::new(), Vec::new());
            for _ in 0..SAMPLES {
                s.clear_column_filters();
                let scan = ask(&mut s, col, text);
                let at = Instant::now();
                let done = scan.run().unwrap();
                scans.push(at.elapsed());
                let at = Instant::now();
                assert!(s.land_filter(done).is_none());
                lands.push(at.elapsed());
                assert_eq!(s.shown(), matches, "{case}");
            }
            report(&format!("scan, {case}, sorted {sorted}"), scans);
            report(&format!("land, {case}, sorted {sorted}"), lands);
        }
    }
    s.clear_column_filters();
    s.clear_local_sort();

    // Stop: from the clear that raises the flag to the scan's return on its own thread.
    let mut stops = Vec::new();
    for sample in 0..SAMPLES {
        let scan = ask(&mut s, 2, "nowhere at all");
        let worker = std::thread::spawn(move || (scan.run().is_none(), Instant::now()));
        std::thread::sleep(Duration::from_millis(1 + sample as u64 % 10));
        let at = Instant::now();
        s.clear_column_filters();
        let (stopped, end) = worker.join().unwrap();
        assert!(stopped, "the scan ended before it was stopped: sleep less");
        stops.push(end.saturating_duration_since(at));
    }
    report("stop, doc", stops);

    // Every push starts from the same rows, on a copy that shares the batches.
    for (what, sorted, col, text, matches) in [
        ("push, no filter", false, 2, "", ROWS),
        ("push, doc filter", false, 2, "town 7", 11_111),
        ("push, sorted, no filter", true, 0, "", ROWS),
        ("push, sorted, every row matches", true, 0, "!null", ROWS),
    ] {
        s.clear_column_filters();
        if sorted {
            s.sort_local(1, false);
        }
        if !text.is_empty() {
            let done = ask(&mut s, col, text).run().unwrap();
            assert!(s.land_filter(done).is_none());
        }
        assert_eq!((s.rows(), s.shown()), (ROWS, matches), "{what}");
        let mut pushes = Vec::new();
        for _ in 0..SAMPLES {
            let (mut onto, b) = (s.snapshot(), big.clone());
            let at = Instant::now();
            onto.push(b);
            pushes.push(at.elapsed());
            assert_eq!(onto.rows(), ROWS + big.len() as u64);
        }
        report(what, pushes);
    }
}

/// Ends the rest and times the one step that lands the answer; None when the rows already follow.
/// A test window draws as soon as it is dirty, so that step holds the first frame too.
fn landing(cx: &mut TestAppContext, o: &Opened) -> Option<Duration> {
    let m = o.model(cx);
    let mark = |cx: &mut TestAppContext| m.read_with(cx, |m, _| m.results()[0].store.filter_mark());
    let before = mark(cx);
    cx.executor().advance_clock(FILTER_DEBOUNCE);
    loop {
        let at = Instant::now();
        if !cx.executor().tick() {
            return None;
        }
        let took = at.elapsed();
        if mark(cx) != before {
            cx.run_until_parked();
            return Some(took);
        }
    }
}

#[gpui_kit::test]
#[ignore = "measurement for the loaded filter scan note"]
fn frames_while_typing(cx: &mut TestAppContext) {
    if cfg!(debug_assertions) {
        panic!("numbers count from a release build only");
    }
    let o = opened(cx, "", "", 0);
    let m = o.model(cx);
    m.update(cx, |m, _| m.set_max_rows(None));
    // Shorter documents, so the result stays under its memory budget.
    o.run(cx, &wide(1, ROWS, 100));
    wait_real(cx, "the first rows", |cx| {
        m.read_with(cx, |m, _| m.has_more())
    });
    m.update(cx, |m, cx| {
        m.fetch_all();
        cx.notify();
    });
    wait_real(cx, "every row", |cx| {
        m.read_with(cx, |m, _| m.results()[0].store.end().is_some())
    });
    assert_eq!(shown(cx, &o), ROWS);
    click_id(cx, o.win, (FIELD, 1usize));
    let (mut keys, mut landed) = (Vec::new(), Vec::new());
    for _ in 0..5 {
        for key in ["i", "t", "e", "m", " ", "4", "9"] {
            let at = Instant::now();
            cx.update_window(o.win, |_, w, cx| {
                w.input(key, cx);
                w.render_frame(cx);
            })
            .unwrap();
            keys.push(at.elapsed());
            landed.extend(landing(cx, &o));
        }
        assert!(shown(cx, &o) < ROWS);
        cx.simulate_keystrokes(o.win, "secondary-a backspace");
        rest(cx);
    }
    report("frame with a key", keys);
    report("landing and its first frame", landed);
}
