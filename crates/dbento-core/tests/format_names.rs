//! The formatter keeps a name as it is written: the engines themselves say what a text calls its
//! tables, columns and headings before and after.

use crate::support::{Cell, my_fixtures, run, text};
use dbento_core::Engine::{self, Duckdb, Libsql, Mysql, Sqlite};
use dbento_core::{FormatOptions, KeywordCase, Limits, Session, SessionOptions, format_sql};

const CASES: [KeywordCase; 2] = [KeywordCase::Upper, KeywordCase::Lower];

fn fmt(engine: Engine, sql: &str, case: KeywordCase) -> String {
    format_sql(
        engine,
        sql,
        &FormatOptions::default().with_keyword_case(case),
    )
}

/// Every word the formatter can recase, each written with a capital so that either case shows.
const WORDS: &str = "After All Alter And Any As Asc Before Begin Between By Case Commit Conflict \
    Constraint Create Cross Current Default Delete Desc Distinct Do Drop Each Else End Escape \
    Except Execute Exists Explain False Fetch Filter First Following For Foreign From Full \
    Function Group Having If Ilike In Index Inner Insert Intersect Interval Into Is Join Key \
    Language Last Lateral Left Like Limit Locked Natural Next Not Nothing Nowait Null Nulls Offset \
    On Only Or Order Outer Over Partition Preceding Primary Recursive References Replace Returning \
    Returns Right Rollback Row Rows Select Set Skip Some Table Then Trigger True Unbounded Union \
    Unique Update Using Values View When Where Window With Within";

/// Places a name can stand in, `@` for the name.
const PLACES: &[&str] = &[
    "create table @ (a int)",
    "create table t (@ int)",
    "create table t (a int, @ text)",
    "create table t (a int, @ text, b int)",
    "create table t (@ decimal(3))",
    "create table t (a int, primary key (a))",
    "create table t (@ int primary key, b int)",
    "create table t (@ int not null, b int)",
    "create table t (@ int default 1)",
    "create table t as select 1 as @",
    "create table t as select 1 as a, 2 as @",
    "create table t as select 1 @",
    "create table t as with @ as (select 1 as a) select * from @",
    "create view @ as select 1 as a",
    "create view v as select 1 as @",
    "create view v (@) as select 1",
    "create view v (a, @) as select 1, 2",
    "create index @ on base (a)",
    "alter table base add column @ int",
    "alter table base rename to @",
    "alter table base rename column a to @",
    "select 1 as @",
    "select 1 as @, 2 as b",
    "select 1 as a, 2 as @ from base",
    "select 1 @",
    "select 1 @, 2 as b",
    "select 1 as a, 2 @ from base",
    "select 'x' @",
    "select a @ from base",
    "select a @, a as b from base",
    "select count(*) @ from base",
    "select count(*) as @ from base",
    "select (1) @",
    "select null @",
    "select case when 1 = 1 then 2 end @",
    "select case when 1 = 1 then 2 end as @",
    "select 1 as a, 1 + 1 @ from base where a = 1",
    "select 1 @ union select 2",
    "select 1 @ union all select 2",
    "select 1 @ except select 2",
    "select 1 @ limit 1",
    "select 1 as @ limit 1",
    "select 1 @ order by 1",
    "select a @ from base group by a",
    "select a as @ from base order by a desc limit 1 offset 0",
    "select @ from (select 1 as @) x",
    "select @, b from (select 1 as @, 2 as b) x",
    "select b, @ from (select 1 as @, 2 as b) x",
    "select x.@ from (select 1 as @) x",
    "select @.a from (select 1 as a) @",
    "select @.* from (select 1 as a) as @",
    "select 1 as a from base @ join base b on 1 = 1",
    "select 1 as a from base as @ left join base b on 1 = 1",
    "select 1 as a from base @ cross join base b",
    "select * from base natural join (select 1 as a, 2 as @) x",
    "with @ as (select 1 as a) select * from @",
    "with @ (a) as (select 1) select a from @",
    "with r (@) as (select 1) select * from r",
    "with r (a, @) as (select 1, 2) select * from r",
    "with r as (select 1 @) select * from r",
    "select sum(a) over (partition by a order by a) @ from base",
    "select sum(a) over (order by a desc) as @ from base",
    "select sum(a) over @ as s from base window @ as (order by a)",
    "select 1 as a from base where a in (select @ from (select 1 as @) x)",
    "select 'a' like 'b' @",
    "select 1 between 0 and 2 @",
    "select 1 is null @",
];

