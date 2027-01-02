//! An open cell editor or record field and a filter over the loaded rows. A filter needs a result
//! that is no browsed table and an editor needs one that is, so they meet only where the SQL is
//! edited under an open editor. The filter waits then until Enter asks, and no text lands on
//! another row.
use crate::open_editors::{
    T_SQL, clicked, field, inspected, inspector_form, staged, type_in_field, type_in_inspector,
};
use crate::support::filter::{FIELD, pane, selection, typed};
use crate::support::loaded_filter::{narrow, rest, shown};
use crate::support::{Opened, click_id, exec, label_of, launched, opened, present, wait_real};
use dbento_app::results_pane::{ResultView, ResultsPane};
use dbento_app::tab_model::Fence;
use dbento_core::{EditValue, RelationKind, RelationRef};
use gpui_kit::component::table::TableSelection;
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{AppContext as _, Context, Focusable as _, TestAppContext, Window, px};

fn on_pane<R>(
    cx: &mut TestAppContext,
    o: &Opened,
    f: impl FnOnce(&mut ResultsPane, &mut Window, &mut Context<ResultsPane>) -> R,
) -> R {
    let pane = pane(cx, o);
    let done = cx
        .update_window(o.win, |_, w, cx| pane.update(cx, |p, cx| f(p, w, cx)))
        .unwrap();
    cx.run_until_parked();
    done
}
/// Opens the cell editor on table row `row`, column `name`, and types over it.
fn type_in_cell(cx: &mut TestAppContext, o: &Opened, row: usize) {
    let opens = on_pane(cx, o, |p, w, cx| p.begin_edit(row, 2, w, cx));
    assert!(opens, "the cell editor opens");
    cx.simulate_input(o.win, "typed");
    let at = Some((row as u64, 1));
    assert_eq!(editing(cx, o), at, "on the row asked for");
}
fn editing(cx: &mut TestAppContext, o: &Opened) -> Option<(u64, usize)> {
    pane(cx, o).read_with(cx, |p, _| p.editing())
}
/// Ends the browse as an edit of its SQL does. The rows stay, with fields that filter them.
fn edit_sql(cx: &mut TestAppContext, o: &Opened) {
    let m = o.model(cx);
    let ended = m.update(cx, |m, cx| m.request_clear_browse(cx));
    assert!(ended, "nothing staged stands in the way");
    cx.run_until_parked();
    let (browses, takes) = m.read_with(cx, |m, _| (m.browse_result(), m.can_filter_columns(0)));
    assert_eq!((browses, takes), (false, true), "its loaded rows filter");
}
/// Clears the filter and browses the table again, which runs it anew: its rows take edits.
fn browse_again(cx: &mut TestAppContext, o: &Opened) {
    let m = o.model(cx);
    m.update(cx, |m, cx| {
        m.clear_loaded_filters(0, cx);
        m.load_target(RelationRef::new("main", "t"), cx);
    });
    wait_real(cx, "the browse", |cx| {
        m.read_with(cx, |m, _| m.browse_result() && !m.running())
    });
    cx.run_until_parked();
}
/// The first column of the row the inspector shows.
fn inspected_id(cx: &mut TestAppContext, o: &Opened) -> Option<String> {
    label_of(cx, o.win, ("inspector-value", 0usize))
}

/// What is open over the rows, each on row 1 with text that differs.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Open {
    Cell,
    /// Text that is no value of its column.
    Inspector,
    /// Text that is one, which only the edited SQL keeps from being staged; the record's too.
    InspectorValid,
    Record,
}
const OPEN: [Open; 4] = [
    Open::Cell,
    Open::Inspector,
    Open::InspectorValid,
    Open::Record,
];

