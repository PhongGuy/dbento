//! CSV and JSON import into Postgres: casts, the cast probe, conflicts, batch refusals,
//! read-only, visibility, cancel, the parameter limit and views.
use std::time::{Duration, Instant};

use crate::support::{
    PgFixture, csv_file, csv_request, json_options, json_request, numbered_csv, pg_fixture, wide,
};
use dbento_core::RelationRef;
use dbento_core::data_import::{
    ColumnMapping, CsvOptions, FileFormat, ImportError, ImportProgress, ImportRequest, JsonLayout,
    MapError, preview_file,
};

const SETUP: &str = r#"
CREATE TYPE mood AS ENUM ('sad', 'happy');
CREATE TABLE t(id int PRIMARY KEY, n int, amount numeric(8,2), d date, ts timestamptz, ok bool,
  j jsonb, b bytea, arr int[], m mood, g int GENERATED ALWAYS AS (n * 2) STORED, note text DEFAULT 'x');
CREATE TABLE ident(id int GENERATED ALWAYS AS IDENTITY, v text);
CREATE TABLE plain(a int, b text);
CREATE TABLE slow(id int);
CREATE FUNCTION slow_down() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN PERFORM pg_sleep(10); RETURN NULL; END $$;
CREATE TRIGGER slow_down BEFORE INSERT ON slow FOR EACH STATEMENT EXECUTE FUNCTION slow_down();
CREATE TABLE bt(id int PRIMARY KEY);
CREATE FUNCTION one_at_a_time() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN
  IF (SELECT count(*) FROM new_rows) > 1 THEN RAISE EXCEPTION 'multi-row insert refused' USING ERRCODE = '23514'; END IF;
  RETURN NULL; END $$;
CREATE TRIGGER one_at_a_time AFTER INSERT ON bt REFERENCING NEW TABLE AS new_rows FOR EACH STATEMENT EXECUTE FUNCTION one_at_a_time();
CREATE VIEW simple AS SELECT id, n FROM t;
CREATE VIEW joined AS SELECT a.id FROM t a JOIN t b USING (id);
"#;
const ID_N: [(usize, &str); 2] = [(0, "id"), (1, "n")];

async fn setup(extra_toml: &str) -> PgFixture {
    let fx = pg_fixture(extra_toml).await;
    fx.db.admin().await.batch_execute(SETUP).await.unwrap();
    fx
}
async fn import(
    fx: &PgFixture,
    text: &str,
    table: &str,
    pairs: &[(usize, &str)],
) -> Result<dbento_core::Applied, ImportError> {
    let path = csv_file(fx.dir.path(), "in.csv", text);
    fx.import(
        csv_request(path, RelationRef::new("public", table), pairs),
        &ImportProgress::new(),
    )
    .await
}
async fn scalar(fx: &PgFixture, sql: &str) -> String {
    fx.db.scalar(sql).await.unwrap()
}

#[tokio::test]
async fn types_round_trip_through_the_cast() {
    let fx = setup("").await;
    let path = csv_file(
        fx.dir.path(),
        "in.csv",
        "id,n,amount,d,ts,ok,j,b,arr,m\n\
        1,10,1.50,2024-01-02,2024-01-02 03:04:05+00,t,\"{\"\"a\"\": 1}\",\\x00ff,\"{1,2}\",happy\n2,,,,,,,,,\n",
    );
    let csv = FileFormat::Csv(CsvOptions::default());
    let mapping = ColumnMapping::by_name(
        &preview_file(&path, &csv, 20).unwrap(),
        &fx.target("public", "t").await,
    );
    let req = ImportRequest::new(path, csv, RelationRef::new("public", "t"), mapping);
    fx.import(req, &ImportProgress::new())
        .await
        .unwrap()
        .commit()
        .await
        .unwrap();
    assert_eq!(
        scalar(
            &fx,
            "SELECT concat_ws('|', id, n, amount, d, ts AT TIME ZONE 'UTC', ok, j->>'a', \
        encode(b, 'hex'), arr[2], m, g, note) FROM t WHERE id = 1"
        )
        .await,
        "1|10|1.50|2024-01-02|2024-01-02 03:04:05|t|1|00ff|2|happy|20|x"
    );
    assert_eq!(
        scalar(
            &fx,
            "SELECT concat_ws('|', n IS NULL, ts IS NULL, j IS NULL, arr IS NULL, m IS NULL) \
        FROM t WHERE id = 2"
        )
        .await,
        "t|t|t|t|t"
    );
}

/// Length and precision limits live in the column's size modifier, which the insert cast lacks.
const SIZED: &str = "CREATE TABLE sized(a text, h bit(4), s varchar(3), c char(2), b text, \
  p numeric(5,2), bits bit(3), vb bit varying(2));";

