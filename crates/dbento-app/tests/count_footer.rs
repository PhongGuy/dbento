//! The footer's words for a result's rows and its count, the clock they name, and which work
//! closed a parked stream.
use dbento_app::results_pane::{CountFacts, clock_hm_in, count_footer, expiry_note};
use dbento_app::tab_model::{CountState, Expiry};
use std::time::{Duration, Instant, SystemTime};

fn done(rows: u64, extra_results: u32, stale: bool) -> CountState {
    CountState::Done {
        rows,
        extra_results,
        at: SystemTime::UNIX_EPOCH,
        stale,
    }
}
fn facts(loaded: u64, more: bool, count: &CountState) -> CountFacts<'_> {
    CountFacts {
        loaded,
        more,
        count,
        elapsed: Duration::from_millis(4_300),
        clock: "14:02",
        scalar: false,
        staged: false,
    }
}
fn shown(f: CountFacts) -> (String, Option<String>, Option<String>, bool) {
    let c = count_footer(&f);
    (c.rows, c.progress, c.total, c.failed)
}
fn some(s: &str) -> Option<String> {
    Some(s.to_owned())
}

#[test]
fn no_count_shows_the_loaded_rows() {
    assert_eq!(
        shown(facts(1_000, true, &CountState::Idle)),
        ("1,000+ rows".into(), None, None, false)
    );
    assert_eq!(shown(facts(1, false, &CountState::Idle)).0, "1 row");
}

#[test]
fn a_running_count_shows_its_rows_and_seconds() {
    let c = CountState::Counting {
        id: 1,
        rows: 12_400,
        started: Instant::now(),
    };
    assert_eq!(
        shown(facts(1_000, true, &c)),
        (
            "1,000+ rows".into(),
            some("counting 12,400 rows \u{b7} 4 s"),
            None,
            false
        )
    );
    let browse = CountFacts {
        scalar: true,
        ..facts(1_000, true, &c)
    };
    assert_eq!(shown(browse).1, some("counting \u{b7} 4 s"));
}

#[test]
fn a_total_past_the_loaded_rows_reads_loaded_of_total() {
    assert_eq!(
        shown(facts(1_000, true, &done(25_000, 0, false))),
        (
            "1,000 of 25,000 rows".into(),
            None,
            some("counted 14:02"),
            false
        )
    );
}

#[test]
fn a_park_exactly_at_the_total_never_reads_n_of_n() {
    assert_eq!(
        shown(facts(5_000, true, &done(5_000, 0, false))),
        ("5,000+ rows".into(), None, some("counted 14:02"), false)
    );
}

#[test]
fn a_total_equal_to_every_loaded_row_is_said_once() {
    assert_eq!(
        shown(facts(25_000, false, &done(25_000, 0, false))),
        ("25,000 rows".into(), None, None, false)
    );
    assert_eq!(shown(facts(1, false, &done(1, 0, false))).0, "1 row");
}

#[test]
fn a_total_the_loaded_rows_contradict_is_out_of_date() {
    assert_eq!(
        shown(facts(25_050, true, &done(25_000, 0, false))),
        (
            "25,050+ rows".into(),
            None,
            some("count of 25,000 (14:02) is out of date"),
            false
        )
    );
    assert_eq!(
        shown(facts(24_990, false, &done(25_000, 0, false))),
        (
            "24,990 rows".into(),
            None,
            some("count of 25,000 (14:02) is out of date"),
            false
        )
    );
}

#[test]
fn a_count_from_before_a_commit_says_so() {
    assert_eq!(
        shown(facts(1_000, true, &done(25_000, 0, true))).2,
        some("counted 14:02, before your commit")
    );
}

#[test]
fn more_result_sets_and_unsaved_edits_follow_the_time() {
    assert_eq!(
        shown(facts(1_000, true, &done(25_000, 2, false))).2,
        some("counted 14:02 \u{b7} 2 more result sets")
    );
    assert_eq!(
        shown(facts(1_000, true, &done(25_000, 1, false))).2,
        some("counted 14:02 \u{b7} 1 more result set")
    );
    let d = done(2_500, 0, false);
    let staged = CountFacts {
        staged: true,
        ..facts(1_000, true, &d)
    };
    assert_eq!(
        shown(staged).2,
        some("counted 14:02 \u{b7} unsaved changes not counted")
    );
}

#[test]
fn a_cancelled_count_says_how_far_it_got() {
    assert_eq!(
        shown(facts(
            1_000,
            true,
            &CountState::Cancelled { at_least: 8_192 }
        )),
        (
            "1,000+ rows".into(),
            None,
            some("count cancelled at 8,192+ rows"),
            false
        )
    );
    assert_eq!(
        shown(facts(1_000, true, &CountState::Cancelled { at_least: 0 })).2,
        some("count cancelled")
    );
}

#[test]
fn a_failed_count_reads_as_a_failure() {
    let f = CountState::Failed("timed out after 8,192 rows".into());
    assert_eq!(
        shown(facts(1_000, true, &f)),
        (
            "1,000+ rows".into(),
            None,
            some("count failed: timed out after 8,192 rows"),
            true
        )
    );
}

#[test]
fn the_clock_reads_hours_and_minutes_in_the_zone() {
    let at = SystemTime::UNIX_EPOCH + Duration::from_secs(14 * 3_600 + 2 * 60 + 11);
    assert_eq!(clock_hm_in(at, &jiff::tz::TimeZone::UTC), "14:02");
    let plus2 = jiff::tz::TimeZone::fixed(jiff::tz::Offset::constant(2));
    assert_eq!(clock_hm_in(at, &plus2), "16:02");
}

#[test]
fn a_closed_stream_names_the_work_that_closed_it() {
    assert_eq!(expiry_note(Expiry::Counted), "Stream closed for the count");
    assert_eq!(
        expiry_note(Expiry::Superseded),
        "Stream closed for the export"
    );
}
