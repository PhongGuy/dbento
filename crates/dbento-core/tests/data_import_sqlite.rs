//! CSV import into SQLite: mapping, one transaction across the commit prompt, batches,
//! cancel, read-only and refusals.
use crate::support::{Fixture, csv_file, csv_request, numbered_csv, sqlite_fixture, wide};
use dbento_core::RelationRef;
use dbento_core::data_import::{ImportError, ImportProgress, MapError, ReadError};

const SETUP: &str = "CREATE TABLE t(id INTEGER PRIMARY KEY, name TEXT, n INTEGER DEFAULT 7,
  g INT GENERATED ALWAYS AS (n * 2) VIRTUAL, pic BLOB);";

#[tokio::test]
async fn generated_columns_are_not_insertable() {
    let target = sqlite_fixture(SETUP, "").target("t").await;
    let got: Vec<(&str, bool)> = target
        .columns()
        .iter()
        .map(|c| (c.name(), c.insertable()))
        .collect();
    assert_eq!(
        got,
        [
            ("id", true),
            ("name", true),
            ("n", true),
            ("g", false),
            ("pic", true)
        ]
    );
}

fn rel(name: &str) -> RelationRef {
    RelationRef::new("main", name)
}
/// Imports `text` into `table` with `pairs` on a fresh `progress`.
async fn import(
    fx: &Fixture,
    text: &str,
    table: &str,
    pairs: &[(usize, &str)],
) -> Result<dbento_core::Applied, ImportError> {
    fx.import(
        csv_request(csv_file(fx.dir.path(), "in.csv", text), rel(table), pairs),
        &ImportProgress::new(),
    )
    .await
}
const ID_N: [(usize, &str); 2] = [(0, "id"), (1, "n")];

#[tokio::test]
async fn commit_after_an_invisible_import_and_defaults_fill_the_rest() {
    let fx = sqlite_fixture(SETUP, "");
    let applied = import(
        &fx,
        "id,name\n1,a\n2,\n3,\"\"\n",
        "t",
        &[(0, "id"), (1, "name")],
    )
    .await
    .unwrap();
    assert_eq!(applied.affected(), 3);
    assert_eq!(
        fx.count("SELECT count(*) FROM t"),
        0,
        "invisible before commit"
    );
    applied.commit().await.unwrap();
    assert_eq!(fx.text("SELECT group_concat(id || ':' || coalesce(name, '-') || ':' || n, ' ' ORDER BY id) FROM t"),
        "1:a:7 2:-:7 3::7");
}

#[tokio::test]
async fn rollback_leaves_the_table_unchanged() {
    let fx = sqlite_fixture(SETUP, "");
    import(&fx, &numbered_csv(3), "t", &ID_N)
        .await
        .unwrap()
        .rollback()
        .await
        .unwrap();
    assert_eq!(fx.count("SELECT count(*) FROM t"), 0);
}

#[tokio::test]
async fn batch_boundaries_lose_and_repeat_no_row() {
    for rows in [999, 1000, 1001] {
        let fx = sqlite_fixture(SETUP, "");
        let progress = ImportProgress::new();
        let path = csv_file(fx.dir.path(), "in.csv", &numbered_csv(rows));
        let applied = fx
            .import(csv_request(path, rel("t"), &ID_N), &progress)
            .await
            .unwrap();
        assert_eq!(progress.sent(), rows as u64, "{rows}");
        applied.commit().await.unwrap();
        assert_eq!(
            fx.text("SELECT count(*) || ':' || sum(n) FROM t"),
            format!("{rows}:{}", rows * (rows + 1) / 2)
        );
    }
}

#[tokio::test]
async fn a_wide_table_splits_by_the_parameter_limit() {
    let (ddl, text, cols) = wide("wide", "INTEGER", 200, 400);
    let fx = sqlite_fixture(&format!("{ddl};"), "");
    let pairs: Vec<(usize, &str)> = cols
        .iter()
        .enumerate()
        .map(|(i, c)| (i, c.as_str()))
        .collect();
    import(&fx, &text, "wide", &pairs)
        .await
        .unwrap()
        .commit()
        .await
        .unwrap();
    assert_eq!(
        fx.count("SELECT count(*) * 1000000 + sum(c200) FROM wide"),
        400_080_200
    );
}

#[tokio::test]
async fn cancel_before_the_first_batch_and_after_the_end() {
    let fx = sqlite_fixture(SETUP, "");
    let path = csv_file(fx.dir.path(), "in.csv", &numbered_csv(10));
    let early = ImportProgress::new();
    early.cancel();
    let err = fx
        .import(csv_request(path.clone(), rel("t"), &ID_N), &early)
        .await
        .unwrap_err();
    assert!(matches!(err, ImportError::Cancelled { sent: 0 }), "{err:?}");
    let late = ImportProgress::new();
    let applied = fx
        .import(csv_request(path, rel("t"), &ID_N), &late)
        .await
        .unwrap();
    late.cancel();
    applied.commit().await.unwrap();
    assert_eq!(fx.count("SELECT count(*) FROM t"), 10);
}

