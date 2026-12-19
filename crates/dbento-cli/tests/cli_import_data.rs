//! `dbento import-data`: a file into a table in one transaction, committed on `--yes` or a
//! terminal's yes and rolled back otherwise.
use crate::common::{count, dbento, sqlite_ws, write_tree};

const T: &str = "CREATE TABLE t(id INTEGER PRIMARY KEY, name TEXT, n INTEGER)";

/// `dbento import-data lite t <file> <extra>` in `ws` after writing `text` to `file`.
fn import(
    ws: &tempfile::TempDir,
    file: &str,
    text: &str,
    extra: &[&str],
    tty: Option<&str>,
) -> std::process::Output {
    std::fs::write(ws.path().join(file), text).unwrap();
    let mut cmd = dbento();
    cmd.current_dir(ws.path())
        .args(["import-data", "lite", "t", file])
        .args(extra);
    if let Some(answer) = tty {
        cmd.env("DBENTO_TEST_ASSUME_TTY", "1").write_stdin(answer);
    }
    cmd.output().unwrap()
}

fn stderr(out: &std::process::Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

fn rows(ws: &tempfile::TempDir) -> String {
    let c = rusqlite::Connection::open(ws.path().join("data/app.db")).unwrap();
    c.query_row(
        "SELECT coalesce(group_concat(id || ':' || coalesce(name, '-') || ':' || coalesce(n, '-'), ' ' ORDER BY id), '') FROM t",
        [],
        |r| r.get(0),
    )
    .unwrap()
}

const CSV: &str = "id,name,n\n1,a,3\n2,b,\n";

#[test]
fn yes_commits_without_asking() {
    let ws = sqlite_ws(T);
    let out = import(&ws, "in.csv", CSV, &["--yes"], None);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert!(!stderr(&out).contains("[y/N]"));
    assert!(
        stderr(&out).contains("imported 2 rows into main.t on 'lite'"),
        "{}",
        stderr(&out)
    );
    assert_eq!(rows(&ws), "1:a:3 2:b:-");
}

#[test]
fn a_terminal_yes_commits_and_anything_else_rolls_back() {
    for (answer, code, want) in [("y\n", 0, "1:a:3 2:b:-"), ("n\n", 2, ""), ("", 2, "")] {
        let ws = sqlite_ws(T);
        let out = import(&ws, "in.csv", CSV, &[], Some(answer));
        assert_eq!(
            out.status.code(),
            Some(code),
            "{answer:?}: {}",
            stderr(&out)
        );
        assert!(
            stderr(&out).contains("Imported 2 rows into main.t on 'lite'; commit? [y/N]"),
            "{}",
            stderr(&out)
        );
        assert_eq!(rows(&ws), want, "{answer:?}");
        if code == 2 {
            assert!(stderr(&out).contains("rolled back"), "{}", stderr(&out));
        }
    }
}

#[test]
fn without_a_terminal_or_yes_it_refuses_before_connecting() {
    // The connection points nowhere, so any connect would fail with exit 1, not 2.
    let ws = write_tree(&[(
        "dbento.toml",
        "dbento = 1\n[connections.lite]\nengine = \"postgres\"\nhost = \"127.0.0.1\"\nport = 1\nuser = \"u\"\ndatabase = \"d\"\n",
    )]);
    let out = import(&ws, "in.csv", CSV, &[], None);
    assert_eq!(out.status.code(), Some(2), "{}", stderr(&out));
    assert!(stderr(&out).contains("pass --yes"), "{}", stderr(&out));
}

#[test]
fn a_preview_error_names_the_record_and_line_before_connecting() {
    // The connection points nowhere, so the located text can only come from the preview.
    let ws = write_tree(&[(
        "dbento.toml",
        "dbento = 1\n[connections.lite]\nengine = \"postgres\"\nhost = \"127.0.0.1\"\nport = 1\nuser = \"u\"\ndatabase = \"d\"\n",
    )]);
    let out = import(&ws, "in.csv", "id,name,n\n1,a,3\n2,b\n", &["--yes"], None);
    assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
    assert!(
        stderr(&out).contains("in.csv: record 2 (line 3): record has 2 fields, expected 3"),
        "{}",
        stderr(&out)
    );
}

#[test]
fn a_json_file_that_is_not_an_array_is_the_whole_files_fault() {
    // Read as UTF-16BE the leading `[{` is one other character, so the array has no bracket.
    let ws = sqlite_ws(T);
    let flags = ["--yes", "--format", "json", "--encoding", "utf-16be"];
    let out = import(&ws, "in.json", "[{\"id\": 1}]\n", &flags, None);
    assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
    assert!(
        stderr(&out).contains(
            "in.json: the file is not a JSON array; choose JSON Lines for one object per line"
        ),
        "{}",
        stderr(&out)
    );
    assert!(!stderr(&out).contains("record 1"), "{}", stderr(&out));
}

#[test]
fn a_json_element_that_is_not_an_object_names_its_record_and_line() {
    let ws = sqlite_ws(T);
    let out = import(&ws, "in.json", "[{\"id\": 1},\n 5]", &["--yes"], None);
    assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
    assert!(
        stderr(&out)
            .contains("in.json: record 2 (line 2): the record is a JSON number, not an object"),
        "{}",
        stderr(&out)
    );
    assert_eq!(rows(&ws), "");
}

#[test]
fn a_json_file_maps_its_keys_by_name() {
    let ws = sqlite_ws(T);
    let text = r#"[{"name": "a", "id": 1, "n": 3}, {"id": 2, "name": "b", "n": null}]"#;
    let out = import(&ws, "in.json", text, &["--yes"], None);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert_eq!(rows(&ws), "1:a:3 2:b:-");
}

#[test]
fn a_json_lines_file_named_json_reads_with_or_without_the_format_flag() {
    let text = "{\"id\": 1, \"name\": \"a\"}\n{\"id\": 2, \"name\": \"b\"}\n";
    for flags in [&["--yes"][..], &["--yes", "--format", "json"]] {
        let ws = sqlite_ws(T);
        let out = import(&ws, "in.json", text, flags, None);
        assert_eq!(out.status.code(), Some(0), "{flags:?}: {}", stderr(&out));
        assert_eq!(rows(&ws), "1:a:- 2:b:-", "{flags:?}");
    }
}

#[test]
fn a_missing_key_fails_with_the_flag_that_relaxes_it() {
    let ws = sqlite_ws(T);
    let text = "{\"id\": 1, \"name\": \"a\"}\n{\"id\": 2}\n";
    let out = import(&ws, "in.jsonl", text, &["--yes"], None);
    assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
    assert!(
        stderr(&out).contains(
            "record 2 (line 2): the record has no key \"name\"; pass --missing-keys null to read it as NULL"
        ),
        "{}",
        stderr(&out)
    );
    assert_eq!(count(&ws, "select count(*) from t"), 0);
    let out = import(
        &ws,
        "in.jsonl",
        text,
        &["--yes", "--missing-keys", "null"],
        None,
    );
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert_eq!(rows(&ws), "1:a:- 2:-:-");
}

#[test]
fn an_unexpected_key_fails_with_the_flag_that_skips_it() {
    let ws = sqlite_ws(T);
    // Discovery reads the first records, so a key that starts late is still a column; the
    // stray key must come after them to be unexpected.
    let mut text: String = (1..=1500).map(|i| format!("{{\"id\": {i}}}\n")).collect();
    text.push_str("{\"id\": 9999, \"zzz\": 1}\n");
    let out = import(&ws, "in.jsonl", &text, &["--yes"], None);
    assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
    assert!(
        stderr(&out).contains("; pass --extra-keys ignore to skip it"),
        "{}",
        stderr(&out)
    );
    let out = import(
        &ws,
        "in.jsonl",
        &text,
        &["--yes", "--extra-keys", "ignore"],
        None,
    );
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert_eq!(count(&ws, "select count(*) from t"), 1501);
}

#[test]
fn by_position_fills_a_headerless_csv_in_column_order() {
    let ws = sqlite_ws(T);
    let out = import(
        &ws,
        "in.txt",
        "1;a;NULL\n2;'b;c';5\n",
        &[
            "--yes",
            "--format",
            "csv",
            "--no-header",
            "--by-position",
            "--delimiter",
            ";",
            "--quote",
            "'",
            "--null",
            "text:NULL",
        ],
        None,
    );
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert_eq!(rows(&ws), "1:a:- 2:b;c:5");
}

#[test]
fn a_header_that_matches_no_column_is_named() {
    let ws = sqlite_ws(T);
    let out = import(&ws, "in.csv", "id,label\n1,x\n", &["--yes"], None);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert!(
        stderr(&out).contains("file column \"label\" matches no column of main.t; it is skipped"),
        "{}",
        stderr(&out)
    );
    assert_eq!(rows(&ws), "1:-:-");
    let out = import(&ws, "in2.csv", "a,b\n1,x\n", &["--yes"], None);
    assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
    assert!(
        stderr(&out).contains("no file column matches a column of main.t by name"),
        "{}",
        stderr(&out)
    );
}

#[test]
fn a_schema_qualified_table_and_a_missing_table() {
    let ws = sqlite_ws(T);
    std::fs::write(ws.path().join("in.csv"), CSV).unwrap();
    let out = dbento()
        .current_dir(ws.path())
        .args(["import-data", "lite", "main.t", "in.csv", "--yes"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    let out = dbento()
        .current_dir(ws.path())
        .args(["import-data", "lite", "nope", "in.csv", "--yes"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
}

#[cfg(feature = "redis")]
#[test]
fn an_engine_without_row_edits_is_refused() {
    let ws = write_tree(&[(
        "dbento.toml",
        "dbento = 1\n[connections.lite]\nengine = \"redis\"\nhost = \"127.0.0.1\"\nport = 1\n",
    )]);
    let out = import(&ws, "in.csv", CSV, &["--yes"], None);
    assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
    assert!(
        stderr(&out).contains("importing data is not available on this engine"),
        "{}",
        stderr(&out)
    );
}

/// Kills `child` and fails the test with `why` and the stderr seen so far.
#[cfg(unix)]
fn give_up(child: &mut std::process::Child, why: &str, seen: &str) -> ! {
    let _ = child.kill();
    let _ = child.wait();
    panic!("{why}; stderr so far:\n{seen}");
}

/// Ctrl-C while rows are already in the open transaction: the import rolls back and exits 130.
/// The file is a FIFO, so the test decides when the import has rows in and when the file ends.
#[cfg(unix)]
#[test]
fn ctrl_c_during_the_import_rolls_back_and_exits_130() {
    use std::io::{BufRead, Write};
    use std::process::{Command, Stdio};
    use std::sync::mpsc::{self, RecvTimeoutError};
    use std::time::{Duration, Instant};

    const DEADLINE: Duration = Duration::from_secs(30);
    let ws = sqlite_ws(T);
    let fifo = ws.path().join("in.csv");
    assert!(
        Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap()
            .success()
    );
    // One read-write end is the only writer for the whole test. On Linux it opens without
    // waiting, every open by dbento joins this same pipe, and the file ends only when it closes.
    let mut pipe = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&fifo)
        .unwrap();
    let mut child = Command::new(assert_cmd::cargo::cargo_bin("dbento"))
        .env(
            "DBENTO_STATE_DIR",
            dbento_testkit::fresh_state_dir(std::path::Path::new(env!("CARGO_TARGET_TMPDIR"))),
        )
        .env_remove("DBENTO_TEST_ASSUME_TTY")
        .current_dir(ws.path())
        .args(["import-data", "lite", "t", "in.csv", "--yes"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // Stderr arrives line by line on a channel, so no wait on it can outlast its deadline.
    let (tx, lines) = mpsc::channel();
    let err = child.stderr.take().unwrap();
    std::thread::spawn(move || {
        for line in std::io::BufReader::new(err).lines().map_while(Result::ok) {
            if tx.send(line).is_err() {
                break;
            }
        }
    });
    let mut seen = String::new();

    // The preview reads the header and two records, so this one write is all it consumes. The
    // extra column draws a warning printed after the preview closed and before the import opens.
    pipe.write_all(b"id,name,n,skip\n1,x,1,s\n2,x,2,s\n")
        .unwrap();
    let started = Instant::now();
    while !seen.contains("matches no column of main.t") {
        match lines.recv_timeout(Duration::from_millis(100)) {
            Ok(line) => seen.push_str(&format!("{line}\n")),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => give_up(
                &mut child,
                "dbento exited before the preview finished",
                &seen,
            ),
        }
        if started.elapsed() > DEADLINE {
            give_up(&mut child, "the preview never finished", &seen);
        }
    }

    // The import reads the whole file from the start: a full SQLite batch lands in its
    // transaction, and it then waits for the file to end.
    let rows: String = (1..=50_000).map(|i| format!("{i},x,{i},s\n")).collect();
    let data = format!("id,name,n,skip\n{rows}");
    let writer = std::thread::spawn(move || pipe.write_all(data.as_bytes()).map(|()| pipe));
    let started = Instant::now();
    while !writer.is_finished() {
        if started.elapsed() > DEADLINE {
            give_up(&mut child, "the import never read the file", &seen);
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let pipe = writer.join().unwrap().unwrap();

    std::thread::sleep(Duration::from_millis(500));
    assert!(
        Command::new("kill")
            .args(["-INT", &child.id().to_string()])
            .status()
            .unwrap()
            .success()
    );
    std::thread::sleep(Duration::from_millis(200));
    drop(pipe);
    let started = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if started.elapsed() > DEADLINE {
            give_up(&mut child, "dbento did not exit after Ctrl-C", &seen);
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    // The reader thread ends once dbento's stderr closes; a grandchild holding it open would not.
    let started = Instant::now();
    loop {
        match lines.recv_timeout(Duration::from_millis(100)) {
            Ok(line) => seen.push_str(&format!("{line}\n")),
            Err(RecvTimeoutError::Timeout) if started.elapsed() > DEADLINE => {
                panic!("dbento's stderr never closed; seen so far:\n{seen}")
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }
    assert_eq!(status.code(), Some(130), "{seen}");
    assert!(seen.contains("nothing was imported"), "{seen}");
    assert_eq!(count(&ws, "select count(*) from t"), 0);
}

/// A Postgres workspace `pg` over a fresh database holding typed table `t`.
async fn pg_ws() -> (dbento_testkit::PgDb, tempfile::TempDir) {
    let db = dbento_testkit::pg_db().await;
    db.admin()
        .await
        .batch_execute(
            "CREATE TABLE t(id int8 PRIMARY KEY, day date, amount numeric(10,2), ok boolean)",
        )
        .await
        .unwrap();
    let toml = format!("dbento = 1\n{}", db.connection_toml("pg", ""));
    let ws = write_tree(&[("dbento.toml", toml.as_str())]);
    (db, ws)
}

/// `dbento import-data pg <table> <file> --yes <extra>` after writing `text` to `file`.
fn pg_import(
    db: &dbento_testkit::PgDb,
    ws: &tempfile::TempDir,
    table: &str,
    file: &str,
    text: &str,
    extra: &[&str],
) -> std::process::Output {
    std::fs::write(ws.path().join(file), text).unwrap();
    dbento()
        .current_dir(ws.path())
        .env(dbento_testkit::SECRET_VAR, db.password())
        .args(["import-data", "pg", table, file, "--yes"])
        .args(extra)
        .output()
        .unwrap()
}

/// Every row of `t` as `id|day|amount|ok`, in id order.
async fn pg_rows(db: &dbento_testkit::PgDb) -> String {
    let row = db
        .admin()
        .await
        .query_one(
            "SELECT coalesce(string_agg(concat_ws('|', id, day, amount, ok), ' ' ORDER BY id), '') FROM t",
            &[],
        )
        .await
        .unwrap();
    row.get(0)
}

#[tokio::test]
async fn a_postgres_csv_import_converts_each_typed_column() {
    let (db, ws) = pg_ws().await;
    let text = "id,day,amount,ok\n1,2026-12-14,12.5,true\n2,,0.25,f\n";
    let out = pg_import(&db, &ws, "public.t", "in.csv", text, &[]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert!(
        stderr(&out).contains("imported 2 rows into public.t on 'pg'"),
        "{}",
        stderr(&out)
    );
    assert_eq!(pg_rows(&db).await, "1|2026-12-14|12.50|t 2|0.25|f");
}

#[tokio::test]
async fn a_postgres_json_import_maps_keys_and_refuses_a_bad_value() {
    let (db, ws) = pg_ws().await;
    let text = r#"[{"ok": true, "id": 1, "amount": 3}, {"id": 2, "day": "2026-01-02", "ok": null, "amount": null}]"#;
    let out = pg_import(&db, &ws, "t", "in.json", text, &["--missing-keys", "null"]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert_eq!(pg_rows(&db).await, "1|3.00|t 2|2026-01-02");
    // The database refuses the value, the import names its record and nothing more goes in.
    let out = pg_import(
        &db,
        &ws,
        "t",
        "bad.jsonl",
        "{\"id\": 3, \"day\": \"soon\"}\n",
        &[],
    );
    assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
    assert!(stderr(&out).contains("record 1"), "{}", stderr(&out));
    assert_eq!(pg_rows(&db).await, "1|3.00|t 2|2026-01-02");
}
