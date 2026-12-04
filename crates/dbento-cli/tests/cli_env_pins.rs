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
