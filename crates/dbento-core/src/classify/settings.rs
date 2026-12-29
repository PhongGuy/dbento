//! Which statements change what a session keeps for the statements after them.

use pg_query::{NodeEnum, protobuf::RangeVar};
use sqlite3_parser::{
    Bump, FallibleIterator as _,
    ast::{Cmd, QualifiedName, Stmt},
    lexer::sql::Parser,
};

use super::mssql::{code_tokens, mssql_changes_settings};
use super::temporary::{Piece, duckdb_pieces, is_any, mysql_pieces, skip, sql_server_pieces};
use super::{mysql_changes_settings, parser_text};
use crate::duck_lex::{Token, Tokens, strip_unicode_spaces};
use crate::export::pragma_admitted;
use crate::redis::lex::parse_script as redis_lines;
use crate::surreal::units::{UnitKind, units};
use crate::{Engine, parse_stack::with_pg_tree};

/// Whether `sql`, one statement for `engine`, may change something a reopened session would lose,
/// such as a setting, a temporary object, an attached database or a lock. False only for what is
/// known to leave the session alone: reads, row changes, transaction control and lasting DDL. A
/// function that a statement calls goes unseen, so `SELECT set_config(...)` reads as harmless.
/// Postgres and SQLite text is parsed for the answer, so it is no question for every frame.
pub fn changes_session(engine: Engine, sql: &str) -> bool {
    match engine {
        Engine::Postgres => {
            // The name a session's own schema goes by, in any object's name.
            sql.to_ascii_lowercase().contains("pg_temp")
                || !with_pg_tree(sql, postgres_keeps).unwrap_or(false)
        }
        Engine::Mysql => mysql_changes_settings(sql) || !mysql_keeps(sql),
        Engine::Mssql => mssql_changes_settings(sql) || !sql_server_keeps(sql),
        Engine::Sqlite | Engine::Libsql => !sqlite_keeps(sql),
        Engine::Duckdb => duckdb_sets(sql) || !duckdb_keeps(sql),
        Engine::Mongodb => mongodb(sql),
        Engine::Surrealdb => units(sql)
            .iter()
            .any(|u| u.refused_use || matches!(u.kind, UnitKind::Use(_))),
        Engine::Redis => redis_lines(sql)
            .iter()
            .any(|line| line.as_ref().map_or(true, |l| redis(&l.args))),
        Engine::Dynamodb | Engine::S3 => false,
    }
}

fn postgres_keeps(parsed: &pg_query::ParseResult) -> bool {
    let stmts = &parsed.protobuf.stmts;
    !stmts.is_empty()
        && (stmts.iter())
            .all(|s| (s.stmt.as_ref().and_then(|n| n.node.as_ref())).is_some_and(node_keeps))
}

#[allow(
    clippy::wildcard_enum_match_arm,
    reason = "every node not named may change the session"
)]
fn node_keeps(node: &NodeEnum) -> bool {
    let lasts = |made: Option<&RangeVar>| made.is_some_and(|r| r.relpersistence != "t");
    match node {
        NodeEnum::SelectStmt(select) => {
            // A UNION keeps the INTO of its first SELECT there.
            let mut next = Some(select);
            while let Some(s) = next {
                if s.into_clause
                    .as_ref()
                    .is_some_and(|i| !lasts(i.rel.as_ref()))
                {
                    return false;
                }
                next = s.larg.as_ref();
            }
            true
        }
        // EXPLAIN ANALYZE runs what it explains.
        NodeEnum::ExplainStmt(e) => {
            (e.query.as_ref().and_then(|q| q.node.as_ref())).is_some_and(node_keeps)
        }
        NodeEnum::CreateStmt(c) => lasts(c.relation.as_ref()),
        NodeEnum::CreateTableAsStmt(c) => {
            (c.into.as_ref()).is_some_and(|into| lasts(into.rel.as_ref()))
        }
        NodeEnum::ViewStmt(v) => lasts(v.view.as_ref()),
        NodeEnum::CreateSeqStmt(s) => lasts(s.sequence.as_ref()),
        NodeEnum::InsertStmt(_)
        | NodeEnum::UpdateStmt(_)
        | NodeEnum::DeleteStmt(_)
        | NodeEnum::MergeStmt(_)
        | NodeEnum::TruncateStmt(_)
        | NodeEnum::CopyStmt(_)
        | NodeEnum::TransactionStmt(_)
        | NodeEnum::VariableShowStmt(_)
        | NodeEnum::IndexStmt(_)
        | NodeEnum::CreateSchemaStmt(_)
        | NodeEnum::CreateFunctionStmt(_)
        | NodeEnum::CreateTrigStmt(_)
        | NodeEnum::CreateEnumStmt(_)
        | NodeEnum::CreateExtensionStmt(_)
        | NodeEnum::AlterTableStmt(_)
        | NodeEnum::RenameStmt(_)
        | NodeEnum::DropStmt(_)
        | NodeEnum::CommentStmt(_)
        | NodeEnum::GrantStmt(_)
        | NodeEnum::VacuumStmt(_)
        | NodeEnum::ReindexStmt(_)
        | NodeEnum::RefreshMatViewStmt(_) => true,
        _ => false,
    }
}

