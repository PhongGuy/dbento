//! The elements gpui-pilot's session backend finds by AT-SPI id. An element enters the
//! accessibility tree only with both an element id and a role, so each must carry a role, and
//! those the pilot reads by name must carry it. Test windows never activate
//! accessibility, so the ids themselves are proven by the pilot's session test.
use crate::support;
use crate::support::opened;
use dbento_app::definition_panel::DefinitionPanel;
use dbento_app::explorer::{connection_a11y_id, connection_id, part_id};
use dbento_app::query_tab::row_limit_label;
use dbento_core::{Definition, ObjectRef, RelationRef};
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{AnyWindowHandle, AppContext as _, ElementId, Role};

#[gpui_kit::test]
fn the_pilot_ids_are_in_the_accessibility_tree(cx: &mut gpui_kit::TestAppContext) {
    let o = opened(cx, "", "", 0);
    o.run(cx, "SELECT 1 AS one UNION ALL SELECT 2");
    o.idle(cx);
    cx.run_until_parked();
    let cap = o.model(cx).read_with(cx, |m, _| m.max_rows());
    let ids: [(ElementId, Option<String>); 6] = [
        (connection_id("lite"), Some("lite".into())),
        ("editor".into(), None),
        ("run-all".into(), Some("Run all".into())),
        ("row-limit".into(), Some(row_limit_label(cap))),
        ("result-grid".into(), None),
        ("footer-rows".into(), Some("2 rows".into())),
    ];
    for (id, label) in ids {
        let (role, found) = cx
            .update_window(o.win, |_, w, cx| {
                w.render_frame(cx);
                let e = w
                    .try_find(id.clone())
                    .unwrap_or_else(|| panic!("no {id:?}"));
                (e.role(), e.label().map(str::to_owned))
            })
            .unwrap();
        assert!(
            role.is_some_and(|r| r != Role::GenericContainer),
            "{id:?} has no accessibility role: {role:?}"
        );
        if label.is_some() {
            assert_eq!(found, label, "{id:?}");
        }
    }
    // AT-SPI names a Label node by its value, which is what the pilot reads the count from.
    let value = cx
        .update_window(o.win, |_, w, _| {
            w.try_find("footer-rows")
                .and_then(|e| e.value().map(str::to_owned))
        })
        .unwrap();
    assert_eq!(value.as_deref(), Some("2 rows"));
}

#[gpui_kit::test]
fn the_parameter_prompt_ids_carry_roles(cx: &mut gpui_kit::TestAppContext) {
    let o = opened(cx, "", "", 0);
    o.run(cx, "SELECT :a");
    support::wait_real(cx, "the prompt", |cx| {
        support::present(cx, o.win, "params-dialog")
    });
    assert_roles(
        cx,
        o.win,
        &[
            "params-dialog",
            "param-field-0",
            "param-null-0",
            "params-run",
            "params-cancel",
        ],
    );
}

/// The session backend finds a connection row by the same spelling the headless path sees for
/// its element id: `kind-name`, or `kind[name]` when the name holds a hyphen.
#[test]
fn a_connection_row_is_found_by_its_kind_and_name() {
    assert_eq!(connection_a11y_id("lite"), "connection-lite");
    assert_eq!(connection_a11y_id("toggle-lite"), "connection[toggle-lite]");
}

/// A slash needs no brackets: gpui-pilot's id rule brackets only names holding a hyphen.
#[test]
fn a_child_connection_keeps_its_slash_in_the_id() {
    assert_eq!(connection_a11y_id("srv/app"), "connection-srv/app");
    assert_eq!(connection_a11y_id("my-srv/app"), "connection[my-srv/app]");
}

