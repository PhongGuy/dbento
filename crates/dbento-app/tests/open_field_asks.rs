//! Whatever asks about staged edits before it replaces the rows asks about an open field too:
//! text that can be staged is staged and counts as an edit, other text is named in the question.
use crate::open_editors::{
    DROPPED, T_SQL, clicked, field, inspected, inspector_form, staged, type_in_field,
    type_in_inspector,
};
use crate::panel_ways::{commit_over_a_load, commit_staged_over, linger, said};
use crate::support::{
    Opened, click_id, exec, label_of, launched, present, value_of, wait_idle, wait_prompt,
    wait_real, wait_unlocked,
};
use dbento_app::record_form::RecordForm;
use dbento_app::results_pane::{ResultView, ResultsPane};
use dbento_app::runner::Event;
use dbento_app::shell::Shell;
use dbento_app::staged::GridRow;
use dbento_app::tab_model::{COLUMNS_BLOCKED, Fence, ROWS_BEFORE_COMMIT};
use dbento_core::{CellRef, EditValue, RelationKind, RelationRef, Sort};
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
pub(crate) fn followed(cx: &mut TestAppContext) -> Opened {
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

fn correct(cx: &mut TestAppContext, o: &Opened, text: &str) {
    let editor = inspector_form(cx, o).read_with(cx, |f, _| f.editor().clone());
    cx.update_window(o.win, |_, w, cx| {
        editor.update(cx, |e, cx| e.set_value(text.to_owned(), w, cx));
    })
    .unwrap();
}
fn stage_all(cx: &mut TestAppContext, o: &Opened) {
    let pane = pane(cx, o);
    cx.update_window(o.win, |_, w, cx| {
        pane.update(cx, |p, cx| p.stage_open_editors(w, cx));
    })
    .unwrap();
    cx.run_until_parked();
}
fn columns(cx: &mut TestAppContext, o: &Opened) -> Option<usize> {
    (o.model(cx)).read_with(cx, |m, _| {
        let first = m.results().first().filter(|_| !m.running());
        first.map(|r| r.store.columns().len())
    })
}

// Only a browse's single result takes edits, so no run beside another one drops an open field.
#[gpui_kit::test]
fn no_field_opens_over_one_of_two_results(cx: &mut TestAppContext) {
    for browsing in [false, true] {
        let o = clicked(cx, "");
        click_id(cx, o.win, "inspector-toggle");
        let (m, run) = (o.model(cx), run_id(cx, &o));
        let two = format!("{T_SQL};\n{T_SQL}");
        m.update(cx, |m, cx| {
            // Editing the SQL ends the browse; a run from the model leaves it.
            assert!(browsing || m.request_clear_browse(cx));
            m.request_run(two, cx)
        });
        wait_run(cx, &o, run);
        let at = m.read_with(cx, |m, _| (m.results().len(), m.browse().is_some()));
        assert_eq!(at, (2, browsing));
        let (pane, inspector) = (pane(cx, &o), inspector_form(cx, &o));
        let record = pane.read_with(cx, |p, _| p.record_form().clone());
        for shown in 0..2 {
            click_id(cx, o.win, ("statement-result", shown));
            let opened = cx.update_window(o.win, |_, w, cx| {
                let cell = pane.update(cx, |p, cx| p.begin_edit(0, 2, w, cx));
                let forms = [&record, &inspector].map(|form| {
                    form.update(cx, |f, cx| {
                        f.show(shown, 0, w, cx);
                        f.begin_edit(1, w, cx)
                    })
                });
                (cell, forms)
            });
            let what = format!("browsing: {browsing}, result {shown}");
            assert_eq!(opened.unwrap(), (false, [false, false]), "{what}");
        }
    }
}

// Keep leaves the text and the rows it was typed on, and Discard says nothing of what it dropped.
#[gpui_kit::test]
fn a_table_shown_over_edited_sql_asks_about_the_cell(cx: &mut TestAppContext) {
    for name in ["t", "u"] {
        let o = stuck_cell(cx, Some("typed"));
        exec(&o.fx, "CREATE TABLE u(id INTEGER PRIMARY KEY)");
        // The table's own text without its ORDER BY line still counts as `t` to the explorer.
        act(cx, &o, |s, w, cx| {
            let tab = s.tab().unwrap().clone();
            tab.update(cx, |t, cx| t.set_sql("SELECT *\nFROM main.t", w, cx));
        });
        let run = run_id(cx, &o);
        for id in ["discard-keep", "discard-edits"] {
            if name == "t" {
                o.open_relation(cx, "t", RelationKind::Table);
            } else {
                let u = RelationRef::new("main", "u");
                (o.model(cx)).update(cx, |m, cx| m.load_target(u, cx));
            }
            wait_real(cx, "the question", |cx| question(cx, &o).is_some());
            let verb = format!("Showing {name}");
            asks(cx, &o, FIELD, &drops_in(&verb, "name"), id);
            click_id(cx, o.win, id);
            if id == "discard-keep" {
                linger(cx);
                let left = (cell_text(cx, &o), run_id(cx, &o), question(cx, &o));
                assert_eq!(left, (Some("typed".to_owned()), run, None), "{name}");
                assert_eq!(columns(cx, &o), Some(3), "{name}: the old rows");
                assert_eq!(notice(cx, &o), None, "{name}: Keep");
            }
        }
        o.wait_browse(cx, &format!("SELECT *\nFROM main.{name}\nORDER BY id ASC"));
        linger(cx);
        let left = (cell_text(cx, &o), question(cx, &o), notice(cx, &o));
        assert_eq!(left, (None, None, None), "{name}: Discard");
    }
}

#[gpui_kit::test]
fn a_table_that_does_not_open_leaves_a_cell_of_edited_sql(cx: &mut TestAppContext) {
    let o = stuck_cell(cx, Some("typed"));
    let run = run_id(cx, &o);
    let gone = RelationRef::new("main", "gone");
    (o.model(cx)).update(cx, |m, cx| m.load_target(gone, cx));
    wait_real(cx, "the answer", |cx| {
        (o.model(cx)).read_with(cx, |m, _| m.target_pending().is_none())
    });
    linger(cx);
    let left = (cell_text(cx, &o), run_id(cx, &o), question(cx, &o));
    assert_eq!(left, (Some("typed".to_owned()), run, None));
    let says = "gone did not open: no table or view main.gone";
    assert_eq!(said(cx, &o).as_deref(), Some(says));
    // The rows belong to no browse now, so the text is refused rather than staged.
    stage_all(cx, &o);
    assert_eq!(cell_text(cx, &o).as_deref(), Some("typed"));
    assert_eq!(staged(cx, &o), 0);
}

// `t` with a save refused over its row, and its columns changed since.
fn drifted(cx: &mut TestAppContext) -> Opened {
    let o = clicked(cx, "");
    let m = o.model(cx);
    assert!(m.update(cx, |m, cx| m.stage_cell(0, 1, "q", cx)), "stages");
    exec(&o.fx, "UPDATE t SET name = name || 'x'");
    assert!(m.update(cx, |m, cx| m.save(cx)), "saves");
    wait_idle(cx, &m);
    wait_unlocked(cx, &o.fx);
    exec(&o.fx, "ALTER TABLE t ADD COLUMN extra TEXT");
    o
}
fn found_changed(cx: &mut TestAppContext, o: &Opened) {
    wait_real(cx, "the changed columns", |cx| {
        said(cx, o).as_deref() == Some(COLUMNS_BLOCKED)
    });
}
// `drifted` with the reload that follows waiting for the returned lock.
fn reloading(cx: &mut TestAppContext) -> (Opened, rusqlite::Connection) {
    let o = drifted(cx);
    let m = o.model(cx);
    assert!(m.update(cx, |m, cx| m.reload_conflicts(cx)), "reloads");
    found_changed(cx, &o);
    let lock = rusqlite::Connection::open(o.fx.dir.path().join("data/app.db")).unwrap();
    lock.execute_batch("BEGIN EXCLUSIVE").unwrap();
    m.update(cx, |m, cx| {
        m.undo(cx);
        m.flush_stale(cx);
        assert!(m.target_pending().is_some(), "the table is being read");
    });
    (o, lock)
}

#[gpui_kit::test]
fn a_reload_after_a_column_change_waits_for_an_open_field(cx: &mut TestAppContext) {
    let o = drifted(cx);
    type_in_inspector(cx, &o);
    let m = o.model(cx);
    assert!(m.update(cx, |m, cx| m.reload_conflicts(cx)), "reloads");
    found_changed(cx, &o);
    // With the edit taken back, only the field is over the rows.
    m.update(cx, |m, cx| {
        m.undo(cx);
        assert!(m.edits().is_empty());
        m.flush_stale(cx);
    });
    linger(cx);
    assert_eq!((inspected(cx, &o), columns(cx, &o)), (zz(), Some(3)));
    assert!(!m.read_with(cx, |m, _| m.save_ready()), "saving is off");
    click_id(cx, o.win, "run-all");
    asks(cx, &o, FIELD, &drops("Running"), "run");
    click_id(cx, o.win, "discard-edits");
    wait_real(cx, "the fresh load", |cx| columns(cx, &o) == Some(4));
    assert_eq!((inspected(cx, &o), question(cx, &o)), (None, None));
}

#[gpui_kit::test]
fn a_field_opened_during_the_reload_is_asked_about(cx: &mut TestAppContext) {
    for keep in [true, false] {
        let (o, lock) = reloading(cx);
        // So that the notice below can only come from Keep.
        says_another(cx, &o);
        type_in_inspector(cx, &o);
        drop(lock);
        wait_real(cx, "the question", |cx| question(cx, &o).is_some());
        asks(cx, &o, FIELD, &drops("Showing t"), "landing");
        if !keep {
            click_id(cx, o.win, "discard-edits");
            wait_real(cx, "the fresh load", |cx| columns(cx, &o) == Some(4));
            assert_eq!(inspected(cx, &o), None);
            continue;
        }
        click_id(cx, o.win, "discard-keep");
        linger(cx);
        assert_eq!((inspected(cx, &o), columns(cx, &o)), (zz(), Some(3)));
        assert_eq!(said(cx, &o).as_deref(), Some(COLUMNS_BLOCKED));
        // Corrected, it is staged on rows that take no save.
        correct(cx, &o, "\\x0a");
        stage_all(cx, &o);
        assert_eq!(staged(cx, &o), 1);
        let saves = (o.model(cx)).update(cx, |m, cx| m.save(cx));
        assert!(!saves, "the old columns take no edit");
    }
}

#[gpui_kit::test]
fn an_untouched_field_does_not_hold_the_reload_back(cx: &mut TestAppContext) {
    let (o, lock) = reloading(cx);
    open_cell(cx, &o, None);
    drop(lock);
    wait_real(cx, "the fresh load", |cx| columns(cx, &o) == Some(4));
    assert_eq!((question(cx, &o), notice(cx, &o)), (None, None));
}

// Rows added before it move the row in the database, not in the grid.
#[gpui_kit::test]
fn a_kept_field_is_saved_to_its_own_row(cx: &mut TestAppContext) {
    let o = launched(cx, LINKS, "");
    o.open_relation(cx, "a", RelationKind::Table);
    o.wait_browse(cx, "SELECT *\nFROM main.a\nORDER BY id ASC");
    cx.update_window(o.win, |_, w, _| w.activate_window())
        .unwrap();
    type_in_inspector(cx, &o);
    let m = o.model(cx);
    let b = RelationRef::new("main", "b");
    m.update(cx, |m, cx| m.load_target(b, cx));
    wait_real(cx, "the question", |cx| question(cx, &o).is_some());
    click_id(cx, o.win, "discard-keep");
    exec(&o.fx, "INSERT INTO a VALUES (0, 'w', x'02')");
    correct(cx, &o, "\\x0a");
    stage_all(cx, &o);
    assert!(m.update(cx, |m, cx| m.save(cx)), "saves");
    wait_prompt(cx, &m);
    let run = run_id(cx, &o);
    m.update(cx, |m, cx| m.commit(cx));
    wait_run(cx, &o, run);
    let hex = |id| value_of(&o.fx, "a", "hex(pic)", id);
    assert_eq!((hex(0), hex(1)), ("02".to_owned(), "0A".to_owned()));
}

// The load the commit gave way to is kept out, and the text stays on rows older than the commit.
#[gpui_kit::test]
fn a_table_kept_out_after_a_commit_leaves_the_field(cx: &mut TestAppContext) {
    for landed in [true, false] {
        let o = clicked(cx, "");
        exec(&o.fx, "CREATE TABLE u(id INTEGER PRIMARY KEY)");
        type_in_inspector(cx, &o);
        let run = run_id(cx, &o);
        commit_over_a_load(cx, &o, "u", landed);
        wait_real(cx, "the question", |cx| question(cx, &o).is_some());
        linger(cx);
        let what = format!("landed: {landed}");
        asks(cx, &o, FIELD, &drops("Showing u"), &what);
        click_id(cx, o.win, "discard-keep");
        linger(cx);
        assert_eq!((inspected(cx, &o), run_id(cx, &o)), (zz(), run), "{what}");
        assert_eq!(said(cx, &o).as_deref(), Some(ROWS_BEFORE_COMMIT), "{what}");
        assert_eq!(value_of(&o.fx, "t", "name", 2), "q", "{what}");
        // The commit may have moved the keys, so only rows loaded since take a save.
        correct(cx, &o, "\\x0a");
        stage_all(cx, &o);
        refuses_the_save(cx, &o, &what);
        assert_eq!(value_of(&o.fx, "t", "hex(pic)", 1), "01", "{what}");
        run_discarding(cx, &o);
        save_bytes(cx, &o);
        assert_eq!(value_of(&o.fx, "t", "hex(pic)", 1), "0A", "{what}");
        assert_eq!(value_of(&o.fx, "t", "name", 2), "q", "{what}");
        let m = o.model(cx);
        let name = m.read_with(cx, |m, _| match m.results()[0].store.cell(1, 1) {
            Some(CellRef::Text(name)) => Some(name.to_owned()),
            _ => None,
        });
        assert_eq!(name.as_deref(), Some("q"), "{what}: the run shows both");
    }
}

// With nothing over the rows, a table that does not open leaves the commit's run to go on.
#[gpui_kit::test]
fn a_table_that_does_not_open_after_a_commit_shows_the_committed_value(cx: &mut TestAppContext) {
    let o = clicked(cx, "");
    let run = run_id(cx, &o);
    commit_over_a_load(cx, &o, "gone", false);
    wait_run(cx, &o, run);
    let m = o.model(cx);
    let name = m.read_with(cx, |m, _| match m.results()[0].store.cell(1, 1) {
        Some(CellRef::Text(name)) => Some(name.to_owned()),
        _ => None,
    });
    assert_eq!(name.as_deref(), Some("q"));
}

fn says_another(cx: &mut TestAppContext, o: &Opened) {
    o.model(cx).update(cx, |m, _| {
        let (run_id, note) = (m.run_id(), "another notice".to_owned());
        m.apply(Event::Unasked { run_id, note });
    });
    assert_eq!(said(cx, o).as_deref(), Some("another notice"), "set");
}
fn refuses_the_save(cx: &mut TestAppContext, o: &Opened, what: &str) {
    assert_eq!(staged(cx, o), 1, "{what}");
    let m = o.model(cx);
    // So that the notice below can only come from the save.
    says_another(cx, o);
    assert!(!m.update(cx, |m, cx| m.save(cx)), "{what}: refused");
    cx.run_until_parked();
    assert_eq!(said(cx, o).as_deref(), Some(ROWS_BEFORE_COMMIT), "{what}");
    assert_eq!(staged(cx, o), 1, "{what}: still staged");
}
// Runs the table again, dropping the one staged edit.
fn run_discarding(cx: &mut TestAppContext, o: &Opened) {
    let run = run_id(cx, o);
    click_id(cx, o.win, "run-all");
    let title = "Discard 1 pending change?";
    asks(cx, o, title, "Not saved to the database yet.", "run");
    click_id(cx, o.win, "discard-edits");
    wait_run(cx, o, run);
}
// Saves new bytes in the first row's `pic`, up to the run that follows the commit.
fn save_bytes(cx: &mut TestAppContext, o: &Opened) {
    let (m, run) = (o.model(cx), run_id(cx, o));
    let bytes = EditValue::Bytes(vec![0x0a]);
    let at = GridRow::Loaded(0);
    assert!(
        m.update(cx, |m, cx| m.set_value(at, 2, bytes, cx)),
        "stages"
    );
    assert!(m.update(cx, |m, cx| m.save(cx)), "saves");
    wait_prompt(cx, &m);
    m.update(cx, |m, cx| m.commit(cx));
    wait_run(cx, o, run);
}
// `setup`'s table `t` in a window that takes keys, with a second table to load over it.
fn over_u(cx: &mut TestAppContext, setup: &str, sql: &str) -> Opened {
    let setup = format!("{setup} CREATE TABLE u(id INTEGER PRIMARY KEY);");
    let o = launched(cx, &setup, "");
    o.open_relation(cx, "t", RelationKind::Table);
    o.wait_browse(cx, sql);
    cx.update_window(o.win, |_, w, _| w.activate_window())
        .unwrap();
    type_in_inspector(cx, &o);
    o
}
fn keep_u_out(cx: &mut TestAppContext, o: &Opened) {
    wait_real(cx, "the question", |cx| question(cx, o).is_some());
    linger(cx);
    asks(cx, o, FIELD, &drops("Showing u"), "after the commit");
    click_id(cx, o.win, "discard-keep");
    linger(cx);
    assert_eq!(inspected(cx, o), zz(), "Keep");
}

// The second row takes over the first one's key, and their values are alike, so nothing in the
// database would refuse the first row's text on it.
#[gpui_kit::test]
fn text_kept_over_moved_keys_is_not_saved_to_another_row(cx: &mut TestAppContext) {
    const SETUP: &str = "CREATE TABLE t(id INTEGER PRIMARY KEY, name TEXT, pic BLOB); \
                         INSERT INTO t VALUES (1, 'first', x'01'), (2, 'second', x'01');";
    let o = over_u(cx, SETUP, T_SQL);
    let m = o.model(cx);
    m.update(cx, |m, cx| {
        assert!(m.stage_cell(0, 0, "3", cx) && m.stage_cell(1, 0, "1", cx));
    });
    commit_staged_over(cx, &o, "u", true);
    keep_u_out(cx, &o);
    let name = |id| value_of(&o.fx, "t", "name", id);
    assert_eq!((name(1), name(3)), ("second".into(), "first".into()));
    correct(cx, &o, "\\x0a");
    stage_all(cx, &o);
    refuses_the_save(cx, &o, "moved");
    let pic = |id| value_of(&o.fx, "t", "hex(pic)", id);
    assert_eq!((pic(1), pic(3)), ("01".to_owned(), "01".to_owned()));
    run_discarding(cx, &o);
    save_bytes(cx, &o);
    assert_eq!((pic(1), pic(3)), ("0A".to_owned(), "01".to_owned()));
}

// SQLite gives a row added after the last one is deleted the same rowid.
#[gpui_kit::test]
fn a_rowid_used_again_by_the_commit_takes_no_save(cx: &mut TestAppContext) {
    const SETUP: &str = "CREATE TABLE t(name TEXT, pic BLOB); \
        INSERT INTO t VALUES ('first', x'01'), ('last', x'01'); \
        CREATE TRIGGER again AFTER DELETE ON t BEGIN \
        INSERT INTO t VALUES ('new', x'01'); END;";
    let o = over_u(
        cx,
        SETUP,
        "SELECT rowid, *\nFROM main.t\nORDER BY rowid ASC",
    );
    let m = o.model(cx);
    assert!(m.update(cx, |m, cx| m.delete_at(GridRow::Loaded(1), cx)));
    commit_staged_over(cx, &o, "u", true);
    keep_u_out(cx, &o);
    let new = "SELECT count(*) FROM t WHERE rowid = 2 AND name = 'new' AND pic = x'01'";
    assert_eq!(o.fx.count(new), 1, "the rowid of the deleted row");
    let (last, bytes) = (GridRow::Loaded(1), EditValue::Bytes(vec![0x0a]));
    assert!(m.update(cx, |m, cx| m.set_value(last, 2, bytes, cx)));
    refuses_the_save(cx, &o, "rowid");
    assert_eq!(o.fx.count(new), 1, "untouched");
}

// With no table to describe its SQL runs as it stands, unless that would drop what was typed.
#[gpui_kit::test]
fn an_untouched_cell_lets_the_sql_of_a_table_run(cx: &mut TestAppContext) {
    for text in [None, Some("typed")] {
        let o = stuck_cell(cx, text);
        let sql = "SELECT *\nFROM main.t";
        act(cx, &o, |s, w, cx| {
            let tab = s.tab().unwrap().clone();
            tab.update(cx, |t, cx| t.set_sql(sql, w, cx));
        });
        exec(&o.fx, "DROP TABLE t");
        let run = run_id(cx, &o);
        o.open_relation(cx, "t", RelationKind::Table);
        wait_real(cx, "the answer", |cx| {
            (o.model(cx)).read_with(cx, |m, _| m.target_pending().is_none() && !m.running())
        });
        linger(cx);
        let left = (cell_text(cx, &o), question(cx, &o), run_id(cx, &o));
        let kept = text.map(str::to_owned);
        let ran = u64::from(text.is_none());
        assert_eq!(left, (kept, None, run + ran), "{text:?}");
        let ends = (o.model(cx)).read_with(cx, |m, _| m.results()[0].sql.clone());
        let says = said(cx, &o).unwrap_or_default();
        assert_eq!(ends == sql, text.is_none(), "{text:?}: {ends}");
        assert_eq!(says.contains("did not open"), text.is_some(), "{says}");
    }
}

// The sort drops the table on its way and runs in its place, so the commit's run is not owed too.
#[gpui_kit::test]
fn a_sort_in_place_of_a_load_after_a_commit_runs_once(cx: &mut TestAppContext) {
    let o = clicked(cx, "");
    exec(&o.fx, "CREATE TABLE u(id INTEGER PRIMARY KEY)");
    let run = run_id(cx, &o);
    commit_over_a_load(cx, &o, "u", false);
    let m = o.model(cx);
    m.update(cx, |m, cx| {
        assert!(m.target_pending().is_some(), "u is still on its way");
        assert!(m.set_sort(Some(Sort::new("name", false)), cx), "sorts");
    });
    o.wait_browse(cx, "SELECT *\nFROM main.t\nORDER BY name ASC, id ASC");
    linger(cx);
    assert_eq!(run_id(cx, &o), run + 1, "one run");
    assert!(m.read_with(cx, |m, _| m.save_ready()), "its rows are new");
}

#[gpui_kit::test]
fn a_filter_given_up_after_a_commit_leaves_saving_off(cx: &mut TestAppContext) {
    let o = clicked(cx, "");
    exec(&o.fx, "CREATE TABLE u(id INTEGER PRIMARY KEY)");
    let run = run_id(cx, &o);
    commit_over_a_load(cx, &o, "u", false);
    let m = o.model(cx);
    m.update(cx, |m, cx| {
        assert!(m.target_pending().is_some(), "u is still on its way");
        assert!(m.apply_filter("id = ?", cx), "filters");
    });
    wait_real(cx, "the prompt for values", |cx| {
        m.read_with(cx, |m, _| m.params_ask().is_some())
    });
    m.update(cx, |m, cx| m.answer_params(None, cx));
    linger(cx);
    assert_eq!(run_id(cx, &o), run, "the old rows");
    assert!(m.update(cx, |m, cx| m.stage_cell(0, 1, "z", cx)), "stages");
    refuses_the_save(cx, &o, "given up");
}
