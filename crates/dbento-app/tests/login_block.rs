//! The explorer's block over the connections that hold a login in a plain field: what it names,
//! how it goes away and when it comes back.
use std::time::Duration;

use crate::support::{Started, click_id, hover, label_of, present, settle_reload, started};
use dbento_app::connection_dialog::Field;
use dbento_app::explorer::{connection_id, part_id};
use dbento_app::sidebar::connection_tooltip;
use dbento_core::Workspace;
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{AppContext as _, ElementId, TestAppContext, px, size};
use std::path::{Path, PathBuf};

const HEADING: &str = "Passwords may be in dbento.toml";
const LOGIN: &str = "u:hunter2@h";

/// A Postgres connection with these values in its plain fields.
fn pg(name: &str, host: &str, database: &str, user: &str) -> String {
    format!(
        "[connections.{name}]\nengine = \"postgres\"\nhost = \"{host}\"\ndatabase = \"{database}\"\nuser = \"{user}\"\n"
    )
}

fn toml(tables: &[String]) -> String {
    format!("dbento = 1\n{}", tables.concat())
}

/// A connection with a login in its host.
fn bad(name: &str) -> String {
    pg(name, LOGIN, "d", "u")
}

fn good(name: &str) -> String {
    pg(name, "h", "d", "u")
}

/// Rewrites `dbento.toml` and lets the app read it.
fn reload(cx: &mut TestAppContext, s: &Started, text: &str) {
    std::fs::write(s.dir.path().join("dbento.toml"), text).unwrap();
    let shell = s.shell.clone();
    cx.update_window(s.win, |_, w, cx| {
        shell.update(cx, |s, cx| s.workspace_files_changed(w, cx))
    })
    .unwrap();
    settle_reload(cx, &s.shell);
}

fn shown(cx: &mut TestAppContext, s: &Started) -> bool {
    present(cx, s.win, "login-block")
}

/// The text of the block's row for connection `name`.
fn row(cx: &mut TestAppContext, s: &Started, name: &str) -> Option<String> {
    let id = part_id("login-text", name);
    present(cx, s.win, id.clone()).then(|| label_of(cx, s.win, id).unwrap())
}

#[gpui_kit::test]
fn the_block_names_connection_and_field_but_no_value(cx: &mut TestAppContext) {
    let s = started(
        cx,
        &toml(&[
            good("clean"),
            pg("prod", LOGIN, LOGIN, "u:hunter2"),
            pg("shop", "h", "password=hunter2", "u"),
        ]),
    );
    assert_eq!(
        label_of(cx, s.win, "login-heading").as_deref(),
        Some(HEADING)
    );
    assert_eq!(
        row(cx, &s, "prod").as_deref(),
        Some("`prod`: `host`, `database`")
    );
    assert_eq!(row(cx, &s, "shop").as_deref(), Some("`shop`: `database`"));
    assert_eq!(row(cx, &s, "clean"), None);
    assert_eq!(
        label_of(cx, s.win, "login-advice").as_deref(),
        Some(
            "Take the login out of the field; a password belongs in the keychain, never in dbento.toml. If this file was ever shared, by git or team sync, change the password too: the history keeps the old one."
        )
    );
    assert!(!present(cx, s.win, "login-more"));
}

#[gpui_kit::test]
fn a_clean_workspace_shows_no_block(cx: &mut TestAppContext) {
    let s = started(cx, &toml(&[good("clean")]));
    assert!(!shown(cx, &s));
}

#[gpui_kit::test]
fn edit_opens_that_connections_form(cx: &mut TestAppContext) {
    let s = started(cx, &toml(&[bad("prod"), bad("shop")]));
    click_id(cx, s.win, part_id("login-edit", "shop"));
    assert!(present(cx, s.win, "conn-name"));
    let name = s.shell.read_with(cx, |s, cx| {
        let form = s.connection_form().unwrap().read(cx);
        form.input(Field::Name).read(cx).value().to_string()
    });
    assert_eq!(name, "shop");
}

