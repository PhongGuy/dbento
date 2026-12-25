//! What a PRAGMA may change on SQLite, and what the guard must leave alone.
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use crate::support::{Cell, Fixture, LONG, MANY, collect, run, sqlite_fixture, text};
use dbento_core::{
    AiLogin, Engine, ExecuteError, ExplainMode, Limits, RelationRef, Session, SessionOptions,
    TxnState, Writes, connect, explain_request,
};

/// Set for the child that asks for process-wide settings; unset, its test returns at once.
const CHILD: &str = "DBENTO_TEST_PRAGMA_CHILD";
const HANG: Duration = Duration::from_secs(60);

const HIDE: &str = "[connections.lite.ai]\nhidden = [\"t.email\"]\n";
const T: &str = "CREATE TABLE t(a INTEGER, email TEXT); INSERT INTO t VALUES (1, 'x'), (2, 'y')";

/// A table and a column named in Latin-1, which no Rust string can hold, beside plain ones.
const LATIN1: &str = "CREATE TABLE parent(id INTEGER PRIMARY KEY);
    CREATE TABLE child(id INTEGER PRIMARY KEY, p INTEGER REFERENCES parent(id));
    CREATE TABLE cafX(id INTEGER PRIMARY KEY, p INTEGER REFERENCES parent(id));
    CREATE TABLE cols(id INTEGER PRIMARY KEY, naXme TEXT);
    INSERT INTO parent VALUES (1), (2); INSERT INTO cafX VALUES (1, 1);
    PRAGMA writable_schema = ON;
    UPDATE sqlite_schema SET
        name = CAST(unhex(replace(hex(name), '58', 'E9')) AS TEXT),
        tbl_name = CAST(unhex(replace(hex(tbl_name), '58', 'E9')) AS TEXT),
        sql = CAST(unhex(replace(hex(sql), '58', 'E9')) AS TEXT)
        WHERE name IN ('cafX', 'cols');";

async fn within<T>(f: impl Future<Output = T>) -> T {
    tokio::time::timeout(HANG, f).await.expect("in time")
}

fn read_only() -> SessionOptions {
    let mut o = SessionOptions::default();
    o.force_read_only = true;
    o
}

async fn ai_session(fx: &Fixture, read_only: bool) -> Session {
    let mut o = SessionOptions::default();
    o.force_read_only = read_only;
    o.ai = Some(AiLogin::new(None));
    let conn = fx.ws.declared("lite").unwrap();
    connect(&fx.ws, conn, None, o).await.unwrap()
}

/// The first value `sql` reads, its one statement run alone.
async fn read(s: &mut Session, sql: &str) -> Cell {
    let ran = run(s, sql, Limits::default()).await.remove(0);
    let ran = ran.unwrap_or_else(|e| panic!("{sql:?}: {e}"));
    ran.rows.into_iter().next().unwrap().remove(0)
}

/// How the last statement of `sql` ended.
async fn end(s: &mut Session, sql: &str) -> Result<(), ExecuteError> {
    let last = run(s, sql, Limits::default()).await.pop().unwrap();
    last.map(|_| ())
}

/// Asserts `sql` is refused as unsupported for the reason `says`.
async fn refused(s: &mut Session, sql: &str, says: &str) {
    match end(s, sql).await {
        Err(ExecuteError::Unsupported { reason }) if reason.contains(says) => {}
        other => panic!("{sql:?}: {other:?}"),
    }
}

const PROCESS: &str = "changes SQLite for the whole app, so Dbento does not run it";
const SETTING: &str = "changes a session setting, which a read-only session refuses; without a \
                       value it reads the setting";

/// Runs `child_asks_for_process_wide_settings` in a process of its own: one setting that got
/// through would starve every later SQLite test of this one.
#[test]
fn no_session_sets_what_the_whole_process_shares() {
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args(["sqlite_pragma::child_asks_for_process_wide_settings"])
        .args(["--exact", "--nocapture", "--test-threads=1"])
        .env(CHILD, "1")
        .stdin(Stdio::null())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + 2 * HANG;
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("the child did not end in time");
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    assert!(status.success(), "{status}");
}