#[allow(
    clippy::wildcard_enum_match_arm,
    reason = "every statement not named may change the session"
)]
fn sqlite_keeps(sql: &str) -> bool {
    // A pragma that only looks something up.
    if pragma_admitted(sql) {
        return true;
    }
    let bump = Bump::new();
    let text = parser_text(sql);
    let mut parser = Parser::new(&bump, text.as_bytes());
    let Ok(Some(Cmd::Stmt(s) | Cmd::Explain(s) | Cmd::ExplainQueryPlan(s))) = parser.next() else {
        return false;
    };
    let quotes = ['"', '\'', '`', '[', ']'];
    let lasts = |name: &QualifiedName<'_>| {
        !(name.db_name.as_ref())
            .is_some_and(|db| db.0.trim_matches(quotes).eq_ignore_ascii_case("temp"))
    };
    let keeps = match &s {
        Stmt::CreateTable {
            temporary,
            tbl_name: name,
            ..
        }
        | Stmt::CreateView {
            temporary,
            view_name: name,
            ..
        } => !temporary && lasts(name),
        // A trigger on a temporary table is temporary itself.
        Stmt::CreateTrigger {
            temporary,
            trigger_name,
            tbl_name,
            ..
        } => !temporary && lasts(trigger_name) && lasts(tbl_name),
        Stmt::CreateVirtualTable { tbl_name, .. } => lasts(tbl_name),
        Stmt::Select(_)
        | Stmt::Insert { .. }
        | Stmt::Update { .. }
        | Stmt::Delete { .. }
        | Stmt::CreateIndex { .. }
        | Stmt::AlterTable(..)
        | Stmt::DropIndex { .. }
        | Stmt::DropTable { .. }
        | Stmt::DropTrigger { .. }
        | Stmt::DropView { .. }
        | Stmt::Begin(..)
        | Stmt::Commit(_)
        | Stmt::Rollback { .. }
        | Stmt::Savepoint(_)
        | Stmt::Release(_)
        | Stmt::Analyze(_)
        | Stmt::Reindex { .. }
        | Stmt::Vacuum(..) => true,
        _ => false,
    };
    keeps && matches!(parser.next(), Ok(None))
}

