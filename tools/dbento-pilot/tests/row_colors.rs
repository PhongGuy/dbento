//! The colours of folders and connections under gpui-pilot, in both themes: every explorer row
//! of a coloured folder is tinted without gaps, a search row carries its connection's colour,
//! the marks of a tag and of a connected session differ, and Settings turns the tints off live.
//! Set DBENTO_SHOTS_DIR to keep the shots.
mod common;

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use common::{Pilot, Rect, bounds, find_node, launch_args};
use serde_json::{Value, json};

const TOML: &str = "dbento = 1\n\n[folders.Local]\ncolor = \"green\"\n\n\
[folders.Production]\ncolor = \"red\"\n\n\
[connections.shop]\nengine = \"sqlite\"\npath = \"shop.db\"\nfolder = \"Local\"\n\n\
[connections.shop-prod]\nengine = \"sqlite\"\npath = \"shop-prod.db\"\nfolder = \"Production\"\n\
read_only = true\n";
const TABLES: &str = "CREATE TABLE customers(id INTEGER PRIMARY KEY, name TEXT);\
CREATE TABLE events(id INTEGER PRIMARY KEY, kind TEXT);\
CREATE TABLE order_items(id INTEGER PRIMARY KEY, order_id INTEGER);\
CREATE TABLE orders(id INTEGER PRIMARY KEY, customer_id INTEGER);\
CREATE TABLE products(id INTEGER PRIMARY KEY, name TEXT);";

async fn workspace() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    // The seed needs both files writable, so read_only joins once they hold their tables.
    let writable = TOML.replace("read_only = true\n", "");
    std::fs::write(dir.path().join("dbento.toml"), writable).unwrap();
    for name in ["shop", "shop-prod"] {
        std::fs::write(dir.path().join(format!("{name}.db")), b"").unwrap();
        let w = dbento_core::Workspace::open(dir.path()).unwrap();
        let conn = w.declared(name).unwrap();
        let mut s = dbento_core::connect(&w, conn, None, Default::default())
            .await
            .unwrap();
        {
            let mut script = s.script(TABLES);
            while let Some(p) = script.next().await {
                let mut stream = p.unwrap().execute(Default::default()).await.unwrap();
                while stream.next_batch().await.unwrap().is_some() {}
            }
        }
        s.close().await.unwrap();
    }
    std::fs::write(dir.path().join("dbento.toml"), TOML).unwrap();
    dir
}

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

async fn click(pilot: &Pilot, id: &str) {
    pilot.ok("click", json!({ "target": { "id": [id] } })).await;
}

async fn key(pilot: &Pilot, keys: &str) {
    pilot.ok("key", json!({ "keys": keys })).await;
}

/// The id of the element named `name` whose id starts with `prefix`, and its bounds.
fn named(tree: &Value, prefix: &str, name: &str) -> Option<(String, Rect)> {
    let id = tree["nodes"].as_array()?.iter().find_map(|n| {
        let id = n["path"].as_array()?.last()?.as_str()?;
        (id.starts_with(prefix) && n["name"] == json!(name)).then(|| id.to_owned())
    })?;
    let at = bounds(tree, &id);
    Some((id, at))
}

fn row(tree: &Value, name: &str) -> Rect {
    named(tree, "tree-row-", name)
        .unwrap_or_else(|| panic!("no row {name}: {tree}"))
        .1
}

/// Rests the pointer on the status bar, off every row.
async fn park(pilot: &Pilot) {
    pilot
        .ok("hover", json!({ "target": { "id": ["status-bar"] } }))
        .await;
}

/// A whole-window shot whose RGB pixels are read by position.
struct Shot(Vec<u8>, usize, usize);

impl Shot {
    async fn take(pilot: &Pilot, file: &Path) -> Shot {
        pilot.ok("wait", json!({ "ms": 300 })).await;
        pilot.ok("screenshot", json!({ "save_to": file })).await;
        let bytes = std::fs::read(file).unwrap();
        let mut reader = png::Decoder::new(std::io::Cursor::new(bytes))
            .read_info()
            .unwrap();
        let mut buf = vec![0; reader.output_buffer_size().unwrap()];
        let frame = reader.next_frame(&mut buf).unwrap();
        Shot(buf, frame.line_size, frame.line_size / frame.width as usize)
    }

    fn at(&self, x: f64, y: f64) -> [i32; 3] {
        let at = y as usize * self.1 + x as usize * self.2;
        [0, 1, 2].map(|i| i32::from(self.0[at + i]))
    }

    /// The one colour `r` shows down its right padding, clear of any text.
    fn fill(&self, r: Rect) -> [i32; 3] {
        let x = r.x + r.w - 4.;
        let first = self.at(x, r.y);
        for y in 0..r.h as usize {
            let here = self.at(x, r.y + y as f64);
            assert_eq!(here, first, "the fill of {r:?} breaks at {y}");
        }
        first
    }
}

/// How far `c` leans to red over green.
fn redness(c: [i32; 3]) -> i32 {
    c[0] - c[1]
}

