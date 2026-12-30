//! No answer an AI gets holds a password that sits in a plain field, nor what an SSH server asked,
//! and neither reaches the files the server keeps.
use std::path::Path;

use crate::common::{TestServer, text};
use dbento_core::{SshEnv, SshHome, StatePaths};
use dbento_testkit::{CANARY, PlantedSsh, canary_fields, canary_toml, closed_port};
use serde_json::json;

/// A server over `toml` whose SSH home and known_hosts are in `home`.
async fn serve(toml: &str, home: &Path) -> TestServer {
    let known = StatePaths::in_dir(home).ssh_known_hosts;
    let env = SshEnv::new(SshHome::new(home, "tester"), known);
    TestServer::start_with(toml, move |o| o.ssh_env(env).env_lookup(|_| None)).await
}

/// What the server wrote to its history; empty before its first entry.
fn history(server: &TestServer) -> String {
    std::fs::read_to_string(server.history_file()).unwrap_or_default()
}

/// Every answer about every connection, then the history and the approvals folder.
async fn texts(server: &TestServer, port: u16) -> Vec<String> {
    let mut texts = vec![text(&server.call("list_connections", json!({})).await)];
    for field in canary_fields(port).iter().filter(|f| f.opens) {
        for (tool, sql) in [("query", "SELECT 1"), ("execute", "DELETE FROM t")] {
            let args = json!({"connection": field.name, "sql": sql});
            let answer = text(&server.call(tool, args).await);
            texts.push(format!("{} {tool}: {answer}", field.name));
        }
    }
    texts.push(history(server));
    texts.extend(files_under(&server.approvals_dir()));
    texts
}

/// The text of every file below `dir`; none while the server has not made the folder.
fn files_under(dir: &Path) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut texts = Vec::new();
    for entry in entries {
        let path = entry.unwrap().path();
        if path.is_dir() {
            texts.extend(files_under(&path));
        } else {
            texts.push(String::from_utf8_lossy(&std::fs::read(path).unwrap()).into_owned());
        }
    }
    texts
}

#[tokio::test]
async fn no_field_leaks_its_canary() {
    let port = closed_port();
    let home = tempfile::tempdir().unwrap();
    let server = serve(&canary_toml(port), home.path()).await;
    let texts = texts(&server, port).await;
    assert!(
        texts[0].contains("access-key-id"),
        "the canaries are listed: {texts:#?}"
    );
    let leaks: Vec<&String> = texts.iter().filter(|t| t.contains(CANARY)).collect();
    assert!(leaks.is_empty(), "{leaks:#?}");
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
    let filed = files_under(&server.approvals_dir());
    assert!(
        filed.iter().any(|t| t.contains("lite")),
        "the request names its connection: {filed:#?}"
    );
    for text in filed.iter().chain([&answer, &history(&server)]) {
        assert!(!text.contains(CANARY), "{text}");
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
            !text.contains("planted-question") && !text.contains(CANARY),
            "{text}"
        );
    }
}

#[tokio::test]
async fn dbento_toml_keeps_its_bytes() {
    let port = closed_port();
    let toml = canary_toml(port);
    let home = tempfile::tempdir().unwrap();
    let server = serve(&toml, home.path()).await;
    texts(&server, port).await;
    let now = std::fs::read(server.root().join("dbento.toml")).unwrap();
    assert_eq!(now, toml.as_bytes());
}