#[gpui_kit::test]
fn more_than_three_connections_are_counted(cx: &mut TestAppContext) {
    let names = ["a", "b", "c", "d", "e"];
    let s = started(cx, &toml(&names.map(bad)));
    let rows = |cx: &mut TestAppContext| names.map(|n| row(cx, &s, n).is_some());
    assert_eq!(rows(cx), [true, true, true, false, false]);
    assert_eq!(
        label_of(cx, s.win, "login-more").as_deref(),
        Some("and 2 more")
    );
    // A corrected connection makes room for the next.
    let fixed = [good("a"), bad("b"), bad("c"), bad("d"), bad("e")];
    reload(cx, &s, &toml(&fixed));
    assert_eq!(rows(cx), [false, true, true, true, false]);
    assert_eq!(
        label_of(cx, s.win, "login-more").as_deref(),
        Some("and 1 more")
    );
}

#[gpui_kit::test]
fn hide_lasts_through_a_reload_and_a_correction(cx: &mut TestAppContext) {
    let names = ["a", "b", "c", "d"];
    let s = started(cx, &toml(&names.map(bad)));
    click_id(cx, s.win, "login-hide");
    assert!(!shown(cx, &s));
    reload(
        cx,
        &s,
        &toml(&[names.map(bad).as_slice(), &[good("e")]].concat()),
    );
    assert!(!shown(cx, &s), "after a reload");
    // The fourth wasn't shown when it was hidden, and still counts as seen.
    reload(cx, &s, &toml(&[good("a"), bad("b"), bad("c"), bad("d")]));
    assert!(!shown(cx, &s), "after a correction");
    assert_eq!(s.toml(), toml(&[good("a"), bad("b"), bad("c"), bad("d")]));
}

#[gpui_kit::test]
fn a_new_field_brings_the_block_back(cx: &mut TestAppContext) {
    let s = started(cx, &toml(&[bad("a"), good("b")]));
    let hide = |cx: &mut TestAppContext| {
        click_id(cx, s.win, "login-hide");
        assert!(!shown(cx, &s));
    };
    hide(cx);
    reload(cx, &s, &toml(&[pg("a", LOGIN, LOGIN, "u"), good("b")]));
    assert!(shown(cx, &s), "another field");
    hide(cx);
    reload(cx, &s, &toml(&[pg("a", LOGIN, LOGIN, "u"), bad("b")]));
    assert!(shown(cx, &s), "another connection");
    hide(cx);
    // Corrected and made again, a mistake is a new one.
    reload(cx, &s, &toml(&[good("a"), good("b")]));
    assert!(!shown(cx, &s));
    reload(cx, &s, &toml(&[bad("a"), good("b")]));
    assert!(shown(cx, &s), "the same mistake again");
}

#[gpui_kit::test]
fn opening_the_workspace_again_shows_it_again(cx: &mut TestAppContext) {
    let s = started(cx, &toml(&[bad("a")]));
    click_id(cx, s.win, "login-hide");
    assert!(!shown(cx, &s));
    let (shell, dir) = (s.shell.clone(), s.dir.path().to_path_buf());
    cx.update_window(s.win, |_, w, cx| {
        shell.update(cx, |s, cx| s.open_workspace(dir, w, cx))
    })
    .unwrap();
    cx.run_until_parked();
    assert!(shown(cx, &s));
}

#[gpui_kit::test]
fn a_colon_in_a_user_shows_no_block_but_a_tooltip(cx: &mut TestAppContext) {
    let s = started(cx, &toml(&[pg("nas", "h", "d", "admin:target")]));
    assert!(!shown(cx, &s));
    hover(cx, s.win, connection_id("nas"));
    cx.executor().advance_clock(Duration::from_secs(2));
    cx.run_until_parked();
    assert_eq!(
        label_of(cx, s.win, "tooltip-text").as_deref(),
        Some(
            "postgres \u{b7} (withheld)@h:5432/d \u{b7} Enter to open a query tab\n`user` may hold a password, because of the `:` in it. If it does, take it out and change it."
        )
    );
}