/// Whether `pieces` open with a statement that leaves the session alone; `more` are the keywords
/// only this engine has. What a temporary object needs beyond CREATE's own words is the caller's.
fn opens_harmless(mut pieces: &[Piece<'_>], more: &[&str]) -> bool {
    const PLAIN: [&str; 24] = [
        "SELECT",
        "WITH",
        "VALUES",
        "TABLE",
        "SHOW",
        "DESCRIBE",
        "DESC",
        "INSERT",
        "UPDATE",
        "DELETE",
        "REPLACE",
        "MERGE",
        "TRUNCATE",
        "ALTER",
        "DROP",
        "BEGIN",
        "START",
        "COMMIT",
        "END",
        "ROLLBACK",
        "SAVEPOINT",
        "ANALYZE",
        "GRANT",
        "REVOKE",
    ];
    // What may stand between CREATE and the kind of the object. TEMP is no part of it.
    const SHAPE: [&str; 9] = [
        "OR",
        "REPLACE",
        "ALTER",
        "UNIQUE",
        "FULLTEXT",
        "SPATIAL",
        "CLUSTERED",
        "NONCLUSTERED",
        "COLUMNSTORE",
    ];
    const KIND: [&str; 9] = [
        "TABLE",
        "VIEW",
        "INDEX",
        "SCHEMA",
        "DATABASE",
        "SEQUENCE",
        "TRIGGER",
        "FUNCTION",
        "PROCEDURE",
    ];
    while let [Piece::Symbol(b'(' | b';'), rest @ ..] = pieces {
        pieces = rest;
    }
    // EXPLAIN ANALYZE runs what it explains.
    pieces = skip(skip(pieces, &["EXPLAIN"]), &["ANALYZE"]);
    let [Piece::Word(first), rest @ ..] = pieces else {
        return false;
    };
    if !is_any(first, &["CREATE"]) {
        return is_any(first, &PLAIN) || is_any(first, more);
    }
    let shape = |p: &&Piece<'_>| matches!(p, Piece::Word(w) if is_any(w, &SHAPE));
    let kind = rest.iter().take_while(shape).count();
    matches!(rest.get(kind), Some(Piece::Word(w)) if is_any(w, &KIND))
}

fn mysql_keeps(sql: &str) -> bool {
    let Some(pieces) = mysql_pieces(sql) else {
        return false;
    };
    // SELECT ... INTO @a and @a := 1 set a variable of the session.
    let row_target = |p: &Piece<'_>| {
        const BEFORE_INTO: [&str; 6] = [
            "INSERT",
            "REPLACE",
            "IGNORE",
            "DELAYED",
            "LOW_PRIORITY",
            "HIGH_PRIORITY",
        ];
        matches!(p, Piece::Word(w) if is_any(w, &BEFORE_INTO))
    };
    let sets = pieces.windows(2).any(|pair| {
        matches!(pair, [Piece::Symbol(b':'), Piece::Symbol(b'=')])
            || matches!(pair, [before, Piece::Word(w)] if is_any(w, &["INTO"]) && !row_target(before))
    });
    !sets && opens_harmless(&pieces, &["OPTIMIZE", "RENAME"])
}

fn sql_server_keeps(sql: &str) -> bool {
    // A batch needs nothing between its statements, so these count anywhere in it. All are
    // reserved words, so a plain name is never one.
    const ANYWHERE: [&str; 8] = [
        "EXEC", "EXECUTE", "CURSOR", "OPEN", "DBCC", "SETUSER", "REVERT", "USE",
    ];
    let session = code_tokens(sql).into_iter().any(|(_, text, _)| {
        text.trim_start_matches(['[', '"']).starts_with('#') || is_any(text.as_bytes(), &ANYWHERE)
    });
    !session && opens_harmless(&sql_server_pieces(sql), &["DECLARE", "IF", "PRINT"])
}

fn duckdb_keeps(sql: &str) -> bool {
    let text = strip_unicode_spaces(sql);
    let tokens: Vec<Token<'_>> = Tokens::new(&text).collect();
    // A name in the session's own database, `temp`.
    let temp = tokens.windows(2).any(|pair| {
        matches!(pair, [Token::Word(w) | Token::Quoted(w), Token::Symbol(b'.')]
            if is_any(w, &["temp"]))
    });
    let creates = tokens
        .iter()
        .any(|t| matches!(t, Token::Word(w) if is_any(w, &["CREATE"])));
    !(temp && creates)
        && opens_harmless(
            &duckdb_pieces(&text),
            &["FROM", "SUMMARIZE", "VACUUM", "CHECKPOINT"],
        )
}

// EXEC may run a queued SELECT, and the others reset or replace what the connection holds.
fn redis(args: &[Vec<u8>]) -> bool {
    let changes = [
        "SELECT", "MULTI", "WATCH", "EXEC", "RESET", "AUTH", "HELLO", "CLIENT",
    ];
    args.first().is_some_and(|name| is_any(name, &changes))
}

#[cfg(feature = "mongodb")]
fn mongodb(sql: &str) -> bool {
    use crate::mongo::parse::{MongoOp, parse_script};
    parse_script(sql)
        .iter()
        .any(|s| s.as_ref().map_or(true, |s| matches!(s.op, MongoOp::Use(_))))
}

#[cfg(not(feature = "mongodb"))]
fn mongodb(_: &str) -> bool {
    true
}

#[cfg(feature = "duckdb")]
fn duckdb_sets(sql: &str) -> bool {
    crate::duckdb::classify::duckdb_sets_session(sql)
}

