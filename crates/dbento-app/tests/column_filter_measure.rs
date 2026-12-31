//! The longest single blocks of the main thread under column filters over many loaded rows; run
//! by hand on a release build.
use crate::support::filter::{FIELD, open_field, pane};
use crate::support::loaded_filter::{narrow, rest, shown};
use crate::support::{Opened, batches, click_id, opened, wait_real};
use dbento_app::results::{Arrange, ResultStore};
use dbento_app::runner::Event;
use dbento_app::tab_model::TabModel;
use dbento_core::{ColumnInfo, Engine, RelationKind, ResultBatch};
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{AppContext as _, Context, Keystroke, TestAppContext};
use std::sync::Arc;
use std::time::{Duration, Instant};

const ROWS: u64 = 500_000;
const REPEATS: usize = 20;
/// How many large batches come at once, and how often. Each time adds some 10,000 rows.
const BURST: usize = 10;
const BURSTS: usize = 10;
const SORTS: usize = 5;
/// The longest the main thread may be kept in one frame.
const FRAME: Duration = Duration::from_micros(6_900);
/// The longest any one wait may take before the measurement gives up.
const LIMIT: Duration = Duration::from_secs(120);
/// A stream: its batches of 1,024 rows, one due every so often, about a million rows a second.
const STREAM: u32 = 100;
const DUE: Duration = Duration::from_millis(1);
/// The rows of the one large sorted result.
const MANY_ROWS: u64 = 5_000_000;
/// The columns of [`rows`] after `k`, which stands in no order and is the one sorted by.
const NAME: usize = 1;
const DOC: usize = 2;
/// A table with the columns of [`rows`] and one row.
const TABLE: &str = "CREATE TABLE t(k INTEGER PRIMARY KEY, name TEXT, doc TEXT); \
                     INSERT INTO t VALUES (1, 'even', 'doc');";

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

/// Prints the median and the worst of `times`, and `verdict` of the worst.
fn line(what: &str, mut times: Vec<Duration>, verdict: impl Fn(Duration) -> &'static str) {
    times.sort();
    let Some(&worst) = times.last() else {
        return println!("{what:<58} no sample");
    };
    println!(
        "{what:<58} n {:>3}  median {:>9.3?}  worst {worst:>9.3?}  {}",
        times.len(),
        times[times.len() / 2],
        verdict(worst)
    );
}

/// [`line`] for blocks of the main thread; a missed budget is said and stops nothing.
fn report(what: &str, times: Vec<Duration>) {
    line(
        what,
        times,
        |worst| if worst > FRAME { "OVER" } else { "ok" },
    );
}

/// One turn of the pump: the store takes all the batches queued, then one search is asked for
/// and one frame.
fn pump(m: &mut TabModel, queued: Vec<ResultBatch>, cx: &mut Context<TabModel>) {
    for batch in queued {
        m.apply(Event::Batch {
            run_id: m.run_id(),
            stmt: 0,
            batch,
        });
    }
    m.search_new(cx);
    cx.notify();
}

