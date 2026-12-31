//! MySQL in the app under gpui-pilot: a read-only refusal, the tree, open data, an edit committed,
//! a foreign key followed, EXPLAIN analyzing a read while only planning a write, and a manual
//! run asking before DDL commits its transaction.
mod common;
use std::path::Path;
use std::time::{Duration, Instant};

use common::{Pilot, find_node, launch_args, name, open_row, seek};
use serde_json::{Value, json};

async fn until(pilot: &Pilot, what: &str, done: impl Fn(&Value) -> bool) -> Value {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let tree = pilot.ok("tree", json!({})).await;
        if done(&tree) {
            return tree;
        }
        assert!(Instant::now() < deadline, "{what} never happened: {tree}");
        pilot.ok("wait", json!({ "ms": 50 })).await;
    }
}
async fn click(pilot: &Pilot, id: &str, extra: Value) {
    let mut args = json!({ "target": { "id": [id] } });
    if let (Some(a), Some(e)) = (args.as_object_mut(), extra.as_object()) {
        a.extend(e.clone());
    }
    pilot.ok("click", args).await;
}
async fn launch(ws: &Path, password: &str) -> Pilot {
    let pilot = Pilot::start().await;
    let mut args = launch_args("headless", ws);
    args["env"] = json!({ dbento_testkit::MY_SECRET_VAR: password });
    pilot.ok("launch", args).await;
    pilot
}
async fn my_exec(ws: &Path, password: &str, sql: &str) {
    let w = dbento_core::Workspace::open(ws).unwrap();
    let conn = w.declared("my").unwrap();
    let secret = Some(dbento_core::Secret::new(password));
    let mut s = dbento_core::connect(&w, conn, secret, Default::default())
        .await
        .unwrap();
    {
        let mut script = s.script(sql);
        while let Some(p) = script.next().await {
            let mut stream = p.unwrap().execute(Default::default()).await.unwrap();
            while stream.next_batch().await.unwrap().is_some() {}
        }
    }
    s.close().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn mysql_refuses_a_read_only_write_then_browses_and_opens_a_table() {
    let db = dbento_testkit::mysql_db().await;
    let ws = tempfile::tempdir().unwrap();
    std::fs::write(
        ws.path().join("dbento.toml"),
        format!(
            "dbento = 1\n{}{}",
            db.connection_toml("my", ""),
            db.connection_toml("ro", "read_only = true")
        ),
    )
    .unwrap();
    my_exec(
        ws.path(),
        db.password(),
        "CREATE TABLE t (id INT PRIMARY KEY, name VARCHAR(10)); INSERT INTO t VALUES (1, 'a'), (2, 'b')",
    )
    .await;

    // A write on the read-only connection fails in the database and changes nothing.
    let pilot = launch(ws.path(), db.password()).await;
    common::open_connection(&pilot, "connection-ro").await;
    pilot
        .ok("tree", json!({ "wait_for": { "id": ["editor"] } }))
        .await;
    pilot
        .ok(
            "type",
            json!({ "target": { "id": ["editor"] }, "text": "INSERT INTO t VALUES (3, 'c')" }),
        )
        .await;
    click(&pilot, "run-all", json!({})).await;
    let tree = until(&pilot, "the refusal", |t| {
        find_node(t, "result-error").is_some()
    })
    .await;
    let says = name(&tree, "result-error-message").unwrap_or_default();
    assert!(says.starts_with("read-only session:"), "{says}");
    assert_eq!(
        db.scalar("SELECT COUNT(*) FROM t").await.as_deref(),
        Some("2")
    );
    assert_eq!(pilot.ok("close", json!({})).await["exit_code"], json!(0));
    pilot.assert_bus_untouched();

    // The tree lists the database and its table; Open data runs the SELECT with a plain-query note.
    let pilot = launch(ws.path(), db.password()).await;
    click(&pilot, "connection-toggle-my", json!({})).await;
    let schema = format!("my.{}", db.database());
    let table = format!("{schema}.t");
    open_row(&pilot, &schema).await;
    let (_, ix) = seek(&pilot, &table).await;
    click(
        &pilot,
        &format!("tree-row-{ix}"),
        json!({ "button": "right" }),
    )
    .await;
    until(&pilot, "the table menu", |t| {
        find_node(t, "tree-menu-open").is_some()
    })
    .await;
    click(&pilot, "tree-menu-open", json!({})).await;
    let tree = until(&pilot, "two rows", |t| {
        name(t, "footer-rows") == Some("2 rows")
    })
    .await;
    assert!(find_node(&tree, "browse-not-editable").is_none(), "{tree}");
    assert!(find_node(&tree, "notice").is_none(), "{tree}");
    assert_eq!(pilot.ok("close", json!({})).await["exit_code"], json!(0));
    pilot.assert_bus_untouched();
}

#[tokio::test(flavor = "multi_thread")]
async fn mysql_edits_a_row_commits_and_follows_a_foreign_key() {
    let db = dbento_testkit::mysql_db().await;
    let ws = tempfile::tempdir().unwrap();
    std::fs::write(
        ws.path().join("dbento.toml"),
        format!("dbento = 1\n{}", db.connection_toml("my", "")),
    )
    .unwrap();
    my_exec(
        ws.path(),
        db.password(),
        "CREATE TABLE parent (id INT PRIMARY KEY, name VARCHAR(10)); \
         CREATE TABLE child (id INT PRIMARY KEY, parent_id INT, note VARCHAR(10), \
           FOREIGN KEY (parent_id) REFERENCES parent (id)); \
         INSERT INTO parent VALUES (1, 'p1'), (2, 'p2'); INSERT INTO child VALUES (1, 2, 'a'), (2, 1, 'b')",
    )
    .await;
    let pilot = launch(ws.path(), db.password()).await;
    click(&pilot, "connection-toggle-my", json!({})).await;
    let schema = format!("my.{}", db.database());
    let table = format!("{schema}.child");
    open_row(&pilot, &schema).await;
    let (_, ix) = seek(&pilot, &table).await;
    click(
        &pilot,
        &format!("tree-row-{ix}"),
        json!({ "button": "right" }),
    )
    .await;
    until(&pilot, "the table menu", |t| {
        find_node(t, "tree-menu-open").is_some()
    })
    .await;
    click(&pilot, "tree-menu-open", json!({})).await;
    let tree = until(&pilot, "two rows", |t| {
        name(t, "footer-rows") == Some("2 rows")
    })
    .await;
    assert!(find_node(&tree, "browse-not-editable").is_none(), "{tree}");

    // Edit a note from the keyboard, save, and commit.
    click(&pilot, "cell-0-2", json!({})).await;
    pilot.ok("key", json!({ "keys": "enter" })).await;
    until(&pilot, "the cell editor", |t| {
        find_node(t, "cell-editor").is_some()
    })
    .await;
    pilot.ok("type", json!({ "text": "z" })).await;
    pilot.ok("key", json!({ "keys": "enter" })).await;
    until(&pilot, "one pending change", |t| {
        name(t, "pending-changes") == Some("1 pending change")
    })
    .await;
    click(&pilot, "save-edits", json!({})).await;
    until(&pilot, "the prompt", |t| {
        find_node(t, "apply-commit").is_some()
    })
    .await;
    click(&pilot, "apply-commit", json!({})).await;
    until(&pilot, "the committed value", |t| {
        name(t, "cell-0-2") == Some("z") && find_node(t, "pending-changes").is_none()
    })
    .await;
    assert_eq!(
        db.scalar("SELECT note FROM child WHERE id = 1")
            .await
            .as_deref(),
        Some("z")
    );

    // The row's outgoing key opens the parent it names.
    click(&pilot, "inspector-toggle", json!({})).await;
    until(&pilot, "the inspector", |t| {
        find_node(t, "inspector-title").is_some() || find_node(t, "inspector-empty").is_some()
    })
    .await;
    click(&pilot, "cell-0-1", json!({})).await;
    until(&pilot, "the outgoing link", |t| {
        name(t, "ref-out-0") == Some("parent id = 2")
    })
    .await;
    click(&pilot, "ref-out-0", json!({})).await;
    until(&pilot, "parent filtered to id 2", |t| {
        name(t, "footer-rows") == Some("1 row") && name(t, "cell-0-1") == Some("p2")
    })
    .await;
    assert_eq!(pilot.ok("close", json!({})).await["exit_code"], json!(0));
    pilot.assert_bus_untouched();
}

#[tokio::test(flavor = "multi_thread")]
async fn mysql_analyzes_a_read_and_only_plans_a_write() {
    let db = dbento_testkit::mysql_db().await;
    let ws = tempfile::tempdir().unwrap();
    std::fs::write(
        ws.path().join("dbento.toml"),
        format!("dbento = 1\n{}", db.connection_toml("my", "")),
    )
    .unwrap();
    my_exec(
        ws.path(),
        db.password(),
        "CREATE TABLE t (id INT PRIMARY KEY, a INT); INSERT INTO t VALUES (1, 10), (2, 20)",
    )
    .await;
    let pilot = launch(ws.path(), db.password()).await;
    common::open_connection(&pilot, "connection-my").await;
    pilot
        .ok("tree", json!({ "wait_for": { "id": ["editor"] } }))
        .await;
    pilot
        .ok(
            "type",
            json!({ "target": { "id": ["editor"] },
                    "text": "UPDATE t SET a = a + 1 WHERE id = 1;\nSELECT * FROM t WHERE a > 5" }),
        )
        .await;

    // The caret sits in the SELECT: ANALYZE runs it unasked and shows its timings, no note.
    pilot.ok("key", json!({ "keys": "ctrl-shift-e" })).await;
    let tree = until(&pilot, "the analyzed read", |t| {
        name(t, "plan-node-0").is_some_and(|n| n.starts_with("Filter"))
    })
    .await;
    assert!(find_node(&tree, "confirm-run").is_none(), "{tree}");
    assert!(find_node(&tree, "plan-note").is_none(), "{tree}");

    // ANALYZE of the UPDATE asks nothing, shows its plan with the plan-only note, and runs nothing.
    pilot.ok("key", json!({ "keys": "ctrl-home" })).await;
    pilot.ok("key", json!({ "keys": "ctrl-shift-e" })).await;
    let tree = until(&pilot, "the write's plan", |t| {
        (0..8).any(|i| name(t, &format!("plan-node-{i}")).is_some_and(|n| n.starts_with("Update")))
    })
    .await;
    assert!(find_node(&tree, "confirm-run").is_none(), "{tree}");
    assert!(find_node(&tree, "plan-note").is_some(), "{tree}");
    assert_eq!(
        db.scalar("SELECT CAST(a AS CHAR) FROM t WHERE id = 1")
            .await
            .as_deref(),
        Some("10")
    );
    assert_eq!(pilot.ok("close", json!({})).await["exit_code"], json!(0));
    pilot.assert_bus_untouched();
}

#[tokio::test(flavor = "multi_thread")]
async fn mysql_hide_from_ai_asks_for_the_login_and_shows_the_grants() {
    let db = dbento_testkit::mysql_db().await;
    let ws = tempfile::tempdir().unwrap();
    std::fs::write(
        ws.path().join("dbento.toml"),
        format!("dbento = 1\n{}", db.connection_toml("my", "")),
    )
    .unwrap();
    my_exec(
        ws.path(),
        db.password(),
        "CREATE TABLE t (id INT PRIMARY KEY, email VARCHAR(50))",
    )
    .await;
    let pilot = launch(ws.path(), db.password()).await;
    click(&pilot, "connection-toggle-my", json!({})).await;
    let schema = format!("my.{}", db.database());
    let (table, column) = (format!("{schema}.t"), format!("{schema}.t.email"));
    open_row(&pilot, &schema).await;
    open_row(&pilot, &table).await;
    let (_, ix) = seek(&pilot, &column).await;
    click(
        &pilot,
        &format!("tree-row-{ix}"),
        json!({ "button": "right" }),
    )
    .await;
    until(&pilot, "the menu", |t| {
        find_node(t, "tree-menu-hide-ai").is_some()
    })
    .await;
    click(&pilot, "tree-menu-hide-ai", json!({})).await;
    until(&pilot, "the login prompt", |t| {
        find_node(t, "save-name").is_some()
    })
    .await;
    pilot
        .ok(
            "type",
            json!({ "target": { "id": ["save-name"] }, "text": "dbento_ai" }),
        )
        .await;
    click(&pilot, "save-ok", json!({})).await;
    let tree = until(&pilot, "the grants", |t| {
        find_node(t, "ai-guidance-copy").is_some()
    })
    .await;
    let sql = name(&tree, "confirm-sql").unwrap_or_default();
    assert!(sql.contains("REFERENCES (`email`)"), "{sql}");
    let toml = std::fs::read_to_string(ws.path().join("dbento.toml")).unwrap();
    assert!(
        toml.contains(&format!("hidden = [\"{}.t.email\"]", db.database())),
        "{toml}"
    );
    assert_eq!(pilot.ok("close", json!({})).await["exit_code"], json!(0));
}

#[tokio::test(flavor = "multi_thread")]
async fn mysql_manual_mode_asks_before_ddl_then_stops_the_run() {
    let db = dbento_testkit::mysql_db().await;
    let ws = tempfile::tempdir().unwrap();
    std::fs::write(
        ws.path().join("dbento.toml"),
        format!(
            "dbento = 1\n{}",
            db.connection_toml("my", "transaction_mode = \"manual\"")
        ),
    )
    .unwrap();
    my_exec(
        ws.path(),
        db.password(),
        "CREATE TABLE t (id INT PRIMARY KEY)",
    )
    .await;

    let pilot = launch(ws.path(), db.password()).await;
    common::open_connection(&pilot, "connection-my").await;
    let tree = pilot
        .ok("tree", json!({ "wait_for": { "id": ["txn-mode"] } }))
        .await;
    assert_eq!(name(&tree, "txn-mode"), Some("Manual"));
    assert_eq!(
        name(&tree, "txn-mode-tip"),
        Some(dbento_app::txn::MYSQL_LOCK_TABLES)
    );
    pilot
        .ok(
            "type",
            json!({
                "target": { "id": ["editor"] },
                "text": "INSERT INTO t VALUES (1); ALTER TABLE t ADD COLUMN y INT; INSERT INTO t VALUES (2)"
            }),
        )
        .await;
    click(&pilot, "run-all", json!({})).await;
    until(&pilot, "the commit question", |t| {
        find_node(t, "confirm-run").is_some()
    })
    .await;
    click(&pilot, "confirm-run", json!({})).await;
    let want = dbento_app::txn::ended_text(dbento_core::Engine::Mysql, 2);
    until(&pilot, "the stop notice", |t| {
        name(t, "status-session") == Some(want.as_str())
    })
    .await;
    assert_eq!(pilot.ok("close", json!({})).await["exit_code"], json!(0));
    pilot.assert_bus_untouched();
    assert_eq!(
        db.scalar("SELECT COUNT(*) FROM t").await.as_deref(),
        Some("1")
    );
}
