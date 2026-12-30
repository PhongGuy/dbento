//! Whatever asks about staged edits before it replaces the rows asks about an open field too:
//! text that can be staged is staged and counts as an edit, other text is named in the question.
use crate::open_editors::{
    DROPPED, T_SQL, clicked, field, inspected, inspector_form, staged, type_in_field,
    type_in_inspector,
};
use crate::support::{Opened, click_id, label_of, launched, present, wait_real};
use dbento_app::record_form::RecordForm;
use dbento_app::results_pane::{ResultView, ResultsPane};
use dbento_app::shell::Shell;
use dbento_app::staged::GridRow;
use dbento_app::tab_model::Fence;
use dbento_core::{RelationKind, RelationRef, Sort};
use gpui_kit::component::table::TableSelection;
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{AppContext as _, Context, Entity, Focusable as _, TestAppContext, Window};

const FIELD: &str = "Discard text in an open field?";
const LINKS: &str = "CREATE TABLE b(id INTEGER PRIMARY KEY, note TEXT); \
                     INSERT INTO b VALUES (1, 'n'), (2, 'm'); \
                     CREATE TABLE a(id INTEGER PRIMARY KEY, name TEXT, pic BLOB); \
                     INSERT INTO a VALUES (1, 'x', x'01'), (2, 'y', NULL);";
const B: &str = "SELECT *\nFROM main.b\nORDER BY id ASC";
const A1: &str = "SELECT *\nFROM main.a\nWHERE (\nid = 1\n)\nORDER BY id ASC";
const B2: &str = "SELECT *\nFROM main.b\nWHERE (\nid = 2\n)\nORDER BY id ASC";