#[tokio::test]
async fn child_asks_for_process_wide_settings() {
    if std::env::var_os(CHILD).is_none() {
        return;
    }
    let test = async {
        let plain = sqlite_fixture(T, "");
        let hiding = sqlite_fixture(T, HIDE);
        let mut sessions = [
            plain.session(SessionOptions::default()).await,
            plain.session(read_only()).await,
            ai_session(&hiding, false).await,
            ai_session(&hiding, true).await,
        ];
        for s in &mut sessions {
            for (name, value) in [
                ("hard_heap_limit", "200000"),
                ("soft_heap_limit", "200000"),
                ("temp_store_directory", "'/tmp'"),
                ("data_store_directory", "'/tmp'"),
            ] {
                for sql in [
                    format!("PRAGMA {name} = {value}"),
                    format!("PRAGMA {name}({value})"),
                    format!("PRAGMA {name} = ''"),
                    format!("EXPLAIN PRAGMA {name} = {value}"),
                    format!("EXPLAIN QUERY PLAN PRAGMA {name} = {value}"),
                    format!(
                        "\u{feff}pragma/**/main . \"{}\" = {value}",
                        name.to_uppercase()
                    ),
                    format!("SELECT 1; PRAGMA {name} = {value}"),
                ] {
                    refused(s, &sql, PROCESS).await;
                }
            }
            assert_eq!(read(s, "PRAGMA hard_heap_limit").await, text("0"));
            assert_eq!(read(s, "PRAGMA soft_heap_limit").await, text("0"));
            let sort = "WITH RECURSIVE r(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM r \
                        WHERE x < 5000) SELECT x, printf('%0900d', x) p FROM r ORDER BY p DESC";
            assert_eq!(read(s, sort).await, text("5000"));
        }
    };
    within(test).await;
}

#[tokio::test]
async fn a_read_only_session_refuses_a_setting_and_keeps_its_value() {
    let fx = sqlite_fixture(T, "");
    let mut s = fx.session(read_only()).await;
    for (name, value) in [
        ("cache_size", "7"),
        ("locking_mode", "EXCLUSIVE"),
        ("busy_timeout", "1"),
        ("query_only", "0"),
        ("trusted_schema", "0"),
    ] {
        let bare = format!("PRAGMA {name}");
        let before = read(&mut s, &bare).await;
        for sql in [
            format!("PRAGMA {name} = {value}"),
            format!("PRAGMA {name}({value})"),
            format!("PRAGMA {name} = ''"),
            format!("pragma \"{}\" = {value}", name.to_uppercase()),
            format!("/* c */ PRAGMA/**/main.[{name}] = {value}"),
            format!("\u{feff}PRAGMA \x0b{name} = {value}"),
            format!("EXPLAIN PRAGMA {name} = {value}"),
            format!("SELECT 1; PRAGMA {name} = {value}"),
        ] {
            refused(&mut s, &sql, SETTING).await;
            assert_eq!(read(&mut s, &bare).await, before, "{sql:?}");
        }
    }
    let e = end(&mut s, "PRAGMA Cache_Size = 7").await.unwrap_err();
    assert_eq!(
        e.to_string(),
        format!("unsupported: PRAGMA cache_size = ... {SETTING}")
    );
}

/// SQLite writes the default to the file as it runs, but sets the live size while compiling.
#[tokio::test]
async fn the_default_cache_size_does_not_change_the_live_one_in_a_read_only_session() {
    let fx = sqlite_fixture(T, "");
    let mut s = fx.session(read_only()).await;
    let before = read(&mut s, "PRAGMA cache_size").await;
    for sql in [
        "PRAGMA default_cache_size = 5",
        "EXPLAIN PRAGMA default_cache_size = 5",
    ] {
        let end = end(&mut s, sql).await;
        let after = read(&mut s, "PRAGMA cache_size").await;
        assert_eq!(after, before, "{sql}: {end:?}");
        assert!(
            matches!(end, Err(ExecuteError::Unsupported { .. })),
            "{sql}: {end:?}"
        );
    }
}

