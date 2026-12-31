//! The pilot harness shared by the MCP tests: a `gpui-pilot` server in a scratch project,
//! plus helpers that open a SQLite workspace, run a query and read the element tree.
#![allow(dead_code)]

use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use rmcp::model::{CallToolRequestParams, CallToolResult};
use rmcp::service::RunningService;
use rmcp::transport::TokioChildProcess;
use rmcp::{RoleClient, ServiceExt};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::process::Command;

pub mod dialog;
pub mod team;

/// The server binary: `GPUI_PILOT_BIN`, else `gpui-pilot` on `PATH`.
pub fn server_bin() -> PathBuf {
    if let Some(bin) = std::env::var_os("GPUI_PILOT_BIN") {
        return PathBuf::from(bin);
    }
    std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
        .map(|dir| dir.join("gpui-pilot"))
        .find(|bin| bin.is_file())
        .expect("no gpui-pilot server: install it (see gpui-pilot.toml) or set GPUI_PILOT_BIN")
}

/// The optimised app the session backend launches (gpui-pilot.toml's session build). bwrap
/// binds it at its own path, so an existing binary is canonicalised to drop any `..`.
pub fn session_app() -> PathBuf {
    let target = std::env::var_os("CARGO_TARGET_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target"));
    let app = target.join("timing/dbento-app");
    std::fs::canonicalize(&app).unwrap_or(app)
}

pub struct Pilot {
    pub client: RunningService<RoleClient, ()>,
    _root: TempDir,
    _temp: TempDir,
    /// Stand-in session bus; nothing under the pilot may connect to it.
    bus: UnixListener,
}

impl Pilot {
    /// Starts the server in a scratch project whose config launches this package's binary
    /// headless and the optimised app in a session, with a cleared environment that points
    /// the session bus and displays at canaries.
    pub async fn start() -> Pilot {
        let (root, temp) = (TempDir::new().unwrap(), TempDir::new().unwrap());
        let config = format!(
            "[headless]\nbinary = {:?}\n\n[session]\nbinary = {:?}\n",
            env!("CARGO_BIN_EXE_dbento-pilot"),
            session_app()
        );
        std::fs::write(root.path().join("gpui-pilot.toml"), config).unwrap();
        let bus_path = temp.path().join("session_bus");
        let bus = UnixListener::bind(&bus_path).unwrap();
        bus.set_nonblocking(true).unwrap();
        let mut command = Command::new(server_bin());
        command
            .arg("mcp")
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", root.path())
            .env("TMPDIR", temp.path())
            .env(
                "DBUS_SESSION_BUS_ADDRESS",
                format!("unix:path={}", bus_path.display()),
            )
            .env("DISPLAY", ":99")
            .env("WAYLAND_DISPLAY", "gpui-pilot-canary")
            .current_dir(root.path());
        let client = ().serve(TokioChildProcess::new(command).unwrap()).await.unwrap();
        Pilot {
            client,
            _root: root,
            _temp: temp,
            bus,
        }
    }

    /// Calls `tool`, requires success, and returns the whole result.
    pub async fn call(&self, tool: &str, args: Value) -> CallToolResult {
        let Value::Object(args) = args else {
            panic!("arguments must be an object")
        };
        let result = self
            .client
            .call_tool(CallToolRequestParams::new(tool.to_owned()).with_arguments(args))
            .await
            .unwrap_or_else(|e| panic!("{tool}: {e}"));
        assert_ne!(
            result.is_error,
            Some(true),
            "{tool} failed: {:?}",
            result.structured_content
        );
        result
    }

    pub async fn ok(&self, tool: &str, args: Value) -> Value {
        self.call(tool, args)
            .await
            .structured_content
            .expect("structured content")
    }

    pub fn assert_bus_untouched(&self) {
        match self.bus.accept() {
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
            other => panic!("something connected to the session bus: {other:?}"),
        }
    }
}

/// A launch in `mode` at 1280 x 800, scale 1, on workspace `ws`, without a build.
pub fn launch_args(mode: &str, ws: &Path) -> Value {
    json!({ "mode": mode, "build": false, "width": 1280, "height": 800, "scale": 1.0, "args": [ws] })
}

/// A workspace whose one connection, `lite`, is an empty SQLite file.
pub fn sqlite_workspace() -> TempDir {
    let ws = tempfile::tempdir().unwrap();
    write_sqlite_workspace(ws.path());
    ws
}

/// [`sqlite_workspace`] in a folder called `name` inside a scratch directory, for a test whose
/// layout depends on the folder name's width; the directory goes when the guard drops.
pub fn sqlite_workspace_named(name: &str) -> (TempDir, PathBuf) {
    let root = tempfile::tempdir().unwrap();
    let ws = root.path().join(name);
    std::fs::create_dir(&ws).unwrap();
    write_sqlite_workspace(&ws);
    (root, ws)
}

