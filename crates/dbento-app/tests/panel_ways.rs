//! What becomes of a text changed in the value panel and not applied, on each way its rows can
//! change or leave.
use crate::browse_continue_view::expired_big;
use crate::open_field_asks::{notice, open_cell, pane, question};
use crate::support::{
    Opened, click_id, db, exec, label_of, launched, present, wait_idle, wait_prompt, wait_real,
};
use crate::value_panel::{browsing_v, draft, press, select, type_draft};
use dbento_app::results_pane::CloseResults;
use dbento_app::shell::Shell;
use dbento_app::staged::GridRow;
use dbento_app::tab_model::{COLUMNS_BLOCKED, Fence, ROWS_BEFORE_COMMIT};
use dbento_app::value_view::TOO_DEEP_TO_FORMAT;
use dbento_core::{ExplainMode, RelationKind, RelationRef, Sort};
use gpui_kit::component::input::EditorState;
use gpui_kit::test::{TestInput, TestWindowExt as _};
use gpui_kit::{
    AppContext as _, Bounds, Context, ElementInputHandler, Entity, EntityId, TestAppContext, Window,
};
use std::cell::Cell;
use std::ops::Range;
use std::rc::Rc;
use std::time::Duration;

const TITLE: &str = "Discard an unapplied value panel draft?";
const GONE: &str = "The text typed in \"note\" was dropped because its rows changed.";
const NOTE: usize = 3;

fn drops(verb: &str) -> String {
    format!("{verb} drops an unapplied value panel draft.")
}
fn act<R>(
    cx: &mut TestAppContext,
    o: &Opened,
    f: impl FnOnce(&mut Shell, &mut Window, &mut Context<Shell>) -> R,
) -> R {
    let shell = o.shell.clone();
    let done = cx
        .update_window(o.win, |_, w, cx| shell.update(cx, |s, cx| f(s, w, cx)))
        .unwrap();
    cx.run_until_parked();
    done
}
fn toggle(cx: &mut TestAppContext, o: &Opened) {
    act(cx, o, |s, _, cx| s.toggle_value_panel(cx));
}
fn rel(name: &str) -> RelationRef {
    RelationRef::new("main", name)
}
fn run_id(cx: &mut TestAppContext, o: &Opened) -> u64 {
    o.model(cx).read_with(cx, |m, _| m.run_id())
}
fn active(cx: &mut TestAppContext, o: &Opened) -> EntityId {
    (o.shell).read_with(cx, |s, _| s.tab().unwrap().entity_id())
}
fn texts_of(cx: &mut TestAppContext, o: &Opened, tab: EntityId) -> Vec<String> {
    o.shell.read_with(cx, |s, cx| {
        let drafts = s.value_panel().read(cx).draft_texts(tab, cx);
        drafts.into_iter().map(|(_, t)| t.to_string()).collect()
    })
}
fn texts(cx: &mut TestAppContext, o: &Opened) -> Vec<String> {
    let tab = active(cx, o);
    texts_of(cx, o, tab)
}
// The first row's `note` changed in the panel; `parked` closes the panel over it.
fn typed(cx: &mut TestAppContext, parked: bool) -> Opened {
    let o = browsing_v(cx, "");
    cx.update_window(o.win, |_, w, _| w.activate_window())
        .unwrap();
    type_note(cx, &o, "typed");
    if parked {
        toggle(cx, &o);
    }
    assert_eq!(texts(cx, &o), ["typed"], "changed");
    o
}
fn type_note(cx: &mut TestAppContext, o: &Opened, text: &str) {
    select(cx, o, 0, NOTE);
    type_draft(cx, o, text);
}
// The first row's `note` with the input method's `text` after it, not committed yet.
fn composing(cx: &mut TestAppContext, text: &str) -> (Opened, Entity<EditorState>) {
    let o = browsing_v(cx, "");
    cx.update_window(o.win, |_, w, _| w.activate_window())
        .unwrap();
    select(cx, &o, 0, NOTE);
    let e = draft(cx, &o).expect("a draft editor");
    cx.update_window(o.win, |_, w, cx| e.update(cx, |e, cx| e.focus(w, cx)))
        .unwrap();
    let end = "plain".len();
    compose(cx, &o, &e, Some(end..end), text);
    assert!(e.read_with(cx, |e, _| e.is_composing()), "composing");
    (o, e)
}
fn compose(
    cx: &mut TestAppContext,
    o: &Opened,
    e: &Entity<EditorState>,
    at: Option<Range<usize>>,
    text: &str,
) {
    cx.update_window(o.win, |_, w, cx| {
        let handler = ElementInputHandler::new(Bounds::default(), e.clone());
        TestInput::new(handler, w).compose_text(at, text, None, cx);
    })
    .unwrap();
    cx.run_until_parked();
}
// Runs from the model, so no click takes the focus and ends the composition first.
fn request_run(cx: &mut TestAppContext, o: &Opened) -> bool {
    let ran = (o.model(cx)).update(cx, |m, cx| m.request_run("SELECT 'zz' AS n".into(), cx));
    cx.run_until_parked();
    ran
}
fn key(cx: &mut TestAppContext, o: &Opened, keys: &str) {
    let editor = (o.shell).read_with(cx, |s, cx| s.tab().unwrap().read(cx).editor().clone());
    cx.update_window(o.win, |_, w, cx| {
        editor.update(cx, |e, cx| e.focus(w, cx));
        w.press(keys, cx);
    })
    .unwrap();
}
fn leave_browse(cx: &mut TestAppContext, o: &Opened) {
    (o.model(cx)).update(cx, |m, cx| {
        assert!(m.request_clear_browse(cx), "it asks nothing")
    });
    cx.run_until_parked();
}