/// Each place with each word that `names` answers for, checked against the same after formatting.
/// Returns how many texts the engine took.
fn every_word_in_every_place(
    engine: Engine,
    places: &[&str],
    mut names: impl FnMut(&str) -> Option<Vec<String>>,
) -> usize {
    let mut taken = 0;
    let mut renamed = Vec::new();
    for place in places {
        for word in WORDS.split_whitespace() {
            let sql = place.replace('@', word);
            // The schema shows a default as its text, and NULL is the value in any case.
            if word == "Null" && place.contains("default @") {
                continue;
            }
            let Some(before) = names(&sql) else { continue };
            taken += 1;
            for case in CASES {
                let out = fmt(engine, &sql, case);
                let after = names(&out);
                if after.as_ref() != Some(&before) {
                    renamed.push(format!("{sql}\n{out}\n{before:?} {after:?}"));
                }
            }
        }
    }
    assert!(
        renamed.is_empty(),
        "{}\n\n{}",
        renamed.len(),
        renamed[..renamed.len().min(40)].join("\n\n")
    );
    taken
}

/// What SQLite calls the tables, columns, defaults and headings of `sql`, and the rows it gives;
/// None when it refuses the text. Every change is undone.
fn sqlite_names(db: &rusqlite::Connection, sql: &str) -> Option<Vec<String>> {
    db.execute_batch("begin").unwrap();
    let read = |sql: &str| -> rusqlite::Result<Vec<String>> {
        let mut statement = db.prepare(sql)?;
        let mut out: Vec<String> = statement.column_names().map(str::to_owned).collect();
        let width = out.len();
        let mut rows = statement.query([])?;
        while let Some(row) = rows.next()? {
            for i in 0..width {
                out.push(format!("{:?}", row.get_ref(i)?));
            }
        }
        Ok(out)
    };
    let got = read(sql).ok().map(|mut out| {
        out.extend(
            read(
                "select m.type, m.name, m.tbl_name, c.name, c.type, c.dflt_value \
                 from sqlite_schema m left join pragma_table_info(m.name) c order by m.name, c.cid",
            )
            .unwrap(),
        );
        out
    });
    db.execute_batch("rollback").unwrap();
    got
}

#[test]
fn sqlite_finds_every_name_as_it_was_written() {
    let db = rusqlite::Connection::open_in_memory().unwrap();
    db.execute_batch("create table base (a int); insert into base values (1)")
        .unwrap();
    let more = [
        "create table t (@)",
        "create table t (a, @)",
        "create table t (a int default @)",
        "create table t (a int, b @)",
        "create table t (a int, b text default @, c int)",
        "create table t (a int, @ text as (a))",
        "create table t (a int, @ decimal(3) as (a), b int)",
        "create table t (a int, constraint @ check (a > 1))",
        "create trigger @ after insert on base begin select 1; end",
        "create trigger t after insert on base begin update base set a = 1 where a = 2; end",
        "create trigger @ before update of a on base for each row when new.a > 1 begin delete from base; end",
        "create virtual table t using fts5(title, @)",
        "create virtual table @ using fts5(title)",
        "insert into base (a) values (1) returning a as @",
        "insert into base (a) values (2) returning a @",
        "insert into base as @ (a) values (1) returning a",
        "update base as @ set a = 1 returning a",
        "delete from base as @ where a = 1 returning a as b",
        "select 1 as a from base @ where 1",
        "select a from base @",
        "select a from base @, base b",
        "select 1 as a from base b, base @ order by 1",
        "select a @ from base order by a desc",
        "select 1 as a from (base @)",
        "select 1 as a from base b join base @ on b.a = 1 left join base c on 1",
        "select a collate nocase @ from base",
    ];
    let places: Vec<&str> = PLACES.iter().chain(&more).copied().collect();
    let taken = every_word_in_every_place(Sqlite, &places, |sql| sqlite_names(&db, sql));
    assert!(taken > 4000, "{taken}");
}

