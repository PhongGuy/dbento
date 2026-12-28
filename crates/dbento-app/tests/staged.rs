//! The staged edit set and the words the save flow shows.
use crate::support::{edit_target, fixture};
use dbento_app::staged::{
    GridRow, PREVIEW_LINES, RowEdit, StagedEdits, cell_of, commit_error_text, edit_value,
    outcome_text, pending_label, preview, prompt_detail, prompt_title, rejection_text, row_key,
    sort_cell,
};
use dbento_core::{
    ApplyError, CellRef, Change, ChangeOutcome, EditBatch, EditValue, ExecuteError, RelationRef,
    RowKey, SortValue,
};

fn key(id: &str) -> RowKey {
    RowKey::new(vec![("id".into(), EditValue::Text(id.into()))])
}
fn text(s: &str) -> EditValue {
    EditValue::Text(s.into())
}
fn was(s: &str) -> SortValue {
    SortValue::Text(s.into())
}

#[test]
fn staging_the_loaded_value_again_unstages_the_cell() {
    let mut s = StagedEdits::default();
    assert!(s.stage(0, key("1"), 1, "name", &was("b"), text("z")));
    assert_eq!(s.cell(0, 1), Some(&text("z")));
    assert_eq!(s.len(), 1);
    assert!(s.stage(0, key("1"), 1, "name", &was("b"), text("b")));
    assert_eq!(s.cell(0, 1), None);
    assert!(s.is_empty());
    assert_eq!(s.row(0), None);
}

#[test]
fn one_change_per_row_with_set_columns_in_grid_order() {
    let mut s = StagedEdits::default();
    s.stage(2, key("3"), 2, "note", &SortValue::Null, text("n"));
    s.stage(2, key("3"), 1, "name", &was("c"), text("x"));
    s.stage(0, key("1"), 1, "name", &was("b"), text("y"));
    assert_eq!(s.len(), 2);
    let (changes, rows) = s.changes();
    assert_eq!(rows, vec![GridRow::Loaded(0), GridRow::Loaded(2)]);
    assert_eq!(
        changes,
        vec![
            Change::Update {
                key: key("1"),
                set: vec![("name".into(), text("y"))],
                expected: vec![("name".into(), was("b"))],
            },
            Change::Update {
                key: key("3"),
                set: vec![("name".into(), text("x")), ("note".into(), text("n"))],
                expected: vec![("name".into(), was("c")), ("note".into(), SortValue::Null)],
            },
        ]
    );
}

#[test]
fn a_delete_replaces_the_rows_cell_edits_and_refuses_later_ones() {
    let mut s = StagedEdits::default();
    s.stage(1, key("2"), 1, "name", &was("a"), text("q"));
    s.delete(1, key("2"), vec![]);
    assert_eq!(
        s.row(1),
        Some(&RowEdit::Delete {
            key: key("2"),
            expected: vec![]
        })
    );
    assert!(s.is_deleted(1));
    assert_eq!(s.cell(1, 1), None);
    assert!(!s.stage(1, key("2"), 1, "name", &was("a"), text("r")));
    assert_eq!(
        s.changes().0,
        vec![Change::Delete {
            key: key("2"),
            expected: vec![]
        }]
    );
    assert_eq!(s.len(), 1);
}

#[test]
fn outcomes_mark_their_rows_until_cleared() {
    let mut s = StagedEdits::default();
    s.stage(0, key("1"), 1, "name", &was("b"), text("y"));
    s.delete(4, key("5"), vec![]);
    s.delete(6, key("7"), vec![]);
    let (_, rows) = s.changes();
    s.set_outcomes(
        &rows,
        &[
            ChangeOutcome::Applied(1),
            ChangeOutcome::Conflict,
            ChangeOutcome::Failed("boom".into()),
        ],
    );
    assert_eq!(s.mark(0), None);
    assert_eq!(s.mark(4), Some("modified or deleted by someone else"));
    assert_eq!(s.mark(6), Some("boom"));
    s.clear_marks();
    assert_eq!(s.mark(4), None);
    assert_eq!(s.len(), 3);
    s.set_outcomes(
        &rows,
        &[
            ChangeOutcome::Ambiguous(2),
            ChangeOutcome::NotAttempted,
            ChangeOutcome::NotAttempted,
        ],
    );
    assert_eq!(s.mark(0), Some("matched 2 rows"));
    assert_eq!(s.mark(4), None);
    s.clear();
    assert!(s.is_empty());
    assert_eq!(s.mark(0), None);
}