#[cfg(not(feature = "duckdb"))]
fn duckdb_sets(_: &str) -> bool {
    true
}

#[cfg(test)]
mod tests {
    use super::changes_session;
    use crate::Engine::{
        self, Duckdb, Dynamodb, Libsql, Mongodb, Mssql, Mysql, Postgres, Redis, S3, Sqlite,
        Surrealdb,
    };

    /// Whether this build has the check `engine`'s answer comes from.
    fn built(engine: Engine) -> bool {
        (engine != Duckdb || cfg!(feature = "duckdb"))
            && (engine != Mongodb || cfg!(feature = "mongodb"))
    }

    #[test]
    fn a_statement_whose_effect_may_die_with_the_session_changes_it() {
        let cases: &[(Engine, &[&str])] = &[
            (
                Postgres,
                &[
                    "SET search_path = app",
                    "/* x */ RESET ALL",
                    "CREATE TEMP TABLE t(x int)",
                    "CREATE TEMP TABLE x AS SELECT * FROM big",
                    "CREATE TABLE pg_temp.x AS SELECT 1",
                    "SELECT * INTO TEMP x FROM big",
                    "SELECT 1 INTO TEMPORARY x UNION SELECT 2",
                    "EXPLAIN ANALYZE CREATE TEMP TABLE x AS SELECT 1",
                    "CREATE LOCAL TEMPORARY VIEW v AS SELECT 1",
                    "CREATE TEMP SEQUENCE s",
                    "PREPARE p AS SELECT 1",
                    "LISTEN news",
                    "DECLARE c CURSOR WITH HOLD FOR SELECT 1",
                    "LOAD 'auto_explain'",
                    "DISCARD ALL",
                    "DO $$ BEGIN END $$",
                    "CALL p()",
                    "SELEC x",
                    "",
                ],
            ),
            (
                Mysql,
                &[
                    "SET @@sql_mode = ''",
                    "# x\nUSE other",
                    "LOCK TABLES t READ",
                    "PREPARE p FROM 'SELECT 1'",
                    "CREATE TEMPORARY TABLE x AS SELECT * FROM big",
                    "CREATE OR REPLACE TEMPORARY TABLE x (a int)",
                    "CREATE /*!50000 TEMPORARY */ TABLE x (a int)",
                    "SELECT a INTO @a FROM t",
                    "SELECT @a := 1",
                    "CALL p()",
                    "FLUSH TABLES WITH READ LOCK",
                ],
            ),
            (
                Mssql,
                &[
                    "SELECT 1; SET ROWCOUNT 5",
                    "USE other",
                    "SELECT * INTO #t FROM big",
                    "SELECT * INTO [#t] FROM big",
                    "CREATE TABLE #t (a int)",
                    "SELECT 1 CREATE TABLE ##t (a int)",
                    "SELECT 1 EXEC sp_set_session_context 'a', 1",
                    "sp_set_session_context 'a', 1",
                    "DECLARE c CURSOR FOR SELECT 1",
                    "SELECT 1 DBCC TRACEON (3604)",
                    "OPEN SYMMETRIC KEY k DECRYPTION BY CERTIFICATE c",
                ],
            ),
            (
                Sqlite,
                &[
                    "PRAGMA cache_size = 500",
                    "ATTACH 'x.db' AS x",
                    "DETACH x",
                    "CREATE TEMP TABLE x AS SELECT * FROM big",
                    "CREATE TABLE temp.x AS SELECT * FROM big",
                    "CREATE TABLE \"temp\".x (a)",
                    "CREATE TEMPORARY VIEW v AS SELECT 1",
                    "CREATE TEMP TRIGGER g AFTER INSERT ON t BEGIN SELECT 1; END",
                    "CREATE VIRTUAL TABLE temp.f USING fts5(a)",
                    "SELEC x",
                ],
            ),
            (
                Libsql,
                &[
                    "PRAGMA foreign_keys = ON",
                    "CREATE TEMP TABLE x AS SELECT 1",
                ],
            ),
            (
                Duckdb,
                &[
                    "SET threads = 2",
                    "PRAGMA threads=2",
                    "USE other",
                    "ATTACH ':memory:' AS x",
                    "LOAD json",
                    "CREATE TEMP TABLE x AS SELECT * FROM big",
                    "CREATE OR REPLACE TEMP VIEW v AS SELECT 1",
                    "CREATE TEMPORARY MACRO m() AS 1",
                    "CREATE TABLE temp.x AS SELECT 1",
                    "CREATE TABLE \"temp\".x AS SELECT 1",
                    "CREATE SECRET s (TYPE s3)",
                    "EXPLAIN ANALYZE CREATE TEMP TABLE x AS SELECT 1",
                    "PREPARE p AS SELECT 1",
                    "CALL f()",
                ],
            ),
            (Mongodb, &["// x\nuse other", "db.t.find("]),
            (Surrealdb, &["USE NS a DB b"]),
            (
                Redis,
                &[
                    "select 2",
                    "MULTI",
                    "WATCH a",
                    "EXEC",
                    "RESET",
                    "GET \"unclosed",
                ],
            ),
        ];
        for (engine, all) in cases.iter().filter(|(engine, _)| built(*engine)) {
            for sql in *all {
                assert!(changes_session(*engine, sql), "{engine:?} {sql}");
            }
        }
    }

