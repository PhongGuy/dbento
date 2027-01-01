//! A wrapped query that repeats the order gives the kept rows in the order of the original.
use super::*;

/// Asserts that each wrap repeats the order and gives the rows that have a first cell in the order
/// the query gave them. Each case orders by something unique, so there is one right order.
async fn keeps_order(s: &mut Session, engine: Engine, label: &str, cases: &[&str]) {
    for sql in cases {
        let w = whole(s, sql).await;
        let want: Vec<_> = w
            .rows
            .iter()
            .filter(|r| r[0].cell != Cell::Null)
            .cloned()
            .collect();
        assert!(want.len() > 1, "{label}: {sql} has no order to lose");
        let text = wrapped_text(engine, sql, &w, 0, "!null");
        assert!(text.contains("\nORDER BY q."), "{label}: {text}");
        let got = typed_rows(s, &text, None).await;
        assert!(got == want, "{label}: {text}\n{got:?}\n{want:?}");
    }
}

/// Asserts that a query in parentheses after a WITH list keeps its rows, and that the wrap says its
/// order may be lost.
async fn mentions_order_after_with(s: &mut Session, engine: Engine, label: &str) {
    let sql = "WITH x AS (SELECT 1 AS one) (SELECT id, name FROM o ORDER BY id DESC)";
    let w = whole(s, sql).await;
    let text = wrapped_text(engine, sql, &w, 0, ">2");
    assert!(
        text.contains("-- The query's own ORDER BY may not hold here;")
            && !text.contains("\nORDER BY"),
        "{label}: {text}"
    );
    let got = cells(typed_rows(s, &text, None).await);
    assert_eq!(got, field(engine, &w, 0, ">2"), "{label}: {text}");
}

/// Names that differ by case, accent and a space, in no order, and a column per kind that sorts
/// by more than its text.
const ROWS: &str = "INSERT INTO o VALUES (4, 'b', 40, 'low'), (2, 'C', NULL, 'high'), (9, 'a', 5, 'mid'), \
      (1, 'A b', 100, 'low'), (7, 'Ab', -3, 'high'), (3, 'é', 7, 'mid'), (8, 'f', 8, 'low'); \
    INSERT INTO p VALUES (9, 1), (3, 2), (4, 3), (20, 4);";

/// What each of the three engines takes as written here.
const COMMON: [&str; 17] = [
    "SELECT id, name FROM o ORDER BY name",
    "SELECT id, name FROM o ORDER BY name DESC",
    "SELECT name, id FROM o ORDER BY 2",
    "SELECT name, id FROM o ORDER BY 2 DESC",
    "SELECT id, name, n FROM o ORDER BY n",
    "SELECT id, n FROM o ORDER BY n DESC",
    "SELECT id, rank_of FROM o ORDER BY rank_of DESC, id",
    "SELECT id, name FROM o ORDER BY id LIMIT 3",
    "SELECT id, name FROM o ORDER BY id DESC LIMIT 3 OFFSET 2",
    // The alias hides the column of the table.
    "SELECT -id AS id, name FROM o ORDER BY id",
    "SELECT n AS id, id AS n FROM o ORDER BY id, n",
    "SELECT o.id, p.g FROM o JOIN p USING (id) ORDER BY id DESC",
    "SELECT id, p.g FROM p LEFT JOIN o USING (id) ORDER BY id DESC",
    "SELECT o.id, p.g FROM p LEFT JOIN o USING (id) ORDER BY id, g",
    "SELECT id, name FROM o UNION SELECT g, 'B' FROM p ORDER BY name, id",
    "SELECT id FROM o UNION ALL SELECT id + 100 FROM p ORDER BY 1 DESC",
    "SELECT rank_of, count(*) AS c FROM o GROUP BY rank_of ORDER BY rank_of",
];

#[tokio::test]
async fn postgres_keeps_the_order_it_repeats() {
    let fx = pg_fixture("").await;
    let setup = format!(
        "CREATE TYPE rank_t AS ENUM ('mid', 'low', 'high'); \
         CREATE TABLE o (id int PRIMARY KEY, name text, n int, rank_of rank_t); \
         CREATE TABLE p (id int, g int); {ROWS}"
    );
    fx.db.admin().await.batch_execute(&setup).await.unwrap();
    let mut s = fx.session(SessionOptions::default()).await;
    keeps_order(&mut s, Engine::Postgres, "pg", &COMMON).await;
    let own = [
        "SELECT id, n FROM o ORDER BY n NULLS FIRST",
        "SELECT id, n FROM o ORDER BY n DESC NULLS LAST",
        "SELECT id, n FROM o ORDER BY 2 ASC NULLS FIRST LIMIT 4",
        "SELECT id, name AS \"Name\" FROM o ORDER BY \"Name\" DESC",
        "SELECT id, name COLLATE \"C\" AS name FROM o ORDER BY name",
        "SELECT o.id, p.g FROM p FULL JOIN o USING (id) ORDER BY id DESC, g",
        "SELECT DISTINCT ON (rank_of) rank_of, id FROM o ORDER BY rank_of, id DESC",
        "VALUES (3, 'x'), (1, 'y'), (2, 'z') ORDER BY column1",
    ];
    keeps_order(&mut s, Engine::Postgres, "pg", &own).await;
    mentions_order_after_with(&mut s, Engine::Postgres, "pg").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn mysql_and_mariadb_keep_the_order_they_repeat() {
    for (label, fx) in my_fixtures("").await {
        let setup = format!(
            "CREATE TABLE o (id INT PRIMARY KEY, name VARCHAR(20) COLLATE utf8mb4_unicode_ci, n INT, \
               rank_of ENUM('mid', 'low', 'high')) ENGINE=InnoDB; \
             CREATE TABLE p (id INT, g INT) ENGINE=InnoDB; {ROWS}"
        );
        fx.exec(&setup).await;
        let mut s = fx.session(SessionOptions::default()).await;
        keeps_order(&mut s, Engine::Mysql, &label, &COMMON).await;
        let own = [
            "SELECT id, name AS `Na me` FROM o ORDER BY `na me` DESC",
            "SELECT id, name COLLATE utf8mb4_bin AS name FROM o ORDER BY name",
            "SELECT id, rank_of + 0 AS rank_of FROM o ORDER BY rank_of, id",
            "SELECT id, n / 7 AS n FROM o ORDER BY n DESC",
        ];
        keeps_order(&mut s, Engine::Mysql, &label, &own).await;
        mentions_order_after_with(&mut s, Engine::Mysql, &label).await;
    }
}
