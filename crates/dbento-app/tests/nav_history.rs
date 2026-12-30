//! Back and Forward walk a preview tab's hops: the pure history, the inspector's buttons and
//! Alt+Left/Right from the grid and the inspector, never from an input.
use crate::support::{Opened, click_id, launched, present, tab_sql, wait_real};
use dbento_app::nav::{Hop, NavHistory};
use dbento_app::schema_tree::NodeKey;
use dbento_app::shell::Shell;
use dbento_core::{RelationKind, RelationRef, Sort};
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{AppContext as _, Context, Focusable as _, TestAppContext, Window};

const T: &str = "CREATE TABLE a(id INTEGER PRIMARY KEY, name TEXT); \
                 CREATE TABLE b(id INTEGER PRIMARY KEY, a_id INTEGER REFERENCES a(id), note TEXT); \
                 INSERT INTO a VALUES (1, 'x'), (2, 'y'); \
                 INSERT INTO b VALUES (1, 1, 'n'), (2, NULL, 'm'), (3, 1, 'o');";
const B: &str = "SELECT *\nFROM main.b\nORDER BY id ASC";
const A1: &str = "SELECT *\nFROM main.a\nWHERE (\nid = '1'\n)\nORDER BY id ASC";
const B_A1: &str = "SELECT *\nFROM main.b\nWHERE (\na_id = '1'\n)\nORDER BY id ASC";

fn hop(f: &str) -> Hop {
    Hop::new(RelationRef::new("main", "a"), f.to_owned())
}
fn follow(cx: &mut TestAppContext, o: &Opened, rel: &str, filter: &str, sql: &str) {
    let (shell, rel, filter) = (
        o.shell.clone(),
        RelationRef::new("main", rel),
        filter.to_owned(),
    );
    cx.update_window(o.win, |_, w, cx| {
        shell.update(cx, |s, cx| s.open_filtered("lite", &rel, filter, w, cx))
    })
    .unwrap();
    o.wait_browse(cx, sql);
}
// b, then a follow to a (one row) and one from that preview to b (two rows).
fn walked(cx: &mut TestAppContext) -> Opened {
    let o = launched(cx, T, "");
    o.open_relation(cx, "b", RelationKind::Table);
    o.wait_browse(cx, B);
    follow(cx, &o, "a", "id = '1'", A1);
    follow(cx, &o, "b", "a_id = '1'", B_A1);
    o
}
// GPUI 0.3.0 writes no accesskit disabled flag for the kit's Button, so the button is
// found shown and its state read from the inspector that draws it.
fn disabled(cx: &mut TestAppContext, o: &Opened, id: &'static str) -> bool {
    cx.run_until_parked();
    assert!(present(cx, o.win, id), "{id} is shown");
    let inspector = o.shell.read_with(cx, |s, _| s.inspector().clone());
    let (back, forward) = inspector.read_with(cx, |i, cx| i.nav_live(cx));
    !if id == "inspector-back" {
        back
    } else {
        forward
    }
}
fn press(cx: &mut TestAppContext, o: &Opened, k: &str) {
    cx.update_window(o.win, |_, w, cx| w.press(k, cx)).unwrap();
    cx.run_until_parked();
}
fn browse_sql(cx: &mut TestAppContext, o: &Opened) -> String {
    let m = o.model(cx);
    wait_real(cx, "an idle tab", |cx| m.read_with(cx, |m, _| !m.running()));
    m.read_with(cx, |m, _| {
        m.browse().map(|b| b.sql().to_owned()).unwrap_or_default()
    })
}

#[test]
fn back_and_forward_walk_the_hops_and_a_new_hop_drops_the_forward_ones() {
    let mut h = NavHistory::default();
    assert!(!h.can_back() && !h.can_forward());
    h.push(hop("id = '1'"));
    assert!(
        !h.can_back(),
        "the first hop has nothing behind it in this tab"
    );
    h.push(hop("id = '2'"));
    h.push(hop("id = '3'"));
    assert_eq!(h.back(), Some(hop("id = '2'")));
    assert_eq!(h.back(), Some(hop("id = '1'")));
    assert_eq!(h.back(), None);
    assert_eq!(h.current(), Some(&hop("id = '1'")));
    assert_eq!(h.forward(), Some(hop("id = '2'")));
    assert!(h.can_forward());
    h.push(hop("id = '9'"));
    assert!(!h.can_forward());
    assert_eq!(h.back(), Some(hop("id = '2'")));
    h.clear();
    assert!(h.current().is_none() && !h.can_back() && !h.can_forward());
}

