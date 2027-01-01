//! Columns whose stored value differs from the one shown, compared and searched as shown.
use super::types::every_value;
use super::*;

const DOUBLES: &str = "CREATE TABLE dd (id INT, p DOUBLE(10,2), q DOUBLE, g FLOAT(7,3)) ENGINE=InnoDB; \
    INSERT INTO dd VALUES (1, 0.1, 0.1, 0.1), (2, 1.25, 1e300, 1.257), (3, 7, 7.123456789, 7), \
      (4, -3.3, -0.0, -2.5), (5, NULL, NULL, NULL);";

#[tokio::test(flavor = "multi_thread")]
async fn a_double_compares_as_the_number_shown() {
    for (label, fx) in my_fixtures("").await {
        fx.exec(DOUBLES).await;
        let mut s = fx.session(SessionOptions::default()).await;
        let e = Engine::Mysql;
        for sql in [
            "SELECT id, p * 1.1 AS r FROM dd",
            "SELECT id, p / 3 AS r FROM dd",
            "SELECT id, -p / 7 AS r FROM dd",
            "SELECT id, avg(p) / 3 AS r FROM dd GROUP BY id",
            "SELECT id, sum(g) AS r FROM dd GROUP BY id",
            "SELECT id, avg(g) AS r FROM dd GROUP BY id",
            "SELECT id, p AS r, q FROM dd",
            "SELECT id, p / 3 AS r FROM dd UNION ALL SELECT id + 10, q / 3 FROM dd",
        ] {
            let w = whole(&mut s, sql).await;
            assert_eq!(w.columns[1].type_name(), "DOUBLE", "{label}: {sql}");
            every_value(&mut s, e, &label, sql, &[], &[]).await;
        }
        let plain = "SELECT id, q FROM dd";
        finds(
            &mut s,
            e,
            &label,
            &[
                (plain, "q", "1e300", &["2"]),
                (plain, "q", ">=1e300", &["2"]),
                (plain, "q", "<0.1", &["4"]),
                (plain, "q", "7.123456789", &["3"]),
            ],
        )
        .await;
        if label.starts_with("mysql") {
            let product = "SELECT id, p * 1.1 AS r FROM dd";
            finds(
                &mut s,
                e,
                &label,
                &[
                    (product, "r", "=7.70", &["3"]),
                    (product, "r", ">7.70", &[]),
                    (product, "r", ">=7.7", &["3"]),
                ],
            )
            .await;
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn mariadb_turns_a_very_large_computed_double_into_another() {
    for (label, fx) in my_fixtures("").await {
        fx.exec(
            "CREATE TABLE large (id INT, v DOUBLE) ENGINE=InnoDB; \
            INSERT INTO large VALUES (1, 1.5e22), (2, -1.5e22), (3, 1.5e16)",
        )
        .await;
        let mut s = fx.session(SessionOptions::default()).await;
        let e = Engine::Mysql;
        let sql = "SELECT id, round(v, 2) AS r, v FROM large";
        let w = whole(&mut s, sql).await;
        let text = wrapped_text(e, sql, &w, 0, ">0");
        assert!(text.contains("-- MariaDB may turn"), "{label}: {text}");
        let got = cells(typed_rows(&mut s, &text, None).await);
        let mut want = cells(w.rows);
        let maria = label.starts_with("mariadb");
        if maria {
            want[0][1] = Cell::Text("100000000000000000.00".into());
            want[1][1] = Cell::Text("-100000000000000000.00".into());
        }
        assert_eq!(got, want, "{label}");
        let found: &[&str] = if maria { &[] } else { &["1"] };
        differ(&mut s, e, &label, &[(sql, "r", ">1e18", found, &["1"])]).await;
        finds(&mut s, e, &label, &[(sql, "v", ">1e18", &["1"])]).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn mariadb_turns_a_very_large_computed_float_into_another() {
    for (label, fx) in my_fixtures("").await {
        fx.exec(
            "CREATE TABLE large (id INT, g FLOAT(30,2)) ENGINE=InnoDB; \
            INSERT INTO large VALUES (1, 1.5e22), (2, -1.5e22), (3, 4)",
        )
        .await;
        let mut s = fx.session(SessionOptions::default()).await;
        let e = Engine::Mysql;
        let sql = "SELECT id, greatest(g, g) AS r FROM large";
        let w = whole(&mut s, sql).await;
        let text = wrapped_text(e, sql, &w, 0, ">0");
        let got = cells(typed_rows(&mut s, &text, None).await);
        let mut want = cells(w.rows);
        if label.starts_with("mariadb") {
            assert_eq!(w.columns[1].type_name(), "FLOAT", "{label}");
            want[0][1] = Cell::Text("99999998430674940.00".into());
            want[1][1] = Cell::Text("-99999998430674940.00".into());
        }
        assert_eq!(got, want, "{label}");
        assert!(text.contains("-- MariaDB may turn"), "{label}: {text}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_mariadb_uuid_or_address_reads_as_the_text_shown() {
    for (label, fx) in my_fixtures("").await {
        if !label.starts_with("mariadb") {
            continue;
        }
        fx.exec(
            "CREATE TABLE a (id INT, u UUID, four INET4, six INET6) ENGINE=InnoDB; \
            INSERT INTO a VALUES \
              (1, 'a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11', '10.0.0.10', '::1'), \
              (2, '00000000-0000-1000-8000-000000000001', '9.0.0.1', 'fe80::1'), \
              (3, '10000000-0000-1000-8000-000000000000', '10.0.0.1', '::ffff:10.0.0.1'), \
              (4, NULL, NULL, NULL);",
        )
        .await;
        let mut s = fx.session(SessionOptions::default()).await;
        let all = "SELECT * FROM a";
        every_value(&mut s, Engine::Mysql, &label, all, &[], &[]).await;
        finds(
            &mut s,
            Engine::Mysql,
            &label,
            &[
                (all, "four", "!=10.0", &["1", "2", "3"]),
                (all, "four", ">=10.0", &["1", "2", "3"]),
                (all, "four", "<abc", &["1", "2", "3"]),
                (all, "four", ">10.0.0.9", &["2"]),
                (all, "four", "10.0.0.1", &["1", "3"]),
                (all, "six", "!=10.0", &["1", "2", "3"]),
                (all, "six", "<abc", &["1", "3"]),
                (all, "six", "=0:0:0:0:0:0:0:1", &[]),
                (all, "six", "FE80::1", &["2"]),
                (all, "six", "=fe80::1", &["2"]),
                (all, "six", "null", &["4"]),
                (all, "u", "!=10.0", &["1", "2", "3"]),
                (all, "u", ">=10.0", &["1", "3"]),
                (all, "u", "<abc", &["1", "2", "3"]),
                (all, "u", "A0EE", &["1"]),
                (all, "u", "=a0eebc999c0b4ef8bb6d6bb9bd380a11", &[]),
                (all, "u", "!null", &["1", "2", "3"]),
            ],
        )
        .await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_real_char_keeps_its_collation() {
    for (label, fx) in my_fixtures("").await {
        fx.exec(
            "CREATE TABLE ch (id INT, b CHAR(6) COLLATE utf8mb4_bin, \
              g CHAR(6) COLLATE utf8mb4_general_ci, l CHAR(6) CHARACTER SET latin1) ENGINE=InnoDB; \
            INSERT INTO ch VALUES (1, 'ab', 'ab', 'ab'), (2, 'AB ', 'AB ', 'AB '), \
              (3, 'é', 'é', 'é'), (4, 'e', 'e', 'e'), (5, '', '', ''), (6, NULL, NULL, NULL);",
        )
        .await;
        let mut s = fx.session(SessionOptions::default()).await;
        let sql = "SELECT * FROM ch";
        let w = whole(&mut s, sql).await;
        for name in ["b", "g", "l"] {
            let col = at(&w, name);
            assert_eq!(w.columns[col].type_name(), "CHAR", "{label} {name}");
            for value in ["ab", "AB", "ab ", "é", "e", "É", "", "z"] {
                for op in ["", "=", "!=", ">", ">=", "<", "<="] {
                    if op.is_empty() && value.is_empty() {
                        continue;
                    }
                    let text =
                        wrapped_text(Engine::Mysql, sql, &w, col, &format!("{op}\"{value}\""));
                    let read = format!("CONCAT(q.`{name}`)");
                    assert!(text.contains(&read), "{label}: {text}");
                    // The column itself is what the text stood for before.
                    let column = text.replace(&read, &format!("q.`{name}`"));
                    assert_eq!(
                        cells(typed_rows(&mut s, &text, None).await),
                        cells(typed_rows(&mut s, &column, None).await),
                        "{label}: {text}"
                    );
                }
            }
        }
        finds(
            &mut s,
            Engine::Mysql,
            &label,
            &[
                (sql, "b", "=ab", &["1"]),
                (sql, "b", "=AB", &["2"]),
                (sql, "b", "=é", &["3"]),
                (sql, "b", "null", &["6"]),
                (sql, "b", "!null", &["1", "2", "3", "4", "5"]),
            ],
        )
        .await;
        differ(
            &mut s,
            Engine::Mysql,
            &label,
            &[
                (sql, "g", "=ab", &["1", "2"], &["1"]),
                (sql, "g", "=e", &["3", "4"], &["4"]),
            ],
        )
        .await;
    }
}

#[tokio::test]
async fn sqlite_finds_a_real_by_the_number_shown() {
    let fx = sqlite_fixture(
        "CREATE TABLE f (id INTEGER, u, d DATE, t TEXT, b BOOLEAN); \
        INSERT INTO f (id, u) VALUES (1, 1e300), (2, 1e16), (3, 1e-5), (4, 0.1 + 0.7), \
          (5, 10000000000000000), (6, -0.0), (7, 2.5), (8, '1e16'), (9, 12.5), (10, NULL); \
        UPDATE f SET d = u, b = u; \
        CREATE VIEW reals(id, t) AS SELECT id, t FROM f WHERE 0 UNION ALL SELECT id, u FROM f;",
        "",
    );
    let mut s = fx.session(SessionOptions::default()).await;
    let e = Engine::Sqlite;
    let all = "SELECT * FROM f";
    // A date column keeps a whole number as an integer and the text '1e16' as one too.
    finds(
        &mut s,
        e,
        "sqlite",
        &[
            (all, "u", "1e300", &["1"]),
            (all, "u", "1e16", &["2", "8"]),
            (all, "u", "1e-5", &["3"]),
            (all, "u", "0.7999999999999999", &["4"]),
            (all, "u", "2.5", &["7", "9"]),
            (all, "d", "1e300", &["1"]),
            (all, "d", "1e-5", &["3"]),
            (all, "d", "0.7999999999999999", &["4"]),
            (all, "d", "2.5", &["7", "9"]),
            (all, "b", "1e300", &["1"]),
            (
                "SELECT id, t FROM f WHERE id < 0 UNION ALL SELECT id, u FROM f",
                "t",
                "1e16",
                &["2", "8"],
            ),
            (
                "SELECT id, d FROM f WHERE id < 0 UNION ALL SELECT id, u FROM f",
                "d",
                "1e16",
                &["2", "8"],
            ),
        ],
    )
    .await;
    differ(
        &mut s,
        e,
        "sqlite",
        &[
            // A part of the number, and a zero with a sign, are only found as SQLite writes them.
            (all, "u", "e16", &["8"], &["2", "8"]),
            (all, "u", "-0.0", &[], &["6"]),
            // A date column compares the text SQLite makes of a number.
            (all, "d", "=1e300", &[], &["1"]),
            (all, "d", "=10000000000000000.0", &[], &["2", "5", "8"]),
        ],
    )
    .await;
}

#[tokio::test]
async fn a_sqlite_text_or_date_column_compares_a_number_as_its_text() {
    let fx = sqlite_fixture(
        "CREATE TABLE a (id INTEGER, t TEXT, nc TEXT COLLATE NOCASE, rt TEXT COLLATE RTRIM, \
          d DATE, ts DATETIME, tm TIME); \
        INSERT INTO a VALUES \
          (1, 'ab', 'AB', 'ab ', '2026-01-01', '2026-01-02 03:02:00', '09:00'), \
          (2, '5', '5', '5', '2026-01-03', '2026-01-02T03:04:00', '10:00'), \
          (3, NULL, NULL, NULL, NULL, NULL, NULL); \
        CREATE TABLE n (id INTEGER, v); INSERT INTO n VALUES (11, 5), (12, 7), (13, 2.5);",
        "",
    );
    let mut s = fx.session(SessionOptions::default()).await;
    let e = Engine::Sqlite;
    let mixed = "SELECT * FROM a UNION ALL SELECT id, v, v, v, v, v, v FROM n";
    finds(
        &mut s,
        e,
        "sqlite",
        &[
            (mixed, "t", "=5", &["11", "2"]),
            (mixed, "t", "!=5", &["1", "12", "13"]),
            (mixed, "t", ">0", &["1", "11", "12", "13", "2"]),
            (mixed, "t", "=2.5", &["13"]),
            (mixed, "nc", "=5", &["11", "2"]),
            (mixed, "nc", "!=5", &["1", "12", "13"]),
            (mixed, "rt", "=5", &["11", "2"]),
            (mixed, "d", "=5", &["11"]),
            (mixed, "d", "!=5", &["1", "12", "13", "2"]),
            (mixed, "d", "<2026-01-02", &["1", "11", "12", "13"]),
            (mixed, "ts", ">2026-01-02 03:03", &["2"]),
            (mixed, "tm", "=5", &["11"]),
        ],
    )
    .await;
    differ(
        &mut s,
        e,
        "sqlite",
        &[
            (mixed, "nc", "=ab", &["1"], &[]),
            (
                mixed,
                "t",
                ">10",
                &["1", "11", "12", "13", "2"],
                &["1", "2"],
            ),
            (mixed, "d", "=5.0", &[], &["11"]),
            (mixed, "rt", "=ab", &["1"], &[]),
        ],
    )
    .await;
}
