use std::io::Read as _;
use std::path::Path;

use crate::common::{count, dbento, redact, sqlite_ws};

const TABLE: &str =
    "CREATE TABLE t(id INTEGER, name TEXT); INSERT INTO t VALUES (1, 'it''s'), (2, 'bento');";

fn query(ws: &tempfile::TempDir, args: &[&str]) -> (i32, Vec<u8>, String) {
    let out = dbento()
        .current_dir(ws.path())
        .arg("query")
        .arg("lite")
        .args(args)
        .output()
        .unwrap();
    (
        out.status.code().unwrap(),
        out.stdout,
        String::from_utf8(out.stderr).unwrap(),
    )
}

/// The `.dbento-export-*` temp files left in `dir`.
fn leftovers(dir: &Path) -> Vec<String> {
    std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with(".dbento-export-"))
        .collect()
}

#[test]
fn each_text_format_writes_the_bytes_stdout_would_get() {
    let ws = sqlite_ws(TABLE);
    let sql = "select id, name from t; select 2 as b";
    // A known extension picks the format; an unknown one needs --format.
    let cases: [(&[&str], &str, &[&str]); 7] = [
        (&["--format", "csv"], "out.csv", &[]),
        (&["--format", "json"], "out.json", &[]),
        (&["--format", "jsonl"], "out.ndjson", &[]),
        (&["--format", "markdown"], "out.md", &[]),
        (
            &["--format", "sql", "--table", "t"],
            "out.sql",
            &["--table", "t"],
        ),
        (&["--format", "table"], "out.txt", &["--format", "table"]),
        (&["--format", "csv"], "out.dat", &["--format", "csv"]),
    ];
    for (stdout_args, file, file_args) in cases {
        let format = stdout_args[1];
        let (code, want, err) = query(&ws, &[&[sql], stdout_args].concat());
        assert_eq!(code, 0, "{format}: {err}");
        let (code, out, err) = query(&ws, &[&[sql, "-o", file], file_args].concat());
        assert_eq!(code, 0, "{format}: {err}");
        assert!(out.is_empty(), "{format}: stdout stays empty");
        assert!(err.contains(&format!("wrote {file}")), "{format}: {err}");
        let got = std::fs::read(ws.path().join(file)).unwrap();
        assert_eq!(redact(&got), redact(&want), "{format}");
    }
    assert!(leftovers(ws.path()).is_empty());
}

#[test]
fn run_writes_its_file_s_results_to_the_output() {
    let ws = sqlite_ws(TABLE);
    std::fs::write(ws.path().join("q.sql"), "select id from t order by id").unwrap();
    let out = dbento()
        .current_dir(ws.path())
        .args(["run", "q.sql", "--conn", "lite", "--output", "ids.csv"])
        .output()
        .unwrap();
    let err = String::from_utf8(out.stderr).unwrap();
    assert_eq!(out.status.code(), Some(0), "{err}");
    assert!(out.stdout.is_empty());
    assert_eq!(
        std::fs::read_to_string(ws.path().join("ids.csv")).unwrap(),
        "id\n1\n2\n"
    );
}

/// The concatenated text of a workbook's shared strings and first sheet.
fn workbook_text(path: &Path) -> String {
    let bytes = std::fs::read(path).unwrap();
    let mut zip = zip::ZipArchive::new(std::io::Cursor::new(bytes)).unwrap();
    let mut text = String::new();
    for part in ["xl/sharedStrings.xml", "xl/worksheets/sheet1.xml"] {
        if let Ok(mut file) = zip.by_name(part) {
            file.read_to_string(&mut text).unwrap();
        }
    }
    text
}

