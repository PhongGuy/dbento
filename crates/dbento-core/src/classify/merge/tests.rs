//! Which `MERGE` asks, on each engine that has one.

use crate::session::{Classification, Unguarded};

const THEN_DELETE: &str = "WHEN MATCHED THEN DELETE";

/// Whether `sql` on the engine named asks as a MERGE that nothing limits.
fn asks(engine: &str, sql: &str) -> bool {
    let class: Classification = match engine {
        "pg" => crate::classify::pg_classification(sql).classification,
        #[cfg(feature = "duckdb")]
        "duck" => crate::duckdb::classify::duckdb_classification(sql).unwrap(),
        "mssql" => crate::classify::mssql::mssql_classification(sql),
        _ => return false,
    };
    class.unguarded.contains(&Unguarded::MergeWithoutCondition)
}

const ENGINES: &[&str] = &[
    "pg",
    #[cfg(feature = "duckdb")]
    "duck",
    "mssql",
];

/// Texts that differ from what is expected of them, `(engines, sql, asks)`.
fn wrong(cases: &[(&[&str], &str, bool)]) -> Vec<String> {
    let mut out = Vec::new();
    for &(engines, sql, want) in cases {
        for engine in engines.iter().filter(|e| ENGINES.contains(e)) {
            // SQL Server wants the `;`, and the others take it.
            let sql = format!("{sql};");
            if asks(engine, &sql) != want {
                out.push(format!("{engine}: {sql} should ask: {want}"));
            }
        }
    }
    out
}

const ALL: &[&str] = &["pg", "duck", "mssql"];

#[test]
fn a_merge_that_nothing_limits_asks_on_every_engine() {
    let merge = |rest: &str| format!("MERGE INTO t USING u ON {rest}");
    let asked = [
        merge("1 = 1 WHEN MATCHED THEN DELETE"),
        merge("1 = 1 WHEN MATCHED THEN UPDATE SET a = 9"),
        merge("u.a = 1 WHEN MATCHED THEN DELETE"),
        merge("a = 1 WHEN MATCHED THEN DELETE"),
        merge("(u.a = 1 AND a = b) WHEN MATCHED THEN UPDATE SET a = 9"),
        // A name in a subquery is the subquery's own, and one in a CASE proves nothing.
        merge("EXISTS (SELECT 1 FROM t WHERE t.a = 1) WHEN MATCHED THEN DELETE"),
        merge("u.a = (SELECT max(t.a) FROM u AS t) WHEN MATCHED THEN DELETE"),
        merge("CASE WHEN t.a = u.a THEN 1 ELSE 1 END = 1 WHEN MATCHED THEN DELETE"),
        // Another branch with a condition limits only itself.
        merge("1 = 1 WHEN MATCHED AND t.a = 1 THEN UPDATE SET a = 9 WHEN MATCHED THEN DELETE"),
        // A key does not limit the rows the source lacks.
        merge("t.a = u.a WHEN NOT MATCHED BY SOURCE THEN DELETE"),
        merge(
            "t.a = u.a WHEN MATCHED THEN UPDATE SET a = 9 WHEN NOT MATCHED BY SOURCE THEN DELETE",
        ),
        merge("t.a = u.a WHEN NOT MATCHED BY SOURCE THEN UPDATE SET a = 9"),
        // An alias hides the table's own name.
        format!("MERGE INTO t AS x USING u ON t.a = u.a {THEN_DELETE}"),
        format!("MERGE INTO t AS x USING u AS t ON t.a = 1 {THEN_DELETE}"),
        format!("MERGE INTO t x USING u ON u.a = 1 {THEN_DELETE}"),
        format!("MERGE INTO s.t USING r.t ON r.t.a = 1 {THEN_DELETE}"),
        "WITH c AS (SELECT 1 AS a) MERGE INTO t USING c ON c.a = 1 WHEN MATCHED THEN DELETE"
            .to_owned(),
        // The condition of a join inside the source is not the MERGE's.
        format!("MERGE INTO t USING u JOIN v ON t.a = v.a ON u.a = 1 {THEN_DELETE}"),
        "/* a /* b */ c */ merge into t using u on 1 = 1 when matched then delete".to_owned(),
    ];
    let cases: Vec<(&[&str], &str, bool)> = asked.iter().map(|s| (ALL, s.as_str(), true)).collect();
    let wrong = wrong(&cases);
    assert!(wrong.is_empty(), "{wrong:#?}");
}

