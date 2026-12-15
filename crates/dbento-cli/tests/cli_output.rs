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
fn a_symlink_counts_as_existing_and_force_replaces_the_link() {
    let ws = sqlite_ws(TABLE);
    use std::os::unix::fs::PermissionsExt as _;
    let target = ws.path().join("target.csv");
    std::fs::write(&target, "old").unwrap();
    std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o604)).unwrap();
    std::os::unix::fs::symlink(&target, ws.path().join("link.csv")).unwrap();
    let (code, _, err) = query(&ws, &["select 1 as a", "-o", "link.csv"]);
    assert_eq!(code, 2, "{err}");
    let (code, _, err) = query(&ws, &["select 1 as a", "-o", "link.csv", "--force"]);
    assert_eq!(code, 0, "{err}");
    let link = ws.path().join("link.csv");
    assert!(!std::fs::symlink_metadata(&link).unwrap().is_symlink());
    assert_eq!(mode(&link), 0o666 & !umask(), "not the target's mode");
    assert_eq!(std::fs::read_to_string(&link).unwrap(), "a\n1\n");
    assert_eq!(std::fs::read_to_string(&target).unwrap(), "old");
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
    std::fs::set_permissions(&kept, std::fs::Permissions::from_mode(0o640)).unwrap();
    let (code, _, err) = query(&ws, &["select 1 as a", "-o", "kept.csv", "--force"]);
    assert_eq!(code, 0, "{err}");
    assert_eq!(mode(&kept), 0o640);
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
