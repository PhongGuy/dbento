//! Rows landing in a sorted result move what the user picked along with its row, worked out
//! without a window.
use crate::support;
use crate::support::arrange::catch_up;
use dbento_app::copy::{CopyFormat, copy_range};
use dbento_app::grid::GridSelection;
use dbento_app::results::ResultStore;
use dbento_app::results_pane::Followed;
use gpui_kit::component::table::TableSelection;

fn push(s: &mut ResultStore, values: &str) {
    for b in support::batches(&format!("SELECT * FROM (VALUES {values})")).1 {
        s.push(b);
    }
}

/// 10, 20, 30 and 40, sorted.
fn sorted(descending: bool) -> ResultStore {
    let (columns, batches) =
        support::batches("SELECT * FROM (VALUES (30, 'c'), (10, 'a'), (40, 'd'), (20, 'b'))");
    let mut s = ResultStore::new(columns);
    batches.into_iter().for_each(|b| s.push(b));
    s.sort_local(0, descending);
    s
}

/// Lands 15, 5 and 25 among the four rows, and hands `check` the way from the order before.
fn landed(mut s: ResultStore, inserted: usize, check: impl FnOnce(Followed<'_>)) {
    let seen = s.shown_order().cloned();
    push(&mut s, "(15, 'x'), (5, 'y'), (25, 'z')");
    catch_up(&mut s);
    check(Followed {
        seen: seen.as_deref().map(Vec::as_slice),
        store: &s,
        inserted,
    });
}

#[test]
fn a_row_follows_what_it_showed() {
    // 5 10 15 20 25 30 40, and the other way round.
    landed(sorted(false), 0, |f| {
        assert_eq!([0, 1, 2, 3].map(|r| f.row(r)), [1, 3, 5, 6].map(Some));
        assert_eq!(f.row(4), None, "no such row was shown");
    });
    landed(sorted(true), 0, |f| {
        assert_eq!([0, 1, 2, 3].map(|r| f.row(r)), [0, 1, 3, 5].map(Some));
    });
}

#[test]
fn an_inserted_row_stays_and_the_rows_below_follow() {
    landed(sorted(false), 2, |f| {
        assert_eq!([0, 1, 2, 3].map(|r| f.row(r)), [0, 1, 3, 5].map(Some));
    });
}

#[test]
fn a_row_shown_as_it_came_stays() {
    let mut s = sorted(false);
    s.clear_local_sort();
    landed(s, 0, |f| {
        assert_eq!([0, 3].map(|r| f.row(r)), [0, 3].map(Some));
    });
}

#[test]
fn a_selection_follows_its_row_and_a_column_stays() {
    landed(sorted(false), 0, |f| {
        for (before, after) in [
            (TableSelection::Cell(1, 2), TableSelection::Cell(3, 2)),
            (TableSelection::Row(2), TableSelection::Row(5)),
            (TableSelection::Column(1), TableSelection::Column(1)),
            (TableSelection::None, TableSelection::None),
            (TableSelection::Cell(9, 1), TableSelection::None),
        ] {
            assert_eq!(f.selection(before), after, "{before:?}");
        }
    });
}

#[test]
fn a_range_keeps_its_two_corners_and_its_added_rows() {
    // Dragged upwards, so the moving corner is the upper one.
    let mut range = GridSelection::new((2, 2), (1, 1));
    range.toggle_row(3);
    range.limit_to(4);
    let mut after = GridSelection::new((5, 2), (3, 1));
    after.toggle_row(6);
    after.limit_to(4);
    landed(sorted(false), 0, |f| {
        assert_eq!(f.range(&range), Some(after));
        assert_eq!(f.range(&GridSelection::new((0, 1), (9, 1))), None);
        let mut gone = GridSelection::new((0, 1), (0, 1));
        gone.toggle_row(9);
        assert_eq!(f.range(&gone), Some(GridSelection::new((1, 1), (1, 1))));
    });
}

#[test]
fn a_followed_range_copies_the_rows_it_was_made_over() {
    let mut range = GridSelection::new((0, 1), (2, 1));
    range.limit_to(4);
    let copy = |f: &Followed<'_>, range: &GridSelection| {
        copy_range(f.store, range, None, f.inserted, &CopyFormat::Tsv, false)
    };
    landed(sorted(false), 0, |f| {
        let mut range = f.range(&range).expect("both corners are shown");
        assert_eq!(copy(&f, &range).as_deref(), Some("10\n20\n30"));
        // A landed row the user then adds is copied like any other.
        range.toggle_row(2);
        assert_eq!(copy(&f, &range).as_deref(), Some("10\n15\n20\n30"));
        // Moving the corner makes the range anew over what is shown.
        range.set_focus((3, 1));
        range.toggle_row(2);
        assert_eq!(copy(&f, &range).as_deref(), Some("10\n15\n20"));
    });
}

#[test]
fn an_inserted_row_does_not_shift_what_a_limited_range_copies() {
    let mut range = GridSelection::new((0, 1), (3, 1));
    range.limit_to(4);
    landed(sorted(false), 1, |f| {
        let range = f.range(&range).expect("both corners are shown");
        let text = copy_range(f.store, &range, None, 1, &CopyFormat::Tsv, false);
        assert_eq!(text.as_deref(), Some("10\n20\n30"));
    });
}

#[test]
fn a_limit_holds_until_the_corner_moves() {
    let mut range = GridSelection::new((0, 1), (4, 1));
    assert!(!range.excludes(2, 100), "no limit yet");
    range.limit_to(4);
    range.limit_to(9);
    assert!(range.excludes(2, 4), "the first limit stands");
    assert!(!range.excludes(2, 3));
    range.toggle_row(2);
    assert!(!range.excludes(2, 4), "added whole");
    range.toggle_row(2);
    range.set_focus((3, 1));
    range.limit_to(9);
    assert!(!range.excludes(2, 8));
    assert!(range.excludes(2, 9));
}

const PITCH: f32 = 26.;

#[test]
fn the_first_row_in_view_keeps_its_place() {
    landed(sorted(false), 0, |f| {
        // Row 1 leads, cut off by a few pixels, and goes to row 3.
        assert_eq!(f.scroll_shift(-PITCH - 7., PITCH, None), -2. * PITCH);
        assert_eq!(f.scroll_shift(-7., PITCH, None), -PITCH);
    });
}

/// An offset a rounding error short of a row's top shows nothing of the row above it.
#[test]
fn a_row_out_of_view_by_a_hair_does_not_lead() {
    landed(sorted(false), 0, |f| {
        assert_eq!(f.scroll_shift(-2. * PITCH + 0.01, PITCH, None), -3. * PITCH);
    });
}

#[test]
fn an_open_menus_row_keeps_its_place_instead() {
    landed(sorted(false), 0, |f| {
        assert_eq!(f.scroll_shift(-7., PITCH, Some(2)), -3. * PITCH);
    });
}

#[test]
fn the_top_stays_the_top() {
    landed(sorted(false), 0, |f| {
        for y in [0., 12.] {
            assert_eq!(f.scroll_shift(y, PITCH, None), 0.);
            assert_eq!(f.scroll_shift(y, PITCH, Some(2)), 0.);
        }
        assert_eq!(f.scroll_shift(-900., PITCH, None), 0., "no row is there");
        assert_eq!(f.scroll_shift(-30., 0., None), 0., "nothing laid out");
    });
}