fn open(cx: &mut TestAppContext, o: &Opened, what: Open) {
    match what {
        Open::Cell => type_in_cell(cx, o, 0),
        Open::Inspector => type_in_inspector(cx, o),
        Open::InspectorValid => {
            type_in_inspector(cx, o);
            let form = inspector_form(cx, o);
            let editor = form.read_with(cx, |f, _| f.editor().clone());
            cx.update_window(o.win, |_, w, cx| {
                editor.update(cx, |e, cx| e.set_value("\\x0a", w, cx))
            })
            .unwrap();
            cx.run_until_parked();
        }
        Open::Record => type_in_field(cx, o, 1, "typed"),
    }
}
/// A table whose SQL was edited while `what` was open, so its text can be staged no more.
fn left_open(cx: &mut TestAppContext, what: Open) -> Opened {
    let o = clicked(cx, "");
    open(cx, &o, what);
    edit_sql(cx, &o);
    assert!(text(cx, &o, what).is_some(), "{what:?} is still open");
    o
}
/// The column and text of `what`; None once it closed.
fn text(cx: &mut TestAppContext, o: &Opened, what: Open) -> Option<(usize, String)> {
    match what {
        Open::Cell => pane(cx, o).read_with(cx, |p, cx| {
            let (_, col) = p.editing()?;
            Some((col, p.cell_editor().read(cx).value().to_string()))
        }),
        Open::Inspector | Open::InspectorValid => inspected(cx, o),
        Open::Record => field(cx, o),
    }
}
/// Types a letter in the field of `name`; the table's row 2 alone has an `a` there.
fn type_letter(cx: &mut TestAppContext, o: &Opened) {
    on_pane(cx, o, |p, w, cx| {
        p.set_view(ResultView::Grid, w, cx);
        p.open_column_filter(1, w, cx);
    });
    cx.simulate_input(o.win, "a");
    cx.run_until_parked();
}
/// Presses Enter and lets it go.
fn enter(cx: &mut TestAppContext, o: &Opened) {
    cx.update_window(o.win, |_, w, cx| w.press("enter", cx))
        .unwrap();
    cx.run_until_parked();
}
fn question(cx: &mut TestAppContext, o: &Opened) -> Option<String> {
    label_of(cx, o.win, "confirm-detail")
}
fn waits(cx: &mut TestAppContext, o: &Opened) -> Option<String> {
    label_of(cx, o.win, "column-filter-waits")
}
fn column(what: Open) -> &'static str {
    match what {
        Open::Cell | Open::Record => "name",
        Open::Inspector | Open::InspectorValid => "pic",
    }
}
fn drops(what: Open) -> String {
    let column = column(what);
    format!("Filtering drops text in the open field \"{column}\" that cannot be staged.")
}
fn waits_for(what: Open) -> String {
    let column = column(what);
    format!("Press Enter in the filter to drop the text in \"{column}\".")
}

#[gpui_kit::test]
fn a_filter_waits_for_open_text_until_enter_asks(cx: &mut TestAppContext) {
    for what in OPEN {
        let o = left_open(cx, what);
        let before = text(cx, &o, what);
        type_letter(cx, &o);
        // The second letter follows at once, as in fast typing.
        cx.simulate_input(o.win, "b");
        rest(cx);
        assert_eq!(question(cx, &o), None, "{what:?}: typing asks nothing");
        assert_eq!(typed(cx, &o), "ab", "{what:?}: every letter stands");
        assert_eq!(waits(cx, &o), Some(waits_for(what)), "{what:?}");
        assert_eq!((shown(cx, &o), staged(cx, &o)), (2, 0), "{what:?}");
        assert_eq!(text(cx, &o, what), before, "{what:?}: the text too");
        enter(cx, &o);
        assert_eq!(question(cx, &o), Some(drops(what)), "{what:?}");
        click_id(cx, o.win, "discard-keep");
        rest(cx);
        assert_eq!(question(cx, &o), None, "{what:?}");
        assert_eq!(typed(cx, &o), "ab", "{what:?}: Keep keeps both");
        assert_eq!(text(cx, &o, what), before, "{what:?}: Keep keeps both");
        assert_eq!((shown(cx, &o), staged(cx, &o)), (2, 0), "{what:?}");
        assert_eq!(label_of(cx, o.win, "notice"), None, "{what:?}");
        // The filter field has the keys again.
        cx.simulate_input(o.win, "c");
        cx.run_until_parked();
        assert_eq!(typed(cx, &o), "abc", "{what:?}");
        assert_eq!(waits(cx, &o), Some(waits_for(what)), "{what:?}: still");
    }
}