#[test]
fn a_folders_tooltip_points_at_no_colon() {
    let text = toml(&[pg("c", LOGIN, "d", "u") + "folder = \"password=hunter2\"\n"]);
    let ws = Workspace::from_text(PathBuf::from("/w"), Path::new("/w/dbento.toml"), &text).unwrap();
    let tip = connection_tooltip(ws.declared("c").unwrap());
    let lines: Vec<&str> = tip.lines().skip(1).collect();
    assert_eq!(
        lines,
        ["`folder` may hold a password. If it does, take it out and change it."]
    );
}

#[gpui_kit::test]
fn a_database_file_shows_no_block(cx: &mut TestAppContext) {
    let s = started(cx, &toml(&[bad("a")]));
    assert!(shown(cx, &s));
    let sidebar = s.sidebar(cx);
    sidebar.update(cx, |s, cx| s.set_file_mode(true, cx));
    assert!(!shown(cx, &s));
}

#[gpui_kit::test]
fn a_file_that_stops_parsing_keeps_the_block(cx: &mut TestAppContext) {
    let s = started(cx, &toml(&[bad("a")]));
    reload(cx, &s, "dbento = [");
    assert!(shown(cx, &s));
    assert!(row(cx, &s, "a").is_some());
}

/// Tab goes from the filter through each Edit to Hide, and Enter presses the focused one.
#[gpui_kit::test]
fn the_buttons_are_reached_by_tab(cx: &mut TestAppContext) {
    let s = started(cx, &toml(&[bad("a"), bad("b")]));
    let stops: [ElementId; 3] = [
        part_id("login-edit", "a"),
        part_id("login-edit", "b"),
        "login-hide".into(),
    ];
    let focused = |cx: &mut TestAppContext| {
        cx.update_window(s.win, |_, w, cx| {
            w.press("tab", cx);
            w.render_frame(cx);
            (stops.iter()).position(|id| w.find(id.clone()).focused() == Some(true))
        })
        .unwrap()
    };
    let seen: Vec<usize> = (0..12).filter_map(|_| focused(cx)).take(3).collect();
    assert_eq!(seen, [0, 1, 2]);
    cx.update_window(s.win, |_, w, cx| w.press("enter", cx))
        .unwrap();
    cx.run_until_parked();
    assert!(!shown(cx, &s));
}

/// At the explorer's narrowest and in a low window, the connections keep room, Hide stays inside
/// the block and each Edit can be scrolled to.
#[gpui_kit::test]
fn a_narrow_explorer_keeps_the_buttons_and_the_list(cx: &mut TestAppContext) {
    let names = ["a", "b", "c", "d", "e"];
    let s = started(cx, &toml(&names.map(bad)));
    let split = s.shell.read_with(cx, |s, _| s.split_state().clone());
    for (height, width) in [(800., 100.), (320., 100.), (320., 260.)] {
        cx.simulate_window_resize(s.win, size(px(900.), px(height)));
        cx.run_until_parked();
        cx.update_window(s.win, |_, w, cx| {
            split.update(cx, |s, cx| s.resize_panel(0, px(width), w, cx));
        })
        .unwrap();
        cx.run_until_parked();
        let mut bounds = |id: ElementId| {
            cx.update_window(s.win, |_, w, cx| {
                w.render_frame(cx);
                w.find(id).bounds()
            })
            .unwrap()
        };
        let seen = format!("{width} px wide in {height} px");
        let panel = bounds("schema-tree".into());
        assert!((f32::from(panel.size.width) - width).abs() < 20., "{seen}");
        let block = bounds("login-block".into());
        let hide = bounds("login-hide".into());
        let edit = bounds(part_id("login-edit", "a"));
        for button in [hide, edit] {
            assert!(
                button.left() >= block.left() && button.right() <= block.right(),
                "{seen}: {button:?} in {block:?}"
            );
        }
        assert!(hide.bottom() <= block.bottom(), "{seen}");
        // In the lowest window that still leaves two rows.
        let list = bounds("explorer-body".into());
        assert!(list.size.height >= px(44.), "{seen}: {list:?}");
        assert!(list.bottom() <= panel.bottom(), "{seen}");
    }
}
