//! QA under gpui-pilot: a proxy added or edited in the connection dialog is written without
//! its password, which goes to the keychain, and the connection reaches the database through it.
mod common;

use common::dialog::{
    answers_42, click, close, edit_dialog, fill, into_view, proxy_table, replace, save_and_close,
    secret, stored, tick, until,
};
use common::{Pilot, find_node, launch_args};
use dbento_testkit::{ConnectProxy, SECRET_VAR};
use serde_json::json;

const PW: &str = "pilot-dialog-proxy-Pw";

#[tokio::test(flavor = "multi_thread")]
async fn a_proxy_added_in_the_dialog_is_written_and_connects() {
    let db = dbento_testkit::pg_db().await;
    let proxy = ConnectProxy::start(Some(("alice", PW)), &[]).await;
    let ws = tempfile::tempdir().unwrap();
    std::fs::write(ws.path().join("dbento.toml"), "dbento = 1\n").unwrap();
    let pilot = Pilot::start().await;
    pilot.ok("launch", launch_args("headless", ws.path())).await;
    click(&pilot, "connection-new").await;
    until(&pilot, "the dialog", |t| {
        find_node(t, "conn-name").is_some()
    })
    .await;
    fill(&pilot, "conn-name", "pg").await;
    fill(&pilot, "conn-host", db.host()).await;
    fill(&pilot, "conn-port", &db.port().to_string()).await;
    fill(&pilot, "conn-database", db.database()).await;
    fill(&pilot, "conn-user", db.user()).await;
    secret(&pilot, "conn-password", db.password()).await;
    tick(&pilot, "conn-proxy").await;
    into_view(&pilot, "conn-proxy-type").await;
    pilot
        .ok(
            "click",
            json!({ "target": { "role": "Tab", "name": "HTTP" } }),
        )
        .await;
    fill(&pilot, "conn-proxy-host", "127.0.0.1").await;
    fill(&pilot, "conn-proxy-port", &proxy.port().to_string()).await;
    fill(&pilot, "conn-proxy-user", "alice").await;
    secret(&pilot, "conn-proxy-password", PW).await;
    save_and_close(&pilot).await;
    let text = std::fs::read_to_string(ws.path().join("dbento.toml")).unwrap();
    assert!(text.contains(&proxy_table("pg", proxy.port())), "{text}");
    // The container's password is the word "postgres", which the engine and user lines carry,
    // so the database password is ruled out by the file having no key that could hold it.
    assert!(
        !text.contains(PW) && !text.contains("password") && !text.contains("secret"),
        "no password in the file: {text}"
    );
    stored(&pilot, "pg").await;
    answers_42(&pilot, "pg").await;
    assert!(
        !proxy.targets().is_empty(),
        "the connection went through the proxy"
    );
    close(pilot).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_edited_proxy_connects_and_a_color_edit_leaves_its_table() {
    let db = dbento_testkit::pg_db().await;
    let (old, new) = (
        ConnectProxy::start(Some(("alice", PW)), &[]).await,
        ConnectProxy::start(Some(("alice", PW)), &[]).await,
    );
    let ws = tempfile::tempdir().unwrap();
    let file = ws.path().join("dbento.toml");
    std::fs::write(
        &file,
        format!(
            "dbento = 1\n{}",
            db.connection_toml("pg", &proxy_table("pg", old.port()))
        ),
    )
    .unwrap();
    let pilot = Pilot::start().await;
    let mut args = launch_args("headless", ws.path());
    args["env"] = json!({ SECRET_VAR: db.password() });
    pilot.ok("launch", args).await;
    edit_dialog(&pilot, "pg").await;
    replace(&pilot, "conn-proxy-port", &new.port().to_string()).await;
    secret(&pilot, "conn-proxy-password", PW).await;
    save_and_close(&pilot).await;
    let text = std::fs::read_to_string(&file).unwrap();
    let table = proxy_table("pg", new.port());
    assert!(text.contains(&table) && !text.contains(PW), "{text}");
    stored(&pilot, "pg").await;
    answers_42(&pilot, "pg").await;
    assert!(
        !new.targets().is_empty() && old.targets().is_empty(),
        "through the new proxy only"
    );

    edit_dialog(&pilot, "pg").await;
    tick(&pilot, "conn-color-1").await;
    save_and_close(&pilot).await;
    let after = std::fs::read_to_string(&file).unwrap();
    assert!(
        after.contains("color = ") && after.contains(&table),
        "{after}"
    );
    assert_eq!(
        after[after.find("[connections.pg.proxy]").unwrap()..],
        text[text.find("[connections.pg.proxy]").unwrap()..],
        "the proxy table is untouched"
    );
    close(pilot).await;
}