/// A new run holding `base` below its own first row, sorted by `k` when `sorted`.
fn start(cx: &mut TestAppContext, o: &Opened, base: &[ResultBatch], sorted: bool) {
    o.run(cx, &rows(1, 1, 100));
    o.idle(cx);
    o.model(cx).update(cx, |m, cx| {
        pump(m, base.to_vec(), cx);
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
    let (before, begun) = (state(cx, o), Instant::now());
    loop {
        assert!(begun.elapsed() < LIMIT, "no scan landed");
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

/// Filters by `case`, which about half the rows pass.
fn filter(cx: &mut TestAppContext, o: &Opened, case: &Case) {
    let m = o.model(cx);
    narrow(cx, &m, 0, case.col, case.whole);
    let half = ROWS * 9 / 20..ROWS * 11 / 20;
    assert!(half.contains(&shown(cx, o)), "{} rows", shown(cx, o));
}

/// Small batches arrive under a filter, one at a time.
fn catching_up(cx: &mut TestAppContext, o: &Opened, what: &str, small: &ResultBatch) {
    let m = o.model(cx);
    let mut lands = Vec::new();
    for _ in 0..REPEATS {
        m.update(cx, |m, cx| pump(m, vec![small.clone()], cx));
        lands.extend(landing(cx, o));
        cx.run_until_parked();
    }
    report(&format!("landing of a catch-up, {what}"), lands);
}

/// Scrolls on by a page and draws the frame.
fn scroll(cx: &mut TestAppContext, o: &Opened, row: &mut usize) -> Duration {
    let table = pane(cx, o).read_with(cx, |p, _| p.table().clone());
    *row += 40;
    let at = Instant::now();
    table.update(cx, |t, cx| t.scroll_to_row(*row, cx));
    cx.update_window(o.win, |_, w, cx| w.render_frame(cx))
        .unwrap();
    at.elapsed()
}

/// Bursts of large batches arrive while the grid scrolls, each burst in one turn of the pump.
fn bursts(cx: &mut TestAppContext, o: &Opened, what: &str, large: &[ResultBatch]) {
    let m = o.model(cx);
    let (mut pumps, mut lands) = (Vec::new(), Vec::new());
    let (mut frames, mut searched) = (Vec::new(), Vec::new());
    let mut row = 1_000;
    for _ in 0..BURSTS {
        let queued = large.to_vec();
        let begun = Instant::now();
        m.update(cx, |m, cx| pump(m, queued, cx));
        pumps.push(begun.elapsed());
        // The rows scroll on before the scan ends and after it landed.
        frames.extend((0..3).map(|_| scroll(cx, o, &mut row)));
        while let Some(took) = landing(cx, o) {
            lands.push(took);
            frames.push(scroll(cx, o, &mut row));
            let waiting = m.read_with(cx, |m, _| m.results()[0].store.unsearched());
            if waiting == 0 {
                searched.push(begun.elapsed());
            }
        }
    }
    let waiting = m.read_with(cx, |m, _| m.results()[0].store.unsearched());
    assert_eq!(waiting, 0, "every row was searched");
    report(&format!("pump with ten 8 MiB batches, {what}"), pumps);
    report(&format!("frame scrolled in the burst, {what}"), frames);
    if !lands.is_empty() {
        report(&format!("landing in the burst, {what}"), lands);
        line(
            &format!("until the last batch is searched, {what}"),
            searched,
            |_| "",
        );
    }
}

/// One key as the app takes it: its handlers, then the one frame of a window gone dirty. The
/// kit's `input` and `press` draw three frames more.
fn key(cx: &mut TestAppContext, o: &Opened, name: &'static str) -> Duration {
    let mut key = Keystroke::parse(name).unwrap();
    if name != "backspace" {
        key.key_char = Some(name.to_owned());
    }
    let at = Instant::now();
    cx.update_window(o.win, |_, w, cx| w.dispatch_keystroke(key, cx))
        .unwrap();
    at.elapsed()
}

/// The keys of [`typing`] in whatever input has the focus, for comparison.
fn keys(cx: &mut TestAppContext, o: &Opened, what: &str) {
    let times = (0..REPEATS)
        .map(|repeat| key(cx, o, if repeat % 2 == 0 { "v" } else { "backspace" }))
        .collect();
    report(&format!("key in {what}"), times);
}

/// Someone types a letter in a field and takes it back, over and over.
fn typing(cx: &mut TestAppContext, o: &Opened, (what, case): (&str, &Case)) {
    click_id(cx, o.win, (FIELD, case.col));
    assert_eq!(open_field(cx, o), Some(case.col), "the field is drawn");
    cx.simulate_input(o.win, case.short);
    rest(cx);
    let (mut keys, mut lands) = (Vec::new(), Vec::new());
    for repeat in 0..REPEATS {
        let name = if repeat % 2 == 0 {
            case.letter
        } else {
            "backspace"
        };
        keys.push(key(cx, o, name));
        // The clock runs every task as it goes on, so the rest's end is called for by hand.
        o.model(cx).update(cx, |m, cx| m.apply_loaded(0, cx));
        lands.extend(landing(cx, o));
        cx.run_until_parked();
    }
    assert_eq!(lands.len(), REPEATS, "each letter filtered anew");
    report(&format!("key in a field, {what}"), keys);
    report(&format!("landing of a new filter, {what}"), lands);
}

/// The same keys over as many rows of a browsed table, whose fields search no loaded rows.
fn typing_in_a_browse(cx: &mut TestAppContext, o: &Opened, base: &[ResultBatch]) {
    o.open_relation(cx, "t", RelationKind::Table);
    let m = o.model(cx);
    wait_real(cx, "the browse", |cx| {
        m.read_with(cx, |m, _| m.browse_result() && !m.running())
    });
    m.update(cx, |m, cx| pump(m, base.to_vec(), cx));
    cx.run_until_parked();
    assert!(m.read_with(cx, |m, _| m.browse_result()), "still a browse");
    assert_eq!(shown(cx, o), ROWS, "every row is loaded");
    click_id(cx, o.win, (FIELD, NAME));
    assert_eq!(open_field(cx, o), Some(NAME), "the field is drawn");
    keys(cx, o, "a browsed table's field");
    let bar = pane(cx, o).read_with(cx, |p, _| p.filter_input().clone());
    cx.update_window(o.win, |_, w, cx| bar.update(cx, |s, cx| s.focus(w, cx)))
        .unwrap();
    cx.run_until_parked();
    keys(cx, o, "a browsed table's WHERE bar");
}

/// Someone sorts the loaded rows by a click on the header of `k`, with the frames a click draws.
fn sorting(cx: &mut TestAppContext, o: &Opened, what: &str) {
    let m = o.model(cx);
    let mut clicks = Vec::new();
    for _ in 0..SORTS {
        let at = Instant::now();
        click_id(cx, o.win, ("result-col", 0usize));
        clicks.push(at.elapsed());
        let sorted = m.read_with(cx, |m, _| m.results()[0].store.local_sort());
        assert_eq!(sorted, Some((0, false)), "the click sorted");
        m.update(cx, |m, cx| m.sort_loaded(0, 0, None, cx));
        cx.run_until_parked();
    }
    report(&format!("click that sorts, {what}"), clicks);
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

    let o = opened(cx, TABLE, "", 0);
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
            filter(cx, &o, case);
            catching_up(cx, &o, &what, &small);
            bursts(cx, &o, &what, &large);
        }
        // What the same rows cost without a filter; only the difference is the filter's.
        start(cx, &o, &base, sorted);
        let tab = o.shell.read_with(cx, |s, _| s.tab().unwrap().clone());
        let editor = tab.read_with(cx, |t, _| t.editor().clone());
        cx.update_window(o.win, |_, w, cx| editor.update(cx, |e, cx| e.focus(w, cx)))
            .unwrap();
        cx.run_until_parked();
        keys(cx, &o, &format!("the SQL editor, {order}"));
        bursts(cx, &o, &format!("no filter, {order}"), &large);
    }
    start(cx, &o, &base, false);
    sorting(cx, &o, "no filter");
    for case in &cases {
        filter(cx, &o, case);
        sorting(cx, &o, &format!("{} filter", case.letters));
        o.model(cx)
            .update(cx, |m, cx| m.clear_loaded_filters(0, cx));
        cx.run_until_parked();
    }
    typing_in_a_browse(cx, &o, &base);
    println!("total {:.1?}", begun.elapsed());
}

/// Batches arrive on a sorted store without a window: each step of placing them apart, with every
/// row placed before the next arrive.
fn placing(what: &str, s: &mut ResultStore, queued: &[ResultBatch]) {
    let (mut pushes, mut jobs, mut lands) = (Vec::new(), Vec::new(), Vec::new());
    for _ in 0..BURSTS {
        let queued = queued.to_vec();
        let at = Instant::now();
        queued.into_iter().for_each(|b| s.push(b));
        let job = s.arrange().expect("rows wait");
        pushes.push(at.elapsed());
        let at = Instant::now();
        let found = job.run().expect("nothing stops it");
        jobs.push(at.elapsed());
        // The store holds the last of the old order by now, so this frees it too.
        let at = Instant::now();
        let walked = s.land(found);
        lands.push(at.elapsed());
        assert_eq!((walked, s.unsearched()), (0, 0), "all placed, none walked");
    }
    report(&format!("arrival alone, {what}"), pushes);
    report(&format!("landing alone, old order freed, {what}"), lands);
    line(&format!("job in the background, {what}"), jobs, |_| "");
}

/// A store of `batches` sorted by its first column, filtered by `text` in the second when given.
fn sorted_store(
    columns: &Arc<[ColumnInfo]>,
    batches: &[ResultBatch],
    text: Option<&str>,
) -> ResultStore {
    let mut s = ResultStore::new(Arc::clone(columns));
    batches.iter().for_each(|b| s.push(b.clone()));
    s.sort_local(0, false);
    if let Some(text) = text {
        s.set_column_text(NAME, text, Some(Engine::Sqlite));
        let found = s.filter_scan().and_then(Arrange::run);
        s.land(found.expect("the filter was searched"));
    }
    s
}

/// Batches of a stream arrive as they fall due, one turn of the pump for all that are, until every
/// row has its place. A job runs on this thread, so what falls due meanwhile comes at once after
/// it, as it would wait in the queue; its time is no block.
fn stream(cx: &mut TestAppContext, o: &Opened, what: &str, batch: &ResultBatch) {
    let m = o.model(cx);
    let before = m.read_with(cx, |m, _| m.results()[0].store.rows());
    let (mut pumps, mut lands, mut came) = (Vec::new(), Vec::new(), 0);
    let begun = Instant::now();
    loop {
        assert!(begun.elapsed() < LIMIT, "the stream never ended");
        let due = (begun.elapsed().as_micros() / DUE.as_micros()) as u32 + 1;
        let due = due.min(STREAM);
        if due > came {
            let queued = vec![batch.clone(); (due - came) as usize];
            came = due;
            let at = Instant::now();
            m.update(cx, |m, cx| pump(m, queued, cx));
            pumps.push(at.elapsed());
        }
        let shown = state(cx, o);
        let at = Instant::now();
        let ran = cx.executor().tick();
        let took = at.elapsed();
        if state(cx, o) != shown {
            lands.push(took);
        }
        let waiting = m.read_with(cx, |m, _| m.results()[0].store.unsearched());
        if came == STREAM && waiting == 0 && !ran {
            break;
        }
    }
    let took = begun.elapsed();
    let rows = m.read_with(cx, |m, _| m.results()[0].store.rows());
    assert_eq!(
        rows - before,
        u64::from(STREAM) * batch.len() as u64,
        "all came"
    );
    println!(
        "{:<58} {} landings in {took:.1?}, {:.0} a second",
        format!("stream of {STREAM} batches, {what}"),
        lands.len(),
        lands.len() as f64 / took.as_secs_f64()
    );
    report(&format!("pump in the stream, {what}"), pumps);
    report(&format!("landing in the stream, {what}"), lands);
}

#[gpui_kit::test]
#[ignore = "measurement: placing the rows that arrive on a sorted result"]
fn placing_rows_at_500_000_and_5_000_000(cx: &mut TestAppContext) {
    if cfg!(debug_assertions) {
        panic!("numbers count from a release build only");
    }
    let begun = Instant::now();
    let (columns, base) = batches(&rows(2, ROWS - 1, 100));
    let batch = batches(&rows(ROWS + 1, 1_024, 100)).1.remove(0);
    assert_eq!(batch.len(), 1_024);
    let mut large = batches(&rows(ROWS + 1, 12_000, 4_200)).1;
    large.truncate(BURST);
    assert!(large.len() == BURST && large.iter().all(|b| b.heap_bytes() >= 8 << 20));
    println!("fixture after {:.1?}", begun.elapsed());
    for (what, text) in [("no filter", None), ("ASCII filter", Some("even"))] {
        let mut s = sorted_store(&columns, &base, text);
        placing(&format!("ten 8 MiB, {what}"), &mut s, &large);
    }
    drop(large);

    let o = opened(cx, TABLE, "", 0);
    for (what, text) in [("no filter", None), ("ASCII filter", Some("even"))] {
        start(cx, &o, &base, true);
        if let Some(text) = text {
            let m = o.model(cx);
            narrow(cx, &m, 0, NAME, text);
        }
        stream(cx, &o, what, &batch);
    }
    drop(base);

    let one_column = |first: u64, count: u64| {
        batches(&format!(
            "WITH RECURSIVE r(x) AS (SELECT {first} UNION ALL SELECT x + 1 FROM r WHERE x < {last}) \
             SELECT x * 48271 % 1000003 AS k FROM r",
            last = first + count - 1
        ))
    };
    let (columns, many) = one_column(1, MANY_ROWS);
    let heap: usize = many.iter().map(ResultBatch::heap_bytes).sum();
    println!("{MANY_ROWS} rows of one column hold {} MiB", heap >> 20);
    assert!(heap < 1 << 30, "the fixture is too large");
    let mut s = sorted_store(&columns, &[], None);
    many.into_iter().for_each(|b| s.push(b));
    s.sort_local(0, false);
    let more = one_column(MANY_ROWS + 1, 1_024).1;
    placing(&format!("1,024 rows on {MANY_ROWS}"), &mut s, &more);
    println!("total {:.1?}", begun.elapsed());
}