/// Only WAL and DELETE are properties of the file, which the read-only open keeps as it is; the
/// other modes last for the session, abbreviations included.
#[tokio::test]
async fn a_read_only_session_keeps_its_journal_mode() {
    for mode in ["delete", "wal"] {
        let fx = sqlite_fixture(&format!("{T}; PRAGMA journal_mode = {mode}"), "");
        let mut s = fx.session(read_only()).await;
        let session_only = [
            "OFF", "OF", "MEMORY", "mem", "TRUNCATE", "PERSIST", "''", "nope", "WA",
        ];
        for value in session_only {
            for sql in [
                format!("PRAGMA journal_mode = {value}"),
                format!("EXPLAIN PRAGMA main.journal_mode({value})"),
            ] {
                let end = end(&mut s, &sql).await;
                let after = read(&mut s, "PRAGMA journal_mode").await;
                assert_eq!(after, text(mode), "{sql}: {end:?}");
                assert!(
                    matches!(&end, Err(ExecuteError::Unsupported { reason })
                        if reason.contains("unless the value is WAL or DELETE")),
                    "{sql}: {end:?}"
                );
            }
        }
        for value in ["WAL", "Wal", "DELETE", "'delete'"] {
            for sql in [
                format!("PRAGMA journal_mode = {value}"),
                format!("EXPLAIN PRAGMA journal_mode = {value}"),
            ] {
                let end = end(&mut s, &sql).await;
                assert!(
                    !matches!(end, Err(ExecuteError::Unsupported { .. })),
                    "{sql}: {end:?}"
                );
                let after = read(&mut s, "PRAGMA journal_mode").await;
                assert_eq!(after, text(mode), "{sql}: {end:?}");
            }
        }
        s.close().await.unwrap();
        assert_eq!(fx.text("PRAGMA journal_mode"), mode);
    }
}

/// A request's text is public, so `explain` can be handed what `explain_request` refuses.
#[tokio::test]
async fn an_explain_request_built_by_hand_sets_nothing_in_a_read_only_session() {
    let fx = sqlite_fixture(T, "");
    let mut s = fx.session(read_only()).await;
    let before = read(&mut s, "PRAGMA cache_size").await;
    let mut request =
        explain_request(Engine::Sqlite, "SELECT 1", ExplainMode::Plan).expect("a read");
    request.sql = "EXPLAIN PRAGMA cache_size = 7".to_owned();
    let end = s.explain(&request).await.map(|_| ());
    assert_eq!(read(&mut s, "PRAGMA cache_size").await, before, "{end:?}");
    assert!(
        matches!(end, Err(ExecuteError::Unsupported { .. })),
        "{end:?}"
    );
}

#[tokio::test]
async fn a_read_only_session_does_not_lock_a_writer_out() {
    let fx = sqlite_fixture(T, "");
    let mut s = fx.session(read_only()).await;
    let _ = end(&mut s, "PRAGMA locking_mode = EXCLUSIVE").await;
    read(&mut s, "SELECT count(*) FROM t").await;
    let other = rusqlite::Connection::open(fx.db_path()).unwrap();
    other.busy_timeout(Duration::from_millis(50)).unwrap();
    other.execute("INSERT INTO t VALUES (3, 'z')", []).unwrap();
}

