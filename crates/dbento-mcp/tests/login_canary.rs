//! No answer an AI gets holds a password that sits in a plain field, nor what an SSH server asked,
//! and neither reaches the files the server keeps.
use std::path::{Path, PathBuf};

use crate::common::{TestServer, text};
use dbento_core::{SshEnv, SshHome, StatePaths, Workspace, login_warnings};
use dbento_testkit::{
    CANARY, CANARY_SECRET, CANARY_SECRET_VARS, PlantedSsh, canary_fields, canary_toml, closed_port,
    holds_canary, texts_under,
};
use serde_json::json;

/// A server over `toml` whose SSH home and known_hosts are in `home`.
async fn serve(toml: &str, home: &Path) -> TestServer {
    let known = StatePaths::in_dir(home).ssh_known_hosts;
    let env = SshEnv::new(SshHome::new(home, "tester"), known);
    TestServer::start_with(toml, move |o| {
        o.ssh_env(env).env_lookup(|v| {
            CANARY_SECRET_VARS
                .contains(&v)
                .then(|| CANARY_SECRET.to_owned())
        })
    })
    .await
}

/// What the server wrote to its history; empty before its first entry.
fn history(server: &TestServer) -> String {
    std::fs::read_to_string(server.history_file()).unwrap_or_default()
}

/// Every answer about every connection, then the history and the approvals folder.
async fn texts(server: &TestServer, port: u16) -> Vec<String> {
    let mut texts = vec![text(&server.call("list_connections", json!({})).await)];
    for field in canary_fields(port).iter().filter(|f| f.opens) {
        for (tool, sql) in [("query", field.read), ("execute", "DELETE FROM t")] {
            let args = json!({"connection": field.name, "sql": sql});
            let answer = text(&server.call(tool, args).await);
            texts.push(format!("{} {tool}: {answer}", field.name));
        }
    }
    texts.push(history(server));
    texts.extend(texts_under(&server.approvals_dir()));
    texts
}

#[tokio::test]
async fn no_field_leaks_its_canary() {
    let port = closed_port();
    let home = tempfile::tempdir().unwrap();
    let toml = canary_toml(port);
    let server = serve(&toml, home.path()).await;
    let texts = texts(&server, port).await;
    assert!(
        texts[0].contains("access-key-id"),
        "the canaries are listed: {texts:#?}"
    );
    assert!(
        (texts.iter()).any(|t| t.starts_with("region query") && t.contains("could not connect")),
        "the made-up secret reached a dial: {texts:#?}"
    );
    let leaks: Vec<&String> = texts.iter().filter(|t| holds_canary(t)).collect();
    assert!(leaks.is_empty(), "{leaks:#?}");
    let now = std::fs::read(server.root().join("dbento.toml")).unwrap();
    assert_eq!(now, toml.as_bytes());
}

/// A path that reads as a URL can be a real file, so this flagged connection opens and its write
/// is filed for approval.
#[cfg(unix)]
#[tokio::test]
async fn a_filed_approval_holds_no_canary() {
    let home = tempfile::tempdir().unwrap();
    let toml = format!(
        "dbento = 1\n[connections.lite]\nengine = \"sqlite\"\npath = \"postgres://u:{CANARY}@h/d\"\n"
    );
    let server = serve(&toml, home.path()).await;
    let file = server.root().join(format!("postgres:/u:{CANARY}@h/d"));
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    rusqlite::Connection::open(&file)
        .unwrap()
        .execute_batch("CREATE TABLE t(a INTEGER)")
        .unwrap();
    let args = json!({"connection": "lite", "sql": "DELETE FROM t WHERE a = 1"});
    let answer = text(&server.call("execute", args).await);
    assert!(answer.contains("approval_required"), "{answer}");
    let filed = texts_under(&server.approvals_dir());
    assert!(
        filed.iter().any(|t| t.contains("lite")),
        "the request names its connection: {filed:#?}"
    );
    for text in filed.iter().chain([&answer, &history(&server)]) {
        assert!(!holds_canary(text), "{text}");
    }
}