#[gpui_kit::test]
fn discard_filters_and_later_letters_ask_nothing(cx: &mut TestAppContext) {
    for what in OPEN {
        let o = left_open(cx, what);
        type_letter(cx, &o);
        // Enter need not wait for the typing to rest.
        enter(cx, &o);
        click_id(cx, o.win, "discard-edits");
        cx.run_until_parked();
        assert_eq!(text(cx, &o, what), None, "{what:?}");
        assert_eq!((typed(cx, &o), waits(cx, &o)), ("a".into(), None));
        assert_eq!(shown(cx, &o), 1, "{what:?}: it filters");
        assert_eq!(label_of(cx, o.win, "notice"), None, "{what:?}: agreed to");
        cx.simulate_input(o.win, "a");
        rest(cx);
        assert_eq!(typed(cx, &o), "aa", "{what:?}: the field has the keys");
        assert_eq!((question(cx, &o), shown(cx, &o)), (None, 0), "{what:?}");
        browse_again(cx, &o);
        cx.simulate_keystrokes(o.win, "enter");
        assert_eq!((staged(cx, &o), text(cx, &o, what)), (0, None), "{what:?}");
    }
}

/// A filter with a mistake would drop the text for nothing.
#[gpui_kit::test]
fn enter_on_a_mistake_drops_no_text(cx: &mut TestAppContext) {
    let o = left_open(cx, Open::Inspector);
    on_pane(cx, &o, |p, w, cx| p.open_column_filter(0, w, cx));
    cx.simulate_input(o.win, ">");
    cx.run_until_parked();
    assert_eq!(waits(cx, &o), None, "Enter would not filter");
    enter(cx, &o);
    assert!(present(cx, o.win, "column-filter-error"), "it says why");
    assert_eq!(question(cx, &o), None);
    assert_eq!(inspected(cx, &o), Some((2, "zz".into())));
}

/// A sound filter waits in one field, so Enter in the one with a mistake asks for it all the same,
/// as the strip says.
#[gpui_kit::test]
fn enter_on_a_mistake_asks_for_the_filter_that_waits_beside_it(cx: &mut TestAppContext) {
    let o = left_open(cx, Open::Inspector);
    type_letter(cx, &o);
    on_pane(cx, &o, |p, w, cx| p.open_column_filter(0, w, cx));
    cx.simulate_input(o.win, ">");
    cx.run_until_parked();
    assert_eq!(waits(cx, &o), Some(waits_for(Open::Inspector)));
    enter(cx, &o);
    assert_eq!(question(cx, &o), Some(drops(Open::Inspector)));
    click_id(cx, o.win, "discard-edits");
    rest(cx);
    assert_eq!((shown(cx, &o), inspected(cx, &o)), (1, None));
    enter(cx, &o);
    assert!(
        present(cx, o.win, "column-filter-error"),
        "then the mistake"
    );
}

/// Leaving the field asks nothing, and Enter in any field asks for what waits in another.
#[gpui_kit::test]
fn a_waiting_filter_is_left_and_asked_for_from_another_field(cx: &mut TestAppContext) {
    let o = left_open(cx, Open::Inspector);
    type_letter(cx, &o);
    on_pane(cx, &o, |p, w, cx| p.open_column_filter(0, w, cx));
    rest(cx);
    assert_eq!((question(cx, &o), shown(cx, &o)), (None, 2));
    assert_eq!(waits(cx, &o), Some(waits_for(Open::Inspector)));
    enter(cx, &o);
    assert_eq!(question(cx, &o), Some(drops(Open::Inspector)));
    click_id(cx, o.win, "discard-edits");
    rest(cx);
    assert_eq!((shown(cx, &o), inspected(cx, &o)), (1, None));
}

/// With the text gone Enter filters unasked, so nothing says that it would drop any.
#[gpui_kit::test]
fn the_strip_goes_with_the_text(cx: &mut TestAppContext) {
    for what in OPEN {
        let o = left_open(cx, what);
        type_letter(cx, &o);
        assert_eq!(waits(cx, &o), Some(waits_for(what)), "{what:?}");
        on_pane(cx, &o, |p, w, cx| p.discard_editors(w, cx));
        assert_eq!(waits(cx, &o), None, "{what:?}");
        on_pane(cx, &o, |p, w, cx| p.open_column_filter(1, w, cx));
        assert_eq!(typed(cx, &o), "a", "{what:?}: the filter is still typed");
        enter(cx, &o);
        assert_eq!((question(cx, &o), shown(cx, &o)), (None, 1), "{what:?}");
    }
}

#[gpui_kit::test]
fn the_strip_takes_two_lines_at_most_in_a_narrow_window(cx: &mut TestAppContext) {
    let o = left_open(cx, Open::Cell);
    type_letter(cx, &o);
    two_lines_at_480(cx, &o);
}

