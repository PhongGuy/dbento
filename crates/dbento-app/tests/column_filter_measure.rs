//! The longest single blocks of the main thread under column filters over many loaded rows; run
//! by hand on a release build.
use crate::support::filter::{FIELD, open_field};
use crate::support::loaded_filter::{narrow, rest, shown};
use crate::support::{Opened, batches, click_id, opened};
use dbento_app::runner::Event;
use dbento_app::tab_model::{FILTER_DEBOUNCE, TabModel};
use dbento_core::ResultBatch;
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{AppContext as _, Context, TestAppContext};
use std::time::{Duration, Instant};

const ROWS: u64 = 500_000;
const REPEATS: usize = 20;
const BURST: usize = 10;
/// The longest the main thread may be kept in one frame.
const FRAME: Duration = Duration::from_micros(6_900);
/// The columns of [`rows`] after `k`, which stands in no order and is the one sorted by.
const NAME: usize = 1;
const DOC: usize = 2;

/// `count` rows from `first` on. About half, in no pattern a processor could guess, have a name
/// with "even" and a doc whose `chars` Cyrillic letters end in "КОНЕЦ", found by reading it all.
fn rows(first: u64, count: u64, chars: usize) -> String {
    let picked = "(x * 7919 % 1000003) * (x * 104729 % 999983) / 64 % 2";
    format!(
        "WITH RECURSIVE r(x) AS (SELECT {first} UNION ALL SELECT x + 1 FROM r WHERE x < {last}) \
         SELECT x * 48271 % 1000003 AS k, iif({picked}, 'even ', 'odd ') || x AS name, \
         replace(hex(zeroblob({half})), '0', 'Ж') || iif({picked}, 'КОНЕЦ', 'ДАЛЬШЕ') AS doc \
         FROM r",
        last = first + count - 1,
        half = chars / 2,
    )
}

/// Prints the median and the worst of `times`; a missed budget is said and stops nothing.
fn report(what: &str, mut times: Vec<Duration>) {
    times.sort();
    let Some(worst) = times.last() else {
        return println!("{what:<54} no sample");
    };
    let median = times[times.len() / 2];
    let verdict = if *worst > FRAME { "OVER" } else { "ok" };
    println!(
        "{what:<54} n {:>3}  median {median:>9.3?}  worst {worst:>9.3?}  {verdict}",
        times.len(),
    );
}

/// What the pump does with a batch: the store takes it, and a search is asked for.
fn pump(m: &mut TabModel, batch: ResultBatch, cx: &mut Context<TabModel>) {
    m.apply(Event::Batch {
        run_id: m.run_id(),
        stmt: 0,
        batch,
    });
    m.search_new(cx);
    cx.notify();
}

/// A new run holding `base` below its own first row, sorted by `k` when `sorted`.
fn start(cx: &mut TestAppContext, o: &Opened, base: &[ResultBatch], sorted: bool) {
    o.run(cx, &rows(1, 1, 100));
    o.idle(cx);
    o.model(cx).update(cx, |m, cx| {
        for batch in base {
            pump(m, batch.clone(), cx);
        }
        if sorted {
            assert!(m.sort_loaded(0, 0, Some(false), cx), "sorted");
        }
    });
    cx.run_until_parked();
    assert_eq!(shown(cx, o), ROWS, "every row is loaded");
}

/// The filter in force and how many rows it searched: a landing changes one of them.
fn state(cx: &mut TestAppContext, o: &Opened) -> (Option<u64>, u64) {
    o.model(cx).read_with(cx, |m, _| {
        let s = &m.results()[0].store;
        (s.filter_mark(), s.searched())
    })
}

/// Runs tasks until a scan lands and times that one step; None when none is on its way. Scans run
/// on this thread too, but in steps of their own. A test window draws as soon as it is dirty, so
/// the step holds the first frame as well.
fn landing(cx: &mut TestAppContext, o: &Opened) -> Option<Duration> {
    let before = state(cx, o);
    loop {
        let at = Instant::now();
        if !cx.executor().tick() {
            return None;
        }
        let took = at.elapsed();
        if state(cx, o) != before {
            return Some(took);
        }
    }
}