fn write_sqlite_workspace(ws: &Path) {
    std::fs::write(
        ws.join("dbento.toml"),
        "dbento = 1\n\n[connections.lite]\nengine = \"sqlite\"\npath = \"app.db\"\n",
    )
    .unwrap();
    std::fs::write(ws.join("app.db"), b"").unwrap();
}

#[derive(Clone, Copy, Debug)]
pub struct Rect {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
}

/// The tree node for element `id`, if any: a session node carries it as `id`, a headless
/// node as the last segment of its `path`.
pub fn find_node<'a>(tree: &'a Value, id: &str) -> Option<&'a Value> {
    tree["nodes"]
        .as_array()
        .expect("tree nodes")
        .iter()
        .find(|n| {
            n["id"] == json!(id) || n["path"].as_array().and_then(|p| p.last()) == Some(&json!(id))
        })
}

pub fn node<'a>(tree: &'a Value, id: &str) -> &'a Value {
    find_node(tree, id).unwrap_or_else(|| panic!("no {id} in the tree: {tree}"))
}

pub fn bounds(tree: &Value, id: &str) -> Rect {
    let b = &node(tree, id)["bounds"];
    let at = |k: &str| {
        b[k].as_f64()
            .unwrap_or_else(|| panic!("{id} has no bounds: {b}"))
    };
    Rect {
        x: at("x"),
        y: at("y"),
        w: at("w"),
        h: at("h"),
    }
}

/// The accessible name of element `id`, if it is drawn.
pub fn name<'a>(tree: &'a Value, id: &str) -> Option<&'a str> {
    find_node(tree, id).and_then(|n| n["name"].as_str())
}

/// The visible index of the explorer row whose aria label is `aria`.
pub fn row_named(tree: &Value, aria: &str) -> Option<usize> {
    (0..500).find(|i| name(tree, &format!("tree-row-{i}")) == Some(aria))
}

async fn scroll_explorer(pilot: &Pilot, list: Rect, notches: i32) {
    let at = json!({ "x": list.x + list.w / 2.0, "y": list.y + list.h / 2.0 });
    pilot
        .ok(
            "scroll",
            json!({ "target": at, "notches": notches, "notch_ms": 1, "settle_ms": 50 }),
        )
        .await;
}

/// Scrolls the explorer until the row labelled `aria` lies wholly inside the list, since a
/// shared gate server can hold more databases than the virtualized tree draws at once and a
/// click aims at the row's centre, which a clipped edge row may not show.
pub async fn seek(pilot: &Pilot, aria: &str) -> (Value, usize) {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let tree = pilot.ok("tree", json!({})).await;
        assert!(Instant::now() < deadline, "row {aria} never showed: {tree}");
        if find_node(&tree, "schema-tree").is_none() {
            pilot.ok("wait", json!({ "ms": 50 })).await;
            continue;
        }
        let list = bounds(&tree, "schema-tree");
        // Down two notches while the row is undrawn, then one notch toward a clipped row.
        let notches = match row_named(&tree, aria) {
            None => 2,
            Some(ix) => {
                let row = bounds(&tree, &format!("tree-row-{ix}"));
                if row.y < list.y - 0.5 {
                    -1
                } else if row.y + row.h > list.y + list.h + 0.5 {
                    1
                } else {
                    return (tree, ix);
                }
            }
        };
        scroll_explorer(pilot, list, notches).await;
    }
}

/// Opens the explorer row labelled `aria` unless it is open, and waits for its children.
/// The app opens a lone or default schema by itself, and a click would close that one again.
/// A row carries no expanded state, but an open one always has a child under it, if only its
/// loading row, so that child is what tells.
pub async fn open_row(pilot: &Pilot, aria: &str) {
    let inside = [':', '/', '.'].map(|sep| format!("{aria}{sep}"));
    let loading = format!("{aria}:loading");
    let deadline = Instant::now() + Duration::from_secs(60);
    let (mut clicked, mut scrolled_from) = (None::<Instant>, None);
    loop {
        let (tree, ix) = seek(pilot, aria).await;
        assert!(Instant::now() < deadline, "{aria} never opened: {tree}");
        let below = name(&tree, &format!("tree-row-{}", ix + 1));
        if below.is_some_and(|l| l != loading && inside.iter().any(|p| l.starts_with(p))) {
            return;
        }
        let (row, list) = (
            bounds(&tree, &format!("tree-row-{ix}")),
            bounds(&tree, "schema-tree"),
        );
        // At the list's edge a child may just be undrawn: scroll until there is room for one,
        // or until the row stays put because it is the last.
        let room = row.y + 2.0 * row.h <= list.y + list.h + 0.5;
        if below.is_none() && !room && scrolled_from != Some(row.y) {
            scrolled_from = Some(row.y);
            scroll_explorer(pilot, list, 1).await;
            continue;
        }
        // If the app opened the row just before the click, the click closed it. It opens a row
        // only once, so a row still closed well after the click is safe to click again.
        let answered = clicked.is_none_or(|at| at.elapsed() > Duration::from_secs(5));
        if below != Some(loading.as_str()) && answered {
            let toggle = format!("tree-toggle-{ix}");
            pilot
                .ok("click", json!({ "target": { "id": [toggle] } }))
                .await;
            clicked = Some(Instant::now());
        }
        pilot.ok("wait", json!({ "ms": 50 })).await;
    }
}