#[tokio::test]
async fn pragmas_that_read_still_answer_in_a_read_only_session() {
    let fx = sqlite_fixture(
        "CREATE TABLE t(a INTEGER PRIMARY KEY, b REFERENCES u(c)); CREATE TABLE u(c PRIMARY KEY); \
         CREATE INDEX i ON t(b); CREATE VIRTUAL TABLE f USING fts5(x); \
         INSERT INTO f VALUES ('hello'); PRAGMA user_version = 3; \
         CREATE VIEW limits AS SELECT * FROM pragma_hard_heap_limit",
        HIDE_NOTHING,
    );
    let ai = ai_session(&fx, true).await;
    for mut s in [fx.session(read_only()).await, ai] {
        for (sql, want) in [
            ("PRAGMA table_info(t)", "0"),
            ("PRAGMA main.table_xinfo('t')", "0"),
            ("PRAGMA table_list(t)", "main"),
            ("PRAGMA index_list = t", "0"),
            ("PRAGMA index_info(i)", "0"),
            ("PRAGMA foreign_key_list(t)", "0"),
            ("PRAGMA integrity_check(5)", "ok"),
            ("PRAGMA quick_check(t)", "ok"),
            ("PRAGMA user_version", "3"),
            ("SELECT name FROM pragma_table_list('t')", "t"),
            ("SELECT name FROM pragma_table_info('t') WHERE pk = 1", "a"),
            ("SELECT * FROM limits", "0"),
            ("SELECT x FROM f WHERE f MATCH 'hello'", "hello"),
            (
                "SELECT 'PRAGMA cache_size = 7' -- PRAGMA cache_size = 7",
                "PRAGMA cache_size = 7",
            ),
            ("SELECT /* pragma cache_size = 7 */ 1", "1"),
        ] {
            assert_eq!(read(&mut s, sql).await, text(want), "{sql:?}");
        }
        assert!(
            end(&mut s, "EXPLAIN QUERY PLAN SELECT * FROM t")
                .await
                .is_ok()
        );
        let t = RelationRef::new("main", "t");
        assert_eq!(s.columns(&t).await.unwrap().len(), 2);
        assert_eq!(s.foreign_keys(&t).await.unwrap().len(), 1);
        assert!(s.relation_objects(&t).await.is_ok());
        assert!(s.edit_target(&t).await.is_ok());
        assert!(s.relations("main").await.is_ok());
        s.close().await.unwrap();
    }
}

const HIDE_NOTHING: &str = "[connections.lite.ai]\nhidden = [\"u.c\"]\n";

#[tokio::test]
async fn a_writable_session_keeps_the_connection_and_file_settings() {
    let fx = sqlite_fixture(T, HIDE);
    let ai = ai_session(&fx, false).await;
    for mut s in [fx.session(SessionOptions::default()).await, ai] {
        for (set, read_back, want) in [
            ("PRAGMA cache_size = 7", "PRAGMA cache_size", "7"),
            ("PRAGMA user_version = 5", "PRAGMA user_version", "5"),
            ("PRAGMA foreign_keys = 1", "PRAGMA foreign_keys", "1"),
        ] {
            end(&mut s, set).await.unwrap();
            assert_eq!(read(&mut s, read_back).await, text(want), "{set}");
        }
        end(
            &mut s,
            "CREATE TABLE n(a); ALTER TABLE n ADD COLUMN b; DROP TABLE n",
        )
        .await
        .unwrap();
        s.close().await.unwrap();
    }
}

#[tokio::test]
async fn a_file_writer_is_left_for_the_database_to_refuse() {
    let fx = sqlite_fixture(T, "");
    let mut s = fx.session(read_only()).await;
    for sql in [
        "PRAGMA user_version = 5",
        "PRAGMA application_id = 5",
        "PRAGMA schema_version = 5",
    ] {
        let e = end(&mut s, sql).await.unwrap_err();
        assert!(
            matches!(e, ExecuteError::ReadOnlyViolation { .. }),
            "{sql}: {e}"
        );
    }
    for sql in [
        "PRAGMA auto_vacuum = 1",
        "PRAGMA journal_mode = WAL",
        "PRAGMA incremental_vacuum(1)",
        "PRAGMA wal_checkpoint(FULL)",
        "PRAGMA optimize(-1)",
    ] {
        let r = end(&mut s, sql).await;
        assert!(
            !matches!(r, Err(ExecuteError::Unsupported { .. })),
            "{sql}: {r:?}"
        );
    }
    assert_eq!(fx.count("PRAGMA user_version"), 0);
    assert_eq!(fx.count("PRAGMA auto_vacuum"), 0);
    assert_eq!(fx.text("PRAGMA journal_mode"), "delete");
    assert_eq!(fx.count("SELECT count(*) FROM sqlite_schema"), 1);
}

/// The reads are admitted by name, so a pragma a later SQLite adds with an argument must be
/// looked at before it may be used in a read-only session.
#[tokio::test]
async fn every_pragma_that_takes_an_argument_to_read_is_admitted() {
    let fx = sqlite_fixture(T, "");
    let mut s = fx.session(read_only()).await;
    let sql = "SELECT l.name FROM pragma_pragma_list AS l \
               JOIN pragma_table_xinfo('pragma_' || l.name) AS c WHERE c.name = 'arg' ORDER BY 1";
    let ran = run(&mut s, sql, Limits::default()).await.remove(0).unwrap();
    assert!(ran.rows.len() >= 10, "{:?}", ran.rows);
    for row in ran.rows {
        let Cell::Text(name) = &row[0] else {
            panic!("{row:?}")
        };
        let r = end(&mut s, &format!("PRAGMA {name}('t')")).await;
        assert!(
            !matches!(r, Err(ExecuteError::Unsupported { .. })),
            "{name}: {r:?}"
        );
    }
}