#[gpui_kit::test]
fn the_strip_and_the_question_cut_a_long_name(cx: &mut TestAppContext) {
    let name = "customer_".repeat(7)[..60].to_owned();
    let table = format!(
        "CREATE TABLE t(id INTEGER PRIMARY KEY, {name} TEXT); INSERT INTO t VALUES (1, 'b'), (2, 'a');"
    );
    let o = launched(cx, &table, "");
    o.open_relation(cx, "t", RelationKind::Table);
    o.wait_browse(cx, T_SQL);
    cx.update_window(o.win, |_, w, _| w.activate_window())
        .unwrap();
    type_in_cell(cx, &o, 0);
    edit_sql(cx, &o);
    type_letter(cx, &o);
    let cut = |chars: usize| format!("{}\u{2026}", &name[..chars]);
    let says = format!(
        "Press Enter in the filter to drop the text in \"{}\".",
        cut(16)
    );
    assert_eq!(waits(cx, &o), Some(says));
    two_lines_at_480(cx, &o);
    enter(cx, &o);
    let says = format!(
        "Filtering drops text in the open field \"{}\" that cannot be staged.",
        cut(40)
    );
    assert_eq!(question(cx, &o), Some(says));
}

fn two_lines_at_480(cx: &mut TestAppContext, o: &Opened) {
    let size = |cx: &mut TestAppContext, width: f32| {
        crate::support::resize(cx, o, width);
        let at = cx
            .update_window(o.win, |_, w, cx| {
                w.render_frame(cx);
                w.try_find("column-filter-waits").map(|e| e.bounds())
            })
            .unwrap()
            .expect("the strip");
        assert!(at.right() <= px(width), "{at:?} is cut at {width}");
        at.size
    };
    // The panes beside the grid leave it about 230 px at 480.
    let (narrow, wide) = (size(cx, 480.), size(cx, 1_280.));
    assert!(
        narrow.height <= wide.height + px(4.),
        "{narrow:?}, {wide:?}"
    );
}

/// The filter needs no session, so a changed connection does not refuse the answer.
#[gpui_kit::test]
fn discard_filters_while_the_connection_is_fenced(cx: &mut TestAppContext) {
    let o = left_open(cx, Open::Cell);
    let m = o.model(cx);
    m.update(cx, |m, cx| m.set_fence(Some(Fence::Gone), cx));
    type_letter(cx, &o);
    enter(cx, &o);
    assert_eq!(question(cx, &o), Some(drops(Open::Cell)));
    click_id(cx, o.win, "discard-edits");
    rest(cx);
    assert_eq!((shown(cx, &o), text(cx, &o, Open::Cell)), (1, None));
    assert_eq!(question(cx, &o), None);
}

#[gpui_kit::test]
fn a_cell_or_field_left_as_it_was_asks_nothing(cx: &mut TestAppContext) {
    for cell in [false, true] {
        let o = clicked(cx, "");
        if cell {
            assert!(on_pane(cx, &o, |p, w, cx| p.begin_edit(0, 2, w, cx)));
        } else {
            click_id(cx, o.win, "row-view-expand");
            click_id(cx, o.win, ("record-value", 1usize));
        }
        edit_sql(cx, &o);
        type_letter(cx, &o);
        assert_eq!(question(cx, &o), None, "cell {cell}");
        rest(cx);
        assert_eq!((shown(cx, &o), typed(cx, &o)), (1, "a".into()), "{cell}");
        assert_eq!((editing(cx, &o), field(cx, &o)), (None, None), "{cell}");
        assert_eq!(label_of(cx, o.win, "notice"), None, "cell {cell}");
    }
}

