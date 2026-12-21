//! A grid save sends the loaded values it staged against, so a row changed elsewhere since
//! it loaded is refused instead of overwritten.
use crate::support::{
    exec, fixture, ready, value_of, wait_idle, wait_prompt, wait_real, wait_unlocked,
};
use dbento_app::staged::GridRow;
use dbento_app::tab_model::{SaveState, TabModel};
use dbento_core::{Change, EditValue, RowKey, SortValue};
use gpui_kit::TestAppContext;

const T: &str = "CREATE TABLE t(id INTEGER PRIMARY KEY, name TEXT, note TEXT, \
                 twice TEXT GENERATED ALWAYS AS (name || name) VIRTUAL); \
                 INSERT INTO t(id, name, note) VALUES (1, 'b', NULL), (2, 'a', 'y');";

// `name` is untyped here: it keeps 5 a number and '5' text.
const U: &str = "CREATE TABLE t(id INTEGER PRIMARY KEY, name, w TEXT); \
                 INSERT INTO t VALUES (1, 5, 'a'), (2, '5', 'b');";

fn text(s: &str) -> EditValue {
    EditValue::Text(s.into())
}
fn was(s: &str) -> SortValue {
    SortValue::Text(s.into())
}
fn num(s: &str) -> SortValue {
    SortValue::Number(s.into())
}
// An INTEGER PRIMARY KEY loads as a number, so the staged key keeps that class.
fn key(id: &str) -> RowKey {
    RowKey::typed(vec![("id".into(), SortValue::Number(id.into()))])
}

#[gpui_kit::test]
fn a_staged_cell_expects_its_loaded_value(cx: &mut TestAppContext) {
    let fx = fixture(T, "");
    let m = ready(cx, &fx, "t");
    assert!(m.update(cx, |m, cx| m.stage_cell(0, 1, "mine", cx)));
    assert!(m.update(cx, |m, cx| m.stage_cell(0, 2, "n", cx)));
    assert_eq!(
        m.read_with(cx, |m, _| m.edits().changes().0),
        vec![Change::Update {
            key: key("1"),
            set: vec![("name".into(), text("mine")), ("note".into(), text("n"))],
            expected: vec![("name".into(), was("b")), ("note".into(), SortValue::Null)],
        }]
    );
}

#[gpui_kit::test]
fn a_deleted_row_expects_every_loaded_column_of_the_target(cx: &mut TestAppContext) {
    let fx = fixture(T, "");
    let m = ready(cx, &fx, "t");
    assert!(m.update(cx, |m, cx| m.stage_cell(1, 1, "q", cx)));
    assert!(m.update(cx, |m, cx| m.delete_row(1, cx)));
    assert_eq!(
        m.read_with(cx, |m, _| m.edits().changes().0),
        vec![Change::Delete {
            key: key("2"),
            expected: vec![
                ("id".into(), num("2")),
                ("name".into(), was("a")),
                ("note".into(), was("y")),
                ("twice".into(), was("aa")),
            ],
        }]
    );
}

#[gpui_kit::test]
fn an_update_over_a_value_changed_elsewhere_conflicts_and_keeps_theirs(cx: &mut TestAppContext) {
    let fx = fixture(T, "");
    let m = ready(cx, &fx, "t");
    assert!(m.update(cx, |m, cx| m.stage_cell(0, 1, "mine", cx)));
    exec(&fx, "UPDATE t SET name = 'theirs' WHERE id = 1");
    assert!(m.update(cx, |m, cx| m.save(cx)));
    wait_idle(cx, &m);
    m.read_with(cx, |m, _| {
        assert_eq!(m.conflicts(), [GridRow::Loaded(0)]);
        assert!(m.edit_banner().is_some());
        assert!(m.apply_prompt().is_none());
    });
    wait_unlocked(cx, &fx);
    assert_eq!(value_of(&fx, "t", "name", 1), "theirs");
}

#[gpui_kit::test]
fn a_delete_of_a_row_changed_elsewhere_conflicts_and_the_row_survives(cx: &mut TestAppContext) {
    let fx = fixture(T, "");
    let m = ready(cx, &fx, "t");
    assert!(m.update(cx, |m, cx| m.delete_row(0, cx)));
    exec(&fx, "UPDATE t SET note = 'late' WHERE id = 1");
    assert!(m.update(cx, |m, cx| m.save(cx)));
    wait_idle(cx, &m);
    assert_eq!(
        m.read_with(cx, |m, _| m.conflicts().to_vec()),
        [GridRow::Loaded(0)]
    );
    wait_unlocked(cx, &fx);
    assert_eq!(fx.count("SELECT count(*) FROM t WHERE id = 1"), 1);
}

