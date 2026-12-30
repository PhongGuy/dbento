//! What the AI is told when a connection has a login in a plain field.
use crate::common::TestServer;
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

/// A server that refuses every Postgres login, quoting the user it was sent; returns its port.
async fn quoting_postgres() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let mut startup = vec![0; 1024];
            let n = stream.read(&mut startup).await.unwrap_or(0);
            let sent = String::from_utf8_lossy(&startup[..n]).into_owned();
            let user = sent.split('\0').skip_while(|w| !w.ends_with("user")).nth(1);
            let said = format!("no entry for \"{}\"", user.unwrap_or("nobody"));
            let fields = format!("SFATAL\0VFATAL\0C28000\0M{said}\0\0");
            let mut reply = vec![b'E'];
            reply.extend((fields.len() as u32 + 4).to_be_bytes());
            reply.extend(fields.as_bytes());
            let _ = stream.write_all(&reply).await;
        }
    });
    port
}

async fn told(user: &str) -> String {
    let port = quoting_postgres().await;
    let toml = format!(
        "dbento = 1\n[connections.c]\nengine = \"postgres\"\nhost = \"127.0.0.1\"\nport = {port}\ndatabase = \"d\"\nuser = \"{user}\"\nsecret = \"none\"\ntls = \"off\"\n"
    );
    let server = TestServer::start(&toml).await;
    let e = server
        .err("query", json!({"connection": "c", "sql": "SELECT 1"}))
        .await;
    assert_eq!(e["code"], "connect", "{e}");
    e.to_string()
}

#[tokio::test]
async fn a_real_connect_with_a_flagged_user_tells_the_ai_no_words() {
    // The server is heard when nothing is flagged, so its silence below is the gate's.
    assert!(told("app").await.contains("no entry for"));
    let text = told("app:hunter2").await;
    assert!(
        !text.contains("hunter2") && !text.contains("no entry"),
        "{text}"
    );
    assert!(
        text.contains("The error message is withheld, because `user` may hold a password."),
        "{text}"
    );
}