#[cfg(feature = "duckdb")]
#[test]
fn duckdb_finds_every_name_as_it_was_written() {
    let db = duckdb::Connection::open_in_memory().unwrap();
    db.execute_batch("create table base (a int); insert into base values (1)")
        .unwrap();
    let read = |sql: &str| -> duckdb::Result<Vec<String>> {
        let mut statement = db.prepare(sql)?;
        let mut rows = statement.query([])?;
        let names = rows.as_ref().map(|s| s.column_names()).unwrap_or_default();
        let width = names.len();
        let mut out = names;
        while let Some(row) = rows.next()? {
            for i in 0..width {
                out.push(format!("{:?}", row.get_ref(i)?));
            }
        }
        Ok(out)
    };
    let names = |sql: &str| {
        db.execute_batch("begin").unwrap();
        let got = read(sql).ok().map(|mut out| {
            for catalog in [
                "select table_name, column_name, data_type, column_default from duckdb_columns() \
                 where not internal order by all",
                "select view_name from duckdb_views() where not internal order by all",
                "select index_name from duckdb_indexes() order by all",
            ] {
                out.extend(read(catalog).unwrap());
            }
            out
        });
        db.execute_batch("rollback").unwrap();
        got
    };
    let more = [
        "select {@: 1}::varchar as s",
        "select {a: 1, @: 2}::varchar as s",
        "select struct_pack(@ := 1)::varchar as s",
        "select @: 1",
        "select 1 as a, @: 2",
        "select 1 as a from @: base",
        "create table t (s struct(@ int))",
        "create table t (s struct(a int, @ text))",
        "create macro @(a) as a + 1",
        "create macro m(@) as 1",
        "create type @ as enum ('a')",
        "from (select 1 as @)",
        "from base @ select a",
        "from base select a as @",
        "from base select a @",
        "from range(2) @(b) select b",
        "select b as c from range(2) @(b)",
        "select * from range(2) r(@)",
        "select 1 as a from base @, base b",
        "select 1 as a from base b asof join base @ on b.a >= 1",
        "select a::int @ from base",
        "select a::int as @ from base",
        "select * exclude (a) from (select 1 as a, 2 as @) x",
        "select * rename (a as @) from base",
        "select * replace (1 as a) from (select 2 as a, 1 as @) x",
        "select interval '1 day' as @",
        "select list_transform([1], lambda @: 2) as s",
        "insert into base values (1) returning a as @",
        "insert into base values (1) returning a @",
        "insert into base as @ values (1) returning a",
        "update base as @ set a = 1",
        "create schema @",
        "select [x for x in [1, 2] if x > 1]::varchar as @",
        "select [@ for @ in [1, 2] if @ > 1]::varchar as s",
        "select [x for x, @ in [1, 2] if @ > 1]::varchar as s",
        "select [if(@ > 1, 1, 0) for @ in [1, 2]]::varchar as s",
        "create sequence @",
    ];
    let places: Vec<&str> = PLACES.iter().chain(&more).copied().collect();
    let taken = every_word_in_every_place(Duckdb, &places, names);
    assert!(taken > 4000, "{taken}");
}

/// The headings and the rows of the last statement of `sql`; None on an error.
async fn answer(s: &mut Session, sql: &str) -> Option<Vec<String>> {
    let ran = run(s, sql, Limits::default()).await.pop()?.ok()?;
    let names = ran.columns.iter().map(|(name, _)| name.clone());
    let rows = ran
        .rows
        .into_iter()
        .flatten()
        .map(|c: Cell| format!("{c:?}"));
    Some(names.chain(rows).collect())
}