#[tokio::test]
async fn length_and_precision_overflows_name_their_column() {
    let fx = setup("").await;
    fx.db.admin().await.batch_execute(SIZED).await.unwrap();
    let names = ["a", "h", "s", "c", "b", "p", "bits", "vb"];
    let pairs: Vec<(usize, &str)> = names.into_iter().enumerate().collect();
    // Hex bits and excess trailing spaces both fit, so a later overflow is the one named.
    let cases = [
        ("x,x5,abcdefghij,ab,y,1.5,101,10", "s", "value too long"),
        ("x,x5,ab     ,abc,y,1.5,101,10", "c", "value too long"),
        (
            "x,x5,abc,ab,y,12345.6,101,10",
            "p",
            "numeric field overflow",
        ),
        (
            "x,x5,abc,ab,y,1.5,10,10",
            "bits",
            "does not match type bit(3)",
        ),
        (
            "x,x5,abc,ab,y,1.5,101,101",
            "vb",
            "too long for type bit varying(2)",
        ),
    ];
    for (row, column, text) in cases {
        let csv = format!("a,h,s,c,b,p,bits,vb\nx,x5,ab,a,y,1.0,111,1\n{row}\n");
        let err = import(&fx, &csv, "sized", &pairs).await.unwrap_err();
        assert!(
            matches!(&err, ImportError::Value { record: 2, column: Some(c), message }
            if c == column && message.contains(text)),
            "{row}: {err:?}"
        );
    }
}

#[tokio::test]
async fn generated_and_always_identity_columns_are_refused_at_mapping() {
    let fx = setup("").await;
    let t = fx.target("public", "t").await;
    assert!(
        !t.column("g").unwrap().insertable() && t.column("n").unwrap().insertable(),
        "g is generated, n is plain"
    );
    for (table, column) in [("t", "g"), ("ident", "id")] {
        let err = import(&fx, "a\n1\n", table, &[(0, column)])
            .await
            .unwrap_err();
        assert!(
            matches!(&err, ImportError::Mapping(MapError::NotWritable { column: c }) if c == column),
            "{err:?}"
        );
    }
}

#[tokio::test]
async fn value_conflict_and_batch_refusals_name_what_they_can() {
    let fx = setup("").await;
    let err = import(&fx, "id,n\n1,1\n2,abc\n", "t", &ID_N)
        .await
        .unwrap_err();
    assert!(
        matches!(&err, ImportError::Value { record: 2, column: Some(c), message }
        if c == "n" && message.contains("invalid input syntax for type integer")),
        "{err:?}"
    );
    let err = import(&fx, &(numbered_csv(599) + "1,1\n"), "t", &ID_N)
        .await
        .unwrap_err();
    assert!(
        matches!(&err, ImportError::Value { record: 600, column: None, message } if message.contains("duplicate key")),
        "{err:?}"
    );
    let err = import(&fx, "id\n1\n2\n", "bt", &[(0, "id")])
        .await
        .unwrap_err();
    assert!(
        matches!(&err, ImportError::Batch { first: 1, last: 2, message } if message.contains("multi-row insert refused")),
        "{err:?}"
    );
    assert_eq!(
        scalar(
            &fx,
            "SELECT (SELECT count(*) FROM t) + (SELECT count(*) FROM bt)"
        )
        .await,
        "0"
    );
}

#[tokio::test]
async fn read_only_is_refused_and_an_open_import_is_invisible() {
    let ro = setup("read_only = true").await;
    let err = import(&ro, &numbered_csv(2), "t", &ID_N).await.unwrap_err();
    assert!(matches!(err, ImportError::ReadOnly), "{err:?}");
    assert_eq!(scalar(&ro, "SELECT count(*) FROM t").await, "0");
    let fx = setup("").await;
    let applied = import(&fx, &numbered_csv(2), "t", &ID_N).await.unwrap();
    assert_eq!(scalar(&fx, "SELECT count(*) FROM t").await, "0");
    applied.commit().await.unwrap();
    assert_eq!(scalar(&fx, "SELECT count(*) FROM t").await, "2");
}

#[tokio::test]
async fn cancel_in_flight_rolls_back() {
    let fx = setup("").await;
    let path = csv_file(fx.dir.path(), "in.csv", "id\n1\n");
    let (progress, started) = (ImportProgress::new(), Instant::now());
    let stop = async {
        tokio::time::sleep(Duration::from_millis(500)).await;
        progress.cancel();
    };
    let req = csv_request(path, RelationRef::new("public", "slow"), &[(0, "id")]);
    let (result, ()) = tokio::join!(fx.import(req, &progress), stop);
    assert!(
        matches!(result.unwrap_err(), ImportError::Cancelled { sent: 0 }),
        "a cancel reports Cancelled"
    );
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "the sleep was cancelled"
    );
    assert_eq!(scalar(&fx, "SELECT count(*) FROM slow").await, "0");
}

#[tokio::test]
async fn a_wide_table_splits_by_the_parameter_limit() {
    let fx = pg_fixture("").await;
    let (ddl, text, cols) = wide("wide", "int", 200, 400);
    fx.db.admin().await.batch_execute(&ddl).await.unwrap();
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
        scalar(&fx, "SELECT count(*) || ':' || sum(c200) FROM wide").await,
        "400:80200"
    );
}

