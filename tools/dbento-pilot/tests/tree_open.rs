//! Opening an explorer row under gpui-pilot: a schema the app opened by itself stays open while
//! its tables still load, and a closed one is opened.
mod common;

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use common::{Pilot, launch_args, name, open_row, row_named, seek};
use serde_json::json;

/// Text only the table listing's SQL holds.
const LISTS_TABLES: &[u8] = b"c.relkind IN ('r'";

/// Whether the relay may pass the table listing on.
type Gate = Arc<(Mutex<bool>, Condvar)>;

/// A relay to the server at `to` that keeps the table listing back until `gate` opens, so the
/// app stays at an open schema whose tables are still loading. Returns its port.
fn relay(to: String, gate: Gate) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for client in listener.incoming() {
            let (Ok(mut client), Ok(mut server)) = (client, TcpStream::connect(&to)) else {
                return;
            };
            let (mut asks, mut sends) = (client.try_clone().unwrap(), server.try_clone().unwrap());
            std::thread::spawn(move || std::io::copy(&mut server, &mut client));
            let gate = gate.clone();
            std::thread::spawn(move || {
                let mut buf = [0; 16 * 1024];
                while let Ok(n @ 1..) = asks.read(&mut buf) {
                    if buf[..n]
                        .windows(LISTS_TABLES.len())
                        .any(|w| w == LISTS_TABLES)
                    {
                        let open = gate.0.lock().unwrap();
                        drop(gate.1.wait_while(open, |open| !*open).unwrap());
                    }
                    if sends.write_all(&buf[..n]).is_err() {
                        break;
                    }
                }
                let _ = sends.shutdown(std::net::Shutdown::Both);
            });
        }
    });
    port
}

#[tokio::test(flavor = "multi_thread")]
async fn a_schema_is_opened_once_whether_the_app_or_the_test_opens_it() {
    let db = dbento_testkit::pg_db().await;
    db.admin()
        .await
        .batch_execute("CREATE TABLE t (id int PRIMARY KEY)")
        .await
        .unwrap();
    let gate = Gate::default();
    let port = relay(format!("{}:{}", db.host(), db.port()), gate.clone());
    let toml = db
        .connection_toml("pg", "")
        .replace(&format!("port = {}", db.port()), &format!("port = {port}"));
    assert!(toml.contains(&format!("port = {port}")), "{toml}");
    let ws = tempfile::tempdir().unwrap();
    std::fs::write(ws.path().join("dbento.toml"), format!("dbento = 1\n{toml}")).unwrap();
    let pilot = Pilot::start().await;
    let mut args = launch_args("headless", ws.path());
    args["env"] = json!({ dbento_testkit::SECRET_VAR: db.password() });
    pilot.ok("launch", args).await;

    pilot
        .ok(
            "click",
            json!({ "target": { "id": ["connection-toggle-pg"] } }),
        )
        .await;
    let (tree, ix) = seek(&pilot, "pg.public").await;
    assert_eq!(
        name(&tree, &format!("tree-row-{}", ix + 1)),
        Some("pg.public:loading")
    );
    let release = async {
        tokio::time::sleep(Duration::from_secs(1)).await;
        *gate.0.lock().unwrap() = true;
        gate.1.notify_all();
    };
    tokio::join!(open_row(&pilot, "pg.public"), release);
    seek(&pilot, "pg.public.t").await;

    // Closed by hand, the same row is opened again.
    pilot
        .ok(
            "click",
            json!({ "target": { "id": [format!("tree-toggle-{ix}")] } }),
        )
        .await;
    let deadline = Instant::now() + Duration::from_secs(30);
    while row_named(&pilot.ok("tree", json!({})).await, "pg.public.t").is_some() {
        assert!(Instant::now() < deadline, "pg.public never closed");
    }
    open_row(&pilot, "pg.public").await;
    seek(&pilot, "pg.public.t").await;
    assert_eq!(pilot.ok("close", json!({})).await["exit_code"], json!(0));
    pilot.assert_bus_untouched();
}