/// A table asked for by the very SQL that ran holds back a typed filter while its rows take edits
/// already. The text then waits on: no filter starts by itself under an open editor.
#[gpui_kit::test]
fn a_held_text_waits_for_an_editor_opened_meanwhile(cx: &mut TestAppContext) {
    let o = clicked(cx, "");
    let m = o.model(cx);
    let table = m.read_with(cx, |m, _| m.browse().cloned().unwrap());
    edit_sql(cx, &o);
    on_pane(cx, &o, |p, w, cx| {
        m.update(cx, |m, cx| {
            assert!(m.type_loaded(0, 1, "a", cx));
            m.set_browse(table, cx);
            m.apply_loaded(0, cx);
        });
        assert!(p.begin_edit(0, 2, w, cx), "the rows take edits");
        let editor = p.cell_editor().clone();
        editor.update(cx, |e, cx| e.set_value("typed", w, cx));
        m.update(cx, |m, cx| m.clear_browse(cx));
    });
    rest(cx);
    // The table's own run had been asked for before its SQL was edited.
    assert!(question(cx, &o).unwrap().starts_with("Running"));
    click_id(cx, o.win, "discard-keep");
    let kept = Some((1, "typed".to_owned()));
    assert_eq!((shown(cx, &o), text(cx, &o, Open::Cell)), (2, kept));
    assert!(m.read_with(cx, |m, _| m.field_pending(0, 1)), "not applied");
    on_pane(cx, &o, |p, w, cx| p.open_column_filter(1, w, cx));
    assert_eq!((typed(cx, &o), question(cx, &o)), ("a".into(), None));
    cx.simulate_keystrokes(o.win, "enter");
    cx.run_until_parked();
    assert_eq!(question(cx, &o), Some(drops(Open::Cell)), "Enter asks");
    click_id(cx, o.win, "discard-keep");
    assert_eq!(typed(cx, &o), "a", "it stays typed");
    cx.simulate_keystrokes(o.win, "escape");
    rest(cx);
    assert_eq!((typed(cx, &o), question(cx, &o)), (String::new(), None));
    assert!(editing(cx, &o).is_some(), "taking it back moves no row");
    type_letter(cx, &o);
    enter(cx, &o);
    click_id(cx, o.win, "discard-edits");
    rest(cx);
    assert_eq!((shown(cx, &o), text(cx, &o, Open::Cell)), (1, None));
    assert!(!m.read_with(cx, |m, _| m.field_pending(0, 1)));
}

/// A text typed in the browsed table's own field, never entered, goes with the browse.
#[gpui_kit::test]
fn a_text_never_entered_does_not_filter_by_itself(cx: &mut TestAppContext) {
    for what in OPEN {
        for loads in [false, true] {
            let at = format!("{what:?}, a table on its way: {loads}");
            let o = clicked(cx, "");
            let m = o.model(cx);
            m.update(cx, |m, cx| m.set_column_draft("name", "a", cx));
            open(cx, &o, what);
            let before = text(cx, &o, what);
            if loads {
                m.update(cx, |m, cx| m.load_target(RelationRef::new("main", "t"), cx));
            }
            m.update(cx, |m, cx| {
                m.request_clear_browse(cx);
                m.cancel();
                m.flush_browse(cx);
            });
            rest(cx);
            assert_eq!((shown(cx, &o), staged(cx, &o)), (2, 0), "{at}");
            assert_eq!(text(cx, &o, what), before, "{at}");
            assert_eq!(question(cx, &o), None, "{at}");
            type_letter(cx, &o);
            assert_eq!(waits(cx, &o), Some(waits_for(what)), "{at}");
            enter(cx, &o);
            assert_eq!(question(cx, &o), Some(drops(what)), "{at}");
        }
    }
}

/// Should a filter land under an editor all the same, the text goes with its rows and says so. No
/// way in the app leads there, so the model is told that nothing is open.
#[gpui_kit::test]
fn a_filter_that_lands_unasked_drops_the_text_with_a_notice(cx: &mut TestAppContext) {
    for what in [Open::Cell, Open::Inspector, Open::InspectorValid] {
        let o = left_open(cx, what);
        let view = match what {
            Open::Cell => pane(cx, &o).entity_id(),
            Open::Inspector | Open::InspectorValid | Open::Record => {
                inspector_form(cx, &o).entity_id()
            }
        };
        let m = o.model(cx);
        m.update(cx, |m, _| m.note_editor(view, false));
        narrow(cx, &m, 0, 1, "=a");
        assert_eq!((shown(cx, &o), text(cx, &o, what)), (1, None), "{what:?}");
        let says = label_of(cx, o.win, "notice").expect("a notice");
        assert!(says.ends_with("its rows changed."), "{what:?}: {says}");
        browse_again(cx, &o);
        cx.simulate_keystrokes(o.win, "enter");
        assert_eq!((staged(cx, &o), text(cx, &o, what)), (0, None), "{what:?}");
    }
}