type Way = (&'static str, Fate, fn(&mut TestAppContext, &Opened));
const WAYS: [Way; 28] = [
    ("Running: button", Asked, |cx, o| {
        click_id(cx, o.win, "run-all")
    }),
    ("Running: key", Asked, |cx, o| key(cx, o, "ctrl-enter")),
    ("Explaining", Asked, |cx, o| {
        act(cx, o, |s, w, cx| {
            let tab = s.tab().unwrap().clone();
            tab.update(cx, |t, cx| t.explain(ExplainMode::Plan, w, cx));
        })
    }),
    ("Showing v", Asked, |cx, o| {
        (o.model(cx)).update(cx, |m, cx| m.load_target(rel("v"), cx))
    }),
    ("Showing u", Asked, |cx, o| {
        exec(&o.fx, "CREATE TABLE u(id INTEGER PRIMARY KEY)");
        (o.model(cx)).update(cx, |m, cx| m.load_target(rel("u"), cx))
    }),
    (
        "Running: the table again from the explorer",
        Asked,
        |cx, o| o.open_relation(cx, "v", RelationKind::Table),
    ),
    ("Sorting", Asked, |cx, o| {
        o.model(cx).update(cx, |m, cx| {
            m.set_sort(Some(Sort::new("note", false)), cx);
        })
    }),
    ("Filtering: where", Asked, |cx, o| {
        o.model(cx).update(cx, |m, cx| {
            m.apply_filter("id = 2", cx);
        })
    }),
    ("Filtering: a column", Asked, |cx, o| filter_column(cx, o)),
    ("Sorting rows the SQL has left", Stays, |cx, o| {
        leave_browse(cx, o);
        let m = o.model(cx);
        m.update(cx, |m, cx| {
            assert!(m.sort_loaded(0, 0, Some(true), cx), "sorts")
        });
    }),
    ("filtering rows the SQL has left", Stays, |cx, o| {
        leave_browse(cx, o);
        filter_column(cx, o);
    }),
    ("typing in the SQL", Stays, leave_browse),
    ("another cell", Stays, |cx, o| select(cx, o, 1, 0)),
    ("no cell", Stays, |cx, o| {
        let table = pane(cx, o).read_with(cx, |p, _| p.table().clone());
        table.update(cx, |t, cx| t.clear_selection(cx));
    }),
    ("the inspector", Stays, |cx, o| {
        act(cx, o, |s, _, cx| s.toggle_inspector(cx));
    }),
    ("another tab and back", Stays, |cx, o| {
        act(cx, o, |s, w, cx| {
            s.new_tab(w, cx);
            s.activate(0, w, cx);
        })
    }),
    ("another tab and back, the SQL edited", Stays, |cx, o| {
        leave_browse(cx, o);
        act(cx, o, |s, w, cx| {
            s.new_tab(w, cx);
            s.activate(0, w, cx);
        })
    }),
    ("add row", Stays, |cx, o| {
        o.model(cx).update(cx, |m, cx| {
            m.add_row(cx);
        })
    }),
    ("delete row", Stays, |cx, o| {
        o.model(cx).update(cx, |m, cx| {
            m.delete_at(GridRow::Loaded(0), cx);
        })
    }),
    ("hide column", Stays, |cx, o| {
        (o.model(cx)).update(cx, |m, cx| m.hide_column(0, NOTE, cx));
    }),
    ("connection edited", Stays, |cx, o| {
        let fence = Fence::Changed {
            now_read_only: true,
        };
        (o.model(cx)).update(cx, |m, cx| m.set_fence(Some(fence), cx))
    }),
    ("connection removed", Stays, |cx, o| {
        (o.model(cx)).update(cx, |m, cx| m.set_fence(Some(Fence::Gone), cx))
    }),
    ("reconnect", Stays, |cx, o| {
        let m = o.model(cx);
        let ws = m.read_with(cx, |m, _| std::sync::Arc::clone(&m.spec().workspace));
        drop(m.update(cx, |m, cx| m.reconnect(ws, cx)));
    }),
    ("disconnect", Stays, |cx, o| {
        act(cx, o, |s, w, cx| s.disconnect("lite", w, cx));
    }),
    ("switch connection", Stays, |cx, o| {
        leave_browse(cx, o);
        act(cx, o, |s, w, cx| {
            let tab = s.tab().unwrap().clone();
            s.switch_tab_connection(&tab, "nopg", w, cx);
        });
    }),
    ("close result", Stays, |cx, o| {
        pane(cx, o).update(cx, |_, cx| cx.emit(CloseResults(vec![0])))
    }),
    ("drop results", Stays, |cx, o| {
        act(cx, o, |s, w, cx| s.drop_other_results(None, w, cx));
    }),
    ("Closing the tab", Asked, |cx, o| {
        act(cx, o, |s, w, cx| s.close_tab_at(0, w, cx));
    }),
];

fn filter_column(cx: &mut TestAppContext, o: &Opened) {
    let pane = pane(cx, o);
    cx.update_window(o.win, |_, w, cx| {
        pane.update(cx, |p, cx| p.open_column_filter(1, w, cx));
    })
    .unwrap();
    cx.simulate_input(o.win, "a");
    cx.simulate_keystrokes(o.win, "enter");
}

/// What a way does to the text.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Fate {
    /// A question, with the text still in the panel.
    Asked,
    /// Still in the panel, and there when the panel opens again.
    Stays,
}
use Fate::{Asked, Stays};