#[test]
fn a_row_key_keeps_each_part_as_a_number_or_text_as_flagged() {
    let row = [
        ("n", CellRef::Text("5"), true),
        ("t", CellRef::Text("5"), false),
    ];
    let identity = vec!["n".to_owned(), "t".to_owned()];
    let key = row_key(&identity, &row).unwrap();
    assert_eq!(
        key,
        RowKey::typed(vec![
            ("n".into(), SortValue::Number("5".into())),
            ("t".into(), SortValue::Text("5".into())),
        ])
    );
    assert_ne!(
        key,
        RowKey::new(vec![("n".into(), text("5")), ("t".into(), text("5"))]),
        "a number part differs from the same text"
    );
}

#[test]
fn a_row_key_reads_the_identity_cells_by_name_in_identity_order() {
    let row = [
        ("name", CellRef::Text("b"), false),
        ("b", CellRef::Null, false),
        ("a", CellRef::Bytes(&[1, 2]), false),
    ];
    let identity = vec!["a".to_owned(), "b".to_owned()];
    assert_eq!(
        row_key(&identity, &row),
        Some(RowKey::new(vec![
            ("a".into(), EditValue::Bytes(vec![1, 2])),
            ("b".into(), EditValue::Null),
        ]))
    );
    assert_eq!(row_key(&["id".to_owned()], &row), None);
    assert_eq!(edit_value(CellRef::Text("x")), Some(text("x")));
    assert_eq!(edit_value(CellRef::Null), Some(EditValue::Null));
    assert_eq!(
        edit_value(CellRef::Bytes(&[7])),
        Some(EditValue::Bytes(vec![7]))
    );
}

#[test]
fn staged_changes_make_a_valid_batch() {
    let fx = fixture(
        "CREATE TABLE t(id INTEGER PRIMARY KEY, name TEXT); INSERT INTO t VALUES (1, 'b');",
        "",
    );
    let mut s = StagedEdits::default();
    s.stage(0, key("1"), 1, "name", &was("b"), text("z"));
    s.delete(3, key("4"), vec![]);
    assert!(EditBatch::new(edit_target(&fx, "t"), s.changes().0).is_ok());
}

#[test]
fn the_save_flow_words() {
    assert_eq!(pending_label(1), "1 pending change");
    assert_eq!(pending_label(3), "3 pending changes");
    assert_eq!(
        prompt_title(&RelationRef::new("public", "film")),
        "Apply changes to public.film"
    );
    assert_eq!(
        prompt_detail(1),
        "Affects 1 row. Locks are held until you choose."
    );
    assert_eq!(
        prompt_detail(4),
        "Affects 4 rows. Locks are held until you choose."
    );
    assert_eq!(outcome_text(&ChangeOutcome::Applied(1)), None);
    assert_eq!(outcome_text(&ChangeOutcome::NotAttempted), None);
    assert_eq!(
        outcome_text(&ChangeOutcome::Conflict).as_deref(),
        Some("modified or deleted by someone else")
    );
    assert_eq!(
        outcome_text(&ChangeOutcome::Ambiguous(3)).as_deref(),
        Some("matched 3 rows")
    );
}

#[test]
fn rejection_names_the_first_failure_else_the_conflicts() {
    use ChangeOutcome::*;
    assert_eq!(
        rejection_text(&[Applied(1), Conflict, Conflict]),
        "Nothing was committed: 2 rows were modified by someone else"
    );
    assert_eq!(
        rejection_text(&[Conflict]),
        "Nothing was committed: 1 row was modified by someone else"
    );
    assert_eq!(
        rejection_text(&[Conflict, Failed("bad input".into()), NotAttempted]),
        "Nothing was committed: bad input"
    );
    assert_eq!(
        rejection_text(&[Applied(1), Ambiguous(3)]),
        "Nothing was committed: 1 change matched more than one row"
    );
    assert_eq!(
        rejection_text(&[Ambiguous(2), Ambiguous(2)]),
        "Nothing was committed: 2 changes matched more than one row"
    );
}

#[test]
fn a_refused_commit_and_a_lost_one_read_differently() {
    let refused = ApplyError::CommitFailed(ExecuteError::database("23503", "deferred fk"));
    assert_eq!(
        commit_error_text(&refused),
        "Commit failed: deferred fk. Nothing was committed."
    );
    let lost = ApplyError::CommitUnknown(ExecuteError::SessionClosed);
    assert_eq!(
        commit_error_text(&lost),
        "The connection closed during COMMIT, so whether the changes were saved is unknown. \
         Run the table query again to check."
    );
}