#[tokio::test]
async fn hidden_columns_stay_refused_in_their_own_words_after_a_pragma_was() {
    let fx = sqlite_fixture(T, HIDE);
    for read_only in [true, false] {
        let mut s = ai_session(&fx, read_only).await;
        for before in [
            "PRAGMA hard_heap_limit = ''",
            "PRAGMA table_info(t)",
            "SELECT 'pragma'",
        ] {
            let _ = end(&mut s, before).await;
            for sql in ["SELECT email FROM t", "SELECT email FROM t -- pragma"] {
                let e = end(&mut s, sql).await.unwrap_err();
                assert!(
                    e.to_string().contains("t.email is prohibited"),
                    "{sql}: {e}"
                );
            }
            let e = end(&mut s, "ALTER TABLE t RENAME TO u").await.unwrap_err();
            assert!(matches!(e, ExecuteError::Database { .. }), "{e}");
        }
    }
}

/// Looking ahead for the last statement compiles the next one too, and its refusal must not
/// name the error of the statement that runs.
#[tokio::test]
async fn a_refusal_found_by_looking_ahead_labels_no_other_error() {
    let fx = sqlite_fixture(T, HIDE);
    let ai = ai_session(&fx, true).await;
    for mut s in [fx.session(read_only()).await, ai] {
        let mut script = s.script("SELECT abs(-9223372036854775808); PRAGMA cache_size = 7");
        let mut first = script.next().await.unwrap().unwrap();
        assert!(!first.is_last().await);
        let e = first
            .execute(Limits::default())
            .await
            .err()
            .expect("an overflow");
        assert!(e.to_string().contains("integer overflow"), "{e}");
        let e = script.next().await.unwrap().map(|_| ()).unwrap_err();
        assert!(matches!(e, ExecuteError::Unsupported { .. }), "{e}");
    }
}

/// Everything below reads or writes beside a name that is not UTF-8.
async fn works_beside_latin1(s: &mut Session, after: &str) {
    let child = RelationRef::new("main", "child");
    let keys = s.foreign_keys(&child).await;
    assert_eq!(keys.map(|k| k.len()).ok(), Some(1), "after {after}");
    assert!(s.relation_objects(&child).await.is_ok(), "after {after}");
    for sql in [
        "DELETE FROM parent WHERE id = 99",
        "UPDATE parent SET id = 5 WHERE id = 99",
        "ANALYZE",
        "VACUUM",
        "SELECT id FROM cols",
    ] {
        let r = end(s, sql).await;
        assert!(r.is_ok(), "{sql:?} after {after}: {r:?}");
    }
}

#[tokio::test]
async fn a_file_with_names_outside_utf_8_works_before_and_after_a_guarded_script() {
    let fx = sqlite_fixture(LATIN1, "");
    let test = async {
        let mut s = fx.session(SessionOptions::default()).await;
        works_beside_latin1(&mut s, "opening").await;
        end(&mut s, "PRAGMA user_version").await.unwrap();
        works_beside_latin1(&mut s, "a pragma that ran").await;
        let long = format!("{LONG} -- pragma");
        let many = format!("{MANY} -- pragma");
        assert!(
            end(&mut s, "SELECT nope FROM parent -- pragma")
                .await
                .is_err()
        );
        works_beside_latin1(&mut s, "a failed prepare").await;
        assert!(end(&mut s, "SELECT 1; PRAGMA nope(").await.is_err());
        works_beside_latin1(&mut s, "a syntax error").await;
        assert!(end(&mut s, "PRAGMA hard_heap_limit = ''").await.is_err());
        works_beside_latin1(&mut s, "a refusal").await;

        let handle = s.cancel_handle();
        let canceller = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(100)).await;
            handle.cancel();
        });
        let r = end(&mut s, &long).await;
        assert!(matches!(r, Err(ExecuteError::Cancelled)), "{r:?}");
        canceller.await.unwrap();
        works_beside_latin1(&mut s, "a cancel").await;

        let mut script = s.script(&many);
        let pending = script.next().await.unwrap().unwrap();
        let mut stream = pending.execute(Limits::default()).await.unwrap();
        assert!(stream.next_batch().await.unwrap().is_some());
        drop(stream);
        drop(script);
        works_beside_latin1(&mut s, "a dropped stream").await;

        let mut script = s.script(&many);
        script.next().await.unwrap().unwrap().skip();
        drop(script);
        works_beside_latin1(&mut s, "a skipped statement").await;
    };
    within(test).await;
}