    #[test]
    fn reads_row_changes_and_lasting_ddl_leave_the_session_alone() {
        let common = [
            "SELECT 1",
            "-- x\nselect temp from readings",
            "WITH a AS (SELECT 1) SELECT * FROM a",
            "INSERT INTO t SELECT * FROM a",
            "UPDATE t SET temp = 1",
            "DELETE FROM t WHERE x = 1",
            "CREATE TABLE readings (temp int, kind int)",
            "CREATE TABLE s.t (a int)",
            "CREATE VIEW v AS SELECT 1 AS a",
            "CREATE UNIQUE INDEX i ON t (a)",
            "ALTER TABLE t ADD COLUMN temp int",
            "DROP TABLE t",
            "SELECT 'CREATE TEMP TABLE #t'",
        ];
        for engine in [Postgres, Mysql, Mssql, Sqlite, Libsql, Duckdb] {
            for sql in common.iter().filter(|_| built(engine)) {
                assert!(!changes_session(engine, sql), "{engine:?} {sql}");
            }
        }
        let cases: &[(Engine, &[&str])] = &[
            (
                Postgres,
                &[
                    "(SELECT 1)",
                    "CREATE TABLE x AS SELECT * FROM big",
                    "SELECT * INTO x FROM big",
                    "EXPLAIN ANALYZE SELECT 1",
                    "SHOW search_path",
                    "BEGIN",
                    "COMMIT",
                    "TRUNCATE t",
                    "CREATE FUNCTION f() RETURNS int LANGUAGE sql SET search_path = public AS 'SELECT 1'",
                ],
            ),
            (
                Mysql,
                &[
                    "(SELECT 1)",
                    "# x\nSELECT 1",
                    "REPLACE INTO t VALUES (1)",
                    "INSERT IGNORE INTO t VALUES (1)",
                    "SHOW TABLES",
                    "DESCRIBE t",
                    "EXPLAIN SELECT 1",
                ],
            ),
            (
                Mssql,
                &[
                    "(SELECT 1)",
                    "SELECT 1\nSELECT 2",
                    "SELECT * INTO copy FROM t",
                    "DECLARE @a int = 1 SELECT @a",
                    "CREATE OR ALTER VIEW v AS SELECT 1 AS a",
                ],
            ),
            (
                Sqlite,
                &[
                    "EXPLAIN QUERY PLAN SELECT 1",
                    "VACUUM",
                    "BEGIN",
                    "PRAGMA table_info(t)",
                    "PRAGMA foreign_keys;",
                ],
            ),
            (Libsql, &["PRAGMA main.table_info('t')"]),
            (
                Duckdb,
                &[
                    "(SELECT 1)",
                    "FROM t",
                    "SUMMARIZE t",
                    "EXPLAIN SELECT 1",
                    "CREATE OR REPLACE TABLE x AS SELECT 1",
                ],
            ),
            (Mongodb, &["db.t.find()"]),
            (Surrealdb, &["SELECT * FROM t"]),
            (Redis, &["GET a", "SCAN 0"]),
            (Dynamodb, &["SELECT * FROM \"t\""]),
            (S3, &["ls"]),
        ];
        for (engine, all) in cases.iter().filter(|(engine, _)| built(*engine)) {
            for sql in *all {
                assert!(!changes_session(*engine, sql), "{engine:?} {sql}");
            }
        }
    }
}