#[test]
fn a_keyed_a_conditioned_or_an_inserting_merge_does_not_ask() {
    let merge = |rest: &str| format!("MERGE INTO t USING u ON {rest}");
    let quiet = [
        merge("t.a = u.a WHEN MATCHED THEN DELETE"),
        merge("(u.a = 1 AND (coalesce(t.a, 0) = u.a)) WHEN MATCHED THEN DELETE"),
        merge("t.a IS NULL OR u.a = 1 WHEN MATCHED THEN UPDATE SET a = 9"),
        merge("t.a = t.a WHEN MATCHED THEN DELETE"),
        merge("1 = 1 WHEN MATCHED AND t.a = 1 THEN DELETE"),
        merge("t.a = u.a WHEN NOT MATCHED BY SOURCE AND t.a = 1 THEN DELETE"),
        merge("1 = 1 WHEN NOT MATCHED THEN INSERT (a) VALUES (u.a)"),
        merge("1 = 1 WHEN NOT MATCHED BY TARGET THEN INSERT (a) VALUES (u.a)"),
        merge(
            "t.a = u.a WHEN MATCHED THEN UPDATE SET a = CASE WHEN u.a = 1 THEN 2 ELSE 3 END \
             WHEN NOT MATCHED THEN INSERT (a) VALUES (u.a)",
        ),
        format!("MERGE INTO t AS x USING u AS y ON x.a = y.a {THEN_DELETE}"),
        format!("MERGE INTO t x USING u y ON y.a = x.a {THEN_DELETE}"),
        format!("MERGE INTO s.t USING r.t ON s.t.a = r.t.a {THEN_DELETE}"),
        format!("MERGE INTO s.t USING u ON t.a = u.a {THEN_DELETE}"),
        format!("MERGE INTO \"T\" USING u ON \"T\".a = u.a {THEN_DELETE}"),
        format!("MERGE INTO t USING (SELECT 1 AS a) q ON t.a = q.a {THEN_DELETE}"),
        format!("MERGE INTO t USING u JOIN v ON u.a = v.a ON t.a = v.a {THEN_DELETE}"),
        "WITH c AS (SELECT 1 AS a) MERGE INTO t USING c ON t.a = c.a WHEN MATCHED THEN DELETE"
            .to_owned(),
    ];
    let cases: Vec<(&[&str], &str, bool)> =
        quiet.iter().map(|s| (ALL, s.as_str(), false)).collect();
    let wrong = wrong(&cases);
    assert!(wrong.is_empty(), "{wrong:#?}");
}