#[tokio::test]
async fn mysql_and_mariadb_find_every_name_as_it_was_written() {
    let more = [
        "create temporary table t (@ int); select * from t",
        "create temporary table t (a int, @ text); select * from t",
        "create temporary table @ (a int); select a from `@`",
        "select 1 as a, 2 @ limit 1",
        "select count(*) @ lock in share mode",
        "select count(*) @ except select 2",
        "select 1 @, 'x' escape",
        "select 1 as a from base @ where 1 = 1",
        "select a from base @",
        "select a from base @, base b where b.a = `@`.a and 1 = 2",
        "select 1 as a from base b join base @ on b.a = `@`.a",
        "select 1 as a from base b, base @ limit 1",
        "select `@`.a from base @ order by 1 limit 5",
        "select `@`.a from base @ use index (i)",
        "select `@`.a from base @ straight_join base b",
        "select `@`.a from base @ lock in share mode",
        "create temporary table t (a int); insert into t select `@`.a from base @ use index (i); select * from t",
        "create temporary table t (a int); insert into t select `@`.a from base @ force index (i); select * from t",
        "create temporary table t (a int); insert into t select `@`.a from base @ ignore index (i); select * from t",
        "create temporary table t (a int); insert into t select `@`.a from base @ straight_join base b; select * from t",
        "create temporary table t (a int); insert into t select `@`.a from base @ lock in share mode; select * from t",
    ];
    for (label, fx) in my_fixtures("").await {
        fx.exec("create table base (a int, key i (a))").await;
        fx.exec("insert into base values (1)").await;
        let mut s = fx.session(SessionOptions::default()).await;
        let mut taken = 0;
        let queries = PLACES
            .iter()
            .filter(|p| !p.starts_with("create") && !p.starts_with("alter"));
        for place in queries.chain(&more) {
            for word in WORDS.split_whitespace() {
                let sql = place.replace('@', word);
                let clean = format!("drop temporary table if exists t, `{word}`");
                answer(&mut s, &clean).await;
                let Some(before) = answer(&mut s, &sql).await else {
                    continue;
                };
                taken += 1;
                // `(1)@` and such are headings of their own text, which the layout may space.
                for case in CASES {
                    let out = fmt(Mysql, &sql, case);
                    answer(&mut s, &clean).await;
                    let after = answer(&mut s, &out).await;
                    assert_eq!(after.as_ref(), Some(&before), "{label}: {sql}\n{out}");
                }
            }
        }
        assert!(taken > 1500, "{label}: {taken}");
    }
}

/// A word recased where nothing around it says what it is has to be reserved on every server.
#[tokio::test]
async fn mysql_and_mariadb_reserve_every_word_that_is_recased_anywhere() {
    let reserved: Vec<&str> = WORDS
        .split_whitespace()
        .filter(|word| {
            fmt(Mysql, &format!("f(1, {word}, 2)"), KeywordCase::Upper)
                .contains(&word.to_uppercase())
        })
        .collect();
    assert!(reserved.len() > 50, "{reserved:?}");
    for (label, fx) in my_fixtures("").await {
        let mut s = fx.session(SessionOptions::default()).await;
        for word in &reserved {
            for place in [
                "create temporary table @ (a int)",
                "create temporary table t (@ int)",
                "select 1 as @",
                "select 1 from (select 1) @",
            ] {
                let sql = place.replace('@', word);
                assert_eq!(answer(&mut s, &sql).await, None, "{label}: {sql}");
            }
        }
        // MariaDB's view of the same name lists words and not which are reserved.
        let listed = "select word from information_schema.keywords where reserved = 1";
        if let Some(Ok(ran)) = run(&mut s, listed, Limits::default()).await.pop() {
            for word in &reserved {
                let upper = text(&word.to_uppercase());
                assert!(ran.rows.contains(&vec![upper]), "{label}: {word}");
            }
        } else {
            assert!(
                label.contains("maria"),
                "{label} has no list of its keywords"
            );
        }
    }
}

#[test]
fn a_few_places_a_name_can_hide_in() {
    let table = [
        (
            Sqlite,
            "create table t (id int, language text, desc text)",
            "CREATE TABLE t (id int, language text, desc text)",
        ),
        (
            Sqlite,
            "create table offset (a int)",
            "CREATE TABLE offset (a int)",
        ),
        (Sqlite, "select 1 language", "SELECT 1 language"),
        (Sqlite, "select 1 as true", "SELECT 1 AS true"),
        (Libsql, "select 1 as true", "SELECT 1 AS true"),
        (Duckdb, "select {language: 1}", "SELECT {language: 1}"),
        (
            Duckdb,
            "select 1 as order, 2 as group, 3 as table",
            "SELECT 1 AS order,\n       2 AS group,\n       3 AS table",
        ),
        (
            Duckdb,
            "create table t as from u select a as from",
            "CREATE TABLE t AS FROM u SELECT a AS from",
        ),
        (
            Mysql,
            "select 1 offset, 'x' escape",
            "SELECT 1\noffset, 'x' escape",
        ),
    ];
    for (engine, sql, want) in table {
        assert_eq!(fmt(engine, sql, KeywordCase::Upper), want, "{engine:?}");
    }
}