#[gpui_kit::test]
fn the_inspector_buttons_walk_the_preview_tabs_history(cx: &mut TestAppContext) {
    let o = walked(cx);
    click_id(cx, o.win, "inspector-toggle");
    assert!(!disabled(cx, &o, "inspector-back"));
    assert!(disabled(cx, &o, "inspector-forward"));
    click_id(cx, o.win, "inspector-back");
    o.wait_browse(cx, A1);
    assert!(!disabled(cx, &o, "inspector-back"), "b, where it started");
    assert!(!disabled(cx, &o, "inspector-forward"));
    click_id(cx, o.win, "inspector-back");
    o.wait_browse(cx, B);
    assert!(disabled(cx, &o, "inspector-back"));
    click_id(cx, o.win, "inspector-forward");
    o.wait_browse(cx, A1);
    click_id(cx, o.win, "inspector-forward");
    o.wait_browse(cx, B_A1);
    assert_eq!(o.shell.read_with(cx, |s, _| s.tabs().len()), 2);
}

#[gpui_kit::test]
fn a_disabled_inspector_button_takes_no_step(cx: &mut TestAppContext) {
    let o = walked(cx);
    click_id(cx, o.win, "inspector-toggle");
    assert!(disabled(cx, &o, "inspector-forward"));
    click_id(cx, o.win, "inspector-forward");
    assert_eq!(browse_sql(cx, &o), B_A1, "no forward hop to take");
    click_id(cx, o.win, "inspector-back");
    o.wait_browse(cx, A1);
    click_id(cx, o.win, "inspector-back");
    o.wait_browse(cx, B);
    assert!(disabled(cx, &o, "inspector-back"));
    click_id(cx, o.win, "inspector-back");
    assert_eq!(browse_sql(cx, &o), B, "no back hop to take");
    assert!(
        !disabled(cx, &o, "inspector-forward"),
        "the forward hop stays"
    );
}

#[gpui_kit::test]
fn alt_arrows_walk_from_the_grid_and_the_inspector_but_not_from_inputs(cx: &mut TestAppContext) {
    let o = walked(cx);
    click_id(cx, o.win, "inspector-toggle");
    let tab = o.shell.read_with(cx, |s, _| s.tab().unwrap().clone());
    let editor = tab.read_with(cx, |t, _| t.editor().clone());
    cx.update_window(o.win, |_, w, cx| editor.update(cx, |e, cx| e.focus(w, cx)))
        .unwrap();
    press(cx, &o, "alt-left");
    assert_eq!(browse_sql(cx, &o), B_A1, "the editor keeps Alt+Left");
    let filter = tab.read_with(cx, |t, cx| t.results_pane().read(cx).filter_input().clone());
    cx.update_window(o.win, |_, w, cx| filter.update(cx, |f, cx| f.focus(w, cx)))
        .unwrap();
    press(cx, &o, "alt-left");
    assert_eq!(browse_sql(cx, &o), B_A1, "the WHERE bar keeps Alt+Left");
    let table = tab.read_with(cx, |t, cx| t.results_pane().read(cx).table().clone());
    cx.update_window(o.win, |_, w, cx| {
        table.read(cx).focus_handle(cx).focus(w, cx)
    })
    .unwrap();
    press(cx, &o, "alt-left");
    o.wait_browse(cx, A1);
    let inspector = o.shell.read_with(cx, |s, _| s.inspector().clone());
    cx.update_window(o.win, |_, w, cx| {
        inspector.read(cx).focus_handle(cx).focus(w, cx)
    })
    .unwrap();
    press(cx, &o, "alt-right");
    o.wait_browse(cx, B_A1);
}

#[gpui_kit::test]
fn back_never_replaces_sql_the_user_typed(cx: &mut TestAppContext) {
    let o = walked(cx);
    let tab = o.shell.read_with(cx, |s, _| s.tab().unwrap().clone());
    cx.update_window(o.win, |_, w, cx| {
        tab.update(cx, |t, cx| t.set_sql("SELECT 42 AS mine", w, cx))
    })
    .unwrap();
    let shell = o.shell.clone();
    let stepped = cx
        .update_window(o.win, |_, w, cx| {
            shell.update(cx, |s, cx| s.nav_back(w, cx))
        })
        .unwrap();
    cx.run_until_parked();
    assert!(!stepped, "typed SQL stops the walk");
    assert_eq!(tab.read_with(cx, |t, cx| t.sql(cx)), "SELECT 42 AS mine");
    click_id(cx, o.win, "inspector-toggle");
    assert!(
        disabled(cx, &o, "inspector-back"),
        "and the inspector's Back"
    );
}