/// The ways to change a field other than typing wait as well.
#[gpui_kit::test]
fn a_paste_waits_as_a_letter_does(cx: &mut TestAppContext) {
    let o = left_open(cx, Open::Cell);
    cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string("a".into()));
    on_pane(cx, &o, |p, w, cx| p.open_column_filter(1, w, cx));
    cx.simulate_keystrokes(o.win, "secondary-v");
    cx.run_until_parked();
    assert_eq!((question(cx, &o), typed(cx, &o)), (None, "a".into()));
    assert_eq!(waits(cx, &o), Some(waits_for(Open::Cell)));
    // Undo in the field takes the pasted text back and filters no more than the paste did.
    cx.simulate_keystrokes(o.win, "secondary-z");
    rest(cx);
    assert_eq!((typed(cx, &o), waits(cx, &o)), (String::new(), None));
    assert_eq!(shown(cx, &o), 2);
    assert!(editing(cx, &o).is_some(), "the text stays");
}

/// The editor out of view is drawn in the header, where the filter row draws its own field.
#[gpui_kit::test]
fn a_filter_asks_about_an_editor_out_of_view(cx: &mut TestAppContext) {
    let o = clicked(cx, "");
    exec(
        &o.fx,
        "WITH RECURSIVE r(x) AS (SELECT 3 UNION ALL SELECT x + 1 FROM r WHERE x < 300) \
         INSERT INTO t(id, name) SELECT x, 'a' FROM r;",
    );
    // The reload shows the new rows.
    let m = o.model(cx);
    m.update(cx, |m, cx| m.run(T_SQL.into(), cx));
    wait_real(cx, "the rows", |cx| {
        m.read_with(cx, |m, _| {
            m.browse_result() && !m.running() && m.results()[0].store.rows() == 300
        })
    });
    cx.run_until_parked();
    type_in_cell(cx, &o, 0);
    let table = pane(cx, &o).read_with(cx, |p, _| p.table().clone());
    table.update(cx, |t, cx| t.scroll_to_row(250, cx));
    crate::support::resize(cx, &o, 1_280.);
    assert!(present(cx, o.win, "cell-editor-away"), "out of view");
    edit_sql(cx, &o);
    assert!(present(cx, o.win, "cell-editor-away"), "the rows stand");
    // Both inputs live in the header now; the keys are the filter field's.
    type_letter(cx, &o);
    enter(cx, &o);
    assert_eq!(question(cx, &o), Some(drops(Open::Cell)));
    click_id(cx, o.win, "discard-keep");
    assert!(present(cx, o.win, "cell-editor-away"), "it stays open");
    assert_eq!(text(cx, &o, Open::Cell), Some((1, "typed".into())));
    enter(cx, &o);
    click_id(cx, o.win, "discard-edits");
    rest(cx);
    assert_eq!((shown(cx, &o), editing(cx, &o)), (299, None));
    assert!(!present(cx, o.win, "cell-editor-away"));
    let focused = cx
        .update_window(o.win, |_, w, cx| {
            let input = pane_input(&o, cx);
            input.read(cx).focus_handle(cx).is_focused(w)
        })
        .unwrap();
    assert!(focused, "the filter field keeps the keys");
    assert_eq!(staged(cx, &o), 0);
}
fn pane_input(
    o: &Opened,
    cx: &gpui_kit::App,
) -> gpui_kit::Entity<gpui_kit::component::input::InputState> {
    let tab = o.shell.read(cx).tab().unwrap().read(cx);
    tab.results_pane().read(cx).column_filter_input().clone()
}

/// "zz" is no text for `pic`, so it holds the inspector on its row while the grid moves on.
#[gpui_kit::test]
fn a_filter_asks_about_an_inspector_held_on_another_row(cx: &mut TestAppContext) {
    let o = clicked(cx, "");
    type_in_inspector(cx, &o);
    click_id(cx, o.win, "cell-1-0");
    edit_sql(cx, &o);
    type_letter(cx, &o);
    enter(cx, &o);
    assert_eq!(question(cx, &o), Some(drops(Open::Inspector)));
    click_id(cx, o.win, "discard-keep");
    assert_eq!(inspected(cx, &o), Some((2, "zz".into())));
    assert_eq!(inspected_id(cx, &o).as_deref(), Some("1"), "its own row");
    assert!(present(cx, o.win, "inspector-held"));
    enter(cx, &o);
    click_id(cx, o.win, "discard-edits");
    rest(cx);
    assert_eq!((shown(cx, &o), inspected(cx, &o)), (1, None));
    assert!(!present(cx, o.win, "inspector-held"));
}

