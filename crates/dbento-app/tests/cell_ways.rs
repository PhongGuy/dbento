//! What becomes of text typed in a cell on each way its rows can change or leave.
use crate::browse_continue_view::expired_big;
use crate::open_editors::{clicked, staged};
use crate::open_field_asks::{cell_text, notice, open_cell, pane, question, stuck_cell};
use crate::support::{Opened, click_id, exec, wait_real};
use dbento_app::shell::Shell;
use dbento_app::staged::GridRow;
use dbento_core::Sort;
use gpui_kit::{AppContext as _, Context, TestAppContext, Window};

fn act(
    cx: &mut TestAppContext,
    o: &Opened,
    f: impl FnOnce(&mut Shell, &mut Window, &mut Context<Shell>),
) {
    let shell = o.shell.clone();
    cx.update_window(o.win, |_, w, cx| shell.update(cx, |s, cx| f(s, w, cx)))
        .unwrap();
}

type Way = (&'static str, fn(&mut TestAppContext, &Opened), [Fate; 2]);
const WAYS: [Way; 17] = [
    (
        "run",
        |cx, o| click_id(cx, o.win, "run-all"),
        [Asked, Asked],
    ),
    (
        "reload the table",
        |cx, o| {
            let rel = dbento_core::RelationRef::new("main", "t");
            o.model(cx).update(cx, |m, cx| m.load_target(rel, cx));
        },
        [Asked, Asked],
    ),
    (
        "sort by header",
        |cx, o| {
            o.model(cx).update(cx, |m, cx| {
                m.set_sort(Some(Sort::new("name", false)), cx);
                m.sort_loaded(0, 1, Some(false), cx);
            });
        },
        [Asked, Asked],
    ),
    (
        "where",
        |cx, o| {
            o.model(cx).update(cx, |m, cx| {
                m.apply_filter("id = 2", cx);
            });
        },
        [Asked, Stays],
    ),
    (
        "column filter",
        |cx, o| {
            let pane = pane(cx, o);
            cx.update_window(o.win, |_, w, cx| {
                pane.update(cx, |p, cx| p.open_column_filter(1, w, cx));
            })
            .unwrap();
            cx.simulate_input(o.win, "a");
            cx.simulate_keystrokes(o.win, "enter");
        },
        [Asked, Asked],
    ),
    (
        "another table",
        |cx, o| {
            exec(&o.fx, "CREATE TABLE u(id INTEGER PRIMARY KEY)");
            let rel = dbento_core::RelationRef::new("main", "u");
            let m = o.model(cx);
            m.update(cx, |m, cx| m.load_target(rel, cx));
        },
        [Asked, Asked],
    ),
    (
        "hide column",
        |cx, o| {
            o.model(cx).update(cx, |m, cx| m.hide_column(0, 1, cx));
        },
        [Told, Told],
    ),
    (
        "hide another column",
        |cx, o| {
            o.model(cx).update(cx, |m, cx| m.hide_column(0, 0, cx));
        },
        [Told, Told],
    ),
    (
        "add row",
        |cx, o| {
            o.model(cx).update(cx, |m, cx| m.add_row(cx));
        },
        [Told, Stays],
    ),
    (
        "delete row",
        |cx, o| {
            o.model(cx)
                .update(cx, |m, cx| m.delete_at(GridRow::Loaded(0), cx));
        },
        [Stays, Stays],
    ),
    (
        "undo",
        |cx, o| {
            let pane = pane(cx, o);
            cx.update_window(o.win, |_, w, cx| {
                pane.update(cx, |p, cx| p.step_history(false, w, cx));
            })
            .unwrap();
        },
        [Stays, Stays],
    ),
    (
        "reconnect",
        |cx, o| {
            let m = o.model(cx);
            let ws = m.read_with(cx, |m, _| std::sync::Arc::clone(&m.spec().workspace));
            drop(m.update(cx, |m, cx| m.reconnect(ws, cx)));
        },
        [Stays, Stays],
    ),
    (
        "disconnect",
        |cx, o| act(cx, o, |s, w, cx| s.disconnect("lite", w, cx)),
        [Asked, Stays],
    ),
    (
        "switch connection",
        |cx, o| {
            act(cx, o, |s, w, cx| {
                let tab = s.tab().unwrap().clone();
                s.switch_tab_connection(&tab, "nopg", w, cx);
            });
        },
        [Stays, Told],
    ),
    (
        "close result",
        |cx, o| {
            let pane = pane(cx, o);
            cx.update_window(o.win, |_, w, cx| {
                pane.update(cx, |p, cx| p.close_results(&[0], false, w, cx));
            })
            .unwrap();
        },
        [Asked, Stays],
    ),
    (
        "drop results",
        |cx, o| act(cx, o, |s, w, cx| s.drop_other_results(None, w, cx)),
        [Told, Told],
    ),
    (
        "close tab",
        |cx, o| act(cx, o, |s, w, cx| s.close_tab_at(0, w, cx)),
        [Asked, Asked],
    ),
];

/// What a way out does to the text.
#[derive(Debug, PartialEq)]
enum Fate {
    /// A question, with the text staged or still open.
    Asked,
    /// Still open.
    Stays,
    /// Gone, and a notice says so.
    Told,
}
use Fate::{Asked, Stays, Told};

fn fate(cx: &mut TestAppContext, o: &Opened, way: &str) -> Fate {
    let text = cell_text(cx, o);
    if question(cx, o).is_some() {
        assert!(text.is_some() || staged(cx, o) == 1, "{way}: lost");
        return Asked;
    }
    if text.as_deref() == Some("typed") {
        return Stays;
    }
    let says = notice(cx, o).unwrap_or_default();
    let told = says.starts_with("The text typed in \"name\"");
    assert!(told, "{way}: silent, {says}");
    Told
}

#[gpui_kit::test]
fn no_way_out_of_a_cell_loses_its_text_unsaid(cx: &mut TestAppContext) {
    // The second answer is for text that the edited SQL keeps from being staged.
    for (way, goes, wants) in WAYS {
        for (stuck, want) in [false, true].into_iter().zip(wants) {
            let what = format!("{way}, stuck: {stuck}");
            let o = if stuck {
                stuck_cell(cx, Some("typed"))
            } else {
                let o = clicked(cx, "");
                open_cell(cx, &o, Some("typed"));
                o
            };
            goes(cx, &o);
            if want == Stays {
                // Long enough for a table or a file to arrive after all.
                for _ in 0..20 {
                    cx.run_until_parked();
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                assert_eq!(fate(cx, &o, &what), want, "{what}");
            } else {
                wait_real(cx, &what, |cx| fate(cx, &o, &what) == want);
            }
        }
    }
}

/// The next page belongs to a new run, so the grid lets go of what was open in it.
#[gpui_kit::test]
fn a_next_page_says_that_it_drops_the_text(cx: &mut TestAppContext) {
    let o = expired_big(cx, None);
    open_cell(cx, &o, Some("typed"));
    let m = o.model(cx);
    assert!(m.update(cx, |m, cx| m.load_on_scroll(0, cx)), "it loads");
    wait_real(cx, "the page", |cx| {
        m.read_with(cx, |m, _| m.results()[0].store.rows() > 1_000)
    });
    assert_eq!(cell_text(cx, &o), None);
    let says = "The text typed in \"v\" was dropped because its rows changed.";
    assert_eq!(notice(cx, &o).as_deref(), Some(says));
}