#[test]
fn an_xlsx_file_holds_the_result_s_rows() {
    let ws = sqlite_ws(TABLE);
    let (code, out, err) = query(&ws, &["select id, name from t", "-o", "t.xlsx"]);
    assert_eq!(code, 0, "{err}");
    assert!(out.is_empty() && err.contains("wrote t.xlsx"), "{err}");
    let text = workbook_text(&ws.path().join("t.xlsx"));
    assert!(text.contains("bento") && text.contains("name"), "{text}");
    assert_eq!(text.matches("<row ").count(), 3, "a header and two rows");
    assert!(leftovers(ws.path()).is_empty());
}

#[test]
fn an_xlsx_script_is_still_refused_with_an_output() {
    let ws = sqlite_ws(TABLE);
    let (code, _, err) = query(&ws, &["select 1; select 2", "-o", "t.xlsx"]);
    assert_eq!(code, 3, "{err}");
    assert!(err.contains("one statement's result"), "{err}");
    assert!(!ws.path().join("t.xlsx").exists());
}

#[test]
fn a_bad_destination_or_format_is_a_usage_error_with_no_file() {
    let ws = sqlite_ws(TABLE);
    std::fs::create_dir(ws.path().join("folder.csv")).unwrap();
    let cases: [(&[&str], &str); 7] = [
        (&["-o", "out.csv", "--format", "json"], "out.csv"),
        (&["-o", "out.csv", "--format", "table"], "out.csv"),
        (&["-o", "out.dat"], "out.dat"),
        (&["-o", "out"], "out"),
        (&["-o", "out.tsv"], "out.tsv"),
        (&["-o", "missing/out.csv"], "missing"),
        (&["--force", "--format", "csv"], "out.csv"),
    ];
    for (args, path) in cases {
        let (code, out, err) = query(&ws, &[&["select 1 as a"], args].concat());
        assert_eq!(code, 3, "{args:?}: {err}");
        assert!(out.is_empty(), "{args:?}");
        assert!(!ws.path().join(path).exists(), "{args:?}");
    }
    let (code, _, err) = query(&ws, &["select 1 as a", "-o", "folder.csv"]);
    assert_eq!(code, 3, "{err}");
    assert!(ws.path().join("folder.csv").is_dir());
    let missing = ws.path().canonicalize().unwrap().join("missing");
    let (_, _, err) = query(&ws, &["select 1 as a", "-o", "missing/out.csv"]);
    let why = format!("the folder `{}` does not exist", missing.display());
    assert!(err.contains(&why), "{err}");
    // Refused before the run: the row must not be there.
    let insert = "insert into t values (3, 'c') returning id";
    let args = [insert, "--format", "csv", "-o", "new.csv/"];
    let (code, _, err) = query(&ws, &args);
    assert_eq!(code, 3, "{err}");
    assert!(err.contains("new.csv/ names a folder"), "{err}");
    assert_eq!(count(&ws, "select count(*) from t"), 2);
    let (_, _, err) = query(&ws, &["select 1 as a", "-o", "out.dat"]);
    assert!(
        err.contains("cannot tell the format of out.dat; pass --format"),
        "{err}"
    );
    let (_, _, err) = query(&ws, &["select 1 as a", "-o", "out.tsv"]);
    assert!(err.contains("no tsv format"), "{err}");
    assert!(leftovers(ws.path()).is_empty());
}

#[test]
fn an_existing_file_is_kept_unless_forced() {
    let ws = sqlite_ws(TABLE);
    let dest = ws.path().join("out.csv");
    std::fs::write(&dest, "old").unwrap();
    let (code, _, err) = query(&ws, &["select 1 as a", "-o", "out.csv"]);
    assert_eq!(code, 2, "{err}");
    assert!(
        err.contains("out.csv already exists; pass --force to replace it"),
        "{err}"
    );
    assert_eq!(std::fs::read_to_string(&dest).unwrap(), "old");
    let (code, _, err) = query(&ws, &["select 1 as a", "-o", "out.csv", "--force"]);
    assert_eq!(code, 0, "{err}");
    assert_eq!(std::fs::read_to_string(&dest).unwrap(), "a\n1\n");
    assert!(leftovers(ws.path()).is_empty());
}

