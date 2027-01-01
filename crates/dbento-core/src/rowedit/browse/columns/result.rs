//! The condition a filter over a query's result becomes when the query is wrapped.

use tokio_postgres::types::Type;

use super::{Kind, mysql_base, written};
use crate::column_filter::{
    CellTest, CmpOp, ColumnTest, FilterTextError as Bad, parse_column_filter, reads_not_finite,
};
use crate::introspect::quote_ident;
use crate::rowedit::EditColumn;
use crate::rowedit::browse::tail::Tail;
use crate::{ColumnInfo, ColumnMeta, Engine};

/// The condition a filter over a query's result adds.
pub(crate) struct ResultCondition {
    pub(crate) sql: String,
    /// SQLite orders the column by what is stored, numbers before text.
    pub(crate) stored_order: bool,
}

/// Why a filter over a result has no condition that asks the same of the server.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ResultRefusal {
    /// MySQL shows a FLOAT rounded, so the value seen may equal no row.
    Rounded,
    /// The text is no filter for the column.
    Text(Bad),
}

/// The condition that filtering `column` of a result by `text` adds to the wrapped query, which
/// stands there as `level`, a name that needs no quotes; None for a blank text. Refuses what the
/// filter over the loaded rows refuses, and what the server would answer otherwise than those rows
/// do.
pub(crate) fn result_condition(
    engine: Engine,
    level: &str,
    column: &ColumnInfo,
    text: &str,
) -> Result<Option<ResultCondition>, ResultRefusal> {
    let Some(test) = parse_column_filter(text).map_err(ResultRefusal::Text)? else {
        return Ok(None);
    };
    CellTest::new(&test, column, Some(engine)).map_err(ResultRefusal::Text)?;
    let test = match test {
        ColumnTest::Contains(value) if CellTest::plain_equals(column, Some(engine)) => {
            ColumnTest::Cmp(CmpOp::Eq, value)
        }
        test @ (ColumnTest::Contains(_)
        | ColumnTest::Cmp(..)
        | ColumnTest::IsNull
        | ColumnTest::NotNull) => test,
    };
    let declared = column.type_name();
    if !matches!(test, ColumnTest::IsNull | ColumnTest::NotNull) {
        if engine == Engine::Mysql && mysql_base(declared).eq_ignore_ascii_case("float") {
            return Err(ResultRefusal::Rounded);
        }
        if engine == Engine::Sqlite && declared.to_ascii_uppercase().contains("BLOB") {
            return Err(ResultRefusal::Text(Bad::Bytes));
        }
    }
    // A result may hold anything whatever its column declares, so only text and dates keep their
    // type on SQLite. The `+` takes the affinity off, which would convert the value compared with.
    let stored = engine == Engine::Sqlite
        && !matches!(
            Kind::sqlite(declared),
            Kind::Text | Kind::LiteDate | Kind::LiteTime
        );
    // SQLite has no literal for these, and as a text one would equal no stored number. A number
    // past the range of a double it reads as an infinity, which the loaded rows never match.
    let endless = |value: &str| {
        reads_not_finite(value) || value.trim().parse::<f64>().is_ok_and(f64::is_infinite)
    };
    if stored && matches!(&test, ColumnTest::Cmp(_, value) if endless(value)) {
        return Err(ResultRefusal::Text(Bad::NotANumber));
    }
    let type_name = if stored { "" } else { declared };
    let sign = if stored { "+" } else { "" };
    let term = format!("{sign}{level}.{}", quote_ident(engine, column.name()));
    let meta = ColumnMeta::new(column.name(), type_name, true, None, None);
    let typed = EditColumn::new(meta, cast_type(column), false);
    let stored_order = stored && matches!(&test, ColumnTest::Cmp(op, _) if op.orders());
    let sql = written(Tail::plain(engine), &typed, &term, test).map_err(ResultRefusal::Text)?;
    Ok(Some(ResultCondition { sql, stored_order }))
}

