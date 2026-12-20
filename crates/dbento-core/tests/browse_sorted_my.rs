//! A sorted browse paged by key reads exactly the rows of one full run on MySQL and MariaDB,
//! and the sorts they compare differently from their ORDER BY are refused.
use crate::support::paging::{page_all, paged, typed_rows};
use crate::support::{Cell, my_fixtures};
use dbento_core::{Browse, BrowseError, SessionOptions, Sort, browse_sql, keyset_refusal};

const SETUP: &str = "CREATE TABLE dg (n INT PRIMARY KEY) ENGINE=InnoDB;
INSERT INTO dg VALUES (0),(1),(2),(3),(4),(5),(6),(7),(8),(9);
CREATE TABLE tt (id INT PRIMARY KEY, i BIGINT NULL, u BIGINT UNSIGNED NULL, de DECIMAL(20,6) NULL,
  d DOUBLE NULL, f FLOAT NULL, t VARCHAR(20) NULL, tb VARCHAR(20) COLLATE utf8mb4_bin NULL,
  tl VARCHAR(20) CHARACTER SET latin1 COLLATE latin1_german1_ci NULL, c CHAR(3) NULL,
  dt DATETIME(6) NULL, ts TIMESTAMP(3) NULL, dd DATE NULL, tm TIME NULL, vb VARBINARY(8) NULL,
  e ENUM('b','a') NULL, nn INT NOT NULL) ENGINE=InnoDB;
INSERT INTO tt SELECT x,
  CASE WHEN x % 9 = 0 THEN NULL WHEN x = 1 THEN 9223372036854775807 WHEN x = 2 THEN -9223372036854775808 ELSE x % 5 - 2 END,
  CASE WHEN x % 8 = 0 THEN NULL WHEN x = 3 THEN 18446744073709551615 ELSE x % 4 END,
  CASE WHEN x % 8 = 1 THEN NULL ELSE (x % 6) / 4 - 0.5 END,
  CASE WHEN x % 8 = 2 THEN NULL WHEN x = 4 THEN 1e300 ELSE (x % 6) * 0.1e0 END,
  CASE WHEN x % 8 = 3 THEN NULL ELSE (x % 6) * 0.1e0 END,
  CASE WHEN x % 7 = 0 THEN NULL ELSE CONCAT(SUBSTRING('aAbB''éz ', x % 8 + 1, 1), x % 3) END,
  CASE WHEN x % 7 = 1 THEN NULL ELSE CONCAT(SUBSTRING('aAbB''éz ', x % 8 + 1, 1), x % 3) END,
  CASE WHEN x % 7 = 2 THEN NULL ELSE CONCAT(SUBSTRING('aAbB''éz ', x % 8 + 1, 1), x % 3) END,
  CASE WHEN x % 7 = 3 THEN NULL ELSE SUBSTRING('aAbB', x % 4 + 1, 1) END,
  CASE WHEN x % 6 = 0 THEN NULL ELSE TIMESTAMP '2026-03-29 00:30:00.123456' + INTERVAL (x % 4) HOUR END,
  CASE WHEN x % 6 = 1 THEN NULL ELSE TIMESTAMP '2026-01-01 00:00:00.5' + INTERVAL (x % 4) HOUR END,
  CASE WHEN x % 6 = 2 THEN NULL ELSE DATE '2026-01-01' + INTERVAL (x % 3) DAY END,
  CASE WHEN x % 6 = 3 THEN NULL WHEN x = 5 THEN '-838:59:59' ELSE SEC_TO_TIME((x % 5) * 3600) END,
  CASE WHEN x % 7 = 4 THEN NULL ELSE UNHEX(CONCAT(LPAD(HEX(x % 5), 2, '0'), 'FF')) END,
  CASE WHEN x % 7 = 5 THEN NULL ELSE ELT(x % 2 + 1, 'a', 'b') END,
  x % 4
FROM (SELECT a.n * 10 + b.n + 1 AS x FROM dg a CROSS JOIN dg b) s WHERE x <= 60;
CREATE TABLE pair (a VARCHAR(5) NOT NULL, b INT NOT NULL, n VARCHAR(5) NULL, PRIMARY KEY (a, b)) ENGINE=InnoDB;
INSERT INTO pair SELECT SUBSTRING('xyz', x % 3 + 1, 1), x, IF(x % 6 = 0, NULL, CONCAT('n', x % 4))
FROM (SELECT a.n * 10 + b.n + 1 AS x FROM dg a CROSS JOIN dg b) s WHERE x <= 40;
CREATE TABLE bs (id INT PRIMARY KEY, t VARCHAR(10) COLLATE utf8mb4_bin NULL) ENGINE=InnoDB;
INSERT INTO bs VALUES (1, 'a\\\\b'), (2, 'a\\\\b'), (3, 'a\\\\c'), (4, 'a'), (5, NULL), (6, 'b\\\\');";