#[gpui_kit::test]
fn staging_an_edit_clears_the_history(cx: &mut TestAppContext) {
    let o = walked(cx);
    let tab = o.shell.read_with(cx, |s, _| s.tab().unwrap().clone());
    assert!(tab.read_with(cx, |t, _| t.nav().can_back()));
    let m = o.model(cx);
    m.update(cx, |m, cx| m.add_row(cx));
    cx.run_until_parked();
    assert!(tab.read_with(cx, |t, _| t.nav().current().is_none() && !t.is_preview()));
}

// The first follow records where it started, so Back returns there with that row selected.
#[gpui_kit::test]
fn back_from_the_first_follow_returns_to_the_starting_row(cx: &mut TestAppContext) {
    let o = launched(cx, T, "");
    o.open_relation(cx, "b", RelationKind::Table);
    o.wait_browse(cx, B);
    let pane = |cx: &mut TestAppContext| {
        o.shell
            .read_with(cx, |s, cx| s.tab().unwrap().read(cx).results_pane().clone())
    };
    let table = pane(cx).read_with(cx, |p, _| p.table().clone());
    table.update(cx, |t, cx| t.set_selected_cell(2, 1, cx));
    cx.run_until_parked();
    follow(cx, &o, "a", "id = '1'", A1);
    click_id(cx, o.win, "inspector-toggle");
    assert!(
        !disabled(cx, &o, "inspector-back"),
        "the follow can go back"
    );
    let inspector = o.shell.read_with(cx, |s, _| s.inspector().clone());
    cx.update_window(o.win, |_, w, cx| {
        inspector.read(cx).focus_handle(cx).focus(w, cx)
    })
    .unwrap();
    press(cx, &o, "alt-left");
    o.wait_browse(cx, B);
    wait_real(cx, "the starting row", |cx| {
        let p = pane(cx);
        p.read_with(cx, |p, cx| p.current_row(cx)) == Some(2)
    });
    assert!(
        disabled(cx, &o, "inspector-back"),
        "nothing before the start"
    );
    assert!(!disabled(cx, &o, "inspector-forward"));
}

/// Runs `act` on the shell in one update, before any load can land.
fn go<R>(
    cx: &mut TestAppContext,
    o: &Opened,
    act: impl FnOnce(&mut Shell, &mut Window, &mut Context<Shell>) -> R,
) -> R {
    let shell = o.shell.clone();
    let done = cx
        .update_window(o.win, |_, w, cx| shell.update(cx, |s, cx| act(s, w, cx)))
        .unwrap();
    cx.run_until_parked();
    done
}
fn link(s: &mut Shell, rel: &str, filter: &str, w: &mut Window, cx: &mut Context<Shell>) {
    let rel = RelationRef::new("main", rel);
    let opened = s.open_filtered("lite", &rel, filter.to_owned(), w, cx);
    assert!(opened, "the link opens");
}
/// Sorts the rows tab 1 still shows, which gives up the table on its way there.
fn sort(s: &mut Shell, descending: bool, cx: &mut Context<Shell>) {
    let m = s.tabs()[1].read(cx).model().clone();
    let by = Some(Sort::new("name", descending));
    assert!(m.update(cx, |m, cx| m.set_sort(by, cx)), "sorts");
}
/// Closes the question for the values of a filter's `?`, so its run never starts.
fn decline(cx: &mut TestAppContext, o: &Opened) {
    let m = o.model(cx);
    wait_real(cx, "the question for values", |cx| {
        m.read_with(cx, |m, _| m.params_ask().is_some())
    });
    m.update(cx, |m, cx| m.answer_params(None, cx));
    cx.run_until_parked();
}
/// Tab `ix`'s current step as table and filter, and whether Back and Forward have one.
fn steps(cx: &mut TestAppContext, o: &Opened, ix: usize) -> (String, bool, bool) {
    o.shell.read_with(cx, |s, cx| {
        let nav = s.tabs()[ix].read(cx).nav();
        let at = nav.current().map_or_else(String::new, |h| {
            format!("{} {}", h.relation.name(), h.filter)
        });
        (at, nav.can_back(), nav.can_forward())
    })
}
/// The table selected in the explorer.
fn explorer(cx: &mut TestAppContext, o: &Opened) -> Option<String> {
    let selected = o
        .shell
        .read_with(cx, |s, cx| s.sidebar().unwrap().read(cx).selected_node());
    match selected {
        Some(NodeKey::Relation { rel, .. }) => Some(rel.name().to_owned()),
        _ => None,
    }
}
// b, then a follow to a's first row in the preview, tab 1.
fn on_a(cx: &mut TestAppContext) -> Opened {
    let o = launched(cx, T, "");
    o.open_relation(cx, "b", RelationKind::Table);
    o.wait_browse(cx, B);
    follow(cx, &o, "a", "id = '1'", A1);
    o
}