#[tokio::test(flavor = "multi_thread")]
async fn rows_carry_their_colour_until_the_setting_turns_it_off() {
    let temp = tempfile::tempdir().unwrap();
    let dir: PathBuf = std::env::var_os("DBENTO_SHOTS_DIR").map_or(temp.path().into(), Into::into);
    std::fs::create_dir_all(&dir).unwrap();
    for theme in ["dark", "light"] {
        let (ws, state) = (workspace().await, tempfile::tempdir().unwrap());
        let pilot = Pilot::start().await;
        let mut args = launch_args("headless", ws.path());
        args["env"] = json!({ "DBENTO_STATE_DIR": state.path(), dbento_pilot::THEME_VAR: theme });
        pilot.ok("launch", args).await;
        for (conn, toggle) in [
            ("shop", "connection-toggle-shop"),
            ("shop-prod", "connection-toggle[shop-prod]"),
        ] {
            click(&pilot, toggle).await;
            until(&pilot, conn, |t| {
                named(t, "tree-row-", &format!("{conn}.main.products")).is_some()
            })
            .await;
        }
        let tree = pilot.ok("tree", json!({})).await;
        let (orders, _) = named(&tree, "tree-row-", "shop.main.orders").unwrap();
        click(&pilot, &orders).await;
        let tree = until(&pilot, "both connected", |t| {
            find_node(t, "connection-status-shop").is_some()
                && find_node(t, "connection-status[shop-prod]").is_some()
        })
        .await;

        park(&pilot).await;
        let shot = Shot::take(&pilot, &dir.join(format!("colors-explorer-{theme}.png"))).await;
        let list = bounds(&tree, "schema-tree");
        let plain = shot.at(list.x + list.w - 4., list.y + list.h - 8.);
        let events = shot.fill(row(&tree, "shop.main.events"));
        let prod = shot.fill(row(&tree, "shop-prod.main.events"));
        assert_ne!(events, plain, "{theme}: a green row is tinted");
        assert_ne!(prod, plain, "{theme}: a red row is tinted");
        assert!(redness(events) < redness(plain) && redness(prod) > redness(plain));
        for (rows, conn) in [(events, "shop"), (prod, "shop-prod")] {
            for table in ["customers", "order_items", "products"] {
                let name = format!("{conn}.main.{table}");
                assert_eq!(shot.fill(row(&tree, &name)), rows, "{theme}: {name}");
            }
        }
        // The selected row keeps its own fill, inside a ring that stands out from the tint.
        let picked = row(&tree, "shop.main.orders");
        let x = picked.x + picked.w - 40.;
        let (ring, inside) = (shot.at(x, picked.y), shot.at(x, picked.y + 3.));
        assert_eq!(ring, shot.at(x, picked.y + picked.h - 1.), "{theme}");
        assert_ne!(ring, events, "{theme}: the ring stands out");
        assert_ne!(ring, inside, "{theme}: the ring is an edge, not a fill");
        // A tag is a filled square, a connected session a hollow ring.
        let tag = bounds(&tree, "connection-color-shop");
        let close = |a: [i32; 3], b: [i32; 3]| (0..3).all(|i| (a[i] - b[i]).abs() <= 40);
        let middle = shot.at(tag.x + 4., tag.y + 4.);
        assert!(
            close(shot.at(tag.x + 1., tag.y), middle),
            "{theme}: the tag's corners are filled"
        );
        let link = bounds(&tree, "connection-status-shop");
        assert_eq!(
            shot.at(link.x + 6., link.y + 6.),
            events,
            "{theme}: the connected mark is hollow"
        );

        key(&pilot, "ctrl-p").await;
        until(&pilot, "the palette", |t| find_node(t, "palette").is_some()).await;
        pilot.ok("type", json!({ "text": "events" })).await;
        let tree = until(&pilot, "both tables", |t| {
            named(t, "palette-row-", "events \u{b7} shop").is_some()
                && named(t, "palette-row-", "events \u{b7} shop-prod").is_some()
                && find_node(t, "palette-ring-0").is_some()
        })
        .await;
        assert!(find_node(&tree, "palette-tint-1").is_some(), "{tree}");
        Shot::take(&pilot, &dir.join(format!("colors-search-{theme}.png"))).await;
        key(&pilot, "escape").await;
        key(&pilot, "escape").await;
        until(&pilot, "no palette", |t| find_node(t, "palette").is_none()).await;

        // Settings turns the tints off while the explorer shows; the marks stay.
        key(&pilot, "ctrl-,").await;
        until(&pilot, "the setting", |t| {
            find_node(t, "settings-color-backgrounds").is_some()
        })
        .await;
        click(&pilot, "settings-color-backgrounds").await;
        key(&pilot, "escape").await;
        let tree = until(&pilot, "no dialog", |t| {
            find_node(t, "settings-dialog").is_none()
        })
        .await;
        park(&pilot).await;
        let off = Shot::take(&pilot, &dir.join(format!("colors-off-{theme}.png"))).await;
        assert_eq!(off.fill(row(&tree, "shop.main.events")), plain, "{theme}");
        assert_eq!(
            off.fill(row(&tree, "shop-prod.main.events")),
            plain,
            "{theme}"
        );
        assert_ne!(
            off.at(tag.x + 4., tag.y + 4.),
            plain,
            "{theme}: the tag stays"
        );
        assert_eq!(pilot.ok("close", json!({})).await["exit_code"], json!(0));
        pilot.assert_bus_untouched();
    }
}