/// MySQL has no RETURNING, so there it is an alias, whatever goes on with the query behind it.
#[test]
fn a_mysql_alias_named_returning_is_kept_before_any_word() {
    for rest in [
        "use index (i)",
        "force index (i)",
        "ignore index (i)",
        "straight_join y",
        "lock in share mode",
        "qualify a > 1",
        "window w as (order by a)",
    ] {
        for head in [
            "insert into t select returning.a from x",
            "insert into t select a",
            "delete returning from x",
        ] {
            let sql = format!("{head} returning {rest}");
            let out = fmt(Mysql, &sql, KeywordCase::Upper);
            assert_ne!(out, sql, "nothing was formatted");
            assert!(!out.contains("RETURNING"), "{out}");
        }
    }
}

/// INSERT may leave out INTO, so the word can be the table, with the rows right behind it.
#[tokio::test]
async fn a_mysql_table_named_returning_is_kept_before_its_rows() {
    for (label, fx) in my_fixtures("").await {
        let mut s = fx.session(SessionOptions::default()).await;
        let create = "create table returning (a int)";
        if answer(&mut s, create).await.is_none() {
            assert!(label.contains("maria"), "{label} refuses the name");
            continue;
        }
        for sql in [
            "insert ignore returning value (1)",
            "insert ignore returning value(1), (2)",
            "insert low_priority returning value (1)",
            "insert high_priority returning value ()",
            "replace low_priority returning value (1)",
            "insert ignore returning values (1)",
            "insert ignore returning set a = 1",
            "insert ignore returning (a) value (1)",
        ] {
            assert!(answer(&mut s, sql).await.is_some(), "{label}: {sql}");
            for case in CASES {
                let out = fmt(Mysql, sql, case);
                assert!(answer(&mut s, &out).await.is_some(), "{label}: {out}");
            }
        }
    }
}