// Staged edits clear the history, so there Back has no step at all.
#[gpui_kit::test]
fn a_link_refused_under_a_staged_edit_leaves_the_explorer_on_the_tabs_table(
    cx: &mut TestAppContext,
) {
    for (rel, filter) in [("b", "id = 'x"), ("gone", "id = 1")] {
        let o = on_a(cx);
        let m = o.model(cx);
        go(cx, &o, |s, w, cx| {
            link(s, rel, filter, w, cx);
            assert!(m.update(cx, |m, cx| m.stage_cell(0, 1, "z", cx)), "stages");
        });
        wait_real(cx, "the refusal", |cx| {
            m.read_with(cx, |m, _| m.notice().is_some())
        });
        assert_eq!(explorer(cx, &o).as_deref(), Some("a"), "{rel}");
        assert_eq!(steps(cx, &o, 1), (String::new(), false, false), "{rel}");
        assert!(!go(cx, &o, |s, w, cx| s.nav_back(w, cx)), "{rel}");
        assert_eq!(tab_sql(cx, &o), A1, "{rel}");
        assert_eq!(m.read_with(cx, |m, _| m.edits().len()), 1, "{rel}");
    }
}

// The user picks connection `lite` in the explorer while the link loads, and keeps it.
#[gpui_kit::test]
fn a_link_given_up_keeps_a_row_picked_meanwhile(cx: &mut TestAppContext) {
    for way in ["staged", "sorted"] {
        let o = on_a(cx);
        let m = o.model(cx);
        go(cx, &o, |s, w, cx| {
            link(s, "b", "id = 'x", w, cx);
            let sidebar = s.sidebar().unwrap().clone();
            sidebar.update(cx, |s, cx| s.select(0, cx));
            match way {
                "staged" => {
                    assert!(m.update(cx, |m, cx| m.stage_cell(0, 1, "z", cx)), "stages")
                }
                _ => sort(s, true, cx),
            }
        });
        if way == "staged" {
            wait_real(cx, "the refusal", |cx| {
                m.read_with(cx, |m, _| m.notice().is_some())
            });
        } else {
            assert_eq!(steps(cx, &o, 1), ("a id = '1'".into(), true, false));
        }
        let picked = o.shell.read_with(cx, |s, cx| {
            let sidebar = s.sidebar().unwrap().read(cx);
            (sidebar.selected(), sidebar.selected_node())
        });
        assert_eq!(picked, (Some(0), None), "{way}");
    }
}

#[gpui_kit::test]
fn a_link_the_tab_gives_up_leaves_no_step(cx: &mut TestAppContext) {
    for way in ["unanswered", "sorted"] {
        let o = on_a(cx);
        go(cx, &o, |s, w, cx| match way {
            "unanswered" => link(s, "b", "a_id = ?", w, cx),
            _ => {
                link(s, "b", "a_id = '1'", w, cx);
                sort(s, true, cx);
            }
        });
        if way == "unanswered" {
            decline(cx, &o);
        }
        assert_eq!(
            steps(cx, &o, 1),
            ("a id = '1'".into(), true, false),
            "{way}"
        );
        assert_eq!(explorer(cx, &o).as_deref(), Some("a"), "{way}");
        assert!(go(cx, &o, |s, w, cx| s.nav_back(w, cx)), "{way}");
        o.wait_browse(cx, B);
        assert_eq!(steps(cx, &o, 1), ("b ".into(), false, true), "{way}");
        assert_eq!(explorer(cx, &o).as_deref(), Some("b"), "{way}");
    }
}