#[tokio::test]
async fn an_ssh_servers_question_never_reaches_the_ai() {
    let ssh = PlantedSsh::start("Is planted-question your code?", "right").await;
    let home = tempfile::tempdir().unwrap();
    let known = StatePaths::in_dir(home.path()).ssh_known_hosts;
    std::fs::write(known, ssh.known_hosts_line("127.0.0.1")).unwrap();
    let toml = format!(
        "dbento = 1\n[connections.c]\nengine = \"postgres\"\nhost = \"db\"\nuser = \"app\"\ndatabase = \"d\"\nsecret = \"none\"\nssh = {{ host = \"127.0.0.1\", port = {}, user = \"u:{CANARY}\" }}\n",
        ssh.port()
    );
    let server = serve(&toml, home.path()).await;
    let args = json!({"connection": "c", "sql": "SELECT 1"});
    let answer = text(&server.call("query", args).await);
    assert!(
        answer.contains("asks for typed answers"),
        "the server asked: {answer}"
    );
    for text in [&answer, &history(&server)] {
        assert!(
            !text.contains("planted-question") && !holds_canary(text),
            "{text}"
        );
    }
}

/// The warnings are for the person at the terminal; an answer says only what it needs to.
#[tokio::test]
async fn tool_answers_carry_no_login_warning() {
    let home = tempfile::tempdir().unwrap();
    let toml = format!(
        "dbento = 1\n[connections.c]\nengine = \"postgres\"\nhost = \"u:{CANARY}@127.0.0.1\"\nuser = \"u:{CANARY}\"\ndatabase = \"d\"\nsecret = \"none\"\nfolder = \"u:{CANARY}@f\"\n"
    );
    let ws = Workspace::from_text(PathBuf::from("/w"), Path::new("/w/dbento.toml"), &toml).unwrap();
    let warnings = login_warnings(&ws, true);
    assert_eq!(warnings.len(), 3);
    let server = serve(&toml, home.path()).await;
    let list = text(&server.call("list_connections", json!({})).await);
    let args = json!({"connection": "c", "sql": "SELECT 1"});
    let refused = text(&server.call("query", args).await);
    assert!(list.contains("(withheld)"), "{list}");
    assert!(
        refused.contains("`host` looks like it holds a login"),
        "{refused}"
    );
    for answer in [&list, &refused] {
        for warning in &warnings {
            assert!(!answer.contains(&warning.to_string()), "{answer}");
        }
        for words in ["was ever shared", "may hold a password", "warning: "] {
            assert!(!answer.contains(words), "{words}: {answer}");
        }
    }
}

#[tokio::test]
async fn a_file_that_stops_opening_is_told_without_the_login_in_it() {
    let head = "dbento = 1\n[connections.c]\nengine = \"redis\"\n";
    let server = TestServer::start(head).await;
    for (line, key) in [
        (
            format!("database = \"appuser:{CANARY}@h\""),
            "connection `c`: redis `database`",
        ),
        (
            format!("ssh = {{ host = \"b\", jump = [\"appuser:{CANARY}@h x\"] }}"),
            "connection `c`: `ssh.jump` entry 1 ",
        ),
        (
            format!("\"appuser:{CANARY}\" = 1"),
            "`connections.c`: unknown field `(withheld)`",
        ),
    ] {
        std::fs::write(server.root().join("dbento.toml"), format!("{head}{line}\n")).unwrap();
        for (tool, args) in [
            ("list_connections", json!({})),
            ("query", json!({"connection": "c", "sql": "PING"})),
        ] {
            let answer = text(&server.call(tool, args).await);
            assert!(answer.contains(key), "{tool}: {answer}");
            assert!(!answer.contains("appuser"), "{tool}: {answer}");
            assert!(!holds_canary(&answer), "{tool}: {answer}");
        }
    }
}