#[test]
fn a_failing_statement_keeps_the_old_file() {
    let ws = sqlite_ws(TABLE);
    let dest = ws.path().join("out.csv");
    std::fs::write(&dest, "old").unwrap();
    let sql = "select 1 as a; select abs(-9223372036854775807 - 1)";
    let (code, out, err) = query(&ws, &[sql, "-o", "out.csv", "--force"]);
    assert_eq!(code, 1, "{err}");
    assert!(out.is_empty());
    assert!(err.contains("error: out.csv was not written"), "{err}");
    assert_eq!(std::fs::read_to_string(&dest).unwrap(), "old");
    assert!(leftovers(ws.path()).is_empty());
}

#[test]
fn an_unconfirmed_delete_writes_no_file() {
    let ws = sqlite_ws(TABLE);
    let (code, _, err) = query(&ws, &["delete from t", "-o", "out.csv"]);
    assert_eq!(code, 2, "{err}");
    assert!(!ws.path().join("out.csv").exists());
    assert_eq!(count(&ws, "select count(*) from t"), 2);
    assert!(leftovers(ws.path()).is_empty());
}

#[test]
fn a_max_rows_cut_still_writes_the_file() {
    let ws = sqlite_ws("");
    let sql = "WITH RECURSIVE r(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM r WHERE x < 10) SELECT x FROM r";
    let (code, _, err) = query(&ws, &[sql, "-o", "out.jsonl", "--max-rows", "3"]);
    assert_eq!(code, 0, "{err}");
    assert!(err.contains("statement 1 truncated by --max-rows"), "{err}");
    let text = std::fs::read_to_string(ws.path().join("out.jsonl")).unwrap();
    assert_eq!(text.lines().count(), 3);
}

/// The permission bits of `path`.
#[cfg(unix)]
fn mode(path: &Path) -> u32 {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::metadata(path).unwrap().permissions().mode() & 0o777
}

/// The umask a child inherits from this process, as a shell reports it.
#[cfg(unix)]
fn umask() -> u32 {
    let out = std::process::Command::new("sh")
        .args(["-c", "umask"])
        .output()
        .unwrap();
    u32::from_str_radix(String::from_utf8(out.stdout).unwrap().trim(), 8).unwrap()
}

#[cfg(unix)]
#[test]
fn a_symlink_counts_as_existing_and_force_writes_the_file_behind_it() {
    let ws = sqlite_ws(TABLE);
    use std::os::unix::fs::PermissionsExt as _;
    let target = ws.path().join("target.csv");
    let link = ws.path().join("link.csv");
    std::fs::write(&target, "old").unwrap();
    std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o604)).unwrap();
    std::os::unix::fs::symlink(&target, &link).unwrap();
    let (code, _, err) = query(&ws, &["select 1 as a", "-o", "link.csv"]);
    assert_eq!(code, 2, "{err}");
    assert!(err.contains("pass --force"), "{err}");
    let (code, _, err) = query(&ws, &["select 1 as a", "-o", "link.csv", "--force"]);
    assert_eq!(code, 0, "{err}");
    assert!(link.is_symlink(), "the link survives");
    assert_eq!(mode(&target), 0o604);
    assert_eq!(std::fs::read_to_string(&target).unwrap(), "a\n1\n");
    assert!(leftovers(ws.path()).is_empty());
}

#[cfg(unix)]
#[test]
fn a_link_to_nothing_is_refused_whatever_the_flags() {
    let ws = sqlite_ws(TABLE);
    std::os::unix::fs::symlink("missing.csv", ws.path().join("link.csv")).unwrap();
    for force in [&[][..], &["--force"]] {
        let args = [&["select 1 as a", "-o", "link.csv"], force].concat();
        let (code, _, err) = query(&ws, &args);
        assert_eq!(code, 2, "{err}");
        assert!(
            err.contains("a link to a file that does not exist"),
            "{err}"
        );
    }
    assert!(!ws.path().join("missing.csv").exists());
}