/// The inspector shows another tab meanwhile and takes its form up again.
#[gpui_kit::test]
fn a_form_kept_while_another_tab_was_shown_is_asked_about(cx: &mut TestAppContext) {
    let o = left_open(cx, Open::Inspector);
    let m = o.model(cx);
    let shell = o.shell.clone();
    cx.update_window(o.win, |_, w, cx| shell.update(cx, |s, cx| s.new_tab(w, cx)))
        .unwrap();
    cx.run_until_parked();
    assert_ne!(o.model(cx).entity_id(), m.entity_id(), "another tab");
    cx.update_window(o.win, |_, w, cx| {
        shell.update(cx, |s, cx| s.activate(0, w, cx))
    })
    .unwrap();
    cx.run_until_parked();
    assert_eq!(inspected(cx, &o), Some((2, "zz".into())), "back");
    type_letter(cx, &o);
    enter(cx, &o);
    assert_eq!(question(cx, &o), Some(drops(Open::Inspector)));
    click_id(cx, o.win, "discard-edits");
    rest(cx);
    // The filter left no row selected; the next one picked is the one that moved in.
    assert!(present(cx, o.win, "inspector-empty"));
    click_id(cx, o.win, "cell-0-0");
    assert_eq!(inspected_id(cx, &o).as_deref(), Some("2"));
    assert_eq!((staged(cx, &o), inspected(cx, &o)), (0, None));
}

/// The table's own SQL is asked for over the rows it already gave, so they are its rows again and
/// take edits. Only the filter over them stands in the way, since it moves them.
#[gpui_kit::test]
fn a_filtered_result_opens_no_editor(cx: &mut TestAppContext) {
    for filtered in [false, true] {
        let o = clicked(cx, "");
        let m = o.model(cx);
        let table = m.read_with(cx, |m, _| m.browse().cloned().unwrap());
        edit_sql(cx, &o);
        if filtered {
            narrow(cx, &m, 0, 1, "=a");
        }
        let opens = on_pane(cx, &o, |p, w, cx| {
            m.update(cx, |m, cx| m.set_browse(table, cx));
            let cell = p.begin_edit(0, 2, w, cx);
            p.finish_edit(false, false, w, cx);
            let form = p.record_form().clone();
            (cell, form.update(cx, |f, cx| f.begin_edit(1, w, cx)))
        });
        assert_eq!(opens, (!filtered, !filtered), "filtered: {filtered}");
    }
}

/// A run of more than one result is no browse, so none of them takes edits, filtered or not.
#[gpui_kit::test]
fn no_result_of_a_script_opens_an_editor(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    o.run(cx, "SELECT 1 AS a; SELECT 1 AS a UNION SELECT 2;");
    o.idle(cx);
    let m = o.model(cx);
    assert_eq!(m.read_with(cx, |m, _| m.results().len()), 2);
    for filtered in [false, true] {
        if filtered {
            narrow(cx, &m, 1, 0, "=2");
            let rows = m.read_with(cx, |m, _| {
                [0, 1].map(|ix: usize| m.results()[ix].store.shown())
            });
            assert_eq!(rows, [1, 1], "the first result keeps its rows");
        }
        for stmt in [0, 1] {
            let form = pane(cx, &o).read_with(cx, |p, _| p.record_form().clone());
            let opens = cx.update_window(o.win, |_, w, cx| {
                form.update(cx, |f, cx| {
                    f.show(stmt, 0, w, cx);
                    f.begin_edit(0, w, cx)
                })
            });
            assert!(!opens.unwrap(), "result {stmt}, filtered: {filtered}");
        }
        assert!(!on_pane(cx, &o, |p, w, cx| p.begin_edit(0, 1, w, cx)));
    }
}

/// Down in a browsed table's field marks a cell, which closes an editor open on another one.
#[gpui_kit::test]
fn down_from_a_field_stages_the_open_editor_on_its_own_row(cx: &mut TestAppContext) {
    let o = clicked(cx, "");
    type_in_cell(cx, &o, 1);
    click_id(cx, o.win, (FIELD, 0usize));
    cx.simulate_keystrokes(o.win, "down");
    cx.run_until_parked();
    assert_eq!(selection(cx, &o), TableSelection::Cell(0, 1));
    assert_eq!(editing(cx, &o), None);
    let cells = o
        .model(cx)
        .read_with(cx, |m, _| [0, 1].map(|row| m.edits().cell(row, 1).cloned()));
    assert_eq!(cells, [None, Some(EditValue::Text("typed".into()))]);
}
