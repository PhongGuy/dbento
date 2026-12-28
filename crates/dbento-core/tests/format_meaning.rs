//! The formatter never changes what a statement does: texts built so that our lexer and the
//! server could read them apart, and the same text run before and after on real servers.

use crate::support::{Cell, my_fixtures, pg_fixture, run, sqlite_fixture, text};
use dbento_core::Engine::{self, Duckdb, Libsql, Mysql, Postgres, Sqlite};
use dbento_core::{
    ExecuteError, FormatOptions, KeywordCase, Limits, Session, SessionOptions, format_sql,
    splits_token,
};

fn fmt(engine: Engine, sql: &str) -> String {
    format_sql(engine, sql, &FormatOptions::default())
}

#[test]
fn a_carriage_return_ends_a_comment_where_the_server_ends_it() {
    let table = [
        (
            Postgres,
            "select -- c\r 'x\n   from y' -- it's",
            "SELECT -- c\n       'x\n   from y' -- it's",
        ),
        (
            Postgres,
            "select a -- c\r, $$b   from c$$ from t -- $$",
            "SELECT a -- c\n       , $$b   from c$$\nFROM t -- $$",
        ),
        (
            Postgres,
            "select a -- c\r/* b   from c */ from t -- */",
            "SELECT a -- c\n       /* b   from c */\nFROM t -- */",
        ),
        // The comment runs to the line feed here, quote and all.
        (
            Sqlite,
            "select a -- c\r 'x   from y\nfrom t -- it's",
            "SELECT a -- c\r 'x   from y\nFROM t -- it's",
        ),
        (
            Mysql,
            "select a # c\r 'x   from y\nfrom t -- it's",
            "SELECT a # c\r 'x   from y\nFROM t -- it's",
        ),
    ];
    for (engine, sql, want) in table {
        assert_eq!(fmt(engine, sql), want, "{engine:?}");
        assert_eq!(fmt(engine, want), want, "{engine:?} idempotent");
    }
}

/// Each of these holds blanks or words that some server takes for part of a literal, a comment or
/// a name, where the layout takes them for code.
#[test]
fn text_that_could_be_read_another_way_comes_back_unchanged() {
    let table = [
        // With standard_conforming_strings off, `b   from c` is inside a literal.
        (Postgres, r"select 'a\'b   from c', 'd\'e'"),
        (Postgres, r"select 1;  select n'a\'b   from c', 'd\'e'"),
        // An escape string stays one in the piece after a newline.
        (Postgres, "select  e'a'\n'\\'  from x', ' b' -- '"),
        // A form of number that some versions refuse and others end before the dashes.
        (Postgres, "select  1e--a, b from t\n, 2"),
        // The server continues a string over a vertical tab; a space would not.
        (Postgres, "select  'a'\u{b}\n'b' from t"),
        // The parameter's name runs to the closing paren, and its case counts.
        (Sqlite, "select  $a(from) from t"),
        (Libsql, "select  :a::from  from t"),
        (Sqlite, "select  1 -- a\u{0}, b from t\n"),
        // The versioned comment is code, so its string runs past the first `*/`.
        (Mysql, "select  /*! 'a*/  from  ' */ from t"),
        (Mysql, "select  /*M! `a*/  from  ` */ from t"),
        // Its line comment hides the first `*/` on servers that run it.
        (Mysql, "select  /*! 1 -- */  from\n */ from t"),
        (Mysql, "select  /*!40101 1 # */  from\n */ from t"),
        // A server too old for it skips to the end of the outer comment.
        (Mysql, "select  1 /*!99999 + /* b */  from  */ from t"),
        // MariaDB's MSSQL mode quotes a name in brackets.
        (Mysql, "select  [a   from b] from t"),
        (Mysql, "select  1 /* a\u{0} */, b from t"),
        // New servers quote a routine's body in dollar signs, where a word's case counts.
        (
            Mysql,
            "create function f() returns int language javascript as $$ if (true) return 1; else return 2 $$",
        ),
        (Mysql, "select  $js$ a   from b $js$ from t"),
    ];
    for (engine, sql) in table {
        for case in [KeywordCase::Upper, KeywordCase::Preserve] {
            let o = FormatOptions::default().with_keyword_case(case);
            assert_eq!(format_sql(engine, sql, &o), sql, "{engine:?} {case:?}");
        }
    }
}

