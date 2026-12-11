//! CSV import into MySQL and MariaDB: casts and defaults, refused columns and tables, value,
//! conflict errors, Notes, visibility, rollback, batches, the parameter limit, views.
use crate::support::{MyFixture, csv_file, csv_request, my_fixtures, numbered_csv, wide};
use dbento_core::data_import::{ImportError, ImportProgress, MapError};
use dbento_core::{Applied, NotEditable};

const SETUP: &str =
    "CREATE TABLE t (id INT PRIMARY KEY, n INT, amount DECIMAL(8,2), d DATE, dt DATETIME,
  ok BOOL, j JSON, g INT AS (n * 2), pic BLOB, note VARCHAR(5) DEFAULT 'x') ENGINE=InnoDB;
CREATE TABLE nk (a INT, b VARCHAR(5), g2 INT AS (a + 1)) ENGINE=InnoDB;
CREATE TABLE my (id INT PRIMARY KEY) ENGINE=MyISAM;
CREATE TABLE notes (a DECIMAL(8,2), d DATE) ENGINE=InnoDB;
CREATE VIEW joined AS SELECT a.id, b.n AS bn FROM t a JOIN t b USING (id);";
const ID_N: [(usize, &str); 2] = [(0, "id"), (1, "n")];

async fn scalar(fx: &MyFixture, sql: &str) -> String {
    fx.db.scalar(sql).await.unwrap()
}
async fn count(fx: &MyFixture, table: &str) -> String {
    scalar(fx, &format!("SELECT CAST(COUNT(*) AS CHAR) FROM {table}")).await
}
async fn import(
    fx: &MyFixture,
    text: &str,
    table: &str,
    pairs: &[(usize, &str)],
) -> Result<Applied, ImportError> {
    fx.import(
        csv_request(
            csv_file(fx.dir.path(), "in.csv", text),
            fx.rel(table),
            pairs,
        ),
        &ImportProgress::new(),
    )
    .await
}
/// Every matrix server with `SETUP` loaded, labelled.
async fn servers(extra_toml: &str) -> Vec<(String, MyFixture)> {
    let all = my_fixtures(extra_toml).await;
    for (_, fx) in &all {
        fx.exec(SETUP).await;
    }
    all
}