#[tokio::test]
async fn a_guarded_script_leaves_an_open_transaction_and_its_temp_table_alone() {
    let fx = sqlite_fixture(T, "");
    let mut s = fx.session(SessionOptions::default()).await;
    s.begin().await.unwrap();
    end(
        &mut s,
        "CREATE TEMP TABLE scratch(a); INSERT INTO scratch VALUES (7); INSERT INTO t VALUES (3, 'z')",
    )
    .await
    .unwrap();
    end(&mut s, "PRAGMA table_info(t)").await.unwrap();
    assert!(end(&mut s, "PRAGMA hard_heap_limit = ''").await.is_err());
    assert_eq!(s.transaction_state(), TxnState::Open);
    assert_eq!(read(&mut s, "SELECT a FROM scratch").await, text("7"));
    assert_eq!(read(&mut s, "SELECT count(*) FROM t").await, text("3"));
    s.commit().await.unwrap();
    assert_eq!(fx.count("SELECT count(*) FROM t"), 3);
}

/// The guard is on only for text that names a pragma, so no other text may set one.
#[tokio::test]
async fn nothing_sets_a_pragma_without_naming_it() {
    let fx = sqlite_fixture(T, "");
    let mut s = fx.session(read_only()).await;
    let before = read(&mut s, "PRAGMA cache_size").await;
    for sql in [
        "PRAG\0MA cache_size = 7",
        "PRAG\u{feff}MA cache_size = 7",
        "PRAG/**/MA cache_size = 7",
        "PRAG\x0bMA cache_size = 7",
        "SELECT 1;\0PRAGMA cache_size = 7",
    ] {
        let _ = run(&mut s, sql, Limits::default()).await;
        assert_eq!(read(&mut s, "PRAGMA cache_size").await, before, "{sql:?}");
    }
    let mut w = fx.session(SessionOptions::default()).await;
    let trigger = "CREATE TRIGGER tr AFTER INSERT ON t BEGIN PRAGMA cache_size = 7; END";
    let e = run(&mut w, trigger, Limits::default())
        .await
        .remove(0)
        .err();
    let e = e.expect("a trigger holds no pragma").to_string();
    assert!(e.contains("syntax error"), "{e}");
}

/// SQLite applies a setting as it compiles it, so looking ahead for the last statement must
/// not apply the next one's before its turn.
#[tokio::test]
async fn looking_ahead_does_not_apply_the_next_setting() {
    let fx = sqlite_fixture(T, HIDE);
    let ai = ai_session(&fx, false).await;
    for mut s in [fx.session(SessionOptions::default()).await, ai] {
        let mut script = s.script("INSERT INTO t VALUES (3, 'z'); PRAGMA query_only = 1");
        let mut first = script.next().await.unwrap().unwrap();
        assert!(!first.is_last().await);
        assert!(!first.is_last().await, "asked twice, answered the same");
        collect(first, Limits::default())
            .await
            .expect("the setting after it is not in force yet");
        drop(script);
        assert_eq!(read(&mut s, "PRAGMA query_only").await, text("0"));

        let mut script = s.script("SELECT 1; PRAGMA query_only(1); SELECT 2");
        let mut first = script.next().await.unwrap().unwrap();
        assert!(!first.is_last().await);
        first.skip();
        drop(script);
        assert_eq!(read(&mut s, "PRAGMA query_only").await, text("0"));
    }
    assert_eq!(fx.count("SELECT count(*) FROM t WHERE a = 3"), 2);
}

