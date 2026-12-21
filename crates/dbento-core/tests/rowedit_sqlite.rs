use std::time::{Duration, Instant};

use crate::support::{Cell, Fixture, edit_value, pairs, rejected, row_key, sqlite_fixture, val};
use dbento_core::{
    ApplyError, Change, ChangeOutcome, EditBatch, EditValue, RowKey, SortValue, apply, render_sql,
};

const SETUP: &str = "
CREATE TABLE t(id INTEGER PRIMARY KEY, name TEXT DEFAULT 'x''y', n INT, pic BLOB,
  g INT GENERATED ALWAYS AS (n * 2) VIRTUAL);
INSERT INTO t(id, name, n) VALUES (1, 'a', 10), (2, 'b', 20), (3, 'c', 30);
CREATE TABLE plain(a, b);
INSERT INTO plain VALUES (1, 'p'), (2, 'q');
CREATE TABLE shadow(\"RowId\" TEXT, b);
INSERT INTO shadow VALUES ('r', 1);
CREATE TABLE nk(k TEXT PRIMARY KEY, v);
INSERT INTO nk VALUES (NULL, 1), (NULL, 2);
CREATE TABLE strict_t(id INTEGER PRIMARY KEY, n INTEGER) STRICT;
INSERT INTO strict_t VALUES (1, 1), (2, 2);
";
const SNAP: &str = "SELECT group_concat(id || ':' || coalesce(name, '-') || ':' || coalesce(n, '-') || ':' \
|| iif(pic IS NULL, '-', hex(pic)) || ':' || coalesce(g, '-'), ' ' ORDER BY id) FROM t";
const ORIGINAL: &str = "1:a:10:-:20 2:b:20:-:40 3:c:30:-:60";

fn setup() -> Fixture {
    sqlite_fixture(SETUP, "")
}

fn update(id: &str, set: &[(&str, EditValue)]) -> Change {
    Change::Update {
        key: row_key(&[("id", val(id))]),
        set: pairs(set),
        expected: vec![],
    }
}

fn changes_for_t() -> Vec<Change> {
    vec![
        update(
            "1",
            &[
                ("name", val("it's")),
                ("pic", EditValue::Bytes(vec![0, 255])),
                ("g", val("0")),
            ],
        ),
        Change::Insert {
            values: pairs(&[("id", val("4")), ("n", val("40")), ("g", val("1"))]),
        },
        Change::Delete {
            key: row_key(&[("id", val("2"))]),
            expected: vec![],
        },
    ]
}

#[tokio::test]
async fn updates_inserts_and_deletes_commit_on_sqlite() {
    let fx = setup();
    let target = fx.target("t").await;
    let applied = fx.apply_changes(&target, changes_for_t()).await.unwrap();
    assert_eq!(applied.affected(), 3);
    applied.commit().await.unwrap();
    assert_eq!(fx.text(SNAP), "1:it's:10:00FF:20 3:c:30:-:60 4:x'y:40:-:80");
}

#[tokio::test]
async fn default_is_the_declared_default_or_null() {
    let fx = setup();
    let target = fx.target("t").await;
    let applied = fx
        .apply_changes(
            &target,
            vec![
                update(
                    "1",
                    &[("name", EditValue::Default), ("n", EditValue::Default)],
                ),
                Change::Insert { values: vec![] },
            ],
        )
        .await
        .unwrap();
    applied.commit().await.unwrap();
    assert_eq!(
        fx.text(SNAP),
        "1:x'y:-:-:- 2:b:20:-:40 3:c:30:-:60 4:x'y:-:-:-"
    );
}

#[tokio::test]
async fn rowid_tables_are_edited_through_their_alias() {
    let fx = setup();
    let plain = fx.target("plain").await;
    let applied = fx
        .apply_changes(
            &plain,
            vec![Change::Update {
                key: row_key(&[("rowid", val("1"))]),
                set: pairs(&[("b", val("z"))]),
                expected: vec![],
            }],
        )
        .await
        .unwrap();
    applied.commit().await.unwrap();
    let shadow = fx.target("shadow").await;
    let applied = fx
        .apply_changes(
            &shadow,
            vec![Change::Update {
                key: row_key(&[("_rowid_", val("1"))]),
                set: pairs(&[("b", val("2"))]),
                expected: vec![],
            }],
        )
        .await
        .unwrap();
    applied.commit().await.unwrap();
    assert_eq!(
        fx.text("SELECT group_concat(b, ',' ORDER BY a) FROM plain"),
        "z,q"
    );
    assert_eq!(fx.text("SELECT RowId || '/' || b FROM shadow"), "r/2");
}

#[tokio::test]
async fn null_text_keys_match_together_and_are_ambiguous() {
    let fx = setup();
    let target = fx.target("nk").await;
    let outcomes = rejected(
        fx.apply_changes(
            &target,
            vec![Change::Update {
                key: row_key(&[("k", EditValue::Null)]),
                set: pairs(&[("v", val("9"))]),
                expected: vec![],
            }],
        )
        .await,
    );
    assert_eq!(outcomes, vec![ChangeOutcome::Ambiguous(2)]);
    assert_eq!(
        fx.text("SELECT group_concat(v, ',' ORDER BY v) FROM nk"),
        "1,2"
    );
}

#[tokio::test]
async fn a_conflict_and_a_bad_value_roll_back_on_sqlite() {
    let fx = setup();
    let target = fx.target("strict_t").await;
    rusqlite::Connection::open(fx.db_path())
        .unwrap()
        .execute("DELETE FROM strict_t WHERE id = 2", [])
        .unwrap();
    let outcomes = rejected(
        fx.apply_changes(
            &target,
            vec![
                update("1", &[("n", val("5"))]),
                update("2", &[("n", val("6"))]),
            ],
        )
        .await,
    );
    assert_eq!(
        outcomes,
        vec![ChangeOutcome::Applied(1), ChangeOutcome::Conflict]
    );
    let outcomes = rejected(
        fx.apply_changes(
            &target,
            vec![
                update("1", &[("n", val("abc"))]),
                update("1", &[("n", val("7"))]),
            ],
        )
        .await,
    );
    match outcomes.as_slice() {
        [ChangeOutcome::Failed(m), ChangeOutcome::NotAttempted] => {
            assert!(
                m.contains("cannot store TEXT value in INTEGER column"),
                "{m}"
            )
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(
        fx.text("SELECT group_concat(id || '=' || n, ',') FROM strict_t"),
        "1=1"
    );
}

#[tokio::test]
async fn a_write_lock_held_elsewhere_fails_as_database_is_locked() {
    let fx = setup();
    let target = fx.target("t").await;
    let holder = rusqlite::Connection::open(fx.db_path()).unwrap();
    holder.execute_batch("BEGIN IMMEDIATE").unwrap();
    let started = Instant::now();
    let result = tokio::time::timeout(
        Duration::from_secs(20),
        fx.apply_changes(&target, vec![update("1", &[("n", val("9"))])]),
    )
    .await
    .expect("apply must give up on the lock by itself");
    match rejected(result).as_slice() {
        [ChangeOutcome::Failed(m)] => assert!(m.contains("database is locked"), "{m}"),
        other => panic!("{other:?}"),
    }
    assert!(
        started.elapsed() >= Duration::from_secs(4),
        "{:?}",
        started.elapsed()
    );
    holder.execute_batch("ROLLBACK").unwrap();
    assert_eq!(fx.text(SNAP), ORIGINAL);
}

#[tokio::test]
async fn dropping_applied_rolls_back_on_sqlite() {
    let fx = setup();
    let target = fx.target("t").await;
    let applied = fx
        .apply_changes(&target, vec![update("1", &[("name", val("gone"))])])
        .await
        .unwrap();
    drop(applied);
    // This write waits on the busy timeout until the dropped session's connection closes.
    rusqlite::Connection::open(fx.db_path())
        .unwrap()
        .execute("UPDATE t SET n = 11 WHERE id = 1", [])
        .unwrap();
    assert_eq!(fx.text(SNAP), "1:a:11:-:22 2:b:20:-:40 3:c:30:-:60");
}

#[tokio::test]
async fn render_sql_run_directly_matches_apply_on_sqlite() {
    let applied_fx = setup();
    let target = applied_fx.target("t").await;
    let mut changes = changes_for_t();
    changes.push(update(
        "3",
        &[("name", EditValue::Default), ("n", EditValue::Null)],
    ));
    let batch = EditBatch::new(target, changes).unwrap();
    let script = render_sql(&batch);
    let applied = apply(
        &applied_fx.ws,
        applied_fx.ws.declared("lite").unwrap(),
        None,
        batch,
    )
    .await
    .unwrap();
    applied.commit().await.unwrap();
    let scripted_fx = setup();
    rusqlite::Connection::open(scripted_fx.db_path())
        .unwrap()
        .execute_batch(&script)
        .unwrap();
    assert_eq!(scripted_fx.text(SNAP), applied_fx.text(SNAP));
    assert_eq!(
        applied_fx.text(SNAP),
        "1:it's:10:00FF:20 3:x'y:-:-:- 4:x'y:40:-:80"
    );
}

/// The value of a loaded cell, Number when SQLite stored it as a number.
fn sort_value(cell: &Cell, number: bool) -> SortValue {
    match cell {
        Cell::Null => SortValue::Null,
        Cell::Text(t) if number => SortValue::Number(t.clone()),
        Cell::Text(t) => SortValue::Text(t.clone()),
        Cell::Bytes(b) => SortValue::Bytes(b.clone()),
    }
}

/// `columns` of a row as one text naming each stored value with its class, as `quote` writes it.
fn identity(columns: &[&str]) -> String {
    columns
        .iter()
        .map(|c| format!("quote({c})"))
        .collect::<Vec<_>>()
        .join(" || ',' || ")
}

/// The keys over `columns` of each row of `ku` as a browse delivers them: the rendered cells,
/// typed by the class each was stored in, beside the row's identity.
async fn loaded_keys(fx: &Fixture, columns: &[&str]) -> Vec<(RowKey, String)> {
    let n = columns.len();
    let classes: Vec<String> = columns.iter().map(|c| format!("typeof({c})")).collect();
    let sql = format!(
        "SELECT {}, {}, {} FROM ku",
        columns.join(", "),
        classes.join(", "),
        identity(columns)
    );
    fx.rows(&sql)
        .await
        .into_iter()
        .map(|row| {
            let parts = columns
                .iter()
                .enumerate()
                .map(|(i, c)| {
                    let number =
                        matches!(&row[n + i], Cell::Text(t) if t == "integer" || t == "real");
                    ((*c).to_owned(), sort_value(&row[i], number))
                })
                .collect();
            let Cell::Text(id) = &row[2 * n] else {
                panic!("quote gives text: {row:?}")
            };
            (RowKey::typed(parts), id.clone())
        })
        .collect()
}

/// Applies `change` alone and commits it, giving the rows it touched or what rejected it.
async fn apply_one(fx: &Fixture, change: Change) -> String {
    let target = fx.target("ku").await;
    match fx.apply_changes(&target, vec![change]).await {
        Ok(applied) => {
            let n = applied.affected();
            applied.commit().await.unwrap();
            format!("applied {n}")
        }
        Err(ApplyError::Rejected { outcomes }) => format!("{outcomes:?}"),
        Err(e) => format!("{e:?}"),
    }
}

/// Updates and then deletes the row of each key of `ku` over `columns` in turn, each on a fresh
/// database built by `setup`, checking that each edit touched exactly that row. Gives the
/// identity of every row edited.
async fn edit_each_key(setup: &str, columns: &[&str]) -> Vec<String> {
    let id = identity(columns);
    let all = format!("SELECT group_concat({id}, ' ' ORDER BY {id}) FROM ku");
    let keys = loaded_keys(&sqlite_fixture(setup, ""), columns).await;
    let mut edited = Vec::new();
    for (key, row) in keys {
        let fx = sqlite_fixture(setup, "");
        let before = fx.text(&all);
        let updated = apply_one(
            &fx,
            Change::Update {
                key: key.clone(),
                set: pairs(&[("v", val("1"))]),
                expected: vec![],
            },
        )
        .await;
        assert_eq!(updated, "applied 1", "update of {row}");
        assert_eq!(
            fx.text(&format!(
                "SELECT coalesce(group_concat({id}, ' '), '') FROM ku WHERE v IS NOT NULL"
            )),
            row,
            "the update of {row} changed exactly its row"
        );
        let deleted = apply_one(
            &fx,
            Change::Delete {
                key,
                expected: vec![],
            },
        )
        .await;
        assert_eq!(deleted, "applied 1", "delete of {row}");
        let left: Vec<&str> = before.split(' ').filter(|r| *r != row).collect();
        let after = fx.text(&format!(
            "SELECT coalesce(group_concat({id}, ' ' ORDER BY {id}), '') FROM ku"
        ));
        assert_eq!(
            after,
            left.join(" "),
            "the delete of {row} removed exactly its row"
        );
        edited.push(row);
    }
    edited.sort();
    edited
}

#[tokio::test]
async fn untyped_keys_match_each_stored_class_exactly() {
    let fx = sqlite_fixture(
        "CREATE TABLE ku(k PRIMARY KEY, v); \
         INSERT INTO ku VALUES (5, 0), (0.30000000000000004, 0), ('abc', 0), (X'0a', 0);",
        "",
    );
    let target = fx.target("ku").await;
    let changes = loaded_keys(&fx, &["k"])
        .await
        .into_iter()
        .map(|(key, _)| Change::Update {
            key,
            set: pairs(&[("v", val("1"))]),
            expected: vec![],
        })
        .collect();
    let applied = fx.apply_changes(&target, changes).await.unwrap();
    assert_eq!(applied.affected(), 4);
    applied.commit().await.unwrap();
    assert_eq!(fx.count("SELECT count(*) FROM ku WHERE v = '1'"), 4);
}

#[tokio::test]
async fn untyped_keys_update_and_delete_exactly_one_row() {
    let edited = edit_each_key(
        "CREATE TABLE ku(k PRIMARY KEY, v); INSERT INTO ku(k) VALUES (5), (9007199254740993), \
         (0.30000000000000004), (1e300), ('abc'), ('1e3');",
        &["k"],
    )
    .await;
    assert_eq!(edited.len(), 6, "{edited:?}");
}

#[tokio::test]
async fn an_untyped_number_beside_the_same_text_edits_only_its_own_row() {
    let edited = edit_each_key(
        "CREATE TABLE ku(k PRIMARY KEY, v); INSERT INTO ku(k) VALUES (5), ('5');",
        &["k"],
    )
    .await;
    assert_eq!(edited, ["'5'", "5"]);
}

#[tokio::test]
async fn a_loaded_text_key_whose_row_went_is_a_conflict_not_the_same_number() {
    let fx = sqlite_fixture(
        "CREATE TABLE ku(k PRIMARY KEY, v); INSERT INTO ku VALUES ('1', 0), (1, 0);",
        "",
    );
    let (key, _) = loaded_keys(&fx, &["k"])
        .await
        .into_iter()
        .find(|(_, row)| row == "'1'")
        .unwrap();
    rusqlite::Connection::open(fx.db_path())
        .unwrap()
        .execute("DELETE FROM ku WHERE typeof(k) = 'text'", [])
        .unwrap();
    let target = fx.target("ku").await;
    let outcomes = rejected(
        fx.apply_changes(
            &target,
            vec![Change::Update {
                key,
                set: pairs(&[("v", val("9"))]),
                expected: vec![],
            }],
        )
        .await,
    );
    assert_eq!(outcomes, vec![ChangeOutcome::Conflict]);
    assert_eq!(
        fx.text("SELECT group_concat(quote(k) || '=' || quote(v), ' ') FROM ku"),
        "1=0"
    );
}

#[tokio::test]
async fn a_strict_any_key_matches_each_stored_class_exactly() {
    let edited = edit_each_key(
        "CREATE TABLE ku(k ANY PRIMARY KEY, v ANY) STRICT; INSERT INTO ku(k) VALUES (5), ('5');",
        &["k"],
    )
    .await;
    assert_eq!(edited, ["'5'", "5"]);
}

#[tokio::test]
async fn a_blob_key_and_a_without_rowid_key_match_each_stored_class_exactly() {
    for table in [
        "ku(k BLOB PRIMARY KEY, v)",
        "ku(k PRIMARY KEY, v) WITHOUT ROWID",
    ] {
        let edited = edit_each_key(
            &format!("CREATE TABLE {table}; INSERT INTO ku(k) VALUES (5), ('5');"),
            &["k"],
        )
        .await;
        assert_eq!(edited, ["'5'", "5"], "{table}");
    }
}

#[tokio::test]
async fn a_composite_untyped_key_matches_each_part_by_its_class() {
    let edited = edit_each_key(
        "CREATE TABLE ku(a, b, v, PRIMARY KEY(a, b)); INSERT INTO ku(a, b) VALUES (1, '1'), ('1', 1);",
        &["a", "b"],
    )
    .await;
    assert_eq!(edited, ["'1',1", "1,'1'"]);
}

#[tokio::test]
async fn untyped_real_keys_round_trip_through_their_rendered_cells() {
    let edited = edit_each_key(
        "CREATE TABLE ku(k PRIMARY KEY, v); INSERT INTO ku(k) VALUES (1.5), (0.1), (1e20);",
        &["k"],
    )
    .await;
    assert_eq!(edited, ["0.1", "1.0e+20", "1.5"]);
}

#[tokio::test]
async fn number_keys_edit_rowid_tables_and_integer_primary_keys() {
    let fx = setup();
    let number = |column: &str, n: &str| {
        RowKey::typed(vec![(column.to_owned(), SortValue::Number(n.to_owned()))])
    };
    let target = fx.target("t").await;
    let applied = fx
        .apply_changes(
            &target,
            vec![
                Change::Update {
                    key: number("id", "1"),
                    set: pairs(&[("name", val("one"))]),
                    expected: vec![],
                },
                Change::Delete {
                    key: number("id", "2"),
                    expected: vec![],
                },
            ],
        )
        .await
        .unwrap();
    assert_eq!(applied.affected(), 2);
    applied.commit().await.unwrap();
    assert_eq!(fx.text(SNAP), "1:one:10:-:20 3:c:30:-:60");
    for (table, column) in [("plain", "rowid"), ("shadow", "_rowid_")] {
        let target = fx.target(table).await;
        let applied = fx
            .apply_changes(
                &target,
                vec![Change::Update {
                    key: number(column, "1"),
                    set: pairs(&[("b", val("z"))]),
                    expected: vec![],
                }],
            )
            .await
            .unwrap();
        assert_eq!(applied.affected(), 1, "{table}");
        applied.commit().await.unwrap();
    }
    assert_eq!(
        fx.text("SELECT group_concat(b, ',' ORDER BY a) FROM plain"),
        "z,q"
    );
    assert_eq!(fx.text("SELECT RowId || '/' || b FROM shadow"), "r/z");
}

const TORTURE: &str = "
CREATE TABLE lt(id INTEGER PRIMARY KEY, r REAL, big INTEGER, flag BOOLEAN, at DATETIME,
  name VARCHAR(10), fp FLOATING POINT, raw, b BLOB);
INSERT INTO lt VALUES
  (1, 0.1, 9223372036854775807, 1, '2024-01-02 03:04:05', 'é ''q'' 👩‍👩‍👧 too long', 1e300, 42, X'00ff'),
  (2, -1e-300, -9223372036854775808, 0, 2460000.5, '', 2.5, 'text', NULL),
  (3, NULL, NULL, NULL, NULL, NULL, NULL, 1.5, X'01'),
  (4, NULL, NULL, NULL, NULL, NULL, NULL, X'02', NULL);
CREATE TABLE kr(k REAL PRIMARY KEY, v);
INSERT INTO kr VALUES (0.1, 0), (1e300, 0);
CREATE TABLE ki(k INT PRIMARY KEY, v);
INSERT INTO ki VALUES (-9223372036854775808, 0), (9223372036854775807, 0);
CREATE TABLE kb(k BOOLEAN PRIMARY KEY, v);
INSERT INTO kb VALUES (1, 0), (0, 0);
CREATE TABLE kd(k DATETIME PRIMARY KEY, v);
INSERT INTO kd VALUES ('2024-01-02 03:04:05', 0), (2460000.5, 0);
CREATE TABLE kv(k VARCHAR(10) PRIMARY KEY, v);
INSERT INTO kv VALUES ('é''q', 0), ('', 0);
";
const TYPES: &str = "typeof(r) || typeof(big) || typeof(flag) || typeof(at) || typeof(name) || typeof(fp) || typeof(b)";

#[tokio::test]
async fn the_sqlite_torture_rows_round_trip_by_text() {
    let fx = sqlite_fixture(TORTURE, "");
    let target = fx.target("lt").await;
    let names: Vec<String> = target
        .columns()
        .iter()
        .map(|c| c.name().to_owned())
        .collect();
    let mut copies = Vec::new();
    for id in 1..=4 {
        let row = fx.row(&format!("SELECT * FROM lt WHERE id = {id}")).await;
        let mut values: Vec<(String, EditValue)> = names
            .iter()
            .zip(&row)
            .skip(1)
            .map(|(n, c)| (n.clone(), edit_value(c)))
            .collect();
        values.insert(0, ("id".to_owned(), val(&(10 + id).to_string())));
        copies.push(Change::Insert { values });
    }
    fx.apply_changes(&target, copies)
        .await
        .unwrap()
        .commit()
        .await
        .unwrap();
    for id in 1..=4 {
        let source = fx.row(&format!("SELECT * FROM lt WHERE id = {id}")).await;
        let copy = fx
            .row(&format!("SELECT * FROM lt WHERE id = {}", 10 + id))
            .await;
        assert_eq!(&copy[1..], &source[1..], "row {id}");
        // Typed columns keep their storage class; the untyped `raw` keeps only its text.
        assert_eq!(
            fx.text(&format!("SELECT {TYPES} FROM lt WHERE id = {}", 10 + id)),
            fx.text(&format!("SELECT {TYPES} FROM lt WHERE id = {id}")),
            "row {id}"
        );
    }
    let nulls = names[1..]
        .iter()
        .map(|n| (n.clone(), EditValue::Null))
        .collect();
    fx.apply_changes(
        &target,
        vec![Change::Update {
            key: row_key(&[("id", val("11"))]),
            set: nulls,
            expected: vec![],
        }],
    )
    .await
    .unwrap()
    .commit()
    .await
    .unwrap();
    assert!(
        fx.row("SELECT * FROM lt WHERE id = 11").await[1..]
            .iter()
            .all(|c| *c == Cell::Null)
    );
    // A key of each declared type matches the text the result delivered.
    for table in ["kr", "ki", "kb", "kd", "kv"] {
        let target = fx.target(table).await;
        let changes = fx
            .rows(&format!("SELECT k FROM {table}"))
            .await
            .iter()
            .map(|r| Change::Update {
                key: RowKey::new(vec![("k".to_owned(), edit_value(&r[0]))]),
                set: pairs(&[("v", val("1"))]),
                expected: vec![],
            })
            .collect();
        let applied = fx.apply_changes(&target, changes).await.unwrap();
        assert_eq!(applied.affected(), 2, "{table}");
        applied.commit().await.unwrap();
    }
}

#[tokio::test]
async fn a_read_only_sqlite_connection_is_refused() {
    let fx = sqlite_fixture(SETUP, "read_only = true\n");
    let target = fx.target("t").await;
    match fx
        .apply_changes(&target, vec![update("1", &[("n", val("9"))])])
        .await
    {
        Err(ApplyError::ReadOnly) => {}
        other => panic!("{other:?}"),
    }
    assert_eq!(fx.text(SNAP), ORIGINAL);
}

const LIT: &str = "CREATE TABLE lit(id INTEGER PRIMARY KEY, n INT, r REAL, d DECIMAL(10,2), s TEXT, u); \
INSERT INTO lit VALUES (1, 1, 0.5, 1.25, '7', 'x'), (2, 2, 1.5, 2.5, '8', 'y');";
const LIT_SNAP: &str = "SELECT group_concat(quote(id) || ',' || quote(n) || ',' || quote(r) || ',' \
|| quote(d) || ',' || quote(s) || ',' || quote(u), ' ' ORDER BY id) FROM lit";

#[tokio::test]
async fn typed_literals_run_directly_store_what_apply_stores_on_sqlite() {
    let applied_fx = sqlite_fixture(LIT, "");
    let target = applied_fx.target("lit").await;
    let changes = vec![
        Change::Update {
            key: row_key(&[("id", val("1"))]),
            set: pairs(&[
                ("n", val("-3")),
                ("r", val("2.5")),
                ("d", val("10.75")),
                ("s", val("4")),
                ("u", val("5")),
            ]),
            expected: vec![],
        },
        Change::Insert {
            values: pairs(&[("id", val("3")), ("n", val("007"))]),
        },
        Change::Delete {
            key: row_key(&[("id", val("2"))]),
            expected: vec![],
        },
    ];
    let batch = EditBatch::new(target, changes).unwrap();
    let script = render_sql(&batch);
    assert!(
        script.contains("SET n = -3, r = 2.5, d = 10.75, s = '4', u = '5' WHERE id = 1;"),
        "{script}"
    );
    let applied = apply(
        &applied_fx.ws,
        applied_fx.ws.declared("lite").unwrap(),
        None,
        batch,
    )
    .await
    .unwrap();
    applied.commit().await.unwrap();
    let scripted_fx = sqlite_fixture(LIT, "");
    rusqlite::Connection::open(scripted_fx.db_path())
        .unwrap()
        .execute_batch(&script)
        .unwrap();
    assert_eq!(scripted_fx.text(LIT_SNAP), applied_fx.text(LIT_SNAP));
    assert_eq!(
        applied_fx.text(LIT_SNAP),
        "1,-3,2.5,10.75,'4','5' 3,7,NULL,NULL,NULL,NULL"
    );
}

#[tokio::test]
async fn an_update_of_the_key_reports_the_key_as_stored() {
    let fx = setup();
    let target = fx.target("t").await;
    let changes = vec![
        update("1", &[("id", val("010"))]),
        update("2", &[("n", val("7"))]),
    ];
    let applied = fx.apply_changes(&target, changes).await.unwrap();
    assert_eq!(
        applied.written_key(0),
        Some(&RowKey::typed(vec![(
            "id".to_owned(),
            SortValue::Number("10".to_owned())
        )]))
    );
    assert_eq!(applied.written_key(1), None, "the key was not written");
    applied.rollback().await.unwrap();
    assert_eq!(fx.text(SNAP), ORIGINAL);
}

/// Sets `ku`'s single key row from `from` to the text '2', commits, and gives the written key
/// beside the key the reloaded row delivers.
async fn rewrite_key(setup: &str, from: SortValue) -> (RowKey, RowKey) {
    let fx = sqlite_fixture(setup, "");
    let target = fx.target("ku").await;
    let applied = fx
        .apply_changes(
            &target,
            vec![Change::Update {
                key: RowKey::typed(vec![("k".to_owned(), from)]),
                set: pairs(&[("k", val("2"))]),
                expected: vec![],
            }],
        )
        .await
        .unwrap();
    let written = applied
        .written_key(0)
        .cloned()
        .expect("the key was written");
    applied.commit().await.unwrap();
    let mut reloaded = loaded_keys(&fx, &["k"]).await;
    assert_eq!(reloaded.len(), 1, "one row holds the key: {reloaded:?}");
    (written, reloaded.remove(0).0)
}

#[tokio::test]
async fn a_written_integer_primary_key_comes_back_as_a_number() {
    let (written, reloaded) = rewrite_key(
        "CREATE TABLE ku(k INTEGER PRIMARY KEY, v); INSERT INTO ku VALUES (1, 0);",
        SortValue::Number("1".to_owned()),
    )
    .await;
    assert_eq!(
        written.parts(),
        [("k".to_owned(), SortValue::Number("2".to_owned()))]
    );
    assert_eq!(written, reloaded);
}

#[tokio::test]
async fn a_written_untyped_key_comes_back_as_the_text_it_was_set_to() {
    let (written, reloaded) = rewrite_key(
        "CREATE TABLE ku(k PRIMARY KEY, v); INSERT INTO ku VALUES (1, 0);",
        SortValue::Number("1".to_owned()),
    )
    .await;
    assert_eq!(
        written.parts(),
        [("k".to_owned(), SortValue::Text("2".to_owned()))]
    );
    assert_eq!(written, reloaded);
}

const LOOSE: &str = "
CREATE TABLE loose(id INTEGER PRIMARY KEY, u, b BLOB, n INTEGER);
INSERT INTO loose VALUES (1, 5, 5, 5), (2, '5', '5', 5);
CREATE TABLE loose_any(id INTEGER PRIMARY KEY, a ANY) STRICT;
INSERT INTO loose_any VALUES (1, 5), (2, '5');
";

/// Columns that keep the class a value was stored in: untyped, BLOB and STRICT ANY.
const CLASSLESS: [(&str, &str); 3] = [("loose", "u"), ("loose", "b"), ("loose_any", "a")];

fn id_key(id: &str) -> RowKey {
    RowKey::typed(vec![("id".to_owned(), SortValue::Number(id.to_owned()))])
}

fn guarded_set(id: &str, column: &str, to: &str, was: SortValue) -> Change {
    Change::Update {
        key: id_key(id),
        set: vec![(column.to_owned(), val(to))],
        expected: vec![(column.to_owned(), was)],
    }
}

fn classes(table: &str, column: &str) -> String {
    format!(
        "SELECT group_concat(typeof({column}) || ':' || {column}, ',' ORDER BY id) FROM {table}"
    )
}

#[tokio::test]
async fn a_number_cell_edited_to_a_number_stays_a_number_and_text_stays_text() {
    for (table, column) in CLASSLESS {
        let fx = sqlite_fixture(LOOSE, "");
        let target = fx.target(table).await;
        let applied = fx
            .apply_changes(
                &target,
                vec![
                    guarded_set("1", column, "6", SortValue::Number("5".to_owned())),
                    guarded_set("2", column, "6", SortValue::Text("5".to_owned())),
                    Change::Insert {
                        values: pairs(&[("id", val("3")), (column, val("6"))]),
                    },
                ],
            )
            .await
            .unwrap();
        applied.commit().await.unwrap();
        assert_eq!(
            fx.text(&classes(table, column)),
            "integer:6,text:6,text:6",
            "{table}.{column}"
        );
    }
}

#[tokio::test]
async fn only_a_canonical_number_is_written_as_a_number() {
    for (to, stored) in [
        ("6.5", "real:6.5"),
        ("-6", "integer:-6"),
        ("6.0", "real:6.0"),
        ("007", "text:007"),
        ("1e3", "text:1e3"),
        ("+6", "text:+6"),
        ("-0", "text:-0"),
        ("6.10", "text:6.10"),
        (" 6", "text: 6"),
        ("NaN", "text:NaN"),
        ("99999999999999999999", "text:99999999999999999999"),
    ] {
        let fx = sqlite_fixture(LOOSE, "");
        let target = fx.target("loose").await;
        let applied = fx
            .apply_changes(
                &target,
                vec![guarded_set("1", "u", to, SortValue::Number("5".to_owned()))],
            )
            .await
            .unwrap();
        applied.commit().await.unwrap();
        assert_eq!(
            fx.text("SELECT typeof(u) || ':' || u FROM loose WHERE id = 1"),
            stored,
            "{to:?}"
        );
    }
}

#[tokio::test]
async fn an_exponent_form_real_round_trips_as_a_real() {
    // Each row holds the real its loaded text names, so the guard passes and the edit lands;
    // only the exact form a real renders as is written as a number.
    for (held, to, stored) in [
        (1e20, "2e20", "real"),
        (1e20, "5e-324", "real"),
        (5e-324, "-1.5e-10", "real"),
        (-1.5e-10, "1e3", "text"),
    ] {
        let fx = sqlite_fixture(LOOSE, "");
        rusqlite::Connection::open(fx.db_path())
            .unwrap()
            .execute("UPDATE loose SET u = ?1 WHERE id = 1", [held])
            .unwrap();
        let target = fx.target("loose").await;
        let applied = fx
            .apply_changes(
                &target,
                vec![guarded_set(
                    "1",
                    "u",
                    to,
                    SortValue::Number(format!("{held:?}")),
                )],
            )
            .await
            .unwrap();
        assert_eq!(applied.affected(), 1, "{to:?}");
        applied.commit().await.unwrap();
        let same = if stored == "real" {
            to.to_owned()
        } else {
            format!("'{to}'")
        };
        assert_eq!(
            fx.text(&format!(
                "SELECT typeof(u) || ':' || (u IS {same}) FROM loose WHERE id = 1"
            )),
            format!("{stored}:1"),
            "{to:?}"
        );
    }
}

#[tokio::test]
async fn an_integer_column_stores_what_the_text_would_have_stored() {
    for (to, stored) in [
        ("6", "integer:6"),
        ("6.0", "integer:6"),
        ("6.5", "real:6.5"),
        ("007", "integer:7"),
    ] {
        let mut got = Vec::new();
        for expected in [
            vec![("n".to_owned(), SortValue::Number("5".to_owned()))],
            vec![],
        ] {
            let fx = sqlite_fixture(LOOSE, "");
            let target = fx.target("loose").await;
            let change = Change::Update {
                key: id_key("1"),
                set: pairs(&[("n", val(to))]),
                expected,
            };
            let applied = fx.apply_changes(&target, vec![change]).await.unwrap();
            applied.commit().await.unwrap();
            got.push(fx.text("SELECT typeof(n) || ':' || n FROM loose WHERE id = 1"));
        }
        assert_eq!(got, [stored, stored], "{to:?}");
    }
}

/// A write through a separate connection, as another client makes it.
fn outside(fx: &Fixture, sql: &str) {
    rusqlite::Connection::open(fx.db_path())
        .unwrap()
        .execute_batch(sql)
        .unwrap();
}

#[tokio::test]
async fn a_value_rewritten_elsewhere_in_the_other_class_is_a_conflict() {
    for (table, column) in CLASSLESS {
        let fx = sqlite_fixture(LOOSE, "");
        let target = fx.target(table).await;
        // Row 1 loaded the number 5 and row 2 the text '5'; another client swaps each class.
        outside(
            &fx,
            &format!(
                "UPDATE {table} SET {column} = '5' WHERE id = 1; \
                 UPDATE {table} SET {column} = 5 WHERE id = 2;"
            ),
        );
        let r = fx
            .apply_changes(
                &target,
                vec![
                    guarded_set("1", column, "6", SortValue::Number("5".to_owned())),
                    guarded_set("2", column, "6", SortValue::Text("5".to_owned())),
                ],
            )
            .await;
        assert_eq!(
            rejected(r),
            vec![ChangeOutcome::Conflict, ChangeOutcome::Conflict],
            "{table}.{column}"
        );
        assert_eq!(
            fx.text(&classes(table, column)),
            "text:5,integer:5",
            "{table}.{column}"
        );
    }
}

#[tokio::test]
async fn a_blob_rewritten_as_text_with_the_same_bytes_is_a_conflict() {
    for (table, column) in CLASSLESS {
        let fx = sqlite_fixture(LOOSE, "");
        outside(
            &fx,
            &format!(
                "UPDATE {table} SET {column} = 'abc' WHERE id = 1; \
                 UPDATE {table} SET {column} = X'616263' WHERE id = 2; \
                 INSERT INTO {table}(id, {column}) VALUES (3, 'abc');"
            ),
        );
        let target = fx.target(table).await;
        // Rows 1 and 3 loaded text and row 2 a blob; another client swaps each class while
        // keeping the bytes.
        outside(
            &fx,
            &format!(
                "UPDATE {table} SET {column} = X'616263' WHERE id IN (1, 3); \
                 UPDATE {table} SET {column} = 'abc' WHERE id = 2;"
            ),
        );
        let text = || SortValue::Text("abc".to_owned());
        let blob = || SortValue::Bytes(b"abc".to_vec());
        let r = fx
            .apply_changes(
                &target,
                vec![
                    guarded_set("1", column, "x", text()),
                    guarded_set("2", column, "x", blob()),
                    Change::Delete {
                        key: id_key("3"),
                        expected: vec![(column.to_owned(), text())],
                    },
                ],
            )
            .await;
        assert_eq!(
            rejected(r),
            vec![ChangeOutcome::Conflict; 3],
            "{table}.{column}"
        );
        assert_eq!(
            fx.text(&classes(table, column)),
            "blob:abc,text:abc,blob:abc",
            "{table}.{column}"
        );
        // A blob that still holds what was loaded passes the guard.
        let applied = fx
            .apply_changes(&target, vec![guarded_set("1", column, "x", blob())])
            .await
            .unwrap();
        assert_eq!(applied.affected(), 1, "{table}.{column}");
        applied.commit().await.unwrap();
        assert_eq!(
            fx.text(&classes(table, column)),
            "text:x,text:abc,blob:abc",
            "{table}.{column}"
        );
    }
}

#[tokio::test]
async fn an_untouched_number_or_text_guards_a_delete_without_a_false_conflict() {
    for (table, column) in CLASSLESS {
        let fx = sqlite_fixture(LOOSE, "");
        let target = fx.target(table).await;
        let applied = fx
            .apply_changes(
                &target,
                vec![
                    Change::Delete {
                        key: id_key("1"),
                        expected: vec![
                            ("id".to_owned(), SortValue::Number("1".to_owned())),
                            (column.to_owned(), SortValue::Number("5".to_owned())),
                        ],
                    },
                    Change::Delete {
                        key: id_key("2"),
                        expected: vec![
                            ("id".to_owned(), SortValue::Number("2".to_owned())),
                            (column.to_owned(), SortValue::Text("5".to_owned())),
                        ],
                    },
                ],
            )
            .await
            .unwrap();
        applied.commit().await.unwrap();
        assert_eq!(
            fx.count(&format!("SELECT count(*) FROM {table}")),
            0,
            "{table}"
        );
    }
}