#[tokio::test]
async fn keyless_tables_and_simple_views_import_and_a_join_view_is_refused() {
    let fx = setup("").await;
    import(&fx, "a,b\n1,x\n", "plain", &[(0, "a"), (1, "b")])
        .await
        .unwrap()
        .commit()
        .await
        .unwrap();
    import(&fx, "id\n1\n", "simple", &[(0, "id"), (0, "n")])
        .await
        .unwrap()
        .commit()
        .await
        .unwrap();
    assert_eq!(
        scalar(
            &fx,
            "SELECT (SELECT count(*) FROM plain) || ':' || (SELECT n FROM t WHERE id = 1)"
        )
        .await,
        "1:1"
    );
    let err = import(&fx, "id\n1\n", "joined", &[(0, "id")])
        .await
        .unwrap_err();
    assert!(
        matches!(&err, ImportError::Database(m) if m.contains("cannot insert into view")),
        "{err:?}"
    );
}

const JT: &str = "CREATE TABLE jt(id int PRIMARY KEY, amount numeric, doc jsonb, raw json, ok bool, flag int, label text);";
/// Imports JSON `text` into `jt`, mapping each previewed column to its namesake.
async fn import_json(
    fx: &PgFixture,
    text: &str,
    columns: &[&str],
    layout: JsonLayout,
    missing_null: bool,
    ignore_extra: bool,
) -> Result<dbento_core::Applied, ImportError> {
    let path = csv_file(fx.dir.path(), "in.json", text);
    let pairs: Vec<(usize, &str)> = columns.iter().copied().enumerate().collect();
    let req = json_request(
        path,
        RelationRef::new("public", "jt"),
        &pairs,
        columns,
        json_options(layout, missing_null, ignore_extra),
    );
    fx.import(req, &ImportProgress::new()).await
}
const VALUES: &str = r#"[{"id": 1, "amount": 12345678901234567890.123456789, "doc": {"a": [1, {"b": 2}]}, "raw": [true, null], "ok": true, "flag": null, "label": false}]"#;
const ALL: [&str; 7] = ["id", "amount", "doc", "raw", "ok", "flag", "label"];
const MISSING: &str = "{\"id\": 1, \"label\": \"a\"}\n{\"id\": 2}\n";
const EXTRA: &str =
    "{\"id\": 3, \"label\": \"c\"}\r\n\r\n{\"id\": 4, \"label\": \"d\", \"zzz\": 1}\r\n";
const MISSING_TEXT: &str = "record 2 (line 2): the record has no key \"label\"; tick \"Missing keys are NULL\" to read it as NULL";
const EXTRA_TEXT: &str = "record 2 (line 3): the key \"zzz\" is not among the previewed columns; tick \"Ignore keys not in the preview\" to skip it";

#[tokio::test]
async fn json_numbers_stay_exact_nest_into_json_and_bools_follow_the_column() {
    let fx = setup("").await;
    fx.db.admin().await.batch_execute(JT).await.unwrap();
    import_json(&fx, VALUES, &ALL, JsonLayout::Array, false, false)
        .await
        .unwrap()
        .commit()
        .await
        .unwrap();
    assert_eq!(
        scalar(
            &fx,
            "SELECT concat_ws('|', amount, doc->'a'->1->>'b', raw->>0, ok, label) FROM jt"
        )
        .await,
        "12345678901234567890.123456789|2|true|t|false"
    );
    let err = import_json(
        &fx,
        r#"[{"id": 2, "flag": true}]"#,
        &["id", "flag"],
        JsonLayout::Array,
        false,
        false,
    )
    .await
    .unwrap_err();
    assert!(
        matches!(&err, ImportError::Value { record: 1, column: Some(c), .. } if c == "flag"),
        "{err:?}"
    );
}

#[tokio::test]
async fn json_missing_and_unexpected_keys_follow_their_settings() {
    let fx = setup("").await;
    fx.db.admin().await.batch_execute(JT).await.unwrap();
    let cols = ["id", "label"];
    let err = import_json(&fx, MISSING, &cols, JsonLayout::Lines, false, false)
        .await
        .unwrap_err();
    assert_eq!(err.to_string(), MISSING_TEXT);
    import_json(&fx, MISSING, &cols, JsonLayout::Lines, true, false)
        .await
        .unwrap()
        .commit()
        .await
        .unwrap();
    assert_eq!(
        scalar(&fx, "SELECT concat_ws('|', count(*), count(label)) FROM jt").await,
        "2|1"
    );
    let err = import_json(&fx, EXTRA, &cols, JsonLayout::Lines, false, false)
        .await
        .unwrap_err();
    assert_eq!(err.to_string(), EXTRA_TEXT);
    import_json(&fx, EXTRA, &cols, JsonLayout::Lines, false, true)
        .await
        .unwrap()
        .commit()
        .await
        .unwrap();
    assert_eq!(
        scalar(
            &fx,
            "SELECT string_agg(label, ',' ORDER BY id) FROM jt WHERE id > 2"
        )
        .await,
        "c,d"
    );
}
