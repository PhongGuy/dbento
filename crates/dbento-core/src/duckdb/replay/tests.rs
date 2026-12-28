use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use ::duckdb::Connection;

use super::{CHANGES, changing_call, check, judge};
use crate::duckdb::cancel::DuckCancel;
use crate::session::ExecuteError;

/// The table functions and table macros that only read, or make rows of their own.
const READS: &[&str] = &[
    "arrow_scan",
    "arrow_scan_dumb",
    "duckdb_approx_database_count",
    "duckdb_available_metrics",
    "duckdb_columns",
    "duckdb_connection_count",
    "duckdb_constraints",
    "duckdb_coordinate_systems",
    "duckdb_databases",
    "duckdb_dependencies",
    "duckdb_dialects",
    "duckdb_eviction_queues",
    "duckdb_extension_repositories",
    "duckdb_extensions",
    "duckdb_external_file_cache",
    "duckdb_external_resource_types",
    "duckdb_external_resources",
    "duckdb_functions",
    "duckdb_grammar_extensions",
    "duckdb_indexes",
    "duckdb_keywords",
    "duckdb_live_query_metrics",
    "duckdb_log_contexts",
    "duckdb_logs",
    "duckdb_logs_parsed",
    "duckdb_memory",
    "duckdb_optimizers",
    "duckdb_prepared_statements",
    "duckdb_profiling_settings",
    "duckdb_schemas",
    "duckdb_secret_type_parameters",
    "duckdb_secret_types",
    "duckdb_secrets",
    "duckdb_sequences",
    "duckdb_settings",
    "duckdb_table_sample",
    "duckdb_tables",
    "duckdb_temporary_files",
    "duckdb_triggers",
    "duckdb_types",
    "duckdb_variables",
    "duckdb_views",
    "generate_series",
    "glob",
    "histogram",
    "histogram_values",
    "pragma_collations",
    "pragma_database_size",
    "pragma_metadata_info",
    "pragma_platform",
    "pragma_show",
    "pragma_storage_info",
    "pragma_table_info",
    "pragma_user_agent",
    "pragma_version",
    "query",
    "query_table",
    "range",
    "read_blob",
    "read_csv",
    "read_csv_auto",
    "read_duckdb",
    "read_single_csv_file",
    "read_text",
    "repeat",
    "repeat_row",
    "seq_scan",
    "sniff_csv",
    "summary",
    "test_all_types",
    "test_vector_types",
    "unnest",
    "which_secret",
];

/// The json extension is not bundled, so DuckDB lists none of its functions here and this one
/// is listed by hand. Bundling json makes the alarm below ask about the others.
const NOT_LOADED: &str = "json_execute_serialized_sql";

