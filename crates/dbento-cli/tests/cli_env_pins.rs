//! Environment secrets from the command line: recorded on first use, refused after a repoint.
use crate::common::{dbento, write_tree};
use std::path::Path;
use std::process::Output;

pub(crate) const VAR: &str = "DBENTO_SECRET_PINNED_PG";
pub(crate) const VALUE: &str = "pinned-Value-7";

/// `pg` on port 1 of `host`, where nothing listens, so a connect fails after the secret is read.
pub(crate) fn toml(host: &str) -> String {
    format!(
        "dbento = 1\n[connections.pg]\nengine = \"postgres\"\nhost = \"{host}\"\nport = 1\ndatabase = \"d\"\nuser = \"u\"\nsecret = {{ env = \"{VAR}\" }}\n"
    )
}

pub(crate) fn run(ws: &Path, state: &Path, args: &[&str]) -> Output {
    dbento()
        .current_dir(ws)
        .env("DBENTO_STATE_DIR", state)
        .env("DBENTO_TEST_NO_KEYCHAIN", "1")
        .env(VAR, VALUE)
        .args(args)
        .output()
        .unwrap()
}

pub(crate) fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

#[test]
fn a_repointed_connection_is_refused_with_the_pin_fix() {
    let state = tempfile::tempdir().unwrap();
    let ws = write_tree(&[("dbento.toml", toml("127.0.0.1").as_str())]);
    let first = run(ws.path(), state.path(), &["query", "pg", "select 1"]);
    assert!(!first.status.success(), "nothing listens");
    assert!(
        !stderr(&first).contains("refusing to send"),
        "first use: {}",
        stderr(&first)
    );
    let record = std::fs::read_to_string(state.path().join("env_secret_targets")).unwrap();
    assert!(record.contains(VAR) && !record.contains(VALUE), "{record}");

    std::fs::write(ws.path().join("dbento.toml"), toml("127.0.0.2")).unwrap();
    let refused = run(ws.path(), state.path(), &["query", "pg", "select 1"]);
    assert!(!refused.status.success());
    let err = stderr(&refused);
    for part in [
        format!("refusing to send {VAR} to the connection 'pg' now points at"),
        "dbento secret pin pg".to_owned(),
        "--yes".to_owned(),
    ] {
        assert!(err.contains(&part), "{part}: {err}");
    }
    assert!(!err.contains(VALUE), "{err}");
}

#[test]
fn secret_pin_admits_the_new_target() {
    let state = tempfile::tempdir().unwrap();
    let ws = write_tree(&[("dbento.toml", toml("127.0.0.1").as_str())]);
    run(ws.path(), state.path(), &["query", "pg", "select 1"]);
    std::fs::write(ws.path().join("dbento.toml"), toml("127.0.0.2")).unwrap();
    assert!(
        stderr(&run(ws.path(), state.path(), &["query", "pg", "select 1"]))
            .contains("refusing to send")
    );

    let pinned = run(ws.path(), state.path(), &["secret", "pin", "pg", "--yes"]);
    assert!(pinned.status.success(), "{}", stderr(&pinned));
    assert!(stderr(&pinned).contains(VAR), "{}", stderr(&pinned));
    let after = run(ws.path(), state.path(), &["query", "pg", "select 1"]);
    assert!(!after.status.success(), "nothing listens");
    assert!(
        !stderr(&after).contains("refusing to send"),
        "{}",
        stderr(&after)
    );
    let record = std::fs::read_to_string(state.path().join("env_secret_targets")).unwrap();
    assert_eq!(
        record.lines().filter(|l| l.starts_with(VAR)).count(),
        2,
        "{record}"
    );
    assert!(!record.contains(VALUE), "{record}");
}

#[test]
fn secret_pin_with_nothing_to_pin_fails_and_says_so() {
    let state = tempfile::tempdir().unwrap();
    let ws = write_tree(&[("dbento.toml", toml("127.0.0.1").as_str())]);
    let out = dbento()
        .current_dir(ws.path())
        .env("DBENTO_STATE_DIR", state.path())
        .env("DBENTO_TEST_NO_KEYCHAIN", "1")
        .env_remove(VAR)
        .args(["secret", "pin", "pg", "--yes"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(stderr(&out).contains("nothing to pin"), "{}", stderr(&out));
    assert!(!state.path().join("env_secret_targets").exists());
}

#[test]
fn secret_pin_without_a_terminal_or_yes_refuses_and_records_nothing() {
    let state = tempfile::tempdir().unwrap();
    let ws = write_tree(&[("dbento.toml", toml("127.0.0.1").as_str())]);
    let out = run(ws.path(), state.path(), &["secret", "pin", "pg"]);
    assert!(!out.status.success(), "{}", stderr(&out));
    let err = stderr(&out);
    assert!(err.contains("--yes") && err.contains(VAR), "{err}");
    assert!(!err.contains(VALUE), "{err}");
    assert!(!state.path().join("env_secret_targets").exists());
}