#[test]
fn text_that_reads_one_way_is_still_laid_out() {
    let table = [
        // One statement alone fails to parse either way with the setting off.
        (
            Postgres,
            r"select a from t where b like '%!_' escape '\' and c = 1",
            "SELECT a\nFROM t\nWHERE b LIKE '%!_' ESCAPE '\\'\n      AND c = 1",
        ),
        (
            Postgres,
            r"select 'a' like 'b' escape '\'; select 'c' like 'd' escape '\'",
            "SELECT 'a' LIKE 'b' ESCAPE '\\';\n\nSELECT 'c' LIKE 'd' ESCAPE '\\'",
        ),
        (
            Postgres,
            r"select 'C:\dir', e'it\'s', $$\'$$ from t",
            "SELECT 'C:\\dir',\n       e'it\\'s',\n       $$\\'$$\nFROM t",
        ),
        (
            Postgres,
            "select U&'d!0061' uescape '!', U&\"a  from\" from t",
            "SELECT U&'d!0061' uescape '!',\n       U&\"a  from\"\nFROM t",
        ),
        (
            Postgres,
            "select a+--c  from\n1, b*/*d  from*/2 from t",
            "SELECT a+--c  from\n       1,\n       b*/*d  from*/2\nFROM t",
        ),
        (
            Sqlite,
            r"select a from t where b like '%\_' escape '\' and c = $p",
            "SELECT a\nFROM t\nWHERE b LIKE '%\\_' ESCAPE '\\'\n      AND c = $p",
        ),
        (
            Mysql,
            "/*!50003 create*/ /*!50017 definer=`r`@`h`*/ view v as select 1; select a, b from t",
            "/*!50003 create*/ /*!50017 definer=`r`@`h`*/ view v AS SELECT 1;\nSELECT a,\n       b\nFROM t",
        ),
        // `1e` is a name here and the dashes open a comment.
        (
            Mysql,
            "select 1e-- a, b  from t\n, c from t",
            "SELECT 1e-- a, b  from t\n       , c\nFROM t",
        ),
    ];
    for (engine, sql, want) in table {
        let out = fmt(engine, sql);
        assert_eq!(out, want, "{engine:?}");
        assert_eq!(fmt(engine, &out), out, "{engine:?} idempotent");
    }
}

/// MySQL tells `offset` from `OFFSET` in the name of a table or an alias on most servers, and
/// these words are free to be names there.
#[test]
fn a_word_mysql_allows_as_a_name_is_recased_only_where_it_cannot_be_one() {
    // Each text with the words that have to survive as they are.
    let kept = [
        ("select * from offset", "\noffset"),
        ("select end.x from t end", "FROM t end"),
        ("select 1 from t as end join u after on 1 = 1", "u after ON"),
        ("select 1 from t as end join u after on 1 = 1", "t AS end"),
        ("select * from db.offset, begin where 1 = 1", "     begin\n"),
        ("select * from (select 1) over", ") over"),
        ("select * from $from", "FROM $from"),
        ("select * from 1$from", "FROM 1$from"),
        ("insert into commit (a) values (1)", "INTO commit ("),
        ("drop table language, view", "DROP TABLE language, view"),
        ("create table offset (a int)", "CREATE TABLE offset ("),
        ("select 1 /*! from */ offset", "*/\noffset"),
        (
            "select case when a then (select b from t end) end from u",
            "FROM t end) END",
        ),
        (
            "select sum(a) over (order by (select b from rows)) from t",
            "FROM rows))",
        ),
        ("select 1 from t nulls first", "t nulls first"),
        ("update skip set a = 1", "UPDATE skip\n"),
    ];
    for (sql, want) in kept {
        let out = fmt(Mysql, sql);
        assert!(out.contains(want), "{sql}\n{out}");
    }
    let keywords = [
        ("begin; commit; rollback", "BEGIN; COMMIT; ROLLBACK"),
        (
            "select case when a then 1 end, b from t limit 5 offset 2",
            "SELECT CASE WHEN a THEN 1 END,\n       b\nFROM t\nLIMIT 5\nOFFSET 2",
        ),
        (
            "select sum(a) over (order by b rows between unbounded preceding and current row) from t",
            "SELECT sum(a) OVER (ORDER BY b ROWS BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW)\nFROM t",
        ),
        (
            "select a from t where b like 'x' escape '!' for update skip locked",
            "SELECT a\nFROM t\nWHERE b LIKE 'x' ESCAPE '!' FOR UPDATE SKIP LOCKED",
        ),
        (
            "with recursive r as (select 1) select * from r where a = any (select 2)",
            "WITH RECURSIVE r AS (SELECT 1)\nSELECT *\nFROM r\nWHERE a = ANY (SELECT 2)",
        ),
        (
            "create or replace view v as select 1",
            "CREATE OR REPLACE VIEW v AS SELECT 1",
        ),
        (
            "create trigger tr after insert on t for each row begin update u set n = 1; end",
            "CREATE TRIGGER tr AFTER INSERT ON t FOR EACH ROW BEGIN UPDATE u SET n = 1; END",
        ),
    ];
    for (sql, want) in keywords {
        assert_eq!(fmt(Mysql, sql), want);
    }
}