/// Ordinary statements with every keyword of the house style in capitals and nothing else.
const ORDINARY: &[&str] = &[
    "SELECT a, b FROM t WHERE a = 1 AND b IS NOT NULL OR a IN (1, 2) ORDER BY a DESC, b ASC LIMIT 10 OFFSET 5",
    "SELECT DISTINCT a FROM t WHERE NOT a LIKE 'x%' AND a NOT LIKE 'y' AND b BETWEEN 1 AND 2",
    "SELECT a, count(*) AS n FROM t GROUP BY a HAVING count(*) > 1 ORDER BY n DESC",
    "SELECT t.a, u.b FROM t LEFT JOIN u ON u.id = t.id INNER JOIN v ON v.id = u.id AND v.a = 1 RIGHT JOIN w ON w.id = v.id",
    "SELECT * FROM t LEFT OUTER JOIN u USING (id) CROSS JOIN v NATURAL JOIN w",
    "SELECT * FROM t AS x JOIN (SELECT a FROM u) AS y ON x.a = y.a WHERE x.b IS NULL",
    "SELECT CASE WHEN a = 1 THEN 'x' WHEN a = 2 THEN 'y' ELSE NULL END AS b FROM t",
    "SELECT CASE a WHEN 1 THEN CASE WHEN b THEN 2 END END FROM t ORDER BY CASE WHEN a THEN 1 ELSE 2 END DESC",
    "SELECT a FROM t UNION SELECT a FROM u UNION ALL SELECT a FROM v",
    "SELECT a FROM t WHERE EXISTS (SELECT 1 FROM u WHERE u.id = t.id) AND NOT EXISTS (SELECT 1 FROM v)",
    "WITH x AS (SELECT 1 AS a), y AS (SELECT 2 AS a) SELECT * FROM x UNION ALL SELECT * FROM y",
    "WITH RECURSIVE r (n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM r WHERE n < 5) SELECT n FROM r",
    "INSERT INTO t (a, b) VALUES (1, 'x'), (2, NULL)",
    "INSERT INTO t (a) SELECT a FROM u WHERE a > 1",
    "UPDATE t SET a = 1, b = NULL WHERE id = 3",
    "DELETE FROM t WHERE a = 1 OR b = 2",
    "CREATE TABLE t (id int PRIMARY KEY, a text NOT NULL DEFAULT 'x', b int UNIQUE, FOREIGN KEY (b) REFERENCES u (id))",
    "CREATE TABLE IF NOT EXISTS t (a int, b int, CONSTRAINT c UNIQUE (a, b), check (a > 1 AND b IS NOT NULL))",
    "CREATE TABLE t AS SELECT a, b FROM u WHERE a > 1",
    "CREATE VIEW v AS SELECT a FROM t WHERE a > 1",
    "CREATE VIEW v AS WITH x AS (SELECT 1 AS a) SELECT * FROM x",
    "CREATE UNIQUE INDEX i ON t (a, b)",
    "DROP TABLE IF EXISTS t",
    "DROP VIEW v",
    "ALTER TABLE t DROP column a",
    "ALTER TABLE t add column a int NOT NULL DEFAULT 1",
    "SELECT sum(a) OVER (PARTITION BY b ORDER BY c DESC ROWS BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW) AS s FROM t",
    "SELECT row_number() OVER (ORDER BY a) AS n, sum(a) OVER (ORDER BY a ROWS BETWEEN 1 PRECEDING AND 1 FOLLOWING) FROM t",
    "SELECT rank() OVER w, sum(a) OVER (w) FROM t WHERE a > 1 WINDOW w AS (PARTITION BY a ORDER BY b)",
    "BEGIN; UPDATE t SET a = 1; COMMIT; BEGIN; DELETE FROM t; ROLLBACK",
    "EXPLAIN SELECT a FROM t",
];

const ORDINARY_SQLITE: &[&str] = &[
    "SELECT a FROM t WHERE a LIKE 'x!%' ESCAPE '!' ORDER BY a collate nocase DESC NULLS LAST, b ASC NULLS FIRST",
    "SELECT count(*) FILTER (WHERE a > 1) AS n, sum(a) FILTER (WHERE b) OVER (ORDER BY c) FROM t FULL OUTER JOIN u ON t.a = u.a",
    "INSERT INTO t (a) VALUES (1) ON CONFLICT (a) DO UPDATE SET a = excluded.a WHERE a > 1 RETURNING a",
    "INSERT INTO t SELECT * FROM u WHERE true ON CONFLICT DO NOTHING",
    "INSERT OR REPLACE INTO t (a) VALUES (1); REPLACE INTO t (a) VALUES (1); INSERT INTO t DEFAULT VALUES",
    "CREATE TABLE t (a integer PRIMARY KEY DESC, b int REFERENCES u (id) ON DELETE cascade ON UPDATE SET NULL, UNIQUE (a DESC, b) ON CONFLICT REPLACE)",
    "CREATE INDEX i ON t (a DESC, b ASC) WHERE a LIKE 'x%' AND a IS NOT NULL",
    "CREATE TRIGGER tr AFTER UPDATE of a, b ON t FOR EACH ROW WHEN new.a LIKE 'x' BEGIN UPDATE u SET n = CASE WHEN 1 THEN 2 END; DELETE FROM v; END; SELECT 1",
    "CREATE temp VIEW v AS SELECT 1; DROP TRIGGER IF EXISTS tr; DROP INDEX i",
    "EXPLAIN query plan SELECT a FROM t WHERE a IS DISTINCT FROM b",
    "SELECT a FROM t EXCEPT SELECT a FROM u INTERSECT SELECT a FROM v",
];