/// Goes off when a DuckDB update brings or drops a table function.
#[test]
fn every_table_function_is_sorted_by_what_it_does_to_the_session() {
    let conn = Connection::open_in_memory().unwrap();
    let mut st = conn
        .prepare(
            "SELECT DISTINCT function_name FROM duckdb_functions() \
             WHERE function_type IN ('table', 'table_macro')",
        )
        .unwrap();
    let found: BTreeSet<String> = st
        .query_map([], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    let sorted: BTreeSet<String> = CHANGES
        .iter()
        .chain(READS)
        .filter(|name| **name != NOT_LOADED)
        .map(|name| (*name).to_owned())
        .collect();
    let new: Vec<_> = found.difference(&sorted).collect();
    assert!(
        new.is_empty(),
        "sort {new:?}: into CHANGES when a rollback leaves what it does, else into READS"
    );
    let gone: Vec<_> = sorted.difference(&found).collect();
    assert!(gone.is_empty(), "DuckDB has no {gone:?} any more");
    let both: Vec<_> = CHANGES.iter().filter(|n| READS.contains(n)).collect();
    assert!(both.is_empty(), "{both:?} is in both halves");
    assert!(CHANGES.contains(&NOT_LOADED));
}

#[test]
fn a_listed_name_counts_only_right_before_a_parenthesis() {
    let calls = [
        "FROM enable_logging()",
        "FROM Enable_Logging /* a */ -- b\n ('x')",
        "FROM \"ENABLE_logging\"()",
        "FROM `enable_logging`()",
        "FROM system.main.enable_logging()",
        "FROM\u{a0}enable_logging\u{a0}()",
        "PIVOT (FROM enable_logging()) ON a",
    ];
    for sql in calls {
        assert_eq!(changing_call(sql), Some("enable_logging"), "{sql}");
    }
    let others = [
        "SELECT 1 AS enable_logging",
        "SELECT enable_logging, (1) FROM t",
        "SELECT 'enable_logging()'",
        "SELECT 1 -- enable_logging()",
        "FROM my_enable_logging()",
    ];
    for sql in others {
        assert_eq!(changing_call(sql), None, "{sql}");
    }
}

fn refusal(ran: Result<(), ExecuteError>) -> Option<String> {
    match ran {
        Err(ExecuteError::ReadOnlyViolation {
            message,
            saved_nothing,
            ..
        }) => {
            assert!(saved_nothing, "it was never run: {message}");
            Some(message)
        }
        Ok(()) => None,
        Err(e) => panic!("{e:?}"),
    }
}

#[test]
fn a_plan_is_judged_by_the_names_on_its_own_lines() {
    let plan = |name: &str| format!("[\n  {{\n    \"name\": \"{name}\",\n  }}\n]\n");
    for name in [
        "ENABLE_LOGGING",
        "enable_logging",
        "ENABLE_LOGGING ",
        "ENABLE_LOGGING a.b",
        "ENABLE_LOGGING\\nx",
    ] {
        let why = refusal(judge(&plan(name))).unwrap_or_else(|| panic!("{name:?} passed"));
        assert!(why.contains("enable_logging()"), "{why}");
    }
    let second = plan("PROJECTION") + &plan("CHECKPOINT");
    assert!(refusal(judge(&second)).is_some(), "the second row");
    let hidden = refusal(judge(&plan("SECURE_VIEW"))).unwrap();
    assert!(hidden.contains("secure view"), "{hidden}");
    for blind in ["", "[]", "{\"name\":\"PROJECTION\"}"] {
        assert!(refusal(judge(blind)).is_some(), "{blind:?} names nothing");
    }
    let quoted = plan("PROJECTION") + "\"Projections\": \"\\\"name\\\": \\\"ENABLE_LOGGING\\\"\"";
    assert_eq!(refusal(judge(&quoted)), None);
    assert_eq!(refusal(judge(&plan("CHECKPOINT_SCAN"))), None);
}

/// `check` as a re-run calls it, inside its transaction.
fn checked(conn: &Connection, text: &str) -> Result<(), ExecuteError> {
    let cancel = DuckCancel::start(Duration::from_secs(3600)).unwrap();
    let generation = cancel.next_generation();
    cancel.begin(generation, None, Arc::new(|| {})).unwrap();
    conn.execute_batch("BEGIN TRANSACTION READ ONLY").unwrap();
    let ran = check(conn, &cancel, text);
    let _ = conn.execute_batch("ROLLBACK");
    cancel.end();
    cancel.shut();
    ran
}

#[test]
fn a_statement_whose_plan_cannot_be_read_is_refused() {
    let conn = Connection::open_in_memory().unwrap();
    // DuckDB prepares this, but has no way to explain it.
    let why = refusal(checked(&conn, "USE main"));
    assert!(why.is_some());
    // The no-break space is kept behind the comment's quote and stripped without it, so the
    // explained statement would read otherwise alone.
    let why = refusal(checked(
        &conn,
        "EXPLAIN /* ' */ ANALYZE SELECT 1 AS a\u{a0}b",
    ));
    assert!(why.is_some());
}

#[test]
fn an_analyzed_statement_is_the_one_explained() {
    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch("CREATE VIEW v AS FROM enable_logging()")
        .unwrap();
    for sql in [
        "EXPLAIN ANALYZE FROM v",
        "EXPLAIN (FORMAT json, ANALYZE) FROM v",
        "explain/**/analyse(FROM v)",
    ] {
        assert!(refusal(checked(&conn, sql)).is_some(), "{sql}");
    }
    for sql in ["EXPLAIN FROM v", "EXPLAIN (FORMAT json) FROM v"] {
        assert!(checked(&conn, sql).is_ok(), "{sql}");
    }
}
