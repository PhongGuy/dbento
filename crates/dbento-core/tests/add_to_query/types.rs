//! Every type of each engine, compared by every operator with each value it shows.
use super::*;

/// Asserts that on each column of `types` every comparison with a shown value, and a search for it,
/// finds the field's rows, and that exactly the columns `searched` take no comparison.
async fn every_operator(s: &mut Session, engine: Engine, label: &str, searched: &[&str]) {
    every_value(s, engine, label, "SELECT * FROM types", searched).await;
}

/// The same on each column of `sql`.
pub(super) async fn every_value(
    s: &mut Session,
    engine: Engine,
    label: &str,
    sql: &str,
    searched: &[&str],
) {
    let w = whole(s, sql).await;
    let mut refused = Vec::new();
    for (col, column) in w.columns.iter().enumerate() {
        let shown = w.rows.iter().filter_map(|r| match &r[col].cell {
            Cell::Text(t) => Some(t),
            Cell::Null | Cell::Bytes(_) => None,
        });
        let mut compared = false;
        for value in shown {
            for op in ["", "=", "!=", ">", ">=", "<", "<="] {
                let filter = format!("{op}\"{}\"", value.replace('"', "\"\""));
                let name = column.name();
                let Ok(text) = add_to_query(engine, sql, w.writes, &w.columns, &[(col, &filter)])
                else {
                    continue;
                };
                compared |= !op.is_empty();
                let got = cells(typed_rows(s, &text, None).await);
                let want = field(engine, &w, col, &filter);
                assert_eq!(got, want, "{label} {name} [{filter}]: {text}");
            }
        }
        if !compared {
            refused.push(column.name());
        }
    }
    assert_eq!(refused, searched, "{label}");
}

#[tokio::test]
async fn each_postgres_type_finds_what_the_field_finds() {
    let fx = pg_fixture("").await;
    let setup = "CREATE TYPE mood AS ENUM ('sad', 'ok'); CREATE DOMAIN small AS int; \
        CREATE TABLE types (i2 int2, i8 int8, o oid, n numeric, f4 float4, f8 float8, b bool, \
          t text, v varchar(9), c char(5), na name, d date, tm time, ts timestamp, tz timestamptz, \
          u uuid, ip inet, ci cidr, dm small, ttz timetz, j jsonb, js json, iv interval, \
          ar int[], e mood, mo money, bi bit(3), ma macaddr, by bytea); \
        INSERT INTO types VALUES \
          (1, 9007199254740993, 4000000000, 1.10, 0.1, 0.1, true, 'ab', 'ab', 'ab', 'ab', \
           '2026-12-28', '14:30', '2026-12-28 00:00', '2026-12-28 00:00+00', \
           'a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11', '10.0.0.1', '10.0.0.0/8', 5, '14:30+01', \
           '{\"a\": 1}', '[1]', '24:00:00', '{1,2}', 'sad', 1234.5, '101', '08:00:2b:01:02:03', '\\x01'), \
          (-5, 9007199254740992, 7, 'NaN', 'NaN', 'NaN', false, 'AB ', 'AB ', 'AB', 'AB', \
           'infinity', '09:00:00.5', '2026-12-28 14:30:05.25', 'infinity', \
           '00000000-0000-0000-0000-000000000000', '10.0.0.10/24', '9.0.0.0/8', -5, '09:00+00', \
           '[2]', '5', '1 day', '{3}', 'ok', -5, '001', '08:00:2b:01:02:04', '\\x'), \
          (10, -1, 0, 1.1, '-infinity', 1e300, NULL, 'É', '5', 'é', 'z', '2025-01-01', '24:00', \
           'infinity', '2026-12-28 23:30:00.5+00', NULL, '9.0.0.1', '::/0', 10, '00:00+02', \
           '\"5\"', 'null', '-1 day', '{}', 'ok', 0, '111', '08:00:2b:01:02:05', NULL), \
          (0, 5, 10, 0, 16777217, '-0', true, '', '', '', '', '12026-01-01', '00:00', \
           '2025-01-01', '2025-01-01 00:00+00', NULL, '::1', '10.0.0.0/16', NULL, '00:00+00', \
           'null', '{}', '1 mon', '{NULL}', NULL, 9, '000', '08:00:2b:01:02:06', NULL)";
    fx.db.admin().await.batch_execute(setup).await.unwrap();
    let mut s = fx.session(SessionOptions::default()).await;
    let searched = ["ttz", "j", "js", "iv", "ar", "e", "mo", "bi", "ma", "by"];
    every_operator(&mut s, Engine::Postgres, "pg", &searched).await;
}

#[tokio::test]
async fn each_sqlite_type_finds_what_the_field_finds() {
    let setup = "CREATE TABLE types (i INTEGER, r REAL, n NUMERIC, de DECIMAL(5,2), b BOOLEAN, \
          t TEXT, v VARCHAR(9), d DATE, ts DATETIME, tm TIME, u, x BLOB); \
        INSERT INTO types VALUES \
          (5, 5, 5, 1.10, 1, '5', 'ab', '2026-12-28', '2026-12-28 00:00:00', '14:30:00', 5, x'01'), \
          (9007199254740993, 0.1, 1e300, 10, 0, '05', 'AB', '2025-01-01', '2026-12-28 14:30:05', '09:00', 10.5, NULL), \
          (-5, -2.5, 0.5, -2, 1, 'É', '', '2027-01-01', '2026-12-28 14:30:05.250', '9:00', -1, NULL), \
          (NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL);";
    let fx = sqlite_fixture(setup, "");
    let mut s = fx.session(SessionOptions::default()).await;
    every_operator(&mut s, Engine::Sqlite, "sqlite", &["x"]).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn each_mysql_and_mariadb_type_finds_what_the_field_finds() {
    let setup = "CREATE TABLE types (ti TINYINT, bi BIGINT, ub BIGINT UNSIGNED, n DECIMAL(10,3), \
          db DOUBLE, t VARCHAR(20) COLLATE utf8mb4_bin, c CHAR(6) COLLATE utf8mb4_bin, d DATE, \
          dt DATETIME, d2 DATETIME(2), tp TIMESTAMP NULL, tm TIME, t2 TIME(2), y YEAR, bo BOOL, \
          f FLOAT, e ENUM('sad','ok'), st SET('x','y'), b BIT(4), vb VARBINARY(4)) ENGINE=InnoDB; \
        INSERT INTO types VALUES \
          (5, 9007199254740993, 18446744073709551615, 1.1, 0.1, 'ab', 'ab', '2026-12-28', \
           '2026-12-28', '2026-12-28', '2026-12-28', '14:30', '14:30', 2026, 1, 0.1, 'sad', 'x,y', b'0101', X'01'), \
          (-5, 9007199254740992, 0, 10, 1e300, 'Xy', 'Xy', '2025-01-01', '2026-12-28 14:30:05', \
           '2026-12-28 14:30:05.25', '2026-12-28 14:30:05', '-01:30', '100:00:00.5', 1999, 0, 16777216, 'ok', '', b'0001', X''), \
          (10, -1, 5, -2, 16777217, 'é', 'é', '1000-01-01', '9999-12-31 23:59:59', '2025-01-01', \
           '2025-01-01', '838:59:59', '00:00', 0, NULL, 5, 'ok', 'y', b'0', NULL), \
          (NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, \
           NULL, NULL, NULL, NULL, NULL);";
    for (label, fx) in my_fixtures("").await {
        fx.exec(setup).await;
        let mut s = fx.session(SessionOptions::default()).await;
        every_operator(&mut s, Engine::Mysql, &label, &["f", "e", "st", "b", "vb"]).await;
    }
}