#[tokio::test]
async fn read_only_is_refused_by_the_database() {
    let fx = sqlite_fixture(SETUP, "read_only = true");
    let err = import(&fx, &numbered_csv(2), "t", &ID_N).await.unwrap_err();
    assert!(matches!(err, ImportError::ReadOnly), "{err:?}");
    assert_eq!(fx.count("SELECT count(*) FROM t"), 0);
}

#[tokio::test]
async fn refusals_before_any_write() {
    let fx = sqlite_fixture(SETUP, "read_only = true");
    for (pairs, want) in [
        (vec![(1, "g")], MapError::NotWritable { column: "g".into() }),
        (
            vec![(2, "pic")],
            MapError::Unsupported {
                column: "pic".into(),
            },
        ),
        (vec![(5, "id")], MapError::NoSuchFileColumn { index: 5 }),
    ] {
        let err = import(&fx, "id,g,pic\n1,2,3\n", "t", &pairs)
            .await
            .unwrap_err();
        assert!(
            matches!(&err, ImportError::Mapping(e) if *e == want),
            "{err:?}"
        );
    }
    let err = import(&fx, "id,n\n", "t", &ID_N).await.unwrap_err();
    assert!(
        matches!(err, ImportError::NoRows),
        "no transaction, so not ReadOnly: {err:?}"
    );
    let missing = fx.dir.path().join("missing.csv");
    let err = fx
        .import(
            csv_request(missing, rel("t"), &ID_N),
            &ImportProgress::new(),
        )
        .await
        .unwrap_err();
    assert!(
        matches!(err, ImportError::File(ReadError::Io(_))),
        "{err:?}"
    );
    assert!(
        err.to_string().starts_with("the file could not be read: "),
        "{err}"
    );
}

#[tokio::test]
async fn a_ragged_file_names_record_and_line_and_rolls_back() {
    let fx = sqlite_fixture(SETUP, "");
    let err = import(&fx, "id,name\n1,a\n2\n", "t", &[(0, "id"), (1, "name")])
        .await
        .unwrap_err();
    assert_eq!(
        err.to_string(),
        "record 2 (line 3): record has 1 fields, expected 2"
    );
    assert_eq!(fx.count("SELECT count(*) FROM t"), 0);
}

#[tokio::test]
async fn a_keyless_table_takes_an_import_and_a_plain_view_is_refused() {
    let fx = sqlite_fixture(
        &format!("{SETUP} CREATE TABLE plain(a, b); CREATE VIEW v AS SELECT id, name FROM t;"),
        "",
    );
    import(&fx, "a,b\n1,x\n2,y\n", "plain", &[(0, "a"), (1, "b")])
        .await
        .unwrap()
        .commit()
        .await
        .unwrap();
    assert_eq!(fx.count("SELECT count(*) FROM plain"), 2);
    let err = import(&fx, "id,name\n1,a\n", "v", &[(0, "id"), (1, "name")])
        .await
        .unwrap_err();
    assert!(
        matches!(&err, ImportError::Database(m) if m.contains("cannot modify v because it is a view")),
        "{err:?}"
    );
}

#[tokio::test]
async fn a_strict_bad_value_names_record_and_column() {
    let fx = sqlite_fixture(
        "CREATE TABLE st(id INTEGER PRIMARY KEY, n INTEGER) STRICT;",
        "",
    );
    let err = import(&fx, "id,n\n1,1\n2,abc\n", "st", &ID_N)
        .await
        .unwrap_err();
    assert!(
        matches!(&err, ImportError::Value { record: 2, column: Some(c), message }
        if c == "n" && message.contains("cannot store TEXT value in INTEGER column st.n")),
        "{err:?}"
    );
    assert_eq!(fx.count("SELECT count(*) FROM st"), 0, "nothing stays");
}

#[tokio::test]
async fn a_conflict_with_an_earlier_batch_names_its_record() {
    let fx = sqlite_fixture(SETUP, "");
    let err = import(&fx, &(numbered_csv(599) + "1,1\n"), "t", &ID_N)
        .await
        .unwrap_err();
    assert_eq!(
        err.to_string(),
        "record 600, column \"id\": UNIQUE constraint failed: t.id"
    );
    assert_eq!(fx.count("SELECT count(*) FROM t"), 0, "nothing stays");
}