#[test]
fn what_only_one_engine_writes_is_read_too() {
    let pg: &[&str] = &["pg"];
    let duck: &[&str] = &["duck"];
    let pg_duck: &[&str] = &["pg", "duck"];
    let mssql: &[&str] = &["mssql"];
    let wrong = wrong(&[
        (
            pg_duck,
            "MERGE INTO t USING u ON true WHEN MATCHED THEN DELETE",
            true,
        ),
        (
            pg_duck,
            "MERGE INTO t USING u ON true WHEN MATCHED THEN DO NOTHING",
            false,
        ),
        (
            pg_duck,
            "WITH m AS (MERGE INTO t USING u ON true WHEN MATCHED THEN DELETE RETURNING 1) SELECT 1",
            true,
        ),
        (
            pg,
            "PREPARE p AS MERGE INTO t USING u ON true WHEN MATCHED THEN DELETE",
            true,
        ),
        (
            pg,
            "MERGE INTO ONLY t USING u ON t.a = ANY (ARRAY[u.a]) WHEN MATCHED THEN DELETE",
            false,
        ),
        (
            pg,
            "MERGE INTO t USING u ON row(t.a) = row(u.a) WHEN MATCHED THEN DELETE",
            false,
        ),
        (
            pg,
            "MERGE INTO t USING u ON t.a::text = u.a::text WHEN MATCHED THEN DELETE",
            false,
        ),
        (
            pg,
            "MERGE INTO t USING u ON t.a COLLATE \"C\" = u.a WHEN MATCHED THEN DELETE",
            false,
        ),
        (
            pg,
            "MERGE INTO t USING u ON (t.a).b = u.a WHEN MATCHED THEN DELETE",
            false,
        ),
        (
            pg,
            "MERGE INTO t USING u ON u.a COLLATE \"C\" = 'x' WHEN MATCHED THEN DELETE",
            true,
        ),
        (
            pg,
            "MERGE INTO t USING u ON (u.a).t = 1 WHEN MATCHED THEN DELETE",
            true,
        ),
        // An index picks an element of the source's array.
        (
            pg,
            "MERGE INTO t USING u ON (u.a)[t.a] = 1 WHEN MATCHED THEN DELETE",
            true,
        ),
        (
            pg,
            "MERGE INTO t USING u ON other.t.a = 1 WHEN MATCHED THEN DELETE",
            true,
        ),
        (
            pg,
            "MERGE INTO t USING u ON t IS NOT NULL WHEN MATCHED THEN DELETE",
            true,
        ),
        (
            duck,
            "MERGE INTO t USING u USING (a) WHEN MATCHED THEN DELETE",
            false,
        ),
        (
            duck,
            "MERGE INTO t USING u USING (a) WHEN NOT MATCHED BY SOURCE THEN DELETE",
            true,
        ),
        (
            duck,
            "MERGE INTO t USING u ON true WHEN MATCHED THEN UPDATE SET *",
            true,
        ),
        (
            duck,
            "\u{feff}MERGE INTO t USING u ON true WHEN MATCHED THEN DELETE",
            true,
        ),
        (
            duck,
            "EXPLAIN MERGE INTO t USING (SELECT [1] AS x) u ON true WHEN MATCHED THEN DELETE",
            false,
        ),
        // A lambda's variable takes the target's name.
        (
            duck,
            "MERGE INTO t USING u ON len(list_filter(u.l, lambda t: t.a = 1)) = 1 WHEN MATCHED THEN DELETE",
            true,
        ),
        (
            duck,
            "MERGE INTO t USING u ON len(list_filter(u.l, t -> t.a = 1)) = 1 WHEN MATCHED THEN DELETE",
            true,
        ),
        (
            duck,
            "MERGE INTO t USING u ON len([t.a FOR t IN u.l]) = 1 WHEN MATCHED THEN DELETE",
            true,
        ),
        (
            duck,
            "MERGE INTO t USING u ON t.j->>'a' = u.a WHEN MATCHED THEN DELETE",
            false,
        ),
        (
            mssql,
            "MERGE t WITH (HOLDLOCK) AS x USING u ON x.a = u.a WHEN MATCHED THEN DELETE OPTION (MERGE JOIN)",
            false,
        ),
        (
            mssql,
            "MERGE TOP (5) PERCENT INTO t WITH (HOLDLOCK) USING u ON 1 = 1 WHEN MATCHED THEN DELETE",
            true,
        ),
        (
            mssql,
            "MERGE dbo.[t] USING u ON [T].a = u.a WHEN MATCHED THEN DELETE",
            false,
        ),
        (
            mssql,
            "MERGE db..t USING u ON db..t.a = u.a WHEN MATCHED THEN DELETE",
            false,
        ),
        (
            mssql,
            "MERGE t USING u INNER MERGE JOIN v ON u.a = v.a ON 1 = 1 WHEN MATCHED THEN DELETE",
            true,
        ),
        // Two names that differ in case only are two names on a server that tells them apart.
        (
            mssql,
            "MERGE t USING u AS T ON T.a = 1 WHEN MATCHED THEN DELETE",
            true,
        ),
        (
            mssql,
            "MERGE t USING u ON dbo.f(t.a).t.b = 1 WHEN MATCHED THEN DELETE",
            false,
        ),
        (
            mssql,
            "MERGE t USING u ON (u.f).t.a = 1 WHEN MATCHED THEN DELETE",
            true,
        ),
        (
            mssql,
            "MERGE t USING u ON t.f(1) = 1 WHEN MATCHED THEN DELETE",
            true,
        ),
        (
            mssql,
            "MERGE range USING u ON 1 = 1 WHEN MATCHED THEN DELETE",
            true,
        ),
        (
            mssql,
            "SELECT 1 MERGE t USING u ON 1 = 1 WHEN MATCHED THEN DELETE",
            true,
        ),
        (
            mssql,
            "IF 1 = 1 BEGIN MERGE t USING u ON 1 = 1 WHEN MATCHED THEN DELETE; END",
            true,
        ),
        (
            mssql,
            "INSERT INTO h SELECT a FROM (MERGE t USING u ON 1 = 1 WHEN MATCHED THEN DELETE OUTPUT deleted.a) AS m",
            true,
        ),
        (
            mssql,
            "MERGE t USING u ON 1 = 1 WHEN MATCHED THEN DELETE OUTPUT $action, deleted.*",
            true,
        ),
        (
            mssql,
            "SELECT * FROM t JOIN u ON t.a = u.a OPTION (MERGE JOIN, MERGE UNION)",
            false,
        ),
        (
            mssql,
            "ALTER PARTITION FUNCTION pf() MERGE RANGE (5)",
            false,
        ),
        (
            mssql,
            "CREATE PROCEDURE p AS MERGE t USING u ON 1 = 1 WHEN MATCHED THEN DELETE",
            false,
        ),
        (
            mssql,
            "SELECT 'MERGE t USING u ON 1 = 1 WHEN MATCHED THEN DELETE'",
            false,
        ),
    ]);
    assert!(wrong.is_empty(), "{wrong:#?}");
}