/// The database answered, so the connection did not close, and its error tells the doubt itself.
#[test]
fn a_commit_that_broke_off_tells_its_own_doubt_and_blames_no_connection() {
    let mut error = ExecuteError::database(
        "778",
        "disk I/O error; part of it may have been saved; check before running it again",
    );
    if let ExecuteError::Database { unconfirmed, .. } = &mut error {
        *unconfirmed = true;
    }
    assert_eq!(
        commit_error_text(&ApplyError::CommitUnknown(error)),
        "Commit failed: disk I/O error; part of it may have been saved; check before running it \
         again. Run the table query again to see what was saved."
    );
}

/// These errors say nothing of what was saved and leave the connection open, so the banner tells
/// the first and does not claim that the connection closed.
#[test]
fn an_unproven_commit_error_says_that_the_outcome_is_unknown() {
    let mut wrong = Vec::new();
    for (error, said) in [
        (
            ExecuteError::database("1180", "Got error 28"),
            "Got error 28",
        ),
        (ExecuteError::read_only("no writes now"), "no writes now"),
        (ExecuteError::Timeout, "the statement timed out"),
    ] {
        let told = commit_error_text(&ApplyError::CommitUnknown(error));
        let want = format!(
            "Commit failed: {said}. Whether the changes were saved is unknown. Run the table \
             query again to see what was saved."
        );
        if told != want {
            wrong.push(told);
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
    let refused = ApplyError::CommitFailed(ExecuteError::read_only("no writes now"));
    assert_eq!(
        commit_error_text(&refused),
        "Commit failed: no writes now. Nothing was committed."
    );
}

#[test]
fn a_commit_refused_for_a_lock_names_who_may_hold_it() {
    let locked = "Commit failed: another connection still holds the database file (a query or \
                  transaction open in another tab, or another program). Nothing was committed.";
    for code in ["5", "261", "517", "773"] {
        let busy = ApplyError::CommitFailed(ExecuteError::database(code, "database is locked"));
        assert_eq!(commit_error_text(&busy), locked, "SQLite code {code}");
    }
}

#[test]
fn the_preview_keeps_the_first_statements_and_counts_the_rest() {
    let sql = (0..PREVIEW_LINES + 5)
        .map(|i| format!("DELETE FROM t WHERE id = {i};"))
        .collect::<Vec<_>>()
        .join("\n");
    let shown = preview(&sql);
    assert_eq!(shown.lines().count(), PREVIEW_LINES + 1);
    assert_eq!(shown.lines().next(), Some("DELETE FROM t WHERE id = 0;"));
    assert_eq!(shown.lines().last(), Some("-- and 5 more statements"));
    let one_more = (0..=PREVIEW_LINES)
        .map(|i| format!("S{i};"))
        .collect::<Vec<_>>()
        .join("\n");
    assert_eq!(
        preview(&one_more).lines().last(),
        Some("-- and 1 more statement")
    );
    assert_eq!(preview("A;\nB;"), "A;\nB;");
}

#[test]
fn the_preview_shows_built_in_casts_unqualified_and_leaves_literals_alone() {
    let sql = "UPDATE ONLY public.t SET a = 'x::pg_catalog.text'::pg_catalog.text, \
               n = '1.5'::pg_catalog.\"numeric\", c = 'y'::pg_catalog.\"char\", \
               m = 'ok'::public.mood, \"pg_catalog.text\" = E'\\\\'''::pg_catalog.\"varchar\" \
               WHERE ctid = '(0,2)'::pg_catalog.tid;";
    assert_eq!(
        preview(sql),
        "UPDATE ONLY public.t SET a = 'x::pg_catalog.text'::text, \
         n = '1.5'::numeric, c = 'y'::\"char\", \
         m = 'ok'::public.mood, \"pg_catalog.text\" = E'\\\\'''::varchar \
         WHERE ctid = '(0,2)'::tid;"
    );
}

#[test]
fn an_update_expects_the_loaded_value_of_each_set_column() {
    let mut s = StagedEdits::default();
    s.stage(2, key("3"), 2, "note", &SortValue::Null, text("n"));
    s.stage(2, key("3"), 1, "name", &was("c"), text("x"));
    s.stage(2, key("3"), 1, "name", &was("c"), text("x2"));
    assert_eq!(
        s.changes().0,
        vec![Change::Update {
            key: key("3"),
            set: vec![("name".into(), text("x2")), ("note".into(), text("n"))],
            expected: vec![("name".into(), was("c")), ("note".into(), SortValue::Null)],
        }]
    );
}

#[test]
fn an_unstaged_cell_drops_its_expected_value() {
    let only_name = vec![Change::Update {
        key: key("1"),
        set: vec![("name".into(), text("z"))],
        expected: vec![("name".into(), was("b"))],
    }];
    let mut s = StagedEdits::default();
    s.stage(0, key("1"), 1, "name", &was("b"), text("z"));
    s.stage(0, key("1"), 2, "note", &SortValue::Null, text("n"));
    assert!(s.revert_cell(0, 2));
    assert_eq!(s.changes().0, only_name);
    s.stage(0, key("1"), 2, "note", &SortValue::Null, text("n"));
    s.stage(0, key("1"), 2, "note", &SortValue::Null, EditValue::Null);
    assert_eq!(s.changes().0, only_name);
}

#[test]
fn a_delete_expects_the_loaded_columns_it_was_given() {
    let loaded: Vec<(String, SortValue)> = vec![
        ("id".into(), was("2")),
        ("name".into(), was("a")),
        ("note".into(), SortValue::Null),
    ];
    let mut s = StagedEdits::default();
    s.stage(1, key("2"), 1, "name", &was("a"), text("q"));
    s.delete(1, key("2"), loaded.clone());
    assert_eq!(
        s.row(1),
        Some(&RowEdit::Delete {
            key: key("2"),
            expected: loaded.clone()
        })
    );
    assert_eq!(
        s.changes().0,
        vec![Change::Delete {
            key: key("2"),
            expected: loaded
        }]
    );
}

#[test]
fn a_baseline_replaces_the_staged_values_of_the_guarded_columns() {
    let mut s = StagedEdits::default();
    s.stage(0, key("1"), 1, "name", &was("b"), text("mine"));
    s.delete(
        1,
        key("2"),
        vec![("id".into(), was("2")), ("name".into(), was("a"))],
    );
    s.rebaseline(
        0,
        vec![
            ("id".into(), was("1")),
            ("name".into(), was("theirs")),
            ("note".into(), SortValue::Null),
        ],
    );
    s.rebaseline(
        1,
        vec![
            ("id".into(), was("2")),
            ("name".into(), was("a2")),
            ("note".into(), was("x")),
        ],
    );
    assert_eq!(
        s.changes().0,
        vec![
            Change::Update {
                key: key("1"),
                set: vec![("name".into(), text("mine"))],
                expected: vec![("name".into(), was("theirs"))],
            },
            Change::Delete {
                key: key("2"),
                expected: vec![("id".into(), was("2")), ("name".into(), was("a2"))],
            },
        ]
    );
}

#[test]
fn a_baseline_outlives_reverts_but_not_clear() {
    let mut s = StagedEdits::default();
    s.stage(0, key("1"), 1, "name", &was("b"), text("mine"));
    s.rebaseline(0, vec![("name".into(), was("theirs"))]);
    assert!(s.revert_cell(0, 1));
    assert!(s.is_empty());
    assert_eq!(
        s.baseline(0),
        Some(&[("name".to_string(), was("theirs"))][..])
    );
    s.stage(0, key("1"), 1, "name", &was("b"), text("mine2"));
    assert_eq!(
        s.changes().0,
        vec![Change::Update {
            key: key("1"),
            set: vec![("name".into(), text("mine2"))],
            expected: vec![("name".into(), was("theirs"))],
        }]
    );
    assert!(s.revert_row(0));
    assert!(s.baseline(0).is_some());
    s.clear();
    assert_eq!(s.baseline(0), None);
    assert_eq!(s, StagedEdits::default());
}

#[test]
fn an_edit_value_reads_back_as_the_cell_it_came_from() {
    for cell in [
        CellRef::Null,
        CellRef::Text("q"),
        CellRef::Bytes(b"\x00\xff"),
    ] {
        let value = edit_value(cell).unwrap();
        assert_eq!(cell_of(&value), Some(cell));
    }
    assert_eq!(cell_of(&EditValue::Default), None);
}

#[test]
fn a_sort_value_shows_as_the_cell_it_was_loaded_from() {
    assert_eq!(sort_cell(&SortValue::Null), Some(CellRef::Null));
    assert_eq!(
        sort_cell(&SortValue::Text("a".into())),
        Some(CellRef::Text("a"))
    );
    assert_eq!(
        sort_cell(&SortValue::Number("5".into())),
        Some(CellRef::Text("5"))
    );
    assert_eq!(
        sort_cell(&SortValue::Bytes(vec![1])),
        Some(CellRef::Bytes(&[1]))
    );
}

#[test]
fn staging_the_loaded_number_again_unstages_the_cell() {
    let mut s = StagedEdits::default();
    let five = SortValue::Number("5".into());
    assert!(s.stage(0, key("1"), 1, "n", &five, text("6")));
    assert_eq!(
        s.changes().0,
        vec![Change::Update {
            key: key("1"),
            set: vec![("n".into(), text("6"))],
            expected: vec![("n".into(), five.clone())],
        }]
    );
    assert!(s.stage(0, key("1"), 1, "n", &five, text("5")));
    assert!(s.is_empty());
}