fn drops(verb: &str) -> String {
    drops_in(verb, "pic")
}
fn drops_in(verb: &str, column: &str) -> String {
    format!("{verb} drops text in the open field \"{column}\" that cannot be staged.")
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
pub(crate) fn pane(cx: &mut TestAppContext, o: &Opened) -> Entity<ResultsPane> {
    (o.shell).read_with(cx, |s, cx| s.tab().unwrap().read(cx).results_pane().clone())
}
fn zz() -> Option<(usize, String)> {
    Some((2, "zz".to_owned()))
}
pub(crate) fn notice(cx: &mut TestAppContext, o: &Opened) -> Option<String> {
    label_of(cx, o.win, "notice")
}
// What the question on screen says.
pub(crate) fn question(cx: &mut TestAppContext, o: &Opened) -> Option<String> {
    label_of(cx, o.win, "confirm-detail")
}
fn asks(cx: &mut TestAppContext, o: &Opened, title: &str, detail: &str, what: &str) {
    assert_eq!(question(cx, o).as_deref(), Some(detail), "{what}");
    let m = o.model(cx);
    let asked = m.read_with(cx, |m, _| m.discard_question().map(|q| q.title.clone()));
    assert_eq!(asked.as_deref(), Some(title), "{what}");
}
fn run_id(cx: &mut TestAppContext, o: &Opened) -> u64 {
    o.model(cx).read_with(cx, |m, _| m.run_id())
}
fn wait_run(cx: &mut TestAppContext, o: &Opened, before: u64) {
    let m = o.model(cx);
    wait_real(cx, "the run", |cx| {
        m.read_with(cx, |m, _| m.run_id() != before && !m.running())
    });
    cx.run_until_parked();
}
fn has_keys(cx: &mut TestAppContext, o: &Opened, form: &Entity<RecordForm>) -> bool {
    let editor = form.read_with(cx, |f, _| f.editor().clone());
    cx.update_window(o.win, |_, w, cx| {
        editor.read(cx).focus_handle(cx).is_focused(w)
    })
    .unwrap()
}
// Asks for new rows the way `way` names.
fn replace_rows(cx: &mut TestAppContext, o: &Opened, way: &str) {
    let m = o.model(cx);
    match way {
        "Running" => click_id(cx, o.win, "run-all"),
        "Sorting" => {
            m.update(cx, |m, cx| {
                m.set_sort(Some(Sort::new("name", false)), cx);
            });
        }
        _ => {
            m.update(cx, |m, cx| {
                m.apply_filter("id = 2", cx);
            });
        }
    }
    cx.run_until_parked();
}
const WAYS: [&str; 3] = ["Running", "Sorting", "Filtering"];

#[gpui_kit::test]
fn new_rows_ask_about_an_open_field_that_cannot_be_staged(cx: &mut TestAppContext) {
    for way in WAYS {
        for record in [false, true] {
            let o = clicked(cx, "");
            if record {
                type_in_field(cx, &o, 2, "zz");
            } else {
                type_in_inspector(cx, &o);
            }
            let what = format!("{way}, record: {record}");
            let open = |cx: &mut TestAppContext| match record {
                true => field(cx, &o),
                false => inspected(cx, &o),
            };
            let run = run_id(cx, &o);
            replace_rows(cx, &o, way);
            asks(cx, &o, FIELD, &drops(way), &what);
            click_id(cx, o.win, "discard-keep");
            assert_eq!(open(cx), zz(), "{what}: Keep");
            assert_eq!(run_id(cx, &o), run, "{what}: Keep");
            assert_eq!(notice(cx, &o), None, "{what}: Keep");
            replace_rows(cx, &o, way);
            click_id(cx, o.win, "discard-edits");
            wait_run(cx, &o, run);
            assert_eq!(open(cx), None, "{what}: Discard");
            assert_eq!(notice(cx, &o), None, "{what}: it was agreed to");
            assert_eq!(question(cx, &o), None, "{what}: one question");
            assert_eq!(run_id(cx, &o), run + 1, "{what}: one run");
        }
    }
}

#[gpui_kit::test]
fn a_question_about_two_fields_names_the_first(cx: &mut TestAppContext) {
    let o = clicked(cx, "");
    type_in_inspector(cx, &o);
    open_cell(cx, &o, Some("typed"));
    let m = o.model(cx);
    m.update(cx, |m, cx| m.request_clear_browse(cx));
    replace_rows(cx, &o, "Running");
    let title = "Discard text in 2 open fields?";
    let says = "Running drops text in the open field \"name\" and 1 more that cannot be staged.";
    asks(cx, &o, title, says, "two");
}

#[gpui_kit::test]
fn keep_gives_the_field_its_keys_back(cx: &mut TestAppContext) {
    let o = clicked(cx, "");
    type_in_inspector(cx, &o);
    let form = inspector_form(cx, &o);
    assert!(has_keys(cx, &o, &form), "typing");
    replace_rows(cx, &o, "Sorting");
    click_id(cx, o.win, "discard-keep");
    assert!(has_keys(cx, &o, &form), "still typing");
}

#[gpui_kit::test]
fn one_question_names_the_edits_and_the_field(cx: &mut TestAppContext) {
    for way in WAYS {
        let o = clicked(cx, "");
        let m = o.model(cx);
        assert!(m.update(cx, |m, cx| m.stage_cell(1, 1, "q", cx)), "stages");
        type_in_inspector(cx, &o);
        let detail = format!("Not saved to the database yet. {}", drops(way));
        let run = run_id(cx, &o);
        replace_rows(cx, &o, way);
        asks(cx, &o, "Discard 1 pending change?", &detail, way);
        click_id(cx, o.win, "discard-keep");
        assert_eq!((inspected(cx, &o), staged(cx, &o)), (zz(), 1), "{way}");
        replace_rows(cx, &o, way);
        click_id(cx, o.win, "discard-edits");
        wait_run(cx, &o, run);
        assert_eq!((inspected(cx, &o), staged(cx, &o)), (None, 0), "{way}");
        assert_eq!(notice(cx, &o), None, "{way}");
    }
}

#[gpui_kit::test]
fn text_that_can_be_staged_counts_as_an_edit(cx: &mut TestAppContext) {
    for way in WAYS {
        for cell in [false, true] {
            let o = clicked(cx, "");
            if cell {
                let pane = pane(cx, &o);
                cx.update_window(o.win, |_, w, cx| {
                    assert!(pane.update(cx, |p, cx| p.begin_edit(0, 2, w, cx)), "opens");
                    w.render_frame(cx);
                    w.input("typed", cx);
                })
                .unwrap();
                cx.run_until_parked();
            } else {
                type_in_field(cx, &o, 1, "typed");
            }
            let run = run_id(cx, &o);
            replace_rows(cx, &o, way);
            let what = format!("{way}, cell: {cell}");
            let detail = "Not saved to the database yet.";
            asks(cx, &o, "Discard 1 pending change?", detail, &what);
            click_id(cx, o.win, "discard-keep");
            assert_eq!(staged(cx, &o), 1, "{what}");
            assert_eq!(run_id(cx, &o), run, "{what}");
        }
    }
}

#[gpui_kit::test]
fn a_field_left_as_it_was_asks_nothing(cx: &mut TestAppContext) {
    for way in WAYS {
        let o = clicked(cx, "");
        click_id(cx, o.win, "row-view-expand");
        click_id(cx, o.win, ("record-value", 1usize));
        assert!(field(cx, &o).is_some(), "open");
        let run = run_id(cx, &o);
        replace_rows(cx, &o, way);
        assert_eq!(question(cx, &o), None, "{way}");
        wait_run(cx, &o, run);
        assert_eq!(run_id(cx, &o), run + 1, "{way}");
        assert_eq!(notice(cx, &o), None, "{way}");
    }
}

// Settling closes the cell, which must not take the keys from where the run was asked for.
#[gpui_kit::test]
fn a_run_over_an_open_cell_leaves_the_keys_in_the_editor(cx: &mut TestAppContext) {
    let o = clicked(cx, "");
    let pane = pane(cx, &o);
    let editor = (o.shell).read_with(cx, |s, cx| s.tab().unwrap().read(cx).editor().clone());
    cx.update_window(o.win, |_, w, cx| {
        assert!(pane.update(cx, |p, cx| p.begin_edit(0, 2, w, cx)), "opens");
        editor.update(cx, |e, cx| e.focus(w, cx));
    })
    .unwrap();
    cx.run_until_parked();
    let run = run_id(cx, &o);
    let m = o.model(cx);
    m.update(cx, |m, cx| m.request_run(T_SQL.into(), cx));
    wait_run(cx, &o, run);
    let keys = cx.update_window(o.win, |_, w, cx| {
        editor.read(cx).focus_handle(cx).is_focused(w)
    });
    assert!(keys.unwrap());
}

// The commit's own run was never the user's to refuse, so it asks nothing and says what it drops.
#[gpui_kit::test]
fn the_run_after_a_save_asks_nothing_and_says_that_it_drops_the_text(cx: &mut TestAppContext) {
    let o = clicked(cx, "");
    let m = o.model(cx);
    assert!(m.update(cx, |m, cx| m.stage_cell(1, 1, "q", cx)), "stages");
    type_in_inspector(cx, &o);
    let run = run_id(cx, &o);
    assert!(m.update(cx, |m, cx| m.save(cx)), "saves");
    wait_real(cx, "the apply prompt", |cx| {
        present(cx, o.win, "apply-commit")
    });
    click_id(cx, o.win, "apply-commit");
    wait_run(cx, &o, run);
    assert_eq!(question(cx, &o), None);
    assert_eq!(inspected(cx, &o), None);
    assert_eq!(notice(cx, &o).as_deref(), Some(DROPPED));
}

// b, then a followed link to a's first row in the preview, whose `pic` holds bad text.
fn followed(cx: &mut TestAppContext) -> Opened {
    let o = launched(cx, LINKS, "");
    o.open_relation(cx, "b", RelationKind::Table);
    o.wait_browse(cx, B);
    follow(cx, &o, "a", "id = 1");
    o.wait_browse(cx, A1);
    cx.update_window(o.win, |_, w, _| w.activate_window())
        .unwrap();
    type_in_inspector(cx, &o);
    o
}
fn follow(cx: &mut TestAppContext, o: &Opened, rel: &str, filter: &str) {
    let rel = RelationRef::new("main", rel);
    act(cx, o, |s, w, cx| {
        s.open_filtered("lite", &rel, filter.to_owned(), w, cx)
    });
}
// The active tab's title and SQL, how many tabs are open, and the steps Back and Forward have.
fn shown(cx: &mut TestAppContext, o: &Opened) -> (String, String, usize, bool, bool) {
    o.shell.read_with(cx, |s, cx| {
        let t = s.tab().unwrap().read(cx);
        let (back, forward) = (t.nav().can_back(), t.nav().can_forward());
        (t.title(), t.sql(cx), s.tabs().len(), back, forward)
    })
}

#[gpui_kit::test]
fn a_link_or_a_back_in_the_same_tab_asks_about_the_field(cx: &mut TestAppContext) {
    for back in [false, true] {
        let o = followed(cx);
        let before = shown(cx, &o);
        let hop = |cx: &mut TestAppContext| match back {
            true => {
                act(cx, &o, |s, w, cx| s.nav_back(w, cx));
            }
            false => follow(cx, &o, "b", "id = 2"),
        };
        hop(cx);
        assert_eq!(question(cx, &o), Some(drops("Showing b")), "back: {back}");
        click_id(cx, o.win, "discard-keep");
        assert_eq!(inspected(cx, &o), zz(), "back: {back}");
        assert_eq!(shown(cx, &o), before, "back: {back}: nothing is followed");
        hop(cx);
        click_id(cx, o.win, "discard-close");
        o.wait_browse(cx, if back { B } else { B2 });
        assert_eq!(inspected(cx, &o), None, "back: {back}");
        assert_eq!(notice(cx, &o), None, "back: {back}");
        let (_, _, tabs, can_back, can_forward) = shown(cx, &o);
        assert_eq!((tabs, can_back, can_forward), (2, !back, back));
    }
}

// A staged edit keeps its tab, as one staged before the click does.
#[gpui_kit::test]
fn a_link_stages_text_that_can_be_and_opens_beside_it(cx: &mut TestAppContext) {
    let o = followed(cx);
    let (form, from) = (inspector_form(cx, &o), o.model(cx));
    let editor = form.read_with(cx, |f, _| f.editor().clone());
    cx.update_window(o.win, |_, w, cx| {
        editor.update(cx, |e, cx| e.set_value("\\x0a", w, cx))
    })
    .unwrap();
    follow(cx, &o, "b", "id = 2");
    o.wait_browse(cx, B2);
    assert_eq!(question(cx, &o), None);
    assert_eq!(shown(cx, &o).2, 3, "a new tab");
    assert_eq!(from.read_with(cx, |m, _| m.edits().len()), 1);
}

#[gpui_kit::test]
fn a_table_that_lands_over_a_field_opened_meanwhile_asks(cx: &mut TestAppContext) {
    for keep in [true, false] {
        let o = launched(cx, LINKS, "");
        o.open_relation(cx, "a", RelationKind::Table);
        o.wait_browse(cx, "SELECT *\nFROM main.a\nORDER BY id ASC");
        cx.update_window(o.win, |_, w, _| w.activate_window())
            .unwrap();
        type_in_inspector(cx, &o);
        let m = o.model(cx);
        // The load is asked for behind the shell, so only its landing can ask.
        let b = RelationRef::new("main", "b");
        m.update(cx, |m, cx| m.load_target(b, cx));
        wait_real(cx, "the question", |cx| question(cx, &o).is_some());
        asks(cx, &o, FIELD, &drops("Showing b"), "landing");
        let id = if keep {
            "discard-keep"
        } else {
            "discard-edits"
        };
        let run = run_id(cx, &o);
        click_id(cx, o.win, id);
        if keep {
            assert_eq!(inspected(cx, &o), zz());
            assert_eq!(run_id(cx, &o), run);
        } else {
            wait_run(cx, &o, run);
            assert_eq!(inspected(cx, &o), None);
            assert_eq!(notice(cx, &o), None);
        }
    }
}

// Typing in the SQL ends the browse, not the field; sorting the rows it left would drop it.
#[gpui_kit::test]
fn sorting_rows_the_sql_has_left_asks_about_the_field(cx: &mut TestAppContext) {
    let o = clicked(cx, "");
    type_in_inspector(cx, &o);
    let m = o.model(cx);
    m.update(cx, |m, cx| m.request_clear_browse(cx));
    cx.run_until_parked();
    assert_eq!((question(cx, &o), inspected(cx, &o)), (None, zz()));
    let sort = |cx: &mut TestAppContext| {
        m.update(cx, |m, cx| m.sort_loaded(0, 1, Some(false), cx));
        cx.run_until_parked();
    };
    sort(cx);
    asks(cx, &o, FIELD, &drops("Sorting"), "local sort");
    click_id(cx, o.win, "discard-keep");
    let sorted = |cx: &mut TestAppContext| {
        m.read_with(cx, |m, _| m.results()[0].store.local_sort().is_some())
    };
    assert_eq!((sorted(cx), inspected(cx, &o)), (false, zz()));
    sort(cx);
    click_id(cx, o.win, "discard-edits");
    assert_eq!((sorted(cx), inspected(cx, &o)), (true, None));
    assert_eq!(notice(cx, &o), None);
}

// Loaded rows sort without a session, so one that needs Reconnect holds nothing back.
#[gpui_kit::test]
fn sorting_loaded_rows_needs_no_reconnect(cx: &mut TestAppContext) {
    for bad in [false, true] {
        let o = clicked(cx, "");
        let m = o.model(cx);
        if bad {
            type_in_inspector(cx, &o);
        } else {
            click_id(cx, o.win, "row-view-expand");
            click_id(cx, o.win, ("record-value", 1usize));
            assert!(field(cx, &o).is_some(), "open");
        }
        m.update(cx, |m, cx| {
            m.request_clear_browse(cx);
            let now_read_only = false;
            m.set_fence(Some(Fence::Changed { now_read_only }), cx);
            m.sort_loaded(0, 1, Some(false), cx);
        });
        cx.run_until_parked();
        if bad {
            asks(cx, &o, FIELD, &drops("Sorting"), "bad text");
            click_id(cx, o.win, "discard-edits");
        }
        assert_eq!(question(cx, &o), None, "bad: {bad}");
        m.update(cx, |_, cx| cx.notify());
        assert_eq!(question(cx, &o), None, "bad: {bad}: it does not come back");
        m.read_with(cx, |m, _| {
            assert!(m.discard_question().is_none(), "bad: {bad}");
            let sort = m.results()[0].store.local_sort();
            assert_eq!(sort, Some((1, false)), "bad: {bad}: it sorted");
        });
    }
}

// The text is valid, so correcting it would not let the step through.
#[gpui_kit::test]
fn undo_names_what_frees_a_field_on_a_deleted_row(cx: &mut TestAppContext) {
    let o = clicked(cx, "");
    type_in_inspector(cx, &o);
    let form = inspector_form(cx, &o);
    click_id(cx, o.win, "inspector-delete");
    let editor = form.read_with(cx, |f, _| f.editor().clone());
    cx.update_window(o.win, |_, w, cx| {
        editor.update(cx, |e, cx| e.set_value("\\x0a", w, cx))
    })
    .unwrap();
    let pane = pane(cx, &o);
    cx.update_window(o.win, |_, w, cx| {
        let table = pane.read(cx).table().clone();
        table.read(cx).focus_handle(cx).focus(w, cx);
        pane.update(cx, |p, cx| p.step_history(false, w, cx));
    })
    .unwrap();
    assert_eq!(
        notice(cx, &o).as_deref(),
        Some(
            "Undo waits for the open field \"pic\", whose row is marked for deletion. Press \
             Escape in it or use Revert row first."
        )
    );
}

// Opens the first row's `name` and types `text` over it; none leaves it as it was.
pub(crate) fn open_cell(cx: &mut TestAppContext, o: &Opened, text: Option<&str>) {
    let pane = pane(cx, o);
    cx.update_window(o.win, |_, w, cx| {
        assert!(pane.update(cx, |p, cx| p.begin_edit(0, 2, w, cx)), "opens");
        w.render_frame(cx);
        if let Some(text) = text {
            w.input(text, cx);
        }
    })
    .unwrap();
    cx.run_until_parked();
}
// The same over a table whose SQL is edited then, so the cell can be staged no more.
pub(crate) fn stuck_cell(cx: &mut TestAppContext, text: Option<&str>) -> Opened {
    let o = clicked(cx, "");
    open_cell(cx, &o, text);
    o.model(cx).update(cx, |m, cx| m.request_clear_browse(cx));
    cx.run_until_parked();
    o
}
pub(crate) fn cell_text(cx: &mut TestAppContext, o: &Opened) -> Option<String> {
    pane(cx, o).read_with(cx, |p, cx| {
        p.editing()?;
        Some(p.cell_editor().read(cx).value().to_string())
    })
}

#[gpui_kit::test]
fn a_cell_that_can_be_staged_no_more_is_asked_about(cx: &mut TestAppContext) {
    for sort in [false, true] {
        let o = stuck_cell(cx, Some("typed"));
        let go = |cx: &mut TestAppContext| {
            if sort {
                cx.update_window(o.win, |_, w, cx| {
                    w.right_click(("result-col", 1usize), cx);
                })
                .unwrap();
                cx.run_until_parked();
                click_id(cx, o.win, "header-menu-sort-asc");
            } else {
                click_id(cx, o.win, "run-all");
            }
            cx.run_until_parked();
        };
        let (verb, run) = (if sort { "Sorting" } else { "Running" }, run_id(cx, &o));
        go(cx);
        asks(cx, &o, FIELD, &drops_in(verb, "name"), verb);
        click_id(cx, o.win, "discard-keep");
        let text = cell_text(cx, &o);
        assert_eq!(text.as_deref(), Some("typed"), "{verb}: Keep");
        assert_eq!(run_id(cx, &o), run, "{verb}: Keep");
        go(cx);
        click_id(cx, o.win, "discard-edits");
        if !sort {
            wait_run(cx, &o, run);
        }
        let left = (cell_text(cx, &o), notice(cx, &o));
        assert_eq!(left, (None, None), "{verb}: Discard");
    }
}

const STUCK: &str =
    "The text typed in \"name\" cannot be staged now. Press Escape in the grid to drop it.";

// Every way out of the cell but Escape keeps its text.
#[gpui_kit::test]
fn a_cell_that_can_be_staged_no_more_stays_open_until_escape(cx: &mut TestAppContext) {
    for way in ["enter", "tab", "another cell", "save", "record view"] {
        let o = stuck_cell(cx, Some("typed"));
        let pane = pane(cx, &o);
        let act =
            |cx: &mut TestAppContext,
             f: fn(&mut ResultsPane, &mut Window, &mut Context<ResultsPane>)| {
                cx.update_window(o.win, |_, w, cx| pane.update(cx, |p, cx| f(p, w, cx)))
                    .unwrap();
            };
        match way {
            "another cell" => click_id(cx, o.win, "cell-1-0"),
            "save" => act(cx, |p, w, cx| p.stage_open_editors(w, cx)),
            "record view" => act(cx, |p, w, cx| p.set_view(ResultView::Record, w, cx)),
            key => cx.simulate_keystrokes(o.win, key),
        }
        cx.run_until_parked();
        assert_eq!(cell_text(cx, &o).as_deref(), Some("typed"), "{way}");
        assert_eq!(notice(cx, &o).as_deref(), Some(STUCK), "{way}");
        let view = pane.read_with(cx, |p, _| p.view());
        assert_eq!(view, ResultView::Grid, "{way}: where the cell is drawn");
        assert_eq!(staged(cx, &o), 0, "{way}");
    }
    for (key, text) in [("escape", Some("typed")), ("enter", None)] {
        let o = stuck_cell(cx, text);
        cx.simulate_keystrokes(o.win, key);
        cx.run_until_parked();
        assert_eq!((cell_text(cx, &o), notice(cx, &o)), (None, None), "{key}");
    }
}

// The grid keeps the keys, so the cell clicked can be copied. The open one is marked, and Escape
// drops its text before the selection.
#[gpui_kit::test]
fn escape_in_the_grid_drops_the_text_a_click_left_behind(cx: &mut TestAppContext) {
    let o = stuck_cell(cx, Some("typed"));
    click_id(cx, o.win, "cell-1-0");
    assert_eq!(cell_text(cx, &o).as_deref(), Some("typed"));
    assert!(present(cx, o.win, "cell-editor-ring"), "it looks open");
    assert_eq!(notice(cx, &o).as_deref(), Some(STUCK));
    cx.simulate_keystrokes(o.win, "secondary-c");
    let copied = cx.read_from_clipboard().and_then(|c| c.text());
    assert_eq!(copied.as_deref(), Some("2"), "the cell clicked");
    let chosen = |cx: &mut TestAppContext| {
        pane(cx, &o).read_with(cx, |p, cx| p.table().read(cx).selection())
    };
    let clicked = chosen(cx);
    cx.simulate_keystrokes(o.win, "escape");
    cx.run_until_parked();
    assert_eq!(cell_text(cx, &o), None);
    assert!(!present(cx, o.win, "cell-editor-ring"));
    // It fades out, long before the five seconds after which any notice goes.
    cx.executor()
        .advance_clock(std::time::Duration::from_secs(1));
    cx.run_until_parked();
    assert_eq!(notice(cx, &o), None, "done as asked");
    assert_eq!(chosen(cx), clicked, "the selection stays");
    cx.simulate_keystrokes(o.win, "escape");
    cx.run_until_parked();
    assert_eq!(chosen(cx), TableSelection::None, "the next one clears it");
}

#[gpui_kit::test]
fn hiding_the_column_of_an_open_cell_says_its_text_went(cx: &mut TestAppContext) {
    let o = clicked(cx, "");
    open_cell(cx, &o, Some("typed"));
    let m = o.model(cx);
    m.update(cx, |m, cx| m.hide_column(0, 1, cx));
    cx.run_until_parked();
    assert_eq!(cell_text(cx, &o), None);
    let says = "The text typed in \"name\" was dropped because the shown columns changed.";
    assert_eq!(notice(cx, &o).as_deref(), Some(says));
}

// The row takes no value, so Undo names what frees the cell rather than staging it.
#[gpui_kit::test]
fn a_cell_on_a_deleted_row_keeps_its_text(cx: &mut TestAppContext) {
    let o = clicked(cx, "");
    open_cell(cx, &o, Some("typed"));
    let m = o.model(cx);
    m.update(cx, |m, cx| assert!(m.delete_at(GridRow::Loaded(0), cx)));
    cx.run_until_parked();
    cx.simulate_keystrokes(o.win, "enter");
    cx.run_until_parked();
    assert_eq!(cell_text(cx, &o).as_deref(), Some("typed"));
    assert_eq!(notice(cx, &o).as_deref(), Some(STUCK));
    let pane = pane(cx, &o);
    cx.update_window(o.win, |_, w, cx| {
        let table = pane.read(cx).table().clone();
        table.read(cx).focus_handle(cx).focus(w, cx);
        pane.update(cx, |p, cx| p.step_history(false, w, cx));
    })
    .unwrap();
    assert_eq!(
        notice(cx, &o).as_deref(),
        Some(
            "Undo waits for the open field \"name\", whose row is marked for deletion. Press \
             Escape in it or use Revert row first."
        )
    );
}

#[gpui_kit::test]
fn closing_the_tab_asks_about_a_cell_that_can_be_staged_no_more(cx: &mut TestAppContext) {
    let o = stuck_cell(cx, Some("typed"));
    act(cx, &o, |s, w, cx| s.close_tab_at(0, w, cx));
    let says = question(cx, &o).expect("the close asks");
    assert!(says.contains("the open field \"name\""), "{says}");
    click_id(cx, o.win, "discard-keep");
    assert_eq!(cell_text(cx, &o).as_deref(), Some("typed"), "Keep");
}