#[tokio::test(flavor = "multi_thread")]
async fn types_round_trip_and_defaults_fill_the_rest() {
    for (label, fx) in servers("").await {
        let text = "id,n,amount,d,dt,ok,j\n1,10,1.50,2024-01-02,2024-01-02 03:04:05,1,\"{\"\"a\"\": 1}\"\n";
        let pairs = [
            (0, "id"),
            (1, "n"),
            (2, "amount"),
            (3, "d"),
            (4, "dt"),
            (5, "ok"),
            (6, "j"),
        ];
        let applied = import(&fx, text, "t", &pairs).await.unwrap();
        assert_eq!(
            count(&fx, "t").await,
            "0",
            "{label}: invisible before commit"
        );
        applied.commit().await.unwrap();
        assert_eq!(
            scalar(
                &fx,
                "SELECT CONCAT_WS('|', id, n, amount, d, dt, ok, JSON_EXTRACT(j, '$.a'), g, note) FROM t"
            )
            .await,
            "1|10|1.50|2024-01-02|2024-01-02 03:04:05|1|1|20|x",
            "{label}"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn refused_columns_tables_and_a_keyless_table() {
    for (label, fx) in servers("").await {
        for (pairs, want) in [
            (
                [(0, "pic")],
                MapError::Unsupported {
                    column: "pic".into(),
                },
            ),
            ([(0, "g")], MapError::NotWritable { column: "g".into() }),
        ] {
            let err = import(&fx, "a\n1\n", "t", &pairs).await.unwrap_err();
            assert!(
                matches!(&err, ImportError::Mapping(e) if *e == want),
                "{label}: {err:?}"
            );
        }
        let err = import(&fx, "a\n1\n", "my", &[(0, "id")]).await.unwrap_err();
        assert!(
            matches!(
                err,
                ImportError::NotImportable {
                    reason: NotEditable::NonTransactional { .. }
                }
            ),
            "{label}: {err:?}"
        );
        let target = fx.target("nk").await;
        assert_eq!(target.not_editable(), Some(&NotEditable::NoKey), "{label}");
        let cols: Vec<(&str, bool, bool)> = target
            .columns()
            .iter()
            .map(|c| (c.name(), c.editable(), c.insertable()))
            .collect();
        assert_eq!(
            cols,
            [("a", false, true), ("b", false, true), ("g2", false, false)],
            "{label}"
        );
        import(&fx, "a,b\n1,x\n2,y\n", "nk", &[(0, "a"), (1, "b")])
            .await
            .unwrap()
            .commit()
            .await
            .unwrap();
        assert_eq!(count(&fx, "nk").await, "2", "{label}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn value_and_conflict_errors_name_the_record() {
    for (label, fx) in servers("").await {
        let err = import(&fx, "id,n\n1,1\n2,abc\n", "t", &ID_N)
            .await
            .unwrap_err();
        assert!(
            matches!(&err, ImportError::Value { record: 2, column: Some(c), .. } if c == "n"),
            "{label}: {err:?}"
        );
        let err = import(&fx, "id,note\n1,abcdefgh\n", "t", &[(0, "id"), (1, "note")])
            .await
            .unwrap_err();
        assert!(
            matches!(&err, ImportError::Value { record: 1, column: Some(c), .. } if c == "note"),
            "{label}: {err:?}"
        );
        let err = import(&fx, &(numbered_csv(599) + "1,1\n"), "t", &ID_N)
            .await
            .unwrap_err();
        assert!(
            matches!(
                &err,
                ImportError::Value {
                    record: 600,
                    column: None,
                    ..
                }
            ),
            "{label}: {err:?}"
        );
        assert_eq!(count(&fx, "t").await, "0", "{label}");
    }
}

// Strict mode turns every Warning an INSERT could raise into an error, and a trigger's own
// warnings never reach the caller, so only Notes are left to ignore here.
#[tokio::test(flavor = "multi_thread")]
async fn notes_do_not_fail_a_record() {
    for (label, fx) in servers("").await {
        import(
            &fx,
            "a,d\n1.555,2024-01-02 03:04:05\n",
            "notes",
            &[(0, "a"), (1, "d")],
        )
        .await
        .unwrap()
        .commit()
        .await
        .unwrap();
        assert_eq!(
            scalar(&fx, "SELECT CONCAT_WS('|', a, d) FROM notes").await,
            "1.56|2024-01-02",
            "{label}"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn rollback_batches_and_the_parameter_limit() {
    for (label, fx) in servers("").await {
        import(&fx, &numbered_csv(3), "t", &ID_N)
            .await
            .unwrap()
            .rollback()
            .await
            .unwrap();
        assert_eq!(count(&fx, "t").await, "0", "{label}");
        for rows in [999, 1000, 1001] {
            fx.exec("DELETE FROM t").await;
            import(&fx, &numbered_csv(rows), "t", &ID_N)
                .await
                .unwrap()
                .commit()
                .await
                .unwrap();
            assert_eq!(
                scalar(&fx, "SELECT CONCAT(COUNT(*), ':', SUM(n)) FROM t").await,
                format!("{rows}:{}", rows * (rows + 1) / 2),
                "{label}"
            );
        }
        let (ddl, text, cols) = wide("wide", "INT", 200, 400);
        fx.exec(&format!("{ddl} ENGINE=InnoDB")).await;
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
            scalar(&fx, "SELECT CONCAT(COUNT(*), ':', SUM(c200)) FROM wide").await,
            "400:80200",
            "{label}"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn read_only_and_a_join_view_are_refused_by_the_database() {
    for (label, fx) in servers("read_only = true").await {
        let err = import(&fx, &numbered_csv(2), "t", &ID_N).await.unwrap_err();
        assert!(matches!(err, ImportError::ReadOnly), "{label}: {err:?}");
    }
    for (label, fx) in servers("").await {
        let err = import(&fx, "id,bn\n1,1\n", "joined", &[(0, "id"), (1, "bn")])
            .await
            .unwrap_err();
        assert!(matches!(err, ImportError::Database(_)), "{label}: {err:?}");
    }
}