/// These engines fold no case: an alias names a column of the result as it is written, and SQLite
/// stores a bare word after DEFAULT as a string.
#[test]
fn an_alias_and_a_bare_default_keep_their_case() {
    for engine in [Sqlite, Libsql, Duckdb] {
        assert_eq!(
            fmt(engine, "select 1 as filter, 2 as Rows"),
            "SELECT 1 AS filter,\n       2 AS Rows",
            "{engine:?}"
        );
        assert_eq!(
            fmt(
                engine,
                "with x as (select 1) select cast(a as int) as b from x"
            ),
            "WITH x AS (SELECT 1)\nSELECT cast(a AS int) AS b\nFROM x",
            "{engine:?}"
        );
    }
    let table = [
        (
            "create table t (a text default after, b int default null)",
            "CREATE TABLE t (a text DEFAULT after, b int DEFAULT NULL)",
        ),
        (
            "insert into t default values",
            "INSERT INTO t DEFAULT VALUES",
        ),
        (
            "create view v as with x as (select 1) select * from x",
            "CREATE VIEW v AS WITH x AS (SELECT 1) SELECT * FROM x",
        ),
    ];
    for (sql, want) in table {
        assert_eq!(fmt(Sqlite, sql), want);
    }
}

/// A selection is formatted without the text around it, so the cut has to be safe under every
/// reading of the whole.
#[test]
fn a_selection_inside_what_may_be_a_literal_splits_a_token() {
    let cuts = |engine, sql: &str, part: &str| {
        let at = sql.find(part).unwrap();
        splits_token(engine, sql, at..at + part.len())
    };
    assert!(cuts(
        Postgres,
        r"select 'a\'b   from c', 'd\'e'",
        "b   from c"
    ));
    assert!(cuts(Mysql, "select /*! 'a*/  b , c  ' */ from t", "b , c"));
    assert!(cuts(Sqlite, "select $a(from) , b", "from"));
    assert!(!cuts(Postgres, r"select 'C:\dir'  , b from t", "b from t"));
    // Alone in its statement the string never ends with the setting off, so nothing can run it.
    let escape = r"select 1 like 'b' escape '\'; select a , b";
    assert!(!cuts(Postgres, escape, "select a , b"));
}

/// The rows of each statement, or the code of the error that stopped the script.
async fn results(s: &mut Session, sql: &str) -> Vec<Result<Vec<Vec<Cell>>, String>> {
    run(s, sql, Limits::default())
        .await
        .into_iter()
        .map(|r| match r {
            Ok(ran) => Ok(ran.rows),
            Err(ExecuteError::Database { code, .. }) => Err(code),
            Err(e) => Err(e.to_string()),
        })
        .collect()
}