#[tokio::test]
async fn a_setting_is_the_last_statement_when_nothing_follows_it() {
    let fx = sqlite_fixture(T, "");
    let mut s = fx.session(SessionOptions::default()).await;
    for (sql, want) in [
        ("PRAGMA cache_size = 7", &[true][..]),
        ("SELECT 1; PRAGMA cache_size = 7; -- end", &[false, true]),
        ("PRAGMA cache_size = 7; SELECT 1", &[false, true]),
        ("SELECT 1; PRAGMA table_info(t)", &[false, true]),
        (
            "PRAGMA cache_size = 7; PRAGMA cache_size = 8; PRAGMA cache_size",
            &[false, false, true],
        ),
    ] {
        let mut script = s.script(sql);
        let mut last = Vec::new();
        while let Some(next) = script.next().await {
            let mut pending = next.unwrap();
            last.push(pending.is_last().await);
            collect(pending, Limits::default()).await.unwrap();
        }
        assert_eq!(last, want, "{sql}");
    }
    // Asked only at the end, the look-ahead still catches up over the settings handed out.
    let mut script = s.script("PRAGMA cache_size = 7; PRAGMA cache_size = 8");
    script.next().await.unwrap().unwrap().skip();
    assert!(script.next().await.unwrap().unwrap().is_last().await);
    drop(script);
    assert_eq!(read(&mut s, "PRAGMA cache_size").await, text("8"));
}

/// A pragma that writes the file asks first, so answering no must leave the file as it was.
/// `default_cache_size` is the exception: it sets the live cache size while compiling.
#[tokio::test]
async fn a_pragma_that_writes_the_file_changes_nothing_until_it_runs() {
    let fx = sqlite_fixture(T, "");
    let mut s = fx.session(SessionOptions::default()).await;
    let before = std::fs::read(fx.db_path()).unwrap();
    for (name, value) in [
        ("user_version", "5"),
        ("application_id", "5"),
        ("schema_version", "9"),
        ("journal_mode", "WAL"),
        ("journal_mode", "OFF"),
        ("optimize", "-2"),
        ("default_cache_size", "9"),
    ] {
        let reads = format!("PRAGMA {name}");
        // `PRAGMA optimize` answers no row, so only the file tells of it.
        let was = match name {
            "optimize" => None,
            _ => Some(read(&mut s, &reads).await),
        };
        let sql = format!("PRAGMA {name} = {value}");
        let mut script = s.script(&sql);
        let pending = script.next().await.unwrap().unwrap();
        assert_eq!(pending.classification().writes, Writes::Yes, "{sql}");
        pending.skip();
        drop(script);
        if was.is_some() {
            assert_eq!(Some(read(&mut s, &reads).await), was, "{sql}");
        }
        assert_eq!(std::fs::read(fx.db_path()).unwrap(), before, "{sql}");
    }
}

/// SQLite's authorizer reaches Dbento through a wrapper that can only pass on UTF-8, so beside
/// hidden columns such a statement is refused, in words that say why.
#[tokio::test]
async fn a_name_outside_utf_8_beside_hidden_columns_is_refused_in_words_that_say_so() {
    let fx = sqlite_fixture(LATIN1, "[connections.lite.ai]\nhidden = [\"child.p\"]\n");
    for read_only in [true, false] {
        let mut s = ai_session(&fx, read_only).await;
        for sql in ["SELECT * FROM cols", "DELETE FROM parent WHERE id = 99"] {
            let e = end(&mut s, sql).await.unwrap_err();
            assert_eq!(
                e.to_string(),
                "unsupported: a name in this file is not UTF-8, so Dbento cannot check this \
                 statement",
                "{sql}"
            );
            let e = end(&mut s, "SELECT p FROM child").await.unwrap_err();
            assert!(e.to_string().contains("child.p is prohibited"), "{e}");
            let e = end(&mut s, "ATTACH '' AS aux").await.unwrap_err();
            assert!(!e.to_string().contains("UTF-8"), "{e}");
        }
        assert_eq!(read(&mut s, "SELECT id FROM parent").await, text("1"));
    }
}
