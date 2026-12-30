//! The filter row over a query's loaded rows: typing narrows them, and never another result's.
use crate::support::filter::{FIELD, open_field, selection};
use crate::support::loaded_filter::{T, queried, rest, shown};
use crate::support::{click_id, label_of, opened, present, wait_real};
use dbento_app::runner::StatementEnd;
use dbento_app::tab_model::TabModel;
use gpui_kit::TestAppContext;
use gpui_kit::component::table::TableSelection;

#[gpui_kit::test]
fn typing_in_a_field_narrows_the_rows_once_it_rests(cx: &mut TestAppContext) {
    let o = queried(cx);
    let field = |cx: &mut TestAppContext| label_of(cx, o.win, (FIELD, 1usize));
    assert_eq!(field(cx).as_deref(), Some("Filter name"));
    click_id(cx, o.win, (FIELD, 1usize));
    assert_eq!(open_field(cx, &o), Some(1));
    cx.simulate_input(o.win, "ann");
    cx.run_until_parked();
    assert_eq!(shown(cx, &o), 3, "typing has not rested");
    rest(cx);
    assert_eq!(shown(cx, &o), 2);
    assert_eq!(label_of(cx, o.win, "cell-1-1").as_deref(), Some("Joanna"));
    assert_eq!(
        field(cx).as_deref(),
        Some("Filter name: ann"),
        "never \"not applied yet\": nothing waits for Enter here"
    );
    assert_eq!(open_field(cx, &o), Some(1), "typing goes on");
    assert_eq!(selection(cx, &o), TableSelection::None);
    assert!(
        !present(cx, o.win, "local-sort"),
        "a field click never sorts"
    );
}

#[gpui_kit::test]
fn the_placeholder_says_how_plain_text_is_read(cx: &mut TestAppContext) {
    let o = queried(cx);
    o.model(cx).read_with(cx, |m, _| {
        let equals = [0, 1].map(|col| m.field_equals(0, col));
        assert_eq!(equals, [true, false], "an INTEGER column, then a TEXT one");
        assert!(m.has_field(0, 2) && !m.has_field(0, 3) && !m.has_field(1, 0));
    });
}

#[gpui_kit::test]
fn a_text_that_does_not_read_says_why_and_what_still_filters(cx: &mut TestAppContext) {
    let o = queried(cx);
    click_id(cx, o.win, (FIELD, 0usize));
    cx.simulate_input(o.win, "<=2");
    rest(cx);
    cx.simulate_keystrokes(o.win, "backspace");
    rest(cx);
    assert_eq!(shown(cx, &o), 2);
    assert_eq!(
        label_of(cx, o.win, (FIELD, 0usize)).as_deref(),
        Some("Filter id: <=, type a value, still filtered by <=2")
    );
    click_id(cx, o.win, (FIELD, 1usize));
    cx.simulate_input(o.win, "=");
    rest(cx);
    assert_eq!(
        label_of(cx, o.win, (FIELD, 1usize)).as_deref(),
        Some("Filter name: =, type a value"),
        "nothing filters by name"
    );
}

#[gpui_kit::test]
fn columns_of_one_name_have_fields_of_their_own(cx: &mut TestAppContext) {
    let o = opened(cx, T, "", 0);
    o.run(cx, "SELECT id AS a, name AS a FROM t");
    o.idle(cx);
    click_id(cx, o.win, (FIELD, 1usize));
    cx.simulate_input(o.win, "bob");
    rest(cx);
    assert_eq!(shown(cx, &o), 1);
    for (col, label) in [(0usize, "Filter a"), (1, "Filter a: bob")] {
        assert_eq!(label_of(cx, o.win, (FIELD, col)).as_deref(), Some(label));
    }
    click_id(cx, o.win, (FIELD, 0usize));
    assert_eq!(crate::support::filter::typed(cx, &o), "");
}

#[gpui_kit::test]
fn a_new_run_closes_the_field_and_drops_its_text(cx: &mut TestAppContext) {
    let o = queried(cx);
    click_id(cx, o.win, (FIELD, 1usize));
    cx.simulate_input(o.win, "ann");
    o.run(cx, "SELECT id, name, note FROM t");
    o.idle(cx);
    rest(cx);
    assert_eq!((open_field(cx, &o), shown(cx, &o)), (None, 3));
}

#[gpui_kit::test]
fn switching_results_filters_the_one_typed_in_at_once(cx: &mut TestAppContext) {
    let o = opened(cx, T, "", 0);
    o.run(cx, "SELECT id, name FROM t; SELECT id, name FROM t");
    o.idle(cx);
    let counts = |cx: &mut TestAppContext| {
        o.model(cx).read_with(cx, |m, _| {
            [0, 1].map(|ix: usize| m.results()[ix].store.shown())
        })
    };
    click_id(cx, o.win, ("statement-result", 0usize));
    click_id(cx, o.win, (FIELD, 1usize));
    cx.simulate_input(o.win, "ann");
    click_id(cx, o.win, ("statement-result", 1usize));
    assert_eq!(open_field(cx, &o), None);
    assert_eq!(
        counts(cx),
        [2, 3],
        "applied where it was typed, without a rest"
    );
    rest(cx);
    assert_eq!(counts(cx), [2, 3]);
    click_id(cx, o.win, ("statement-result", 0usize));
    assert_eq!(
        label_of(cx, o.win, (FIELD, 1usize)).as_deref(),
        Some("Filter name: ann"),
        "a switch keeps the filter"
    );
}

#[gpui_kit::test]
fn switching_tabs_filters_the_tab_typed_in(cx: &mut TestAppContext) {
    let o = queried(cx);
    let first = o.model(cx);
    click_id(cx, o.win, (FIELD, 1usize));
    cx.simulate_input(o.win, "ann");
    cx.simulate_keystrokes(o.win, "secondary-t");
    cx.run_until_parked();
    assert_ne!(o.model(cx), first, "another tab is active");
    o.run(cx, "SELECT id, name, note FROM t");
    o.idle(cx);
    rest(cx);
    assert_eq!(shown(cx, &o), 3, "the text belonged to the first tab");
    assert_eq!(first.read_with(cx, |m, _| m.results()[0].store.shown()), 2);
}

#[gpui_kit::test]
fn a_result_that_failed_after_its_first_rows_offers_no_row_to_hide(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    o.run(
        cx,
        "WITH RECURSIVE r(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM r WHERE x < 5000) \
         SELECT abs(CASE x WHEN 4000 THEN -9223372036854775807 - 1 ELSE x END) AS x FROM r",
    );
    let m = o.model(cx);
    wait_real(cx, "the first rows", |cx| {
        m.read_with(cx, |m, _| m.has_more() || m.parked_at_cap().is_some())
    });
    m.update(cx, |m, _| m.fetch_all());
    wait_real(cx, "the failure", |cx| {
        m.read_with(cx, |m, _| m.results()[0].store.end().is_some())
    });
    let failed = |m: &TabModel| matches!(m.results()[0].store.end(), Some(StatementEnd::Failed(_)));
    assert!(m.read_with(cx, |m, _| failed(m) && m.results()[0].store.rows() > 0));
    assert!(!present(cx, o.win, (FIELD, 0usize)), "the error shows");
    assert!(!present(cx, o.win, "column-filters-toggle"));
}
