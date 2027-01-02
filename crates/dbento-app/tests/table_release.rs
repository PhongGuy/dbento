//! A kit table that has been drawn is freed once its last handle goes, and the vendored kit
//! crates are the ones resolved: gpui-component, whose row-menu builder holds the table weakly,
//! gpui-base, whose scrollbar shows for every scroll, and gpui_platform_linux, which passes on
//! every key release on X11.
use gpui_kit::component::table::{Column, DataTable, TableDelegate, TableState};
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{
    App, AppContext as _, Context, Entity, IntoElement, ParentElement as _, Render, Styled as _,
    TestAppContext, Window, div,
};

struct Rows;
impl TableDelegate for Rows {
    fn columns_count(&self, _: &App) -> usize {
        1
    }
    fn rows_count(&self, _: &App) -> usize {
        3
    }
    fn column(&self, _: usize, _: &App) -> Column {
        Column::new("value", "Value")
    }
    fn render_td(
        &mut self,
        row: usize,
        _: usize,
        _: &mut Window,
        _: &mut Context<TableState<Self>>,
    ) -> impl IntoElement {
        div().child(row.to_string())
    }
}

/// Draws its table while it holds one.
struct Host {
    table: Option<Entity<TableState<Rows>>>,
}
impl Render for Host {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
            .size_full()
            .children(self.table.as_ref().map(DataTable::new))
    }
}

#[gpui_kit::test]
fn a_drawn_table_is_freed_once_its_host_lets_go(cx: &mut TestAppContext) {
    crate::support::init(cx);
    let (win, host) = crate::support::open_window(cx, Default::default(), |window, cx| {
        let table = cx.new(|cx| TableState::new(Rows, window, cx).cell_selectable(true));
        cx.new(|_| Host { table: Some(table) })
    })
    .unwrap();
    cx.update_window(win, |_, w, cx| w.render_frame(cx))
        .unwrap();
    let weak = host.read_with(cx, |h, _| h.table.as_ref().map(Entity::downgrade).unwrap());
    host.update(cx, |h, cx| {
        h.table = None;
        cx.notify();
    });
    cx.run_until_parked();
    cx.update_window(win, |_, w, cx| {
        w.refresh();
        w.render_frame(cx)
    })
    .unwrap();
    cx.run_until_parked();
    assert!(
        weak.upgrade().is_none(),
        "the drawn table outlived its host"
    );
}

/// The resolved version of `krate` and whether it comes from a registry.
fn locked(krate: &str) -> (String, bool) {
    let lock = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/../../Cargo.lock"))
        .expect("the workspace lock file");
    let block = lock
        .split("[[package]]")
        .find(|b| b.lines().any(|l| l == format!("name = \"{krate}\"")))
        .expect("the crate is locked");
    let version = block
        .lines()
        .find_map(|l| l.strip_prefix("version = \""))
        .and_then(|v| v.strip_suffix('"'))
        .expect("a version line")
        .to_owned();
    let registry = block.lines().any(|l| l.starts_with("source = "));
    (version, registry)
}

// The registry's 1.2.0 still holds the table strongly in its row-menu builder; the vendored copy does not.
#[test]
fn the_vendored_gpui_component_is_still_the_one_resolved() {
    let (version, registry) = locked("gpui-component");
    let parts: Vec<u64> = version.split('.').map(|p| p.parse().unwrap()).collect();
    assert!(
        parts <= vec![1, 2, 0],
        "gpui-component {version} is locked: re-check the row-menu builder, then drop or re-vendor vendor/gpui-component"
    );
    assert!(
        !(version == "1.2.0" && registry),
        "vendor patch not applied: gpui-component 1.2.0 resolves from the registry"
    );
}

// The freed-table test passes on the kit's own builder too, so the patch is read in the source.
#[test]
fn the_vendored_row_menu_builder_holds_the_table_weakly() {
    let state = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../vendor/gpui-component/src/table/state.rs"
    ))
    .expect("the vendored table state");
    let builders: Vec<&str> = state
        .split(".context_menu({\n")
        .skip(1)
        .filter_map(|body| body.lines().next())
        .map(str::trim)
        .collect();
    assert_eq!(builders, ["let view = cx.entity().downgrade();"]);
}

// The registry's 1.2.0 hides the scrollbar from most wheel scrolls; the vendored copy does not.
#[test]
fn the_vendored_gpui_base_is_still_the_one_resolved() {
    let (version, registry) = locked("gpui-base");
    assert_eq!(
        version, "1.2.0",
        "run the scrollbar tests without the patch, then drop or re-vendor vendor/gpui-base"
    );
    assert!(
        !registry,
        "vendor patch not applied: gpui-base resolves from the registry"
    );
}

// The registry's 0.3.0 loses key releases on X11; the vendored copy does not.
#[test]
fn the_vendored_gpui_platform_linux_is_still_the_one_resolved() {
    let (version, registry) = locked("gpui_platform_linux");
    assert_eq!(
        version, "0.3.0",
        "do the hand check in its DBENTO-PATCHES without the patches, then drop or re-vendor vendor/gpui_platform_linux"
    );
    assert!(
        !registry,
        "vendor patch not applied: gpui_platform_linux resolves from the registry"
    );
}

// Only a real X server sends these events, so both patches are read in the source.
#[test]
fn the_vendored_x11_client_keeps_every_key_release() {
    let client = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../vendor/gpui_platform_linux/src/linux/x11/client.rs"
    ))
    .expect("the vendored X11 client");
    for (patch, line) in [
        (
            "P1, held keys repeat without releases",
            "let repeat = xkb::PerClientFlag::DETECTABLE_AUTO_REPEAT;",
        ),
        (
            "P1, the server is asked for it",
            "xcb_connection.xkb_per_client_flags(",
        ),
        (
            "P2, a second release keeps the first",
            "events.extend(last_key_release.replace(event));",
        ),
    ] {
        let found = client.lines().filter(|l| l.trim() == line).count();
        assert_eq!(found, 1, "{patch}: see DBENTO-PATCHES beside it");
    }
    assert!(
        !client.contains("last_key_release = Some(event);"),
        "P2: a second release overwrites the first"
    );
}
