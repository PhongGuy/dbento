//! Column filters in the tab model: what a field holds, what runs on Enter, and what every
//! other change of the browse keeps.
use crate::support::{exec, fixture, ready, wait_real};
use dbento_app::browse::{BrowseState, misfits};
use dbento_app::tab_model::{Discard, TabModel};
use dbento_core::{Browse, BrowseError, ColumnFilter, FilterTextError, RelationRef, Sort};
use gpui_kit::{Entity, TestAppContext};

const T: &str = "CREATE TABLE t(id INTEGER PRIMARY KEY, name TEXT, n INTEGER); \
                 INSERT INTO t VALUES (1, 'ann', 5), (2, 'bob', 7), (3, 'Joanna', NULL); \
                 CREATE TABLE other(id INTEGER PRIMARY KEY);";

fn draft(cx: &mut TestAppContext, m: &Entity<TabModel>, column: &str, text: &str) {
    m.update(cx, |m, cx| m.set_column_draft(column, text, cx));
}
fn apply(cx: &mut TestAppContext, m: &Entity<TabModel>, filter: &str) -> bool {
    m.update(cx, |m, cx| m.apply_filters(filter, cx))
}
/// The applied column filters as `column text`, and the browse SQL's conditions.
fn applied(cx: &mut TestAppContext, m: &Entity<TabModel>) -> (Vec<String>, String) {
    m.read_with(cx, |m, _| {
        let text = |c: &ColumnFilter| format!("{} {}", c.column(), c.text());
        let sql = m.browse().unwrap().sql();
        let tail = sql.split_once("main.t").unwrap().1;
        (
            m.column_filters().iter().map(text).collect(),
            tail.to_owned(),
        )
    })
}
fn field(
    cx: &mut TestAppContext,
    m: &Entity<TabModel>,
    c: &str,
) -> (String, Option<FilterTextError>) {
    m.read_with(cx, |m, _| {
        let (text, error) = m.column_field(c);
        (text.to_owned(), error)
    })
}

#[gpui_kit::test]
fn enter_applies_the_where_text_and_every_field(cx: &mut TestAppContext) {
    let fx = fixture(T, "");
    let m = ready(cx, &fx, "t");
    draft(cx, &m, "name", "ann");
    draft(cx, &m, "n", "5");
    assert_eq!(applied(cx, &m).0, [""; 0], "nothing runs while typing");
    assert!(apply(cx, &m, "id < 3"));
    let (filters, sql) = applied(cx, &m);
    assert_eq!(filters, ["name ann", "n 5"]);
    assert_eq!(
        sql,
        "\nWHERE (\nid < 3\n)\nAND name LIKE '%ann%' ESCAPE '!'\nAND n = '5'\nORDER BY id ASC"
    );
    // An emptied field drops its filter; the others stay.
    draft(cx, &m, "name", " ");
    assert!(apply(cx, &m, ""));
    assert_eq!(applied(cx, &m).0, ["n 5"]);
}

#[gpui_kit::test]
fn a_value_that_does_not_fit_runs_nothing_and_says_why(cx: &mut TestAppContext) {
    let fx = fixture(T, "");
    let m = ready(cx, &fx, "t");
    let run = m.read_with(cx, |m, _| m.run_id());
    draft(cx, &m, "name", "ann");
    draft(cx, &m, "n", "abc");
    assert_eq!(
        field(cx, &m, "n"),
        ("abc".into(), Some(FilterTextError::NotANumber))
    );
    assert_eq!(field(cx, &m, "name"), ("ann".into(), None));
    assert!(!apply(cx, &m, "id < 3"));
    m.read_with(cx, |m, _| {
        assert_eq!((m.run_id(), m.bad_draft()), (run, Some("n")));
        assert_eq!(m.browse().unwrap().browse().filter, None);
        assert!(m.column_filters().is_empty());
    });
}

#[gpui_kit::test]
fn sorting_and_the_cell_filter_keep_the_columns(cx: &mut TestAppContext) {
    let fx = fixture(T, "");
    let m = ready(cx, &fx, "t");
    draft(cx, &m, "n", "!null");
    assert!(apply(cx, &m, ""));
    draft(cx, &m, "name", "bo");
    assert!(m.update(cx, |m, cx| m.cycle_sort("name", cx)));
    assert!(m.update(cx, |m, cx| m.set_sort(Some(Sort::new("id", true)), cx)));
    assert!(m.update(cx, |m, cx| m.apply_filter("id = 2", cx)));
    let (filters, sql) = applied(cx, &m);
    assert_eq!(filters, ["n !null"]);
    assert_eq!(
        sql,
        "\nWHERE (\nid = 2\n)\nAND n IS NOT NULL\nORDER BY id DESC"
    );
    assert_eq!(
        field(cx, &m, "name").0,
        "bo",
        "typing that did not run stays"
    );
    let settings = m.read_with(cx, |m, _| m.browse_settings().unwrap());
    assert_eq!(settings.columns, [ColumnFilter::new("n", "!null")]);
}

