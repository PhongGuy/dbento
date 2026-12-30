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
const SURE: [&str; 2] = [
    "warning: connection `prod`: `host` looks like it holds a login. Keep only the address there; a password belongs in the keychain (`dbento secret set prod`), never in dbento.toml. If this file was ever shared, by git or team sync, change the password too: the history keeps the old one.",
    "warning: connection `shop`: `database` looks like it holds a login. Take the login out of it; a password belongs in the keychain (`dbento secret set shop`), never in dbento.toml. If this file was ever shared, by git or team sync, change the password too: the history keeps the old one.",
];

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

    /// The lines of `dbento <args>`'s stderr that warn.
    fn warned(&self, args: &[&str]) -> Vec<String> {
        let err = String::from_utf8(self.run(args).stderr).unwrap();
        assert!(!err.contains("hunter2"), "{args:?}: {err}");
        let lines = err.lines().filter(|l| l.starts_with("warning: "));
        lines.map(str::to_owned).collect()
    }
}

#[test]
fn every_command_tells_a_sure_field_on_stderr() {
    let ws = Ws::new(FLAGGED);
    for args in [
        &["connections"][..],
        &["connections", "--format", "json"],
        &["query", "lite", "SELECT 1"],
        &["secret", "delete", "lite"],
        &["mcp"],
    ] {
        let warned = ws.warned(args);
        for line in SURE {
            let times = warned.iter().filter(|w| *w == line).count();
            assert_eq!(times, 1, "{args:?}: {line}\n{warned:#?}");
        }
    }
}

#[test]
fn a_colon_in_a_user_is_told_by_connections_only() {
    let ws = Ws::new(FLAGGED);
    assert_eq!(ws.warned(&["query", "lite", "SELECT 1"]), SURE);
    assert_eq!(ws.warned(&["mcp"]), SURE);
    for args in [&["connections"][..], &["connections", "--format", "json"]] {
        let warned = ws.warned(args);
        let [host, database, user, folder] = &warned[..] else {
            panic!("four lines: {warned:#?}");
        };
        assert_eq!([host, database], SURE);
        assert!(
            user.starts_with("warning: connection `prod`: `user` may hold a password, because"),
            "{user}"
        );
        assert!(
            folder.starts_with("warning: connection `prod`: `folder` may hold a password. "),
            "{folder}"
        );
    }
    let legal = Ws::new(
        "[connections.nas]\nengine = \"postgres\"\nhost = \"h\"\ndatabase = \"d\"\nuser = \"admin:target\"\n",
    );
    assert!(legal.warned(&["query", "lite", "SELECT 1"]).is_empty());
    assert_eq!(legal.warned(&["connections"]).len(), 1);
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