const ORDINARY_DUCKDB: &[&str] = &[
    "SELECT a FROM t WHERE a ILIKE 'x%' AND NOT b OR a IS NOT DISTINCT FROM TRUE ORDER BY ALL",
    "SELECT * FROM t semi JOIN u ON t.a = u.a LEFT JOIN v ON v.a IS NULL FULL JOIN w USING (a) ORDER BY a DESC NULLS LAST",
    "FROM t SELECT a, NULL::int WHERE a = FALSE",
    "INSERT INTO t VALUES (1, DEFAULT) ON CONFLICT DO NOTHING; INSERT INTO t BY name SELECT 1 AS a",
    "INSERT INTO t SELECT * FROM u ON CONFLICT (a) DO UPDATE SET a = 1 RETURNING a",
    "CREATE OR REPLACE TABLE t AS FROM u; CREATE OR REPLACE VIEW v AS VALUES (1); CREATE INDEX i ON t (a)",
    "SELECT now() - INTERVAL '7 days' AS a, INTERVAL 1 day AS b, count(*) FILTER (WHERE a > 1) OVER (PARTITION BY b) FROM (VALUES (1), (2)) x",
    "SELECT * FROM t, LATERAL (SELECT a FROM u) x WHERE a = ANY (SELECT 1)",
    "DROP INDEX i; ALTER TABLE t ALTER column a SET DEFAULT 1; SET x = 1",
    "WITH x AS (SELECT 1) INSERT INTO t SELECT * FROM x",
    "UPDATE t AS x SET a = 1 FROM u WHERE x.a = u.a",
    "SELECT [x FOR x IN l IF x > 1] AS b, [y FOR y IN [z FOR z IN l IF z > 1] IF y > 1] AS c FROM t",
];

const ORDINARY_MYSQL: &[&str] = &[
    "SELECT a FROM t WHERE a LIKE 'x!%' ESCAPE '!' FOR UPDATE SKIP LOCKED",
    "SELECT a FROM t EXCEPT SELECT a FROM u INTERSECT SELECT a FROM v LIMIT ? OFFSET ?",
    "SELECT a FROM t WHERE a = ANY (SELECT 1) FOR UPDATE NOWAIT",
    "INSERT INTO t (a) VALUES (1) ON duplicate KEY UPDATE a = 2; REPLACE INTO t (a) VALUES (1)",
    "INSERT INTO t (a) VALUES (1) RETURNING a",
    "CREATE OR REPLACE VIEW v AS SELECT 1; DROP VIEW IF EXISTS v",
    "CREATE FUNCTION f(a int) RETURNS int return a + 1",
    "CREATE procedure p() BEGIN SELECT 1; IF a THEN SELECT 2; END IF; END; SELECT 1",
    "CREATE procedure p() begin label: loop SELECT 1; end loop; end; SELECT 1",
    "CREATE TRIGGER tr BEFORE INSERT ON t FOR EACH ROW BEGIN SET new.a = 1; END",
    "SELECT * FROM t, LATERAL (SELECT a FROM u) x; DO 1",
    "DELETE FROM t WHERE a = 1 RETURNING a; INSERT INTO t (a) VALUES (1) ON duplicate KEY UPDATE a = 2 RETURNING a",
    "CREATE event e ON schedule every 1 day do BEGIN SELECT 1; END; SELECT 1",
];

/// Laid out from all lower case, an ordinary statement has every keyword in capitals again, and
/// from capitals it comes out all lower case.
#[test]
fn an_ordinary_statement_has_all_its_keywords_in_one_case() {
    let flat = |sql: &str| sql.split_whitespace().collect::<String>();
    // MySQL has no full join and Postgres and SQL Server have rules of their own.
    let mut wrong = Vec::new();
    for (engine, own) in [
        (Sqlite, ORDINARY_SQLITE),
        (Libsql, ORDINARY_SQLITE),
        (Duckdb, ORDINARY_DUCKDB),
        (Mysql, ORDINARY_MYSQL),
    ] {
        for sql in ORDINARY.iter().chain(own) {
            let sql = (*sql).to_owned();
            let lower = sql.to_ascii_lowercase();
            for (input, case, want) in [
                (&lower, KeywordCase::Upper, &sql),
                (&sql, KeywordCase::Lower, &lower),
            ] {
                let out = fmt(engine, input, case);
                if flat(&out) != flat(want) {
                    wrong.push(format!("{engine:?}\n{want}\n{out}"));
                }
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n\n"));
}
