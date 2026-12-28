use dbento_app::run_target::{run_range, statement_at};
use dbento_core::Engine::{Duckdb, Dynamodb, Libsql, Mssql, Mysql, Postgres, Sqlite, Surrealdb};

#[test]
fn the_caret_picks_the_statement_on_its_line() {
    let sql = "SELECT 1;\nSELECT 2;";
    for engine in [Sqlite, Postgres] {
        assert_eq!(statement_at(engine, sql, 0), Some(0..9));
        assert_eq!(
            statement_at(engine, sql, 9),
            Some(0..9),
            "right after the semicolon"
        );
        assert_eq!(statement_at(engine, sql, 10), Some(9..19));
        assert_eq!(statement_at(engine, sql, 19), Some(9..19));
    }
}

#[test]
fn blank_space_belongs_to_the_statement_on_its_line_else_the_next() {
    let sql = "SELECT 1;  \n\nSELECT 2;";
    for engine in [Sqlite, Postgres] {
        assert_eq!(statement_at(engine, sql, 10), Some(0..9));
        assert_eq!(statement_at(engine, sql, 12), Some(9..22));
    }
    assert_eq!(statement_at(Sqlite, "SELECT 1;\n\n", 11), Some(0..9));
    assert_eq!(statement_at(Sqlite, "SELECT 1", 3), Some(0..8));
    assert_eq!(statement_at(Sqlite, "", 0), None);
    assert_eq!(statement_at(Sqlite, "  -- c", 3), None);
}

#[test]
fn a_comment_belongs_by_the_newline_rule() {
    for engine in [Sqlite, Postgres] {
        // On the line of the first statement: the first statement.
        assert_eq!(
            statement_at(engine, "SELECT 1; -- c\nSELECT 2;", 12),
            Some(0..9)
        );
        // On a line of its own before the second: the second, with its comment.
        assert_eq!(
            statement_at(engine, "SELECT 1;\n-- next\nSELECT 2;", 12),
            Some(9..27)
        );
    }
    assert_eq!(
        statement_at(Sqlite, "SELECT 1; /* c */ SELECT 2;", 12),
        Some(0..9)
    );
}

#[test]
fn a_selection_runs_as_is_and_a_blank_one_falls_back_to_the_caret() {
    let sql = "SELECT 1; SELECT 2;";
    assert_eq!(run_range(Sqlite, sql, 10..19), Some(10..19));
    assert_eq!(run_range(Sqlite, sql, 0..8), Some(0..8));
    assert_eq!(run_range(Sqlite, sql, 9..10), Some(0..9));
    assert_eq!(
        run_range(Postgres, "SELECT $$;$$; SELECT 2", 2..2),
        Some(0..13)
    );
    assert_eq!(run_range(Sqlite, "", 0..0), None);
}

// The PRAGMA must not ride along with the statement before it.
#[test]
fn a_caret_in_text_only_duckdb_reads_runs_its_own_statement() {
    let sql = "SELECT 1a; PRAGMA threads=2; SELECT 1";
    assert_eq!(run_range(Duckdb, sql, 3..3), Some(0..10));
    assert_eq!(run_range(Duckdb, sql, 15..15), Some(10..28));
    assert_eq!(run_range(Duckdb, sql, 33..33), Some(28..37));
}

/// What a caret in `word` runs, as text.
fn runs(engine: dbento_core::Engine, sql: &str, word: &str) -> String {
    let caret = sql.find(word).unwrap() + 1;
    let range = statement_at(engine, sql, caret).unwrap();
    sql[range].trim().to_owned()
}

#[test]
fn a_comment_ends_at_a_lone_carriage_return_where_the_engine_ends_it() {
    for engine in [Postgres, Duckdb] {
        let sql = "SELECT 1; -- c\rDELETE FROM t";
        assert_eq!(runs(engine, sql, "SELECT"), "SELECT 1;", "{engine:?}");
        assert_eq!(
            runs(engine, sql, "DELETE"),
            "-- c\rDELETE FROM t",
            "{engine:?}"
        );
        let swapped = "DELETE FROM t; -- c\rSELECT 1";
        assert_eq!(runs(engine, swapped, "DELETE"), "DELETE FROM t;");
        assert_eq!(runs(engine, swapped, "SELECT"), "-- c\rSELECT 1");
    }
    let batches = "SELECT 1\nGO\n-- c\rDELETE FROM t";
    assert_eq!(runs(Mssql, batches, "SELECT"), "SELECT 1");
    assert_eq!(runs(Mssql, batches, "DELETE"), "-- c\rDELETE FROM t");
    let swapped = "DELETE FROM t\nGO\n-- c\rSELECT 1";
    assert_eq!(runs(Mssql, swapped, "DELETE"), "DELETE FROM t");
    assert_eq!(runs(Mssql, swapped, "SELECT"), "-- c\rSELECT 1");
}