#[cfg(unix)]
#[test]
fn a_new_file_follows_the_umask_and_a_replaced_one_keeps_its_mode() {
    use std::os::unix::fs::PermissionsExt as _;
    let umask = umask();
    let ws = sqlite_ws(TABLE);
    let (code, _, err) = query(&ws, &["select 1 as a", "-o", "new.csv"]);
    assert_eq!(code, 0, "{err}");
    assert_eq!(mode(&ws.path().join("new.csv")), 0o666 & !umask);
    let kept = ws.path().join("kept.csv");
    std::fs::write(&kept, "old").unwrap();
    for old in [0o640, 0o600] {
        std::fs::set_permissions(&kept, std::fs::Permissions::from_mode(old)).unwrap();
        let (code, _, err) = query(&ws, &["select 1 as a", "-o", "kept.csv", "--force"]);
        assert_eq!(code, 0, "{err}");
        assert_eq!(mode(&kept), old);
    }
}

#[test]
fn a_failed_connect_says_the_file_was_not_written() {
    let ws = sqlite_ws("");
    std::fs::remove_dir_all(ws.path().join("data")).unwrap();
    let (code, _, err) = query(&ws, &["select 1 as a", "-o", "out.csv"]);
    assert_eq!(code, 3, "{err}");
    assert!(
        err.trim_end().ends_with("error: out.csv was not written"),
        "{err}"
    );
    assert_eq!(
        err.matches("error:").count(),
        2,
        "the connect error once: {err}"
    );
    assert!(!ws.path().join("out.csv").exists());
    assert!(leftovers(ws.path()).is_empty());
}