#[test]
fn a_merge_beside_another_unguarded_change_is_named_after_it() {
    use Unguarded::{DeleteWithoutWhere, MergeWithoutCondition};
    let found = [DeleteWithoutWhere, MergeWithoutCondition];
    let merge = "MERGE INTO t USING u ON 1 = 1 WHEN MATCHED THEN DELETE;";
    let pg = crate::classify::pg_classification(&format!("{merge} DELETE FROM t"));
    assert_eq!(pg.classification.unguarded, found);
    let mssql = crate::classify::mssql::mssql_classification(&format!("{merge} DELETE FROM t"));
    assert_eq!(mssql.unguarded, found);
}

/// Reading is one pass, so neither nesting nor repetition makes it slow or deep.
#[test]
fn a_hostile_text_is_read_in_one_pass() {
    for sql in [
        "MERGE ".repeat(200_000),
        "(MERGE t USING u ON ".repeat(50_000),
        "MERGE t USING u ON 1 = 1 WHEN MATCHED THEN DELETE ".repeat(20_000),
    ] {
        let start = std::time::Instant::now();
        super::super::mssql::merge_unguarded(&sql);
        assert!(start.elapsed() < std::time::Duration::from_secs(20));
    }
}

#[test]
fn the_kind_has_a_label_of_its_own() {
    assert_eq!(
        Unguarded::MergeWithoutCondition.label(),
        "MERGE without a condition"
    );
}