#[gpui_kit::test]
fn no_way_loses_a_text_changed_in_the_panel_unasked(cx: &mut TestAppContext) {
    let mut wrong = Vec::new();
    for (way, want, goes) in WAYS {
        for parked in [false, true] {
            let o = typed(cx, parked);
            goes(cx, &o);
            // Long enough for a table or a run to land after all.
            for _ in 0..20 {
                cx.run_until_parked();
                if question(cx, &o).is_some() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            let asked = question(cx, &o);
            if want == Stays
                && asked.is_none()
                && !(o.shell).read_with(cx, |s, _| s.value_panel_open())
            {
                toggle(cx, &o);
            }
            let got = (texts(cx, &o), asked);
            let verb = way.split(':').next().unwrap();
            let says = (want == Asked).then(|| drops(verb));
            if got != (vec!["typed".to_owned()], says) {
                wrong.push(format!("{way}, parked: {parked}: {got:?}"));
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

type Replaces = (&'static str, fn(&mut TestAppContext, &Opened));
const REPLACES: [Replaces; 4] = [
    ("Running", |cx, o| click_id(cx, o.win, "run-all")),
    ("Sorting", |cx, o| {
        o.model(cx).update(cx, |m, cx| {
            m.set_sort(Some(Sort::new("note", false)), cx);
        })
    }),
    ("Filtering", |cx, o| {
        o.model(cx).update(cx, |m, cx| {
            m.apply_filter("id = 1", cx);
        })
    }),
    ("Showing v", |cx, o| {
        (o.model(cx)).update(cx, |m, cx| m.load_target(rel("v"), cx));
        let o_win = o.win;
        wait_real(cx, "the question", |cx| {
            label_of(cx, o_win, "confirm-detail").is_some()
        });
    }),
];

#[gpui_kit::test]
fn keep_leaves_the_panel_as_it_was_and_discard_goes_on_once(cx: &mut TestAppContext) {
    for (verb, goes) in REPLACES {
        for parked in [false, true] {
            let what = format!("{verb}, parked: {parked}");
            let o = typed(cx, parked);
            let m = o.model(cx);
            let at = |cx: &mut TestAppContext| {
                let table = pane(cx, &o).read_with(cx, |p, _| p.table().clone());
                let caret = draft(cx, &o).map(|e| {
                    let range = e.read_with(cx, |e, _| e.selected_range());
                    (e.entity_id(), range)
                });
                let rows = m.read_with(cx, |m, _| (m.run_id(), m.results()[0].store.rows()));
                (caret, table.read_with(cx, |t, _| t.selection()), rows)
            };
            let before = at(cx);
            goes(cx, &o);
            cx.run_until_parked();
            assert_eq!(question(cx, &o), Some(drops(verb)), "{what}");
            let title = m.read_with(cx, |m, _| m.discard_question().map(|q| q.title.clone()));
            assert_eq!(title.as_deref(), Some(TITLE), "{what}");
            click_id(cx, o.win, "discard-keep");
            cx.run_until_parked();
            assert_eq!(at(cx), before, "{what}: Keep");
            assert_eq!(texts(cx, &o), ["typed"], "{what}: Keep");
            goes(cx, &o);
            cx.run_until_parked();
            click_id(cx, o.win, "discard-edits");
            wait_real(cx, &what, |cx| {
                m.read_with(cx, |m, _| m.run_id() != before.2.0 && !m.running())
            });
            assert_eq!(run_id(cx, &o), before.2.0 + 1, "{what}: one run");
            let left = (texts(cx, &o), question(cx, &o), notice(cx, &o));
            assert_eq!(left, (vec![], None, None), "{what}: Discard");
            if parked {
                toggle(cx, &o);
            }
            let dropped = label_of(cx, o.win, "value-panel-dropped");
            assert_eq!(dropped, None, "{what}: it was agreed to");
        }
    }
}

#[gpui_kit::test]
fn a_text_unchanged_or_typed_back_asks_nothing(cx: &mut TestAppContext) {
    for back in [false, true] {
        let o = browsing_v(cx, "");
        if back {
            type_note(cx, &o, "typed");
            type_draft(cx, &o, "plain");
        } else {
            select(cx, &o, 0, NOTE);
            assert!(draft(cx, &o).is_some());
        }
        let run = run_id(cx, &o);
        click_id(cx, o.win, "run-all");
        o.idle(cx);
        assert_eq!(
            (question(cx, &o), run_id(cx, &o)),
            (None, run + 1),
            "{back}"
        );
    }
}

#[gpui_kit::test]
fn an_applied_or_discarded_draft_is_asked_about_no_more(cx: &mut TestAppContext) {
    let o = typed(cx, false);
    press(cx, &o, "value-panel-discard");
    let run = run_id(cx, &o);
    click_id(cx, o.win, "run-all");
    o.idle(cx);
    assert_eq!((question(cx, &o), run_id(cx, &o)), (None, run + 1));
    type_note(cx, &o, "again");
    press(cx, &o, "value-panel-apply");
    click_id(cx, o.win, "run-all");
    let says = question(cx, &o);
    assert_eq!(says.as_deref(), Some("Not saved to the database yet."));
}

#[gpui_kit::test]
fn one_question_names_the_edits_and_the_draft(cx: &mut TestAppContext) {
    let o = typed(cx, false);
    open_cell(cx, &o, Some("[7]"));
    click_id(cx, o.win, "run-all");
    let says = format!("Not saved to the database yet. {}", drops("Running"));
    assert_eq!(question(cx, &o), Some(says));
    click_id(cx, o.win, "discard-keep");
    assert_eq!(texts(cx, &o), ["typed"]);
    assert_eq!(o.model(cx).read_with(cx, |m, _| m.edits().len()), 1);
}

#[gpui_kit::test]
fn a_run_while_composing_asks_about_the_text(cx: &mut TestAppContext) {
    let (o, _) = composing(cx, "ni");
    let run = run_id(cx, &o);
    assert!(!request_run(cx, &o), "it asks before it runs");
    assert_eq!(question(cx, &o), Some(drops("Running")));
    click_id(cx, o.win, "discard-keep");
    cx.run_until_parked();
    let left = (texts(cx, &o), run_id(cx, &o));
    assert_eq!(left, (vec!["plainni".to_owned()], run));
}

#[gpui_kit::test]
fn a_cancelled_composition_asks_nothing(cx: &mut TestAppContext) {
    let (o, e) = composing(cx, "ni");
    assert_eq!(texts(cx, &o), ["plainni"], "a text while composing");
    compose(cx, &o, &e, None, "");
    assert_eq!(e.read_with(cx, |e, _| e.value().to_string()), "plain");
    assert!(texts(cx, &o).is_empty(), "nothing is left of it");
    assert!(request_run(cx, &o), "it runs");
    assert_eq!(question(cx, &o), None);
}

/// The blinking cursor notifies the editor too, which is no change to the text.
#[gpui_kit::test]
fn a_refused_format_stays_while_composing(cx: &mut TestAppContext) {
    let o = browsing_v(cx, "");
    cx.update_window(o.win, |_, w, _| w.activate_window())
        .unwrap();
    select(cx, &o, 0, 4);
    let deep = format!("{}{}", "[".repeat(200), "]".repeat(200));
    type_draft(cx, &o, &deep);
    let e = draft(cx, &o).expect("a draft editor");
    compose(cx, &o, &e, Some(deep.len()..deep.len()), " ");
    press(cx, &o, "value-panel-format");
    assert!(e.read_with(cx, |e, _| e.is_composing()), "still composing");
    let says = |cx: &mut TestAppContext| label_of(cx, o.win, "value-panel-error");
    assert_eq!(says(cx).as_deref(), Some(TOO_DEEP_TO_FORMAT));
    let blinks = Rc::new(Cell::new(0));
    let seen = Rc::clone(&blinks);
    let _seen = cx.update(|cx| cx.observe(&e, move |_, _| seen.set(seen.get() + 1)));
    for _ in 0..6 {
        cx.executor().advance_clock(Duration::from_millis(300));
        cx.run_until_parked();
    }
    assert!(blinks.get() > 0, "the cursor blinked");
    assert_eq!(says(cx).as_deref(), Some(TOO_DEEP_TO_FORMAT), "blinked");
    compose(cx, &o, &e, None, "  ");
    assert_eq!(says(cx), None, "a changed text is checked again");
}

#[gpui_kit::test]
fn closing_the_panel_while_composing_keeps_the_text(cx: &mut TestAppContext) {
    let (o, _) = composing(cx, "ni");
    toggle(cx, &o);
    assert_eq!(texts(cx, &o), ["plainni"], "closed");
    toggle(cx, &o);
    let shown = draft(cx, &o).map(|e| e.read_with(cx, |e, _| e.value().to_string()));
    assert_eq!(shown.as_deref(), Some("plainni"), "open again");
}

/// The next page adds rows below, so the changed row and its text stay and can be applied.
#[gpui_kit::test]
fn a_next_page_keeps_the_text(cx: &mut TestAppContext) {
    for parked in [false, true] {
        let o = expired_big(cx, None);
        toggle(cx, &o);
        select(cx, &o, 0, 1);
        type_draft(cx, &o, "typed");
        if parked {
            toggle(cx, &o);
        }
        let m = o.model(cx);
        assert!(m.update(cx, |m, cx| m.load_on_scroll(0, cx)), "it loads");
        wait_real(cx, "the page", |cx| {
            m.read_with(cx, |m, _| m.results()[0].store.rows() > 1_000)
        });
        if parked {
            toggle(cx, &o);
        }
        assert_eq!(texts(cx, &o), ["typed"], "parked: {parked}");
        press(cx, &o, "value-panel-apply");
        assert_eq!(
            m.read_with(cx, |m, _| m.edits().len()),
            1,
            "parked: {parked}"
        );
    }
}

/// The commit's own run was never the user's to refuse, so it says what it drops, wherever the text
/// is kept by then.
#[gpui_kit::test]
fn the_run_after_a_save_says_that_it_drops_the_text(cx: &mut TestAppContext) {
    for place in ["open", "closed", "another tab"] {
        let o = typed(cx, place == "closed");
        let (m, tab) = (o.model(cx), active(cx, &o));
        assert!(m.update(cx, |m, cx| m.stage_cell(1, 1, "q", cx)), "stages");
        let run = run_id(cx, &o);
        assert!(m.update(cx, |m, cx| m.save(cx)), "saves");
        wait_prompt(cx, &m);
        if place == "another tab" {
            act(cx, &o, |s, w, cx| s.new_tab(w, cx));
            m.update(cx, |m, cx| m.commit(cx));
        } else {
            click_id(cx, o.win, "apply-commit");
        }
        wait_real(cx, "the run", |cx| {
            m.read_with(cx, |m, _| m.run_id() != run && !m.running())
        });
        assert_eq!(notice(cx, &o).as_deref(), Some(GONE), "{place}");
        let left = (question(cx, &o), texts_of(cx, &o, tab));
        assert_eq!(left, (None, vec![]), "{place}");
        act(cx, &o, |s, w, cx| s.activate(0, w, cx));
        click_id(cx, o.win, "run-all");
        assert_eq!(
            question(cx, &o),
            None,
            "{place}: nothing is left to ask about"
        );
    }
}

#[gpui_kit::test]
fn a_panel_whose_draft_was_discarded_shows_no_value_without_a_cell(cx: &mut TestAppContext) {
    let o = typed(cx, false);
    let run = run_id(cx, &o);
    click_id(cx, o.win, "run-all");
    click_id(cx, o.win, "discard-edits");
    let m = o.model(cx);
    wait_real(cx, "the run", |cx| {
        m.read_with(cx, |m, _| m.run_id() != run && !m.running())
    });
    let cell = pane(cx, &o).read_with(cx, |p, cx| p.cursor_cell(cx));
    let shown = label_of(cx, o.win, "value-panel-count");
    assert_eq!((cell, shown), (None, None));
    assert!(present(cx, o.win, "value-panel-empty"), "it says so");
}

// The table's own text without its ORDER BY line still counts as this table to the explorer.
#[gpui_kit::test]
fn a_table_opened_again_over_edited_sql_asks_about_the_draft(cx: &mut TestAppContext) {
    for parked in [false, true] {
        let o = typed(cx, parked);
        leave_browse(cx, &o);
        act(cx, &o, |s, w, cx| {
            let tab = s.tab().unwrap().clone();
            tab.update(cx, |t, cx| t.set_sql("SELECT *\nFROM main.v", w, cx));
        });
        let run = run_id(cx, &o);
        for keep in [true, false] {
            o.open_relation(cx, "v", RelationKind::Table);
            wait_real(cx, "the question", |cx| question(cx, &o).is_some());
            assert_eq!(question(cx, &o), Some(drops("Showing v")), "{parked}");
            assert_eq!(texts(cx, &o), ["typed"], "{parked}");
            click_id(
                cx,
                o.win,
                if keep {
                    "discard-keep"
                } else {
                    "discard-edits"
                },
            );
            if keep {
                let left = (texts(cx, &o), run_id(cx, &o));
                assert_eq!(left, (vec!["typed".to_owned()], run), "{parked}");
            }
        }
        o.wait_browse(cx, "SELECT *\nFROM main.v\nORDER BY id ASC");
        let left = (texts(cx, &o), question(cx, &o), notice(cx, &o));
        assert_eq!(left, (vec![], None, None), "{parked}");
    }
}

/// The reload after a column change waits for a changed text as it does for staged edits.
#[gpui_kit::test]
fn a_reload_after_a_column_change_waits_for_the_text(cx: &mut TestAppContext) {
    for parked in [false, true] {
        let o = expired_big(cx, None);
        toggle(cx, &o);
        select(cx, &o, 0, 1);
        type_draft(cx, &o, "typed");
        if parked {
            toggle(cx, &o);
        }
        exec(&o.fx, "ALTER TABLE big ADD COLUMN extra TEXT");
        let m = o.model(cx);
        assert!(m.update(cx, |m, cx| m.load_on_scroll(0, cx)), "it loads");
        wait_real(cx, "the page to end", |cx| {
            m.read_with(cx, |m, _| !m.running() && m.notice().is_some())
        });
        let says = m.read_with(cx, |m, _| m.notice().map(str::to_owned));
        assert_eq!(says.as_deref(), Some(COLUMNS_BLOCKED), "{parked}");
        assert_eq!(texts(cx, &o), ["typed"], "{parked}");
        click_id(cx, o.win, "run-all");
        assert_eq!(question(cx, &o), Some(drops("Running")), "{parked}");
        click_id(cx, o.win, "discard-edits");
        wait_real(cx, "the fresh load", |cx| {
            m.read_with(cx, |m, _| {
                let first = m.results().first();
                !m.running() && first.is_some_and(|r| r.store.columns().len() == 4)
            })
        });
        assert_eq!(
            (texts(cx, &o), question(cx, &o)),
            (vec![], None),
            "{parked}"
        );
    }
}

// The second row's column 1 saved over a load of table `to`, as `commit_staged_over` does.
pub(crate) fn commit_over_a_load(cx: &mut TestAppContext, o: &Opened, to: &str, landed: bool) {
    let m = o.model(cx);
    assert!(m.update(cx, |m, cx| m.stage_cell(1, 1, "q", cx)), "stages");
    commit_staged_over(cx, o, to, landed);
}
// Commits what is staged with table `to` asked for: answered before the commit when `landed`,
// else still being described when the commit is done.
pub(crate) fn commit_staged_over(cx: &mut TestAppContext, o: &Opened, to: &str, landed: bool) {
    let m = o.model(cx);
    assert!(m.update(cx, |m, cx| m.save(cx)), "saves");
    wait_prompt(cx, &m);
    if landed {
        m.update(cx, |m, cx| m.load_target(rel(to), cx));
        // Read from the model, since the apply prompt is on screen beside it.
        wait_real(cx, "the question over the edit", |cx| {
            m.read_with(cx, |m, _| {
                let asked = m.discard_question().filter(|q| q.settled);
                asked.is_some_and(|q| q.detail.starts_with("Not saved"))
            })
        });
        m.update(cx, |m, cx| m.commit(cx));
        wait_idle(cx, &m);
        return;
    }
    let file = rusqlite::Connection::open(db(&o.fx)).unwrap();
    // Changes by itself once another connection has committed.
    let version = || -> i64 {
        let read = |r: &rusqlite::Row<'_>| r.get(0);
        file.query_row("PRAGMA data_version", [], read).unwrap()
    };
    let before = version();
    m.update(cx, |m, cx| m.commit(cx));
    // The tab hears of the commit only when it is parked below, after the lock holds back the
    // description it asks for here.
    for _ in 0..500 {
        if version() != before {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_ne!(version(), before, "the commit reaches the file");
    file.execute_batch("BEGIN EXCLUSIVE").unwrap();
    m.update(cx, |m, cx| m.load_target(rel(to), cx));
    wait_idle(cx, &m);
    m.read_with(cx, |m, _| {
        assert!(m.target_pending().is_some(), "the table is being read");
        assert!(!m.save_ready(), "its rows are older than the commit");
    });
}
pub(crate) fn said(cx: &mut TestAppContext, o: &Opened) -> Option<String> {
    (o.model(cx)).read_with(cx, |m, _| m.notice().map(str::to_owned))
}
// Long enough for a table or a run to land after all.
pub(crate) fn linger(cx: &mut TestAppContext) {
    for _ in 0..20 {
        cx.run_until_parked();
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// The commit's own run gave way to a table that is then kept out, so the rows with the text on
/// them say that they are older than the commit.
#[gpui_kit::test]
fn keeping_another_table_out_after_a_commit_keeps_the_text(cx: &mut TestAppContext) {
    for landed in [true, false] {
        let o = typed(cx, false);
        exec(&o.fx, "CREATE TABLE u(id INTEGER PRIMARY KEY)");
        let run = run_id(cx, &o);
        commit_over_a_load(cx, &o, "u", landed);
        wait_real(cx, "the question", |cx| question(cx, &o).is_some());
        linger(cx);
        // The edit is saved by now, so only the text is at stake.
        assert_eq!(question(cx, &o), Some(drops("Showing u")), "{landed}");
        click_id(cx, o.win, "discard-keep");
        linger(cx);
        let left = (texts(cx, &o), run_id(cx, &o), question(cx, &o));
        assert_eq!(left, (vec!["typed".to_owned()], run, None), "{landed}");
        let says = said(cx, &o);
        assert_eq!(says.as_deref(), Some(ROWS_BEFORE_COMMIT), "{landed}");
    }
}

#[gpui_kit::test]
fn a_table_that_does_not_open_after_a_commit_says_so_beside_the_hint(cx: &mut TestAppContext) {
    let o = typed(cx, false);
    exec(&o.fx, "CREATE TABLE u(id INTEGER PRIMARY KEY)");
    let run = run_id(cx, &o);
    commit_over_a_load(cx, &o, "u", true);
    // Asked for in place of the table that made the commit's run give way.
    (o.model(cx)).update(cx, |m, cx| m.load_target(rel("gone"), cx));
    wait_real(cx, "the answer", |cx| {
        (o.model(cx)).read_with(cx, |m, _| m.target_pending().is_none())
    });
    linger(cx);
    let left = (texts(cx, &o), run_id(cx, &o), question(cx, &o));
    assert_eq!(left, (vec!["typed".to_owned()], run, None));
    let why = "gone did not open: no table or view main.gone";
    let says = said(cx, &o);
    assert_eq!(says, Some(format!("{why}. {ROWS_BEFORE_COMMIT}")));
}

#[gpui_kit::test]
fn a_table_that_waited_for_a_commit_shows_with_nothing_held(cx: &mut TestAppContext) {
    for landed in [true, false] {
        let o = browsing_v(cx, "");
        exec(&o.fx, "CREATE TABLE u(id INTEGER PRIMARY KEY)");
        commit_over_a_load(cx, &o, "u", landed);
        o.wait_browse(cx, "SELECT *\nFROM main.u\nORDER BY id ASC");
        linger(cx);
        assert_eq!((question(cx, &o), said(cx, &o)), (None, None), "{landed}");
    }
}

const LINKS: &str = "CREATE TABLE a(id INTEGER PRIMARY KEY, note TEXT); \
                     INSERT INTO a VALUES (1, 'x'); \
                     CREATE TABLE b(id INTEGER PRIMARY KEY, note TEXT); \
                     INSERT INTO b VALUES (1, 'n'), (2, 'm');";

#[gpui_kit::test]
fn a_link_or_a_back_in_the_same_tab_asks_about_the_draft(cx: &mut TestAppContext) {
    let follow = |cx: &mut TestAppContext, o: &Opened, name: &str, filter: &str| {
        act(cx, o, |s, w, cx| {
            s.open_filtered("lite", &rel(name), filter.to_owned(), w, cx)
        });
    };
    for back in [false, true] {
        let o = launched(cx, LINKS, "");
        o.open_relation(cx, "b", RelationKind::Table);
        o.wait_browse(cx, "SELECT *\nFROM main.b\nORDER BY id ASC");
        follow(cx, &o, "a", "id = 1");
        o.wait_browse(
            cx,
            "SELECT *\nFROM main.a\nWHERE (\nid = 1\n)\nORDER BY id ASC",
        );
        toggle(cx, &o);
        select(cx, &o, 0, 1);
        type_draft(cx, &o, "typed");
        let hop = |cx: &mut TestAppContext| match back {
            true => {
                act(cx, &o, |s, w, cx| s.nav_back(w, cx));
            }
            false => follow(cx, &o, "b", "id = 2"),
        };
        let shown = |cx: &mut TestAppContext| {
            o.shell.read_with(cx, |s, cx| {
                let t = s.tab().unwrap().read(cx);
                (
                    t.title(),
                    t.sql(cx),
                    t.nav().can_back(),
                    t.nav().can_forward(),
                )
            })
        };
        let before = shown(cx);
        hop(cx);
        assert_eq!(question(cx, &o), Some(drops("Showing b")), "back: {back}");
        click_id(cx, o.win, "discard-keep");
        assert_eq!((texts(cx, &o), shown(cx)), (vec!["typed".into()], before));
        hop(cx);
        click_id(cx, o.win, "discard-close");
        let sql = if back { "" } else { "WHERE (\nid = 2\n)\n" };
        o.wait_browse(cx, &format!("SELECT *\nFROM main.b\n{sql}ORDER BY id ASC"));
        let left = (texts(cx, &o), question(cx, &o), notice(cx, &o));
        assert_eq!(left, (vec![], None, None), "back: {back}");
    }
}