// MariaDB orders UUID (version 1 to 5 swapped, others as written) and INET6 by their stored
// layout, not their text, so these values sort differently from the strings the cursor holds.
const MARIADB_SETUP: &str = "CREATE TABLE mu (id INT PRIMARY KEY, u UUID NULL, ip INET6 NULL) ENGINE=InnoDB;
INSERT INTO mu SELECT x,
  CASE WHEN x % 9 = 0 THEN NULL ELSE CONCAT(LPAD(HEX(x % 4), 8, '0'), '-', LPAD(HEX(x % 2), 4, '0'), '-',
    ELT(x % 3 + 1, '1000-8000', '4000-9000', '0000-0000'), '-', LPAD(HEX(5 - x % 5), 12, '0')) END,
  CASE WHEN x % 8 = 0 THEN NULL ELSE ELT(x % 5 + 1, CONCAT('10.0.0.', x % 3), '::1',
    CONCAT('2001:db8::', x % 4), CONCAT('255.1.2.', x % 2), '::') END
FROM (SELECT a.n * 10 + b.n + 1 AS x FROM dg a CROSS JOIN dg b) s WHERE x <= 60;";

#[tokio::test(flavor = "multi_thread")]
async fn mysql_sorted_pages_join_up_to_one_full_run() {
    for (label, fx) in my_fixtures("").await {
        fx.exec(SETUP).await;
        let mut s = fx.session(SessionOptions::default()).await;
        let tt = fx.target("tt").await;
        let mut cols = vec![
            "i", "u", "de", "t", "tb", "tl", "c", "dt", "ts", "dd", "tm", "vb", "nn", "id",
        ];
        match keyset_refusal(&tt, "d") {
            None => cols.push("d"),
            Some(e) => assert_eq!(e, BrowseError::Unkeyable { column: "d".into() }, "{label}"),
        }
        let nulls = page_all(&mut s, &tt, &cols, "id % 5 <> 0", 7, &label).await;
        assert!(nulls > 0, "{label}: some page ended on a NULL sort value");
        for column in ["f", "e"] {
            assert_eq!(
                keyset_refusal(&tt, column),
                Some(BrowseError::Unkeyable {
                    column: column.into()
                }),
                "{label}"
            );
        }
        let pair = fx.target("pair").await;
        page_all(&mut s, &pair, &["n", "a", "b"], "b % 3 <> 0", 4, &label).await;
        if label.starts_with("mariadb") {
            fx.exec(MARIADB_SETUP).await;
            for column in ["u", "ip"] {
                let sql =
                    format!("SELECT {column} FROM mu WHERE {column} IS NOT NULL ORDER BY {column}");
                let texts: Vec<String> = typed_rows(&mut s, &sql, None)
                    .await
                    .into_iter()
                    .map(|r| match &r[0].cell {
                        Cell::Text(t) => t.clone(),
                        other @ (Cell::Null | Cell::Bytes(_)) => {
                            panic!("{label} {column}: {other:?}")
                        }
                    })
                    .collect();
                assert!(!texts.is_sorted(), "{label}: {column} orders as its text");
            }
            let mu = fx.target("mu").await;
            page_all(&mut s, &mu, &["u", "ip"], "id % 5 <> 0", 7, &label).await;
        }
        s.close().await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn mysql_text_needing_a_converted_literal_pages_by_key_or_is_refused() {
    for (label, fx) in my_fixtures("").await {
        fx.exec(SETUP).await;
        let mut s = fx.session(SessionOptions::default()).await;
        let bs = fx.target("bs").await;
        let browse = Browse::new(None, Some(Sort::new("t", false)));
        let full = typed_rows(&mut s, &browse_sql(&bs, &browse).unwrap(), None).await;
        match paged(&mut s, &bs, &browse, 2).await {
            Ok(p) => assert_eq!(p.rows, full, "{label}"),
            Err(e) => assert_eq!(e, BrowseError::Unkeyable { column: "t".into() }, "{label}"),
        }
        s.close().await.unwrap();
    }
}
