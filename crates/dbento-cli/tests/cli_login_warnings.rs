//! A login in a plain field of `dbento.toml` is told on stderr, by connection and field, and
//! changes nothing else.
use std::process::Output;
use std::time::Duration;

use crate::common::{dbento, redact, sqlite_ws};
use tempfile::TempDir;

/// Two sure fields, one of a parent whose children repeat it, and two that only may hold a login.
const FLAGGED: &str = "[connections.prod]
engine = \"postgres\"
host = \"u:hunter2@127.0.0.1\"
database = \"d\"
databases = [\"a\", \"b\"]
user = \"u:hunter2\"
folder = \"u:hunter2@f\"
[connections.shop]
engine = \"mysql\"
host = \"127.0.0.1\"
port = 1
database = \"u:hunter2@d\"
user = \"u\"
";
const SURE: &str = "\
warning: connection `prod`: `host` looks like it holds a login. Keep only the address there.
warning: connection `shop`: `database` looks like it holds a login. Take the login out of it.
A password belongs in the keychain (`dbento secret set <name>`), never in dbento.toml. If this file was ever shared, by git or team sync, change the password too: the history keeps the old one.
";
/// What `connections` says: the fields that may hold a login too, each with its connection's.
const ALL: &str = "\
warning: connection `prod`: `host` looks like it holds a login. Keep only the address there.
warning: connection `prod`: `user` may hold a password, because of the `:` in it. If it does, take it out. If the `:` belongs there, nothing needs to change.
warning: connection `prod`: `folder` may hold a password. If it does, take it out. If it holds none, nothing needs to change.
warning: connection `shop`: `database` looks like it holds a login. Take the login out of it.
A password belongs in the keychain (`dbento secret set <name>`), never in dbento.toml. If this file was ever shared, by git or team sync, change the password too: the history keeps the old one.
";

/// A workspace whose `lite` opens, followed by `more`, and a home of its own.
struct Ws {
    dir: TempDir,
    home: TempDir,
}

impl Ws {
    fn new(more: &str) -> Ws {
        let dir = sqlite_ws("CREATE TABLE t(a INTEGER); INSERT INTO t VALUES (1), (2);");
        let ws = Ws {
            dir,
            home: TempDir::new().unwrap(),
        };
        std::fs::write(ws.file(), ws.toml() + more).unwrap();
        ws
    }

    fn file(&self) -> std::path::PathBuf {
        self.dir.path().join("dbento.toml")
    }

    fn toml(&self) -> String {
        std::fs::read_to_string(self.file()).unwrap()
    }

    fn run(&self, args: &[&str]) -> Output {
        dbento()
            .current_dir(self.dir.path())
            .env("HOME", self.home.path())
            .env("DBENTO_TEST_SSH_HOME", self.home.path())
            .env("DBENTO_TEST_NO_KEYCHAIN", "1")
            .args(args)
            .write_stdin("")
            .timeout(Duration::from_secs(60))
            .output()
            .unwrap()
    }

    /// What `dbento <args>` says on stderr.
    fn stderr(&self, args: &[&str]) -> String {
        let err = String::from_utf8(self.run(args).stderr).unwrap();
        assert!(!err.contains("hunter2"), "{args:?}: {err}");
        err
    }
}

#[test]
fn every_command_tells_the_sure_fields_and_the_advice_once() {
    let ws = Ws::new(FLAGGED);
    for args in [
        &["query", "lite", "SELECT 1"][..],
        &["secret", "delete", "lite"],
        &["mcp"],
    ] {
        let err = ws.stderr(args);
        assert_eq!(err.matches(SURE).count(), 1, "{args:?}: {err}");
        for said in ["warning: ", "A password belongs"] {
            let times = SURE.matches(said).count();
            assert_eq!(err.matches(said).count(), times, "{args:?}: {err}");
        }
    }
}

#[test]
fn a_colon_in_a_user_is_told_by_connections_only() {
    let ws = Ws::new(FLAGGED);
    for args in [&["connections"][..], &["connections", "--format", "json"]] {
        assert_eq!(ws.stderr(args), ALL, "{args:?}");
    }
    let legal = Ws::new(
        "[connections.nas]\nengine = \"postgres\"\nhost = \"h\"\ndatabase = \"d\"\nuser = \"admin:target\"\n",
    );
    let quiet = legal.stderr(&["query", "lite", "SELECT 1"]);
    assert!(
        !quiet.contains("nas") && !quiet.contains("password"),
        "{quiet}"
    );
    let told = legal.stderr(&["connections"]);
    assert!(
        told.starts_with("warning: connection `nas`: `user` may hold"),
        "{told}"
    );
    assert!(told.contains("(`dbento secret set nas`)"), "{told}");
}

#[test]
fn stdout_and_exit_codes_are_as_without_the_warning() {
    let (flagged, clean) = (Ws::new(FLAGGED), Ws::new(""));
    for (args, code) in [
        (&["query", "lite", "SELECT a FROM t"][..], 0),
        (&["query", "lite", "SELECT a FROM t", "--format", "json"], 0),
        (&["query", "lite", "SELECT a FROM missing"], 1),
        (&["query", "nobody", "SELECT 1"], 3),
        (&["mcp"], 1),
    ] {
        let (with, without) = (flagged.run(args), clean.run(args));
        assert_eq!(with.status.code(), Some(code), "{args:?}");
        assert_eq!(without.status.code(), Some(code), "{args:?}");
        assert_eq!(redact(&with.stdout), redact(&without.stdout), "{args:?}");
    }
    let table = flagged.run(&["connections"]);
    let json = flagged.run(&["connections", "--format", "json"]);
    for (out, expected) in [(&table, TABLE), (&json, JSON)] {
        assert_eq!(out.status.code(), Some(0));
        assert_eq!(String::from_utf8_lossy(&out.stdout), expected);
    }
}

const TABLE: &str = r#"name   | engine   | target                       | read_only | color | folder
-------+----------+------------------------------+-----------+-------+-----------
lite   | sqlite   | data/app.db                  | false     |       |
prod   | postgres | (withheld)@(withheld):5432/d | false     |       | (withheld)
prod/a | postgres | (withheld)@(withheld):5432/a | false     |       | (withheld)
prod/b | postgres | (withheld)@(withheld):5432/b | false     |       | (withheld)
shop   | mysql    | u@127.0.0.1:1/(withheld)     | false     |       |
"#;
const JSON: &str = r#"{"dbento":1,"connections":[{"name":"lite","engine":"sqlite","target":"data/app.db","read_only":false,"color":null,"folder":null},{"name":"prod","engine":"postgres","target":"(withheld)@(withheld):5432/d","read_only":false,"color":null,"folder":"(withheld)"},{"name":"prod/a","engine":"postgres","target":"(withheld)@(withheld):5432/a","read_only":false,"color":null,"folder":"(withheld)"},{"name":"prod/b","engine":"postgres","target":"(withheld)@(withheld):5432/b","read_only":false,"color":null,"folder":"(withheld)"},{"name":"shop","engine":"mysql","target":"u@127.0.0.1:1/(withheld)","read_only":false,"color":null,"folder":null}]}
"#;

#[test]
fn the_file_keeps_its_bytes() {
    let ws = Ws::new(FLAGGED);
    let before = ws.toml();
    for args in [
        &["connections"][..],
        &["query", "lite", "SELECT 1"],
        &["mcp"],
    ] {
        ws.run(args);
        assert_eq!(ws.toml(), before, "{args:?}");
    }
}

#[test]
fn a_file_that_cannot_be_opened_is_told_without_the_login_in_it() {
    const PG: &str = "[connections.prod]\nengine = \"postgres\"\nhost = \"h\"\ndatabase = \"d\"\nuser = \"me\"\n";
    for (line, key) in [
        (
            "ssh = { host = \"b\", jump = [\"appuser:hunter2\"] }",
            "connection `prod`: `ssh.jump` entry 1 needs a port",
        ),
        (
            "databases = [\"appuser:hunter2@h\"]",
            "connection `prod`: `databases` entry 1 must match",
        ),
        (
            "uri = \"mongodb://appuser:hunter2@h",
            "dbento.toml: line 10: ",
        ),
        (
            "\"appuser:hunter2@h\" = 1",
            "`connections.prod`: unknown field `(withheld)`",
        ),
    ] {
        let ws = Ws::new(&format!("{PG}{line}\n"));
        for args in [&["connections"][..], &["mcp"]] {
            let err = ws.stderr(args);
            assert!(err.contains(key), "{args:?}: {err}");
            assert!(!err.contains("appuser"), "{args:?}: {err}");
        }
    }
}