// A stopped link leaves the tab waiting on the link's own table, so its step stands.
#[gpui_kit::test]
fn a_stopped_link_keeps_its_step(cx: &mut TestAppContext) {
    let o = on_a(cx);
    go(cx, &o, |s, w, cx| {
        link(s, "b", "a_id = '1'", w, cx);
        s.tabs()[1].clone().update(cx, |t, cx| t.cancel(cx));
    });
    assert_eq!(steps(cx, &o, 1), ("b a_id = '1'".into(), true, false));
    assert_eq!(explorer(cx, &o).as_deref(), Some("b"));
    assert!(go(cx, &o, |s, w, cx| s.nav_back(w, cx)));
    o.wait_browse(cx, A1);
    assert_eq!(steps(cx, &o, 1), ("a id = '1'".into(), true, true));
}

#[gpui_kit::test]
fn a_back_a_forward_or_a_link_given_up_keeps_every_step(cx: &mut TestAppContext) {
    let o = on_a(cx);
    follow(cx, &o, "b", "", B);
    go(cx, &o, |s, w, cx| s.nav_back(w, cx));
    o.wait_browse(cx, A1);
    let between = ("a id = '1'".to_owned(), true, true);
    assert_eq!(steps(cx, &o, 1), between);
    for (way, descending) in [("back", true), ("forward", false), ("link", true)] {
        go(cx, &o, |s, w, cx| {
            match way {
                "back" => assert!(s.nav_back(w, cx)),
                "forward" => assert!(s.nav_forward(w, cx)),
                _ => link(s, "b", "", w, cx),
            }
            sort(s, descending, cx);
        });
        assert_eq!(steps(cx, &o, 1), between, "{way}");
        assert_eq!(explorer(cx, &o).as_deref(), Some("a"), "{way}");
    }
    assert!(go(cx, &o, |s, w, cx| s.nav_forward(w, cx)));
    o.wait_browse(cx, B);
    assert_eq!(steps(cx, &o, 1), ("b ".into(), true, false));
}

#[gpui_kit::test]
fn a_filter_given_up_after_a_link_landed_keeps_its_step(cx: &mut TestAppContext) {
    let o = walked(cx);
    let m = o.model(cx);
    let landed = ("b a_id = '1'".to_owned(), true, false);
    assert!(m.update(cx, |m, cx| m.apply_filter("id = ?", cx)));
    decline(cx, &o);
    assert_eq!(steps(cx, &o, 1), landed);
    // The tab has left the link's own filter by the second time.
    assert!(m.update(cx, |m, cx| m.apply_filter("id = 3", cx)));
    o.wait_browse(
        cx,
        "SELECT *\nFROM main.b\nWHERE (\nid = 3\n)\nORDER BY id ASC",
    );
    assert!(m.update(cx, |m, cx| m.apply_filter("id = ?", cx)));
    decline(cx, &o);
    assert_eq!(steps(cx, &o, 1), landed);
    assert_eq!(explorer(cx, &o).as_deref(), Some("b"));
}

#[gpui_kit::test]
fn two_quick_links_whose_last_is_refused_leave_neither_step(cx: &mut TestAppContext) {
    let o = on_a(cx);
    go(cx, &o, |s, w, cx| {
        link(s, "b", "a_id = '1'", w, cx);
        link(s, "b", "a_id = ?", w, cx);
    });
    decline(cx, &o);
    assert_eq!(steps(cx, &o, 1), ("a id = '1'".into(), true, false));
    assert_eq!(explorer(cx, &o).as_deref(), Some("a"));
}

// The second link gives up the first one's table and lands itself, so its step stays.
#[gpui_kit::test]
fn a_quick_link_back_into_the_tabs_table_keeps_its_step(cx: &mut TestAppContext) {
    let o = on_a(cx);
    go(cx, &o, |s, w, cx| {
        link(s, "b", "a_id = '1'", w, cx);
        link(s, "a", "id = '2'", w, cx);
    });
    o.wait_browse(
        cx,
        "SELECT *\nFROM main.a\nWHERE (\nid = '2'\n)\nORDER BY id ASC",
    );
    assert_eq!(steps(cx, &o, 1), ("a id = '2'".into(), true, false));
    assert_eq!(explorer(cx, &o).as_deref(), Some("a"));
}

#[gpui_kit::test]
fn a_background_tabs_refused_link_leaves_the_explorer_alone(cx: &mut TestAppContext) {
    let o = on_a(cx);
    go(cx, &o, |s, w, cx| {
        link(s, "b", "", w, cx);
        s.activate(0, w, cx);
        sort(s, true, cx);
    });
    assert_eq!(steps(cx, &o, 1), ("a id = '1'".into(), true, false));
    assert_eq!(
        explorer(cx, &o).as_deref(),
        Some("b"),
        "the active tab's table"
    );
}
