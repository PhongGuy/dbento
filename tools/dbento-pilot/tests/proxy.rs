//! The built app runs a query on a Postgres connection that goes through a proxy.
mod common;
use std::time::{Duration, Instant};

use common::{Pilot, find_node, launch_args, open_connection};
use dbento_testkit::{ConnectProxy, SECRET_VAR};
use serde_json::json;

const PW: &str = "pilot-proxy-Pw";

#[tokio::test(flavor = "multi_thread")]
async fn a_proxied_postgres_query_renders_its_result() {
    let db = dbento_testkit::pg_db().await;
    let proxy = ConnectProxy::start(Some(("alice", PW)), &[]).await;
    let ws = tempfile::tempdir().unwrap();
    let table = format!(
        "[connections.pg.proxy]\ntype = \"http\"\nhost = \"127.0.0.1\"\nport = {}\nuser = \"alice\"\n",
        proxy.port()
    );
    std::fs::write(
        ws.path().join("dbento.toml"),
        format!("dbento = 1\n{}", db.connection_toml("pg", &table)),
    )
    .unwrap();
    let pilot = Pilot::start().await;
    let mut args = launch_args("headless", ws.path());
    args["env"] = json!({ SECRET_VAR: db.password(), "DBENTO_PROXY_PASSWORD_PG": PW });
    pilot.ok("launch", args).await;
    open_connection(&pilot, "connection-pg").await;
    pilot
        .ok("tree", json!({ "wait_for": { "id": ["editor"] } }))
        .await;
    pilot
        .ok(
            "type",
            json!({ "target": { "id": ["editor"] }, "text": "SELECT 41 + 1" }),
        )
        .await;
    pilot
        .ok("click", json!({ "target": { "id": ["run-all"] } }))
        .await;
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let tree = pilot.ok("tree", json!({})).await;
        if find_node(&tree, "cell-0-0").and_then(|n| n["name"].as_str()) == Some("42") {
            break;
        }
        assert!(Instant::now() < deadline, "no result: {tree}");
        pilot.ok("wait", json!({ "ms": 50 })).await;
    }
    assert!(
        !proxy.targets().is_empty(),
        "the connection went through the proxy"
    );
    assert_eq!(
        pilot.ok("close", json!({})).await["exit_code"],
        json!(0),
        "the app closes cleanly"
    );
    pilot.assert_bus_untouched();
}