#[gpui_kit::test]
fn staged_edits_ask_first_and_keep_puts_the_fields_back(cx: &mut TestAppContext) {
    let fx = fixture(T, "");
    let m = ready(cx, &fx, "t");
    assert!(m.update(cx, |m, cx| m.stage_cell(0, 1, "z", cx)));
    for discard in [false, true] {
        draft(cx, &m, "name", "bob");
        assert!(!apply(cx, &m, ""));
        let q = m
            .read_with(cx, |m, _| m.discard_question().cloned())
            .unwrap();
        let columns = vec![ColumnFilter::new("name", "bob")];
        assert_eq!(q.action, Discard::Filter(String::new(), columns));
        m.update(cx, |m, cx| m.answer_discard(q.id, discard, cx));
        let want = if discard { "bob" } else { "" };
        assert_eq!(field(cx, &m, "name").0, want);
    }
    assert_eq!(applied(cx, &m).0, ["name bob"]);
}

#[gpui_kit::test]
fn another_table_forgets_the_fields_and_a_reload_keeps_the_filters(cx: &mut TestAppContext) {
    let fx = fixture(T, "");
    let m = ready(cx, &fx, "t");
    draft(cx, &m, "name", "ann");
    assert!(apply(cx, &m, ""));
    draft(cx, &m, "n", "5");
    let load = |cx: &mut TestAppContext, table: &str| {
        let rel = RelationRef::new("main", table);
        let same = m.read_with(cx, |m, _| m.browse_settings().unwrap());
        let browse = if table == "t" {
            same
        } else {
            Browse::default()
        };
        m.update(cx, |m, cx| m.load_target_browse(rel.clone(), browse, cx));
        wait_real(cx, table, |cx| {
            m.read_with(cx, |m, _| {
                m.target_pending().is_none() && *m.browse().unwrap().target().relation() == rel
            })
        });
    };
    load(cx, "t");
    assert_eq!(applied(cx, &m).0, ["name ann"]);
    assert_eq!(field(cx, &m, "n").0, "5");
    load(cx, "other");
    assert_eq!(field(cx, &m, "n").0, "");
    assert!(m.read_with(cx, |m, _| m.column_filters().is_empty()));
}

#[gpui_kit::test]
fn a_walk_back_replaces_the_fields_or_says_which_filter_does_not_fit(cx: &mut TestAppContext) {
    let fx = fixture(T, "");
    let m = ready(cx, &fx, "t");
    draft(cx, &m, "name", "ann");
    let run = m.read_with(cx, |m, _| m.run_id());
    for (column, text, reason) in [
        ("gone", "x", "no column gone to filter (typed: x)"),
        (
            "n",
            "abc",
            "the filter on n: this column holds numbers (typed: abc)",
        ),
    ] {
        let columns = vec![
            ColumnFilter::new("id", "1"),
            ColumnFilter::new(column, text),
        ];
        assert!(!m.update(cx, |m, cx| m.replace_filters("id > 1", columns, cx)));
        m.read_with(cx, |m, _| {
            assert_eq!((m.run_id(), m.filter_error()), (run, Some(reason)));
            assert!(m.column_filters().is_empty(), "nothing was applied in part");
        });
        assert!(
            !m.update(cx, |m, cx| m.remove_misfits(cx)),
            "the tab is not held"
        );
        assert_eq!(field(cx, &m, "name").0, "ann", "a refusal keeps the typing");
    }
    let kept = vec![ColumnFilter::new("n", "7")];
    assert!(m.update(cx, |m, cx| m.replace_filters("id > 1", kept.clone(), cx)));
    assert_eq!(applied(cx, &m).0, ["n 7"]);
    assert_eq!(field(cx, &m, "name").0, "");
    assert_eq!(
        m.read_with(cx, |m, _| m.filter_error().map(str::to_owned)),
        None
    );
    let target = m.read_with(cx, |m, _| m.browse().unwrap().target().clone());
    assert!(misfits(&target, &kept).is_empty());
    let gone = [ColumnFilter::new("gone", "x")];
    let unknown = BrowseError::UnknownFilter {
        column: "gone".into(),
    };
    assert_eq!(misfits(&target, &gone), vec![(gone[0].clone(), unknown)]);
    // Every builder starts from the whole browse, so a state keeps its columns through each.
    let state = BrowseState::new(target, Browse::default().with_columns(kept.clone())).unwrap();
    let state = state
        .with_filters("id > 1", kept.clone())
        .unwrap()
        .with_next_sort("n")
        .unwrap();
    let state = state.with_sort(Some(Sort::new("id", true))).unwrap();
    assert_eq!(state.browse().columns, kept);
}

#[gpui_kit::test]
fn a_draft_goes_with_its_column_and_the_others_stay(cx: &mut TestAppContext) {
    let fx = fixture(T, "");
    let m = ready(cx, &fx, "t");
    draft(cx, &m, "n", "abc");
    draft(cx, &m, "name", "ann");
    exec(&fx, "ALTER TABLE t DROP COLUMN n");
    let rel = RelationRef::new("main", "t");
    m.update(cx, |m, cx| m.load_target_browse(rel, Browse::default(), cx));
    wait_real(cx, "the table without n", |cx| {
        m.read_with(cx, |m, _| {
            m.browse().unwrap().target().column("n").is_none()
        })
    });
    assert_eq!(field(cx, &m, "n"), (String::new(), None));
    assert_eq!(field(cx, &m, "name").0, "ann");
    // The text n refused would otherwise hold back every later Enter, with no field to clear it.
    assert!(apply(cx, &m, ""));
    assert_eq!(applied(cx, &m).0, ["name ann"]);
}