fn assert_roles(cx: &mut gpui_kit::TestAppContext, win: AnyWindowHandle, ids: &[&'static str]) {
    for id in ids {
        let role = cx
            .update_window(win, |_, w, cx| {
                w.render_frame(cx);
                w.try_find(*id).unwrap_or_else(|| panic!("no {id}")).role()
            })
            .unwrap();
        assert!(
            role.is_some_and(|r| r != Role::GenericContainer),
            "{id} has no accessibility role: {role:?}"
        );
    }
}

#[gpui_kit::test]
fn the_definition_panel_ids_carry_roles(cx: &mut gpui_kit::TestAppContext) {
    support::init(cx);
    let win = cx.add_window(|_, cx| DefinitionPanel::new(cx));
    let any: AnyWindowHandle = win.into();
    let v = ObjectRef::relation(RelationRef::new("main", "v"));
    win.update(cx, |p, _, cx| p.loading("lite", v.clone(), cx))
        .unwrap();
    assert_roles(
        cx,
        any,
        &[
            "definition-panel",
            "definition-title",
            "definition-loading",
            "definition-reload",
            "definition-close",
        ],
    );
    win.update(cx, |p, w, cx| p.show("lite", &v, Err("boom".into()), w, cx))
        .unwrap();
    assert_roles(cx, any, &["definition-error", "definition-reload"]);
    // fixture: core constructor
    let composed = Definition::new("CREATE TYPE main.mood AS ENUM ('a');", false, true);
    win.update(cx, |p, w, cx| p.show("lite", &v, Ok(composed), w, cx))
        .unwrap();
    assert_roles(
        cx,
        any,
        &[
            "definition-note",
            "definition-editor",
            "definition-copy",
            "definition-open-tab",
            "definition-reload",
        ],
    );
}

// Asserts `id` carries a role and, when given, the name assistive technology reads.
fn assert_named(
    cx: &mut gpui_kit::TestAppContext,
    win: AnyWindowHandle,
    id: impl Into<ElementId>,
    name: &str,
) {
    let id = id.into();
    let (role, label) = cx
        .update_window(win, |_, w, cx| {
            w.render_frame(cx);
            let e = w
                .try_find(id.clone())
                .unwrap_or_else(|| panic!("no {id:?}"));
            (e.role(), e.label().map(str::to_owned))
        })
        .unwrap();
    assert!(
        role.is_some_and(|r| r != Role::GenericContainer),
        "{id:?} has no accessibility role: {role:?}"
    );
    assert_eq!(label.as_deref(), Some(name), "{id:?}");
}

#[gpui_kit::test]
fn the_start_card_and_explorer_controls_carry_roles_and_names(cx: &mut gpui_kit::TestAppContext) {
    let o = support::launched(cx, "", "");
    for (ix, name) in ["New tab", "Open query", "New connection", "History"]
        .into_iter()
        .enumerate()
    {
        assert_named(cx, o.win, ("start-action", ix), name);
    }
    assert_named(cx, o.win, "connection-new", "New connection");
    assert_named(cx, o.win, "schema-refresh", "Refresh");
    support::click_id(cx, o.win, connection_id("lite"));
    // The selected row keeps its actions once the pointer leaves it, so no hover is needed.
    support::hover(cx, o.win, "schema-refresh");
    assert_named(
        cx,
        o.win,
        part_id("edit-connection", "lite"),
        "Edit connection",
    );
    assert_named(
        cx,
        o.win,
        part_id("connection-new-query", "lite"),
        "New query",
    );
}

#[gpui_kit::test]
fn the_tab_strip_carries_roles_and_names(cx: &mut gpui_kit::TestAppContext) {
    let o = opened(cx, "", "", 0);
    let title = o
        .shell
        .read_with(cx, |s, cx| s.tab().unwrap().read(cx).title());
    assert_named(cx, o.win, ("tab", 0usize), &title);
    assert_named(cx, o.win, ("tab-close", 0usize), "Close tab");
    assert_named(cx, o.win, "tab-new", "New tab");
    let role = cx
        .update_window(o.win, |_, w, cx| {
            w.render_frame(cx);
            w.find(("tab", 0usize)).role()
        })
        .unwrap();
    assert_eq!(role, Some(Role::Tab));
}

#[gpui_kit::test]
fn the_new_index_dialog_ids_carry_roles(cx: &mut gpui_kit::TestAppContext) {
    let o = support::launched(cx, "CREATE TABLE t(a, b);", "");
    let shell = o.shell.clone();
    cx.update_window(o.win, |_, w, cx| {
        shell.update(cx, |s, cx| {
            s.new_index("lite", RelationRef::new("main", "t"), w, cx)
        })
    })
    .unwrap();
    support::wait_real(cx, "the columns", |cx| {
        support::present(cx, o.win, "new-index-dialog")
            && !support::present(cx, o.win, "new-index-state")
    });
    assert_roles(
        cx,
        o.win,
        &[
            "new-index-dialog",
            "new-index-name",
            "new-index-add",
            "new-index-unique",
            "new-index-preview",
            "new-index-left-out",
            "new-index-close",
            "new-index-open",
            "new-index-run",
        ],
    );
}

#[gpui_kit::test]
fn the_login_block_carries_roles_and_names(cx: &mut gpui_kit::TestAppContext) {
    let s = support::started(
        cx,
        "dbento = 1\n[connections.prod]\nengine = \"postgres\"\nhost = \"u:hunter2@h\"\ndatabase = \"d\"\nuser = \"u\"\n",
    );
    let heading = "Passwords may be in dbento.toml";
    assert_named(cx, s.win, "login-block", heading);
    assert_named(cx, s.win, "login-heading", heading);
    assert_named(cx, s.win, part_id("login-text", "prod"), "`prod`: `host`");
    assert_named(
        cx,
        s.win,
        part_id("login-edit", "prod"),
        "Edit connection prod",
    );
    assert_named(cx, s.win, "login-hide", "Hide");
    assert_roles(cx, s.win, &["login-advice"]);
}