#[tokio::test]
async fn postgres_answers_the_same_before_and_after_formatting() {
    let texts = [
        "select -- c\r 'x\n   from y' -- it's",
        "select 1 -- c\r+1, $$b   from c$$ -- $$",
        "select 1 -- c\r/* , 2   from c */ , 3 -- */",
        r"select 'a\'b   from c', 'd\'e'",
        r"select 'a' , 'a\'b   from c', 'd\'e' ; select 2",
        r"select n'a\'b   from c', 'd\'e'",
        "select 'a' , e'a'\n'\\'  from x', ' b' -- '",
        r"select 'a%b' like 'a!%b' escape '!' , 'a%b' like 'a\%b' escape '\'",
        r"select 'C:\dir'  , e'it\'s',   $q$ \'  from $q$",
        "select 'a'\r'b   from' , 'c' -- it's\r'd' -- more\n\n 'e'",
        "select 'a'\u{b}\n'b' , 1",
        r"select U&'d!0061t  a' uescape '!' , U&'\0061'",
        "select 2-- c  from\n-1 , 3*/* c  /* d  */ from */4,5+-- it's\r6",
        "select a.end , a.\"From\" from (select 1 as end , 2 as \"From\") as a",
        "select 1 as Filter , 'Filter' , \"filter\" from (select 3 as FILTER) t",
        "select 1e--a, b from t\n, 2",
    ];
    let fx = pg_fixture("").await;
    for setting in ["on", "off"] {
        let mut s = fx.session(SessionOptions::default()).await;
        let set =
            format!("set standard_conforming_strings = {setting}; set escape_string_warning = off");
        assert!(results(&mut s, &set).await.iter().all(Result::is_ok));
        for sql in texts {
            let before = results(&mut s, sql).await;
            for case in [KeywordCase::Upper, KeywordCase::Lower] {
                let out = format_sql(
                    Postgres,
                    sql,
                    &FormatOptions::default().with_keyword_case(case),
                );
                let after = results(&mut s, &out).await;
                assert_eq!(after, before, "{setting}: {sql}\n---\n{out}");
            }
        }
        // The premise of the test: the setting is the one the session reads with.
        let strings = results(&mut s, texts[3]).await;
        assert_eq!(strings[0].is_ok(), setting == "off", "{strings:?}");
    }
}

#[tokio::test]
async fn mysql_and_mariadb_answer_the_same_before_and_after_formatting() {
    let texts = [
        "select * from offset",
        "select end.a from offset end where end.a = 1",
        "select * from offset as after , (select 2) language",
        "select * from $from",
        "select 1 /*! + 1 */ , 'a*/  b'",
        "select /*! 'a*/  from  ' , */ 2",
        "select 1 /*!99999 + /* b */  from  */ , 3",
        "select 1 # c\r'x   from\n , 2 -- it's",
        "select 5--1 , 5-- 1  from x\n+2",
        "select _utf8mb4'a   from' , n'b   from' , 'c'  'd'",
        "select a as b1 , 1e-- a  from\n from (select 1 as a , 2 as 1e) t",
        "select count(*) , max( a ) from offset limit 1 offset 0",
    ];
    for (label, fx) in my_fixtures("").await {
        for table in ["offset", "$from"] {
            fx.exec(&format!("CREATE TABLE `{table}` (a int)")).await;
            fx.exec(&format!("INSERT INTO `{table}` VALUES (1)")).await;
        }
        for mode in ["", "ANSI_QUOTES", "IGNORE_SPACE", "NO_BACKSLASH_ESCAPES"] {
            let mut s = fx.session(SessionOptions::default()).await;
            let set = format!("set session sql_mode = '{mode}'");
            assert!(results(&mut s, &set).await.iter().all(Result::is_ok));
            let mut answered = 0;
            for sql in texts {
                let before = results(&mut s, sql).await;
                let out = fmt(Mysql, sql);
                let after = results(&mut s, &out).await;
                assert_eq!(after, before, "{label} {mode}: {sql}\n---\n{out}");
                answered += usize::from(before[0].is_ok());
            }
            assert!(answered > texts.len() / 2, "{label} {mode}: {answered}");
        }
    }
}

#[tokio::test]
async fn sqlite_stores_the_same_default_before_and_after_formatting() {
    let fx = sqlite_fixture("", "");
    let mut s = fx.session(SessionOptions::default()).await;
    let sql = "create table t (a text default after , b int); insert into t (b) values (1) ; \
        select a , b -- c\r 'x   from\n from t ; drop table t";
    let before = results(&mut s, sql).await;
    assert_eq!(before[2], Ok(vec![vec![text("after"), text("1")]]));
    let out = fmt(Sqlite, sql);
    assert_ne!(out, sql, "nothing was formatted");
    assert_eq!(results(&mut s, &out).await, before, "{out}");
}