/// The row count the result footer shows ("2,048 rows", "1,000+ rows").
pub fn rows_loaded(tree: &Value) -> u64 {
    let name = node(tree, "footer-rows")["name"]
        .as_str()
        .expect("footer-rows has a name");
    footer_count(name).unwrap_or_else(|| panic!("no count in {name:?}"))
}

fn footer_count(name: &str) -> Option<u64> {
    name.chars()
        .take_while(|c| c.is_ascii_digit() || *c == ',')
        .filter(char::is_ascii_digit)
        .collect::<String>()
        .parse()
        .ok()
}

/// Selects the connection row with element id `id` and presses Enter, which opens or
/// activates its query tab; a double click on the row only expands it.
pub async fn open_connection(pilot: &Pilot, id: &str) {
    pilot.ok("click", json!({ "target": { "id": [id] } })).await;
    pilot.ok("key", json!({ "keys": "enter" })).await;
}

/// Opens connection `lite` from its row, types `sql`, lifts the row limit when
/// `unlimited`, runs it and waits for the footer to count a first row.
pub async fn run_query(pilot: &Pilot, sql: &str, unlimited: bool) {
    open_connection(pilot, "connection-lite").await;
    pilot
        .ok("tree", json!({ "wait_for": { "id": ["editor"] } }))
        .await;
    pilot
        .ok(
            "type",
            json!({ "target": { "id": ["editor"] }, "text": sql }),
        )
        .await;
    if unlimited {
        // The row-limit button cycles 1k, 10k, 100k, 1M, then no limit.
        for _ in 0..4 {
            pilot
                .ok("click", json!({ "target": { "id": ["row-limit"] } }))
                .await;
        }
        let tree = pilot.ok("tree", json!({})).await;
        assert_eq!(node(&tree, "row-limit")["name"], json!("no limit"));
    }
    pilot
        .ok("click", json!({ "target": { "id": ["run-all"] } }))
        .await;
    // Grid cells carry no AT-SPI id, so both modes wait on the footer, which renders in the
    // same frame as the rows it counts.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        let tree = pilot.ok("tree", json!({})).await;
        let counted = find_node(&tree, "footer-rows")
            .and_then(|n| n["name"].as_str())
            .and_then(footer_count);
        if counted.is_some_and(|n| n > 0) {
            return;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "no rows within 30 s: {tree}"
        );
        pilot.ok("wait", json!({ "ms": 50 })).await;
    }
}

/// The committed demo workspace, `make demo`'s source.
const DEMO: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../examples/demo");

fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_dir(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), target).unwrap();
        }
    }
}

/// A fresh copy of the demo workspace in a folder named `shop` (the name the approval dialog
/// shows), with shop.sqlite built from its seed through core, as `make demo` builds it.
pub async fn demo_workspace() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().join("shop");
    copy_dir(Path::new(DEMO), &ws);
    std::fs::write(ws.join("shop.sqlite"), b"").unwrap();
    let seed = std::fs::read_to_string(ws.join("seed.sql")).unwrap();
    let w = dbento_core::Workspace::open(&ws).unwrap();
    let conn = w.declared("shop").unwrap();
    let mut s = dbento_core::connect(&w, conn, None, Default::default())
        .await
        .unwrap();
    {
        let mut script = s.script(&seed);
        while let Some(p) = script.next().await {
            let mut stream = p.unwrap().execute(Default::default()).await.unwrap();
            while stream.next_batch().await.unwrap().is_some() {}
        }
    }
    s.close().await.unwrap();
    (dir, ws)
}

/// The approval target of `conn` as `ws` resolves it now, or a fixed stand-in for a name
/// it cannot resolve.
pub fn approval_target(ws: &Path, conn: &str) -> dbento_core::ApprovalTarget {
    let resolved = dbento_core::Workspace::open(ws)
        .ok()
        .and_then(|w| w.connection(conn).map(std::borrow::Cow::into_owned));
    let config = resolved.unwrap_or_else(|| {
        dbento_core::Workspace::from_text(
            PathBuf::from("/nowhere"),
            Path::new("/nowhere/dbento.toml"),
            "dbento = 1\n[connections.x]\nengine = \"postgres\"\nhost = \"nowhere\"\nuser = \"u\"\ndatabase = \"x\"\n",
        )
        .unwrap()
        .declared("x")
        .unwrap()
        .clone()
    });
    // Only a file that exists can be approved, so a missing one is made empty.
    if let Some(file) = config.file_path().filter(|f| !f.exists()) {
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, "").unwrap();
    }
    dbento_core::ApprovalTarget::of(&config)
}