// A SurrealDB unit starts at its first token, or at a comment before it that only some versions end
// there: one that reads on must see the comment, not the code behind it alone.
#[test]
fn a_surrealdb_comment_ends_at_every_line_end_it_knows() {
    for end in ['\n', '\r', '\u{85}', '\u{2028}', '\u{2029}'] {
        let lead = match end {
            '\n' => String::new(),
            _ => format!("-- c{end}"),
        };
        let sql = format!("RETURN 1; -- c{end}DELETE t");
        assert_eq!(runs(Surrealdb, &sql, "RETURN"), "RETURN 1;", "{end:?}");
        let delete = format!("{lead}DELETE t");
        assert_eq!(runs(Surrealdb, &sql, "DELETE"), delete, "{end:?}");
        let swapped = format!("DELETE t; -- c{end}RETURN 1");
        assert_eq!(runs(Surrealdb, &swapped, "DELETE"), "DELETE t;", "{end:?}");
        let ret = format!("{lead}RETURN 1");
        assert_eq!(runs(Surrealdb, &swapped, "RETURN"), ret, "{end:?}");
    }
}

#[test]
fn a_comment_runs_past_a_lone_carriage_return_elsewhere() {
    for (engine, first) in [
        (Sqlite, "SELECT 1;"),
        (Libsql, "SELECT 1;"),
        (Mysql, "SELECT 1"),
        (Dynamodb, "SELECT 1"),
    ] {
        let sql = "SELECT 1; -- c\rDELETE FROM t";
        assert_eq!(runs(engine, sql, "DELETE"), first, "{engine:?}");
    }
}

#[test]
fn a_carriage_return_before_a_newline_changes_nothing() {
    for engine in [Postgres, Duckdb, Sqlite, Libsql, Mysql, Dynamodb, Surrealdb] {
        let sql = "SELECT 1; -- c\r\nDELETE FROM t";
        assert!(runs(engine, sql, "SELECT").starts_with("SELECT 1"));
        assert!(runs(engine, sql, "c\r").starts_with("SELECT 1"));
        assert!(runs(engine, sql, "DELETE").ends_with("DELETE FROM t"));
    }
    let batches = "SELECT 1\r\nGO\r\n-- c\r\nDELETE FROM t";
    assert_eq!(runs(Mssql, batches, "SELECT"), "SELECT 1");
    assert_eq!(runs(Mssql, batches, "c\r"), "-- c\r\nDELETE FROM t");
    assert_eq!(runs(Mssql, batches, "DELETE"), "-- c\r\nDELETE FROM t");
}

#[cfg(not(target_os = "macos"))]
#[test]
fn key_hints_spell_the_bindings() {
    use dbento_app::keymap::{RUN_ALL_KEYS, RUN_STATEMENT_KEYS, key_hint};
    assert_eq!(key_hint(RUN_STATEMENT_KEYS), ["Ctrl", "\u{23CE}"]);
    assert_eq!(key_hint(RUN_ALL_KEYS), ["Ctrl", "Shift", "\u{23CE}"]);
}

#[cfg(not(target_os = "macos"))]
#[test]
fn arrow_keys_hint_as_arrows_and_other_keys_stay_upper_case() {
    use dbento_app::keymap::{NAV_BACK_KEYS, NAV_FORWARD_KEYS, key_hint, plus_keys};
    assert_eq!(plus_keys(NAV_BACK_KEYS), "Alt+\u{2190}");
    assert_eq!(plus_keys(NAV_FORWARD_KEYS), "Alt+\u{2192}");
    assert_eq!(key_hint("ctrl-delete"), ["Ctrl", "Del"]);
    assert_eq!(key_hint("f2"), ["F2"]);
}