// The temp file appears only after the signal handlers are installed, so a TERM from then on
// must end at 143 with nothing left; the pause lets it land while the statement runs.
#[cfg(unix)]
#[test]
fn sigterm_mid_run_leaves_no_file_and_no_temp_file() {
    use std::time::{Duration, Instant};
    let ws = sqlite_ws("");
    let mut child = std::process::Command::new(assert_cmd::cargo::cargo_bin("dbento"))
        .env(
            "DBENTO_STATE_DIR",
            dbento_testkit::fresh_state_dir(Path::new(env!("CARGO_TARGET_TMPDIR"))),
        )
        .env_remove("DBENTO_TEST_ASSUME_TTY")
        .current_dir(ws.path())
        .args(["query", "lite", crate::common::LONG, "-o", "out.csv"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let started = Instant::now();
    while leftovers(ws.path()).is_empty() {
        if started.elapsed() > Duration::from_secs(20) || child.try_wait().unwrap().is_some() {
            let _ = child.kill();
            panic!("the run never made its temp file");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    std::thread::sleep(Duration::from_millis(300));
    let sent = std::process::Command::new("kill")
        .args(["-TERM", &child.id().to_string()])
        .status()
        .unwrap();
    assert!(sent.success(), "kill delivers SIGTERM");
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if started.elapsed() > Duration::from_secs(30) {
            let _ = child.kill();
            panic!("dbento did not exit after SIGTERM");
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    assert_eq!(status.code(), Some(143));
    assert!(!ws.path().join("out.csv").exists());
    assert!(leftovers(ws.path()).is_empty());
}

/// `t`'s rows in the database `file`, which must be whole.
fn rows(file: &Path) -> i64 {
    let c = rusqlite::Connection::open(file).unwrap();
    c.query_row("SELECT count(*) FROM t", [], |r| r.get(0))
        .unwrap()
}

/// The output named like the database it is read from, by its own name or another.
#[cfg(unix)]
#[test]
fn an_output_never_replaces_the_database_it_reads() {
    for mode in ["DELETE", "WAL"] {
        let ws = sqlite_ws(TABLE);
        let data = ws.path().join("data");
        rusqlite::Connection::open(data.join("app.db"))
            .unwrap()
            .execute_batch(&format!("PRAGMA journal_mode = {mode}"))
            .unwrap();
        std::fs::hard_link(data.join("app.db"), data.join("hard.csv")).unwrap();
        std::os::unix::fs::symlink("app.db", data.join("soft.csv")).unwrap();
        for name in ["app.db", "hard.csv", "soft.csv"] {
            for force in [&[][..], &["--force"]] {
                let to = format!("data/{name}");
                let args = ["select id from t", "--format", "csv", "-o", &to];
                let (code, _, err) = query(&ws, &[&args, force].concat());
                assert_eq!(code, 2, "{mode} {name} {force:?}: {err}");
                assert!(
                    err.contains(&format!("error: {name} is a database file")),
                    "{err}"
                );
            }
        }
        assert_eq!(rows(&data.join("app.db")), 2, "{mode}");
        assert!(leftovers(&data).is_empty());
    }
}

/// This test is another program to `dbento`: its open connection must go on as if nothing
/// happened.
#[test]
fn an_output_never_replaces_a_database_or_working_file_another_program_uses() {
    let idle = "INSERT INTO t VALUES (2)";
    let txn = "BEGIN IMMEDIATE; INSERT INTO t VALUES (2)";
    for (journal, held, to) in [
        ("DELETE", idle, "other.db"),
        ("DELETE", txn, "other.db"),
        ("DELETE", txn, "other.db-journal"),
        ("WAL", idle, "other.db"),
        ("WAL", idle, "other.db-wal"),
        ("WAL", idle, "other.db-shm"),
    ] {
        let ws = sqlite_ws(TABLE);
        let file = ws.path().join("other.db");
        let c = rusqlite::Connection::open(&file).unwrap();
        c.execute_batch(&format!(
            "PRAGMA journal_mode = {journal}; CREATE TABLE t(a); INSERT INTO t VALUES (1); {held}"
        ))
        .unwrap();
        let args = ["select id from t", "--format", "csv", "--force", "-o", to];
        let (code, _, err) = query(&ws, &args);
        assert_eq!(code, 2, "{journal} {to}: {err}");
        assert!(err.contains(&format!("error: {to} ")), "{err}");
        if held == txn {
            c.execute_batch("COMMIT").unwrap();
        }
        c.execute_batch("INSERT INTO t VALUES (3)").unwrap();
        drop(c);
        assert_eq!(rows(&file), 3, "{journal} {to}");
        assert!(leftovers(ws.path()).is_empty());
    }
}

#[test]
fn an_output_never_replaces_an_empty_file_that_may_be_a_new_database() {
    let ws = sqlite_ws(TABLE);
    std::fs::write(ws.path().join("new.db"), "").unwrap();
    for force in [&[][..], &["--force"]] {
        let args = ["select id from t", "--format", "csv", "-o", "new.db"];
        let (code, _, err) = query(&ws, &[&args, force].concat());
        assert_eq!(code, 2, "{err}");
        assert!(
            err.contains("error: new.db is empty and may be a new database"),
            "{err}"
        );
    }
    assert_eq!(
        std::fs::metadata(ws.path().join("new.db")).unwrap().len(),
        0
    );
}

#[cfg(unix)]
#[test]
fn a_folder_that_takes_no_file_is_named_before_anything_connects() {
    use std::os::unix::fs::PermissionsExt as _;
    let ws = sqlite_ws("");
    // A run that got as far as connecting would fail on this instead.
    std::fs::remove_dir_all(ws.path().join("data")).unwrap();
    let shut = ws.path().join("shut");
    std::fs::create_dir(&shut).unwrap();
    std::fs::write(shut.join("out.csv"), "old").unwrap();
    let chmod = |mode| std::fs::set_permissions(&shut, std::fs::Permissions::from_mode(mode));
    chmod(0o555).unwrap();
    let probe = std::fs::write(shut.join("probe"), "");
    let (code, _, err) = query(&ws, &["select 1 as a", "-o", "shut/out.csv", "--force"]);
    chmod(0o755).unwrap();
    assert!(probe.is_err(), "run this as a user, not root");
    assert_eq!(code, 3, "{err}");
    let why = format!(
        "no file can be created in {}, so choose another folder",
        std::fs::canonicalize(&shut).unwrap().display()
    );
    assert!(err.contains(&why), "{err}");
    assert_eq!(
        std::fs::read_to_string(shut.join("out.csv")).unwrap(),
        "old"
    );
    assert_eq!(std::fs::read_dir(&shut).unwrap().count(), 1);
}

// A file size limit stops the write halfway, as a full disk does; the signal sent along with
// the error is ignored so the error is what the run sees.
#[cfg(target_os = "linux")]
#[test]
fn a_disk_that_fills_halfway_keeps_the_old_file_and_its_mode() {
    use std::os::unix::fs::PermissionsExt as _;
    let ws = sqlite_ws("");
    let dest = ws.path().join("out.csv");
    std::fs::write(&dest, "old").unwrap();
    std::fs::set_permissions(&dest, std::fs::Permissions::from_mode(0o640)).unwrap();
    let sql = "WITH RECURSIVE r(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM r WHERE x < 300000) SELECT x FROM r";
    let out = std::process::Command::new("sh")
        .arg("-c")
        .arg("trap '' XFSZ; ulimit -f 512 && exec \"$0\" \"$@\"")
        .arg(assert_cmd::cargo::cargo_bin("dbento"))
        .args(["query", "lite", sql, "-o", "out.csv", "--force"])
        .env(
            "DBENTO_STATE_DIR",
            dbento_testkit::fresh_state_dir(Path::new(env!("CARGO_TARGET_TMPDIR"))),
        )
        .env_remove("DBENTO_TEST_ASSUME_TTY")
        .current_dir(ws.path())
        .output()
        .unwrap();
    let err = String::from_utf8(out.stderr).unwrap();
    assert_eq!(out.status.code(), Some(1), "{err}");
    assert!(err.contains("error: out.csv was not written"), "{err}");
    assert_eq!(std::fs::read_to_string(&dest).unwrap(), "old");
    assert_eq!(mode(&dest), 0o640);
    assert!(leftovers(ws.path()).is_empty());
}

#[test]
fn two_outputs_to_one_path_at_once_leave_one_whole_file() {
    /// Stands for a run whose rename was denied, past every real exit code.
    const DENIED: i32 = 999;
    let ws = sqlite_ws("");
    let both = |to: &str, force: &[&str]| {
        let barrier = std::sync::Barrier::new(2);
        let mut codes = std::thread::scope(|s| {
            ["select 'a' as x", "select 'b' as x"]
                .map(|sql| {
                    let (ws, barrier) = (&ws, &barrier);
                    s.spawn(move || {
                        barrier.wait();
                        query(ws, &[&[sql, "-o", to], force].concat())
                    })
                })
                .map(|t| t.join().unwrap())
        })
        .map(|(code, _, err)| {
            // Windows may deny the rename while the other run has the file open.
            let denied = cfg!(windows) && err.contains("permission denied");
            assert!(
                code == 0 || err.contains("already exists") || denied,
                "{err}"
            );
            if denied { DENIED } else { code }
        });
        codes.sort_unstable();
        codes
    };
    std::fs::write(ws.path().join("over.csv"), "old").unwrap();
    let ended = both("over.csv", &["--force"]);
    assert!(ended == [0, 0] || ended == [0, DENIED], "{ended:?}");
    let ended = both("new.csv", &[]);
    assert!(ended == [0, 2] || ended == [0, DENIED], "{ended:?}");
    for name in ["over.csv", "new.csv"] {
        let text = std::fs::read_to_string(ws.path().join(name)).unwrap();
        assert!(["x\na\n", "x\nb\n"].contains(&text.as_str()), "{text:?}");
    }
    assert!(leftovers(ws.path()).is_empty());
}