/// The column's Postgres type, in `pg_catalog` only when its oid is one of the system's own, since
/// a user's type may carry the same name.
fn cast_type(column: &ColumnInfo) -> String {
    match column.pg_type_oid().and_then(Type::from_oid) {
        Some(ty) => format!("pg_catalog.{}", ty.name()),
        None => column.type_name().to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::{ResultRefusal, result_condition};
    use crate::column_filter::{CellTest, ColumnTest, FilterTextError as Bad};
    use crate::{ColumnInfo, Engine};

    fn cond(
        engine: Engine,
        ty: &str,
        oid: Option<u32>,
        text: &str,
    ) -> Result<String, ResultRefusal> {
        let column = ColumnInfo::new("c", ty, oid);
        result_condition(engine, "q", &column, text).map(|c| c.map_or(String::new(), |c| c.sql))
    }
    type Case<'a> = (
        &'a str,
        Option<u32>,
        &'a str,
        Result<&'a str, ResultRefusal>,
    );
    fn check(engine: Engine, cases: &[Case<'_>]) {
        for (ty, oid, text, want) in cases {
            let want = want.map(str::to_owned);
            assert_eq!(
                cond(engine, ty, *oid, text),
                want,
                "{engine:?} {ty}: {text}"
            );
        }
    }
    fn bad(reason: Bad) -> ResultRefusal {
        ResultRefusal::Text(reason)
    }

    #[test]
    fn postgres_reads_only_its_own_types() {
        check(
            Engine::Postgres,
            &[
                ("int4", Some(23), "", Ok("")),
                ("int4", Some(23), "5", Ok("q.c = '5'")),
                ("int4", Some(23), ">=5", Ok("q.c >= '5'")),
                ("int4", Some(23), "!null", Ok("q.c IS NOT NULL")),
                ("int4", Some(23), "5.5", Err(bad(Bad::WholeNumber))),
                ("int4", Some(23), "abc", Err(bad(Bad::NotANumber))),
                ("bool", Some(16), "yes", Ok("q.c = 'true'")),
                ("text", Some(25), "a'b", Ok("q.c ILIKE '%a''b%' ESCAPE '!'")),
                ("bytea", Some(17), "x", Err(bad(Bad::Bytes))),
                // A type of the user's own, whatever its name.
                (
                    "int4",
                    Some(99_999),
                    "5",
                    Ok("q.c::text ILIKE '%5%' ESCAPE '!'"),
                ),
                ("mood", Some(99_999), "=sad", Err(bad(Bad::NoCompare))),
            ],
        );
    }

    #[test]
    fn mysql_reads_the_result_types() {
        check(
            Engine::Mysql,
            &[
                ("INT", None, "5", Ok("q.`c` = 5")),
                ("BIGINT UNSIGNED", None, "-1", Err(bad(Bad::OutOfRange))),
                ("VARCHAR", None, "ab", Ok("q.`c` LIKE '%ab%' ESCAPE '!'")),
                ("FLOAT", None, "0.1", Err(ResultRefusal::Rounded)),
                ("FLOAT", None, "=0.1", Err(ResultRefusal::Rounded)),
                ("FLOAT UNSIGNED", None, ">1", Err(ResultRefusal::Rounded)),
                ("FLOAT", None, "null", Ok("q.`c` IS NULL")),
                ("YEAR", None, "20", Err(bad(Bad::Year))),
                ("ENUM", None, "sad", Ok("q.`c` LIKE '%sad%' ESCAPE '!'")),
                ("ENUM", None, "=sad", Err(bad(Bad::NoCompare))),
                ("BLOB", None, "x", Err(bad(Bad::Bytes))),
            ],
        );
    }

    #[test]
    fn sqlite_compares_what_is_stored_unless_text_or_a_date_is_declared() {
        check(
            Engine::Sqlite,
            &[
                ("INTEGER", None, "5", Ok("+q.c IN (5, '5')")),
                ("INTEGER", None, "=abc", Ok("+q.c = 'abc'")),
                ("INTEGER", None, "abc", Err(bad(Bad::NotANumber))),
                ("INTEGER", None, ">5", Ok("+q.c > 5")),
                ("", None, "5", Ok("+q.c LIKE '%5%' ESCAPE '!'")),
                ("", None, "=5", Ok("+q.c IN (5, '5')")),
                ("BOOLEAN", None, "=1", Ok("+q.c IN (1, '1')")),
                ("TEXT", None, "=5", Ok("q.c = '5'")),
                ("VARCHAR(20)", None, ">b", Ok("q.c > 'b'")),
                ("DATE", None, "=2026-12-28", Ok("q.c = '2026-12-28'")),
                ("BLOB", None, "=x", Err(bad(Bad::Bytes))),
                ("BLOB", None, "!null", Ok("+q.c IS NOT NULL")),
            ],
        );
    }

    #[test]
    fn sqlite_refuses_what_is_no_finite_number_where_it_compares_what_is_stored() {
        let refused = Err(bad(Bad::NotANumber));
        check(
            Engine::Sqlite,
            &[
                ("REAL", None, "inf", refused),
                ("REAL", None, "=inf", refused),
                ("REAL", None, ">-inf", refused),
                ("REAL", None, "!=Infinity", refused),
                ("REAL", None, "<+INF", refused),
                ("REAL", None, "=NaN", refused),
                ("REAL", None, "=-nan", refused),
                ("REAL", None, "!null", Ok("+q.c IS NOT NULL")),
                ("", None, "=inf", refused),
                ("", None, "inf", Ok("+q.c LIKE '%inf%' ESCAPE '!'")),
                ("", None, "=info", Ok("+q.c = 'info'")),
                ("TEXT", None, "=inf", Ok("q.c = 'inf'")),
                ("DATE", None, "=inf", Ok("q.c = 'inf'")),
            ],
        );
        check(
            Engine::Postgres,
            &[("float8", Some(701), "=inf", Ok("q.c = 'inf'"))],
        );
    }

    #[test]
    fn sqlite_refuses_a_number_it_would_read_as_infinity() {
        let db = rusqlite::Connection::open_in_memory().unwrap();
        let equal = |sql: &str| db.query_row(sql, [], |r| r.get::<_, bool>(0)).unwrap();
        db.execute_batch("CREATE TABLE t (r REAL)").unwrap();
        db.execute("INSERT INTO t VALUES (?1)", [f64::INFINITY])
            .unwrap();
        assert!(equal("SELECT +r = 1e999 AND +r > 1e308 FROM t"));

        let refused = Err(bad(Bad::NotANumber));
        let digits = format!("={}", "9".repeat(400));
        check(
            Engine::Sqlite,
            &[
                ("REAL", None, "1e999", refused),
                ("REAL", None, "=1e999", refused),
                ("REAL", None, ">-1e999", refused),
                ("INTEGER", None, "<+1.5E999", refused),
                ("", None, "=1e999", refused),
                ("REAL", None, &digits, refused),
                ("REAL", None, "=1e308", Ok("+q.c IN (1e308, '1e308')")),
                ("", None, "1e999", Ok("+q.c LIKE '%1e999%' ESCAPE '!'")),
                ("TEXT", None, "=1e999", Ok("q.c = '1e999'")),
            ],
        );
    }

    #[test]
    fn only_a_stored_order_on_sqlite_says_so() {
        let stored = |engine, ty: &str, oid, text: &str| {
            let column = ColumnInfo::new("c", ty, oid);
            result_condition(engine, "q", &column, text)
                .unwrap()
                .unwrap()
                .stored_order
        };
        assert!(stored(Engine::Sqlite, "", None, ">5"));
        assert!(stored(Engine::Sqlite, "INTEGER", None, "<=5"));
        assert!(!stored(Engine::Sqlite, "INTEGER", None, "=5"));
        assert!(!stored(Engine::Sqlite, "TEXT", None, ">b"));
        assert!(!stored(Engine::Postgres, "int4", Some(23), ">5"));
    }

    #[test]
    fn plain_text_asks_the_same_as_over_the_loaded_rows() {
        let types: &[(Engine, &str, Option<u32>, &str)] = &[
            (Engine::Postgres, "int2", Some(21), "2026"),
            (Engine::Postgres, "int8", Some(20), "2026"),
            (Engine::Postgres, "oid", Some(26), "2026"),
            (Engine::Postgres, "numeric", Some(1700), "2026"),
            (Engine::Postgres, "float4", Some(700), "2026"),
            (Engine::Postgres, "float8", Some(701), "2026"),
            (Engine::Postgres, "bool", Some(16), "true"),
            (Engine::Postgres, "text", Some(25), "2026"),
            (Engine::Postgres, "bpchar", Some(1042), "2026"),
            (Engine::Postgres, "varchar", Some(1043), "2026"),
            (Engine::Postgres, "date", Some(1082), "2026"),
            (Engine::Postgres, "timestamp", Some(1114), "2026"),
            (Engine::Postgres, "timestamptz", Some(1184), "2026"),
            (Engine::Postgres, "time", Some(1083), "20"),
            (Engine::Postgres, "uuid", Some(2950), "2026"),
            (Engine::Postgres, "inet", Some(869), "2026"),
            (Engine::Postgres, "jsonb", Some(3802), "2026"),
            (Engine::Postgres, "interval", Some(1186), "2026"),
            (Engine::Mysql, "TINYINT", None, "26"),
            (Engine::Mysql, "SMALLINT UNSIGNED", None, "2026"),
            (Engine::Mysql, "MEDIUMINT", None, "2026"),
            (Engine::Mysql, "INT", None, "2026"),
            (Engine::Mysql, "BIGINT", None, "2026"),
            (Engine::Mysql, "DECIMAL", None, "2026"),
            (Engine::Mysql, "DOUBLE", None, "2026"),
            (Engine::Mysql, "YEAR", None, "2026"),
            (Engine::Mysql, "CHAR", None, "2026"),
            (Engine::Mysql, "TEXT", None, "2026"),
            (Engine::Mysql, "DATE", None, "2026"),
            (Engine::Mysql, "DATETIME", None, "2026"),
            (Engine::Mysql, "TIMESTAMP", None, "2026"),
            (Engine::Mysql, "TIME", None, "20"),
            (Engine::Mysql, "JSON", None, "2026"),
            (Engine::Mysql, "SET", None, "2026"),
            (Engine::Sqlite, "INTEGER", None, "2026"),
            (Engine::Sqlite, "REAL", None, "2026"),
            (Engine::Sqlite, "NUMERIC", None, "2026"),
            (Engine::Sqlite, "TEXT", None, "2026"),
            (Engine::Sqlite, "DATETIME", None, "2026"),
            (Engine::Sqlite, "BOOLEAN", None, "1"),
            (Engine::Sqlite, "", None, "2026"),
        ];
        for (engine, ty, oid, text) in types {
            let column = ColumnInfo::new("c", *ty, *oid);
            let plain = ColumnTest::Contains((*text).to_owned());
            assert!(
                CellTest::new(&plain, &column, Some(*engine)).is_ok(),
                "{engine:?} {ty}"
            );
            let sql = cond(*engine, ty, *oid, text).unwrap();
            let equals = CellTest::plain_equals(&column, Some(*engine));
            assert_eq!(!sql.contains("LIKE"), equals, "{engine:?} {ty}: {sql}");
        }
    }
}
