//! A pasted connection URL never shows its password in the element tree or any reply.
mod common;

use std::time::{Duration, Instant};

use common::{Pilot, dialog, find_node, launch_args, sqlite_workspace};
use serde_json::{Value, json};

/// Every three-character run of `secret` that appears in `log`.
fn leaks(log: &str, secret: &str) -> Vec<String> {
    let chars: Vec<char> = secret.chars().collect();
    let runs = chars.windows(3).map(|w| w.iter().collect::<String>());
    runs.filter(|run| log.contains(run.as_str())).collect()
}

/// Calls `tool` and appends its whole result, structured and text, to `log`.
async fn logged(pilot: &Pilot, log: &mut String, tool: &str, args: Value) -> Value {
    let result = pilot.call(tool, args).await;
    log.push_str(&serde_json::to_string(&result).unwrap());
    log.push('\n');
    result.structured_content.expect("structured content")
}

async fn until_node(pilot: &Pilot, log: &mut String, id: &str) -> Value {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let tree = logged(pilot, log, "tree", json!({})).await;
        if find_node(&tree, id).is_some() {
            return tree;
        }
        assert!(Instant::now() < deadline, "{id} never appeared: {tree}");
        pilot.ok("wait", json!({ "ms": 50 })).await;
    }
}

/// Sets the clipboard outside the log, since that reply repeats the text by design.
async fn copy(pilot: &Pilot, text: &str) {
    pilot.ok("clipboard", json!({ "set": text })).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_pasted_password_never_reaches_the_tree() {
    // Every three-character run holds a symbol, so nothing else can match by chance.
    let (button, refused, field) = ("Q#z7!v%K9&", "V@y3^W#k6!", "J%q4&X^b8@");
    let (unknown, redis) = ("H*r9^D!c4$", "T!w6^Y$p2*");
    let string = "N@d5^S&g3*";
    let ws = sqlite_workspace();
    let pilot = Pilot::start().await;
    let mut log = String::new();
    let args = launch_args("headless", ws.path());
    logged(&pilot, &mut log, "launch", args).await;
    let target = |id: &str| json!({ "target": { "id": [id] } });
    logged(&pilot, &mut log, "click", target("connection-new")).await;
    until_node(&pilot, &mut log, "conn-paste-url").await;

    // Raw, as many people paste it: one `@`, so the parser can still tell where it ends.
    copy(
        &pilot,
        &format!("postgres://app:{button}@db.co/shop?sslmode=require"),
    )
    .await;
    logged(&pilot, &mut log, "click", target("conn-paste-url")).await;
    let tree = until_node(&pilot, &mut log, "conn-url-filled").await;
    assert!(find_node(&tree, "conn-url-notes").is_some(), "{tree}");
    logged(&pilot, &mut log, "click", target("conn-url-undo")).await;

    // Two raw `@` and a `/`: refused, and the refusal repeats nothing.
    copy(&pilot, &format!("postgres://app:{refused}/@db.co/shop")).await;
    logged(&pilot, &mut log, "click", target("conn-paste-url")).await;
    until_node(&pilot, &mut log, "conn-url-error").await;

    // A scheme Dbento does not know may carry a password as well, so Host never takes it.
    copy(
        &pilot,
        &format!("cockroachdb://db.co/shop?user=app&password={unknown}"),
    )
    .await;
    logged(&pilot, &mut log, "click", target("conn-host")).await;
    logged(&pilot, &mut log, "key", json!({ "keys": "ctrl-v" })).await;
    let tree = logged(&pilot, &mut log, "tree", json!({})).await;
    let says = find_node(&tree, "conn-url-error").and_then(|n| n["name"].as_str());
    assert!(
        says.is_some_and(|s| s.contains("does not know this kind of URL")),
        "{tree}"
    );

    // Nor does it take a connection string that fits several databases.
    copy(
        &pilot,
        &format!("Server=db.co;Database=shop;User Id=app;Password={string}"),
    )
    .await;
    logged(&pilot, &mut log, "click", target("conn-host")).await;
    logged(&pilot, &mut log, "key", json!({ "keys": "ctrl-v" })).await;
    let tree = logged(&pilot, &mut log, "tree", json!({})).await;
    let says = find_node(&tree, "conn-url-error").and_then(|n| n["name"].as_str());
    assert!(
        says.is_some_and(|s| s.contains("does not say which database")),
        "{tree}"
    );

    // Redis takes a userinfo without `:` as the password, so it never shows as the user.
    copy(&pilot, &format!("redis://{redis}@db.co:6379/0")).await;
    logged(&pilot, &mut log, "click", target("conn-paste-url")).await;
    until_node(&pilot, &mut log, "conn-url-filled").await;
    logged(&pilot, &mut log, "click", target("conn-url-undo")).await;

    // Pasted into Host, the text goes to the form and not into the field.
    copy(&pilot, &format!("postgres://app:{field}@db.co/shop")).await;
    logged(&pilot, &mut log, "click", target("conn-host")).await;
    logged(&pilot, &mut log, "key", json!({ "keys": "ctrl-v" })).await;
    let tree = until_node(&pilot, &mut log, "conn-url-filled").await;
    assert!(find_node(&tree, "conn-url-error").is_none(), "{tree}");
    assert!(log.contains("db.co"), "the host does show: {log}");

    for secret in [button, refused, unknown, string, redis, field] {
        assert_eq!(leaks(&log, secret), Vec::<String>::new(), "{log}");
    }
    dialog::discard(&pilot).await;
    assert_eq!(pilot.ok("close", json!({})).await["exit_code"], json!(0));
    pilot.assert_bus_untouched();
}