/// One case: its name, the column filtered, a search half the rows pass, and two texts to type
/// that do the same, the second a letter longer.
struct Case {
    letters: &'static str,
    col: usize,
    whole: &'static str,
    short: &'static str,
    letter: &'static str,
}

/// Rows arrive under a filter: one small batch at a time, then ten large ones at once.
fn arriving(
    cx: &mut TestAppContext,
    o: &Opened,
    (what, case): (&str, &Case),
    small: &ResultBatch,
    large: &[ResultBatch],
) {
    let m = o.model(cx);
    narrow(cx, &m, 0, case.col, case.whole);
    let half = ROWS * 9 / 20..ROWS * 11 / 20;
    assert!(half.contains(&shown(cx, o)), "{} rows", shown(cx, o));
    let mut lands = Vec::new();
    for _ in 0..REPEATS {
        m.update(cx, |m, cx| pump(m, small.clone(), cx));
        lands.extend(landing(cx, o));
        cx.run_until_parked();
    }
    report(&format!("landing of a catch-up, {what}"), lands);
    let (mut pumps, mut lands) = (Vec::new(), Vec::new());
    for _ in 0..REPEATS / BURST {
        for batch in large.iter().cloned() {
            let at = Instant::now();
            m.update(cx, |m, cx| pump(m, batch, cx));
            pumps.push(at.elapsed());
        }
        while let Some(took) = landing(cx, o) {
            lands.push(took);
        }
    }
    let waiting = m.read_with(cx, |m, _| m.results()[0].store.unsearched());
    assert_eq!(waiting, 0, "every row was searched");
    report(&format!("pump with a batch of the burst, {what}"), pumps);
    report(&format!("landing in the burst, {what}"), lands);
}

/// Someone types a letter in a field and takes it back, over and over.
fn typing(cx: &mut TestAppContext, o: &Opened, (what, case): (&str, &Case)) {
    click_id(cx, o.win, (FIELD, case.col));
    assert_eq!(open_field(cx, o), Some(case.col), "the field is drawn");
    cx.simulate_input(o.win, case.short);
    rest(cx);
    let (mut keys, mut lands) = (Vec::new(), Vec::new());
    for repeat in 0..REPEATS {
        let at = Instant::now();
        cx.update_window(o.win, |_, w, cx| {
            if repeat % 2 == 0 {
                w.input(case.letter, cx);
            } else {
                w.press("backspace", cx);
            }
            w.render_frame(cx);
        })
        .unwrap();
        keys.push(at.elapsed());
        cx.executor().advance_clock(FILTER_DEBOUNCE);
        lands.extend(landing(cx, o));
        cx.run_until_parked();
    }
    assert_eq!(lands.len(), REPEATS, "each letter filtered anew");
    report(&format!("key in a field, {what}"), keys);
    report(&format!("landing of a new filter, {what}"), lands);
}

#[gpui_kit::test]
#[ignore = "measurement: the longest main-thread blocks of the loaded filters"]
fn main_thread_blocks_at_500_000_rows(cx: &mut TestAppContext) {
    if cfg!(debug_assertions) {
        panic!("numbers count from a release build only");
    }
    let begun = Instant::now();
    let base = batches(&rows(2, ROWS - 1, 100)).1;
    let small = batches(&rows(ROWS + 1, 1_000, 100)).1.remove(0);
    let mut large = batches(&rows(ROWS + 1, 12_000, 4_200)).1;
    large.truncate(BURST);
    assert_eq!(large.len(), BURST);
    assert!(large.iter().all(|b| b.heap_bytes() >= 8 << 20));
    println!("fixture after {:.1?}", begun.elapsed());

    let o = opened(cx, "", "", 0);
    let cases = [
        Case {
            letters: "ASCII",
            col: NAME,
            whole: "even",
            short: "e",
            letter: "v",
        },
        Case {
            letters: "Cyrillic",
            col: DOC,
            whole: "конец",
            short: "к",
            letter: "о",
        },
    ];
    for sorted in [false, true] {
        let order = if sorted { "sorted" } else { "plain" };
        for case in &cases {
            let what = format!("{}, {order}", case.letters);
            start(cx, &o, &base, sorted);
            typing(cx, &o, (&what, case));
            start(cx, &o, &base, sorted);
            arriving(cx, &o, (&what, case), &small, &large);
        }
    }
    println!("total {:.1?}", begun.elapsed());
}