#[gpui_kit::test]
fn a_staged_untyped_cell_expects_its_loaded_class(cx: &mut TestAppContext) {
    let fx = fixture(U, "");
    let m = ready(cx, &fx, "t");
    assert!(m.update(cx, |m, cx| m.stage_cell(0, 1, "6", cx)));
    assert!(m.update(cx, |m, cx| m.stage_cell(1, 1, "6", cx)));
    assert_eq!(
        m.read_with(cx, |m, _| m.edits().changes().0),
        vec![
            Change::Update {
                key: key("1"),
                set: vec![("name".into(), text("6"))],
                expected: vec![("name".into(), num("5"))],
            },
            Change::Update {
                key: key("2"),
                set: vec![("name".into(), text("6"))],
                expected: vec![("name".into(), was("5"))],
            },
        ]
    );
}

#[gpui_kit::test]
fn a_deleted_untyped_row_expects_each_column_in_its_loaded_class(cx: &mut TestAppContext) {
    let fx = fixture(U, "");
    let m = ready(cx, &fx, "t");
    assert!(m.update(cx, |m, cx| m.delete_row(0, cx)));
    assert_eq!(
        m.read_with(cx, |m, _| m.edits().changes().0),
        vec![Change::Delete {
            key: key("1"),
            expected: vec![
                ("id".into(), num("1")),
                ("name".into(), num("5")),
                ("w".into(), was("a")),
            ],
        }]
    );
}

#[gpui_kit::test]
fn a_deleted_blob_cell_expects_bytes_and_text_with_the_same_bytes_expects_text(
    cx: &mut TestAppContext,
) {
    let fx = fixture(
        "CREATE TABLE t(id INTEGER PRIMARY KEY, name); \
         INSERT INTO t VALUES (1, X'616263'), (2, 'abc');",
        "",
    );
    let m = ready(cx, &fx, "t");
    assert!(m.update(cx, |m, cx| m.delete_row(0, cx)));
    assert!(m.update(cx, |m, cx| m.delete_row(1, cx)));
    assert_eq!(
        m.read_with(cx, |m, _| m.edits().changes().0),
        vec![
            Change::Delete {
                key: key("1"),
                expected: vec![
                    ("id".into(), num("1")),
                    ("name".into(), SortValue::Bytes(b"abc".to_vec())),
                ],
            },
            Change::Delete {
                key: key("2"),
                expected: vec![("id".into(), num("2")), ("name".into(), was("abc"))],
            },
        ]
    );
}

/// Waits until the save either settled or stopped at the commit prompt.
fn settled(cx: &mut TestAppContext, m: &gpui_kit::Entity<TabModel>) {
    wait_real(cx, "the save to settle or prompt", |cx| {
        m.read_with(cx, |m, _| {
            matches!(m.save_state(), SaveState::Idle | SaveState::Prompt)
        })
    });
}

#[gpui_kit::test]
fn an_untyped_number_edited_in_the_grid_is_saved_as_a_number(cx: &mut TestAppContext) {
    let fx = fixture(U, "");
    let m = ready(cx, &fx, "t");
    assert!(m.update(cx, |m, cx| m.stage_cell(0, 1, "6", cx)));
    assert!(m.update(cx, |m, cx| m.stage_cell(1, 1, "6", cx)));
    assert!(m.update(cx, |m, cx| m.save(cx)));
    wait_prompt(cx, &m);
    m.update(cx, |m, cx| m.commit(cx));
    wait_idle(cx, &m);
    assert_eq!(
        value_of(&fx, "t", "typeof(name) || ':' || name", 1),
        "integer:6"
    );
    assert_eq!(
        value_of(&fx, "t", "typeof(name) || ':' || name", 2),
        "text:6"
    );
}

#[gpui_kit::test]
fn an_untyped_number_rewritten_elsewhere_as_text_conflicts(cx: &mut TestAppContext) {
    let fx = fixture(U, "");
    let m = ready(cx, &fx, "t");
    assert!(m.update(cx, |m, cx| m.stage_cell(0, 1, "6", cx)));
    exec(&fx, "UPDATE t SET name = '5' WHERE id = 1");
    assert!(m.update(cx, |m, cx| m.save(cx)));
    settled(cx, &m);
    assert_eq!(
        m.read_with(cx, |m, _| m.conflicts().to_vec()),
        [GridRow::Loaded(0)]
    );
    wait_unlocked(cx, &fx);
    assert_eq!(
        value_of(&fx, "t", "typeof(name) || ':' || name", 1),
        "text:5"
    );
}

#[gpui_kit::test]
fn a_delete_on_an_integer_keyed_table_commits_without_a_false_conflict(cx: &mut TestAppContext) {
    let fx = fixture(T, "");
    let m = ready(cx, &fx, "t");
    assert!(m.update(cx, |m, cx| m.delete_row(0, cx)));
    assert!(m.update(cx, |m, cx| m.save(cx)));
    wait_prompt(cx, &m);
    m.update(cx, |m, cx| m.commit(cx));
    wait_idle(cx, &m);
    assert_eq!(fx.count("SELECT count(*) FROM t WHERE id = 1"), 0);
}
