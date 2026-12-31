//! Saving a browse tab's staged edits: the open transaction, commit and its re-run, roll
//! back, and rejected changes marked and kept.
use crate::support::{
    edit_target, exec, fixture, init_tokio, pg_ready, ready, value_of, wait_idle, wait_prompt,
    wait_real,
};
use dbento_app::staged::RowEdit;
use dbento_app::tab_model::{ROWS_BEFORE_COMMIT, SaveState, TabModel};
use dbento_core::{CellRef, Change, EditBatch, EditValue, RowKey, render_sql};
use gpui_kit::{Entity, TestAppContext};

const T: &str = "CREATE TABLE t(id INTEGER PRIMARY KEY, name TEXT); \
                 INSERT INTO t VALUES (1, 'b'), (2, 'a'), (3, 'c');";

fn cell(cx: &mut TestAppContext, m: &Entity<TabModel>, row: u64, col: usize) -> Option<String> {
    m.read_with(cx, |m, _| {
        match m.results().first()?.store.cell(row, col)? {
            CellRef::Text(s) => Some(s.to_owned()),
            CellRef::Null | CellRef::Bytes(_) | _ => None,
        }
    })
}

#[gpui_kit::test]
fn commit_writes_the_edit_and_runs_the_browse_again(cx: &mut TestAppContext) {
    let fx = fixture(T, "");
    let m = ready(cx, &fx, "t");
    assert!(m.update(cx, |m, cx| m.stage_cell(0, 1, "z", cx)));
    let first_run = m.read_with(cx, |m, _| m.run_id());
    assert!(m.update(cx, |m, cx| m.save(cx)));
    wait_prompt(cx, &m);
    let batch = EditBatch::new(
        edit_target(&fx, "t"),
        vec![Change::Update {
            key: RowKey::new(vec![("id".into(), EditValue::Text("1".into()))]),
            set: vec![("name".into(), EditValue::Text("z".into()))],
            expected: vec![],
        }],
    )
    .unwrap();
    let prompt = m.read_with(cx, |m, _| m.apply_prompt().cloned()).unwrap();
    assert_eq!(prompt.title, "Apply changes to main.t");
    assert!(!prompt.production);
    assert_eq!(
        prompt.detail,
        "Affects 1 row. Locks are held until you choose."
    );
    assert_eq!(prompt.sql, render_sql(&batch));
    assert_eq!(m.read_with(cx, |m, _| m.save_state()), SaveState::Prompt);
    assert_eq!(
        value_of(&fx, "t", "name", 1),
        "b",
        "nothing commits before the choice"
    );
    assert!(
        !m.update(cx, |m, cx| m.stage_cell(1, 1, "q", cx)),
        "no staging while a save is in flight"
    );
    m.update(cx, |m, cx| m.commit(cx));
    wait_real(cx, "the re-run", |cx| {
        m.read_with(cx, |m, _| {
            m.run_id() > first_run && !m.running() && m.save_state() == SaveState::Idle
        })
    });
    assert_eq!(value_of(&fx, "t", "name", 1), "z");
    assert!(m.read_with(cx, |m, _| m.edits().is_empty() && m.edit_banner().is_none()));
    assert_eq!(cell(cx, &m, 0, 1).as_deref(), Some("z"));
}

#[gpui_kit::test]
fn the_rows_a_commit_ran_again_can_be_saved(cx: &mut TestAppContext) {
    let fx = fixture(T, "");
    let m = ready(cx, &fx, "t");
    for text in ["z", "y"] {
        assert!(m.update(cx, |m, cx| m.stage_cell(0, 1, text, cx)));
        let run = m.read_with(cx, |m, _| m.run_id());
        assert!(m.update(cx, |m, cx| m.save(cx)), "{text}");
        wait_prompt(cx, &m);
        m.update(cx, |m, cx| m.commit(cx));
        wait_real(cx, "the re-run", |cx| {
            m.read_with(cx, |m, _| m.run_id() > run && !m.running())
        });
        assert!(m.read_with(cx, |m, _| m.save_ready()), "{text}");
        assert_eq!(value_of(&fx, "t", "name", 1), text);
    }
}

#[gpui_kit::test]
fn roll_back_leaves_the_table_and_keeps_the_edits(cx: &mut TestAppContext) {
    let fx = fixture(T, "");
    let m = ready(cx, &fx, "t");
    assert!(m.update(cx, |m, cx| m.delete_row(1, cx)));
    assert!(matches!(
        m.read_with(cx, |m, _| m.edits().row(1).cloned()),
        Some(RowEdit::Delete { .. })
    ));
    assert!(m.update(cx, |m, cx| m.save(cx)));
    wait_prompt(cx, &m);
    m.update(cx, |m, cx| m.rollback(cx));
    wait_idle(cx, &m);
    assert_eq!(fx.count("SELECT count(*) FROM t"), 3);
    m.read_with(cx, |m, _| {
        assert!(m.apply_prompt().is_none());
        assert!(m.edits().is_deleted(1));
        assert_eq!(m.edit_banner(), None);
    });
}

#[gpui_kit::test]
fn a_row_changed_elsewhere_is_rejected_marked_and_kept(cx: &mut TestAppContext) {
    let fx = fixture(T, "");
    let m = ready(cx, &fx, "t");
    assert!(m.update(cx, |m, cx| m.stage_cell(0, 1, "z", cx)));
    exec(&fx, "DELETE FROM t WHERE id = 1");
    assert!(m.update(cx, |m, cx| m.save(cx)));
    wait_idle(cx, &m);
    m.read_with(cx, |m, _| {
        assert!(m.apply_prompt().is_none());
        assert_eq!(
            m.edit_banner(),
            Some("Nothing was committed: 1 row was modified by someone else")
        );
        assert_eq!(
            m.edits().mark(0),
            Some("modified or deleted by someone else")
        );
        assert_eq!(m.edits().len(), 1);
    });
    assert_eq!(fx.count("SELECT count(*) FROM t"), 2);
}

#[gpui_kit::test]
fn a_value_the_database_refuses_fails_with_its_message(cx: &mut TestAppContext) {
    let fx = fixture(
        "CREATE TABLE c(id INTEGER PRIMARY KEY, n INTEGER CHECK (n > 0)); \
         INSERT INTO c VALUES (1, 5);",
        "",
    );
    let m = ready(cx, &fx, "c");
    assert!(m.update(cx, |m, cx| m.stage_cell(0, 1, "-1", cx)));
    assert!(m.update(cx, |m, cx| m.save(cx)));
    wait_idle(cx, &m);
    m.read_with(cx, |m, _| {
        let banner = m.edit_banner().unwrap();
        assert!(
            banner.starts_with("Nothing was committed: CHECK constraint failed"),
            "{banner}"
        );
        assert!(
            m.edits()
                .mark(0)
                .unwrap()
                .contains("CHECK constraint failed")
        );
    });
    assert_eq!(fx.count("SELECT n FROM c WHERE id = 1"), 5);
}

#[gpui_kit::test]
fn nothing_staged_saves_nothing(cx: &mut TestAppContext) {
    let fx = fixture(T, "");
    let m = ready(cx, &fx, "t");
    assert!(!m.read_with(cx, |m, _| m.can_save()));
    assert!(!m.update(cx, |m, cx| m.save(cx)));
    assert_eq!(m.read_with(cx, |m, _| m.save_state()), SaveState::Idle);
    assert!(m.read_with(cx, |m, _| m.apply_prompt().is_none()));
}

#[gpui_kit::test]
fn a_production_apply_prompt_says_where_it_commits(cx: &mut TestAppContext) {
    let fx = fixture(T, "color = \"red\"");
    let m = ready(cx, &fx, "t");
    assert!(m.update(cx, |m, cx| m.stage_cell(0, 1, "z", cx)));
    assert!(m.update(cx, |m, cx| m.save(cx)));
    wait_prompt(cx, &m);
    let prompt = m.read_with(cx, |m, _| m.apply_prompt().cloned()).unwrap();
    assert!(prompt.production);
    assert_eq!(prompt.title, "Apply changes to main.t on production 'lite'");
    assert_eq!(
        prompt.detail,
        "Affects 1 row. Locks are held until you choose."
    );
    m.update(cx, |m, cx| m.rollback(cx));
    wait_idle(cx, &m);
    assert_eq!(value_of(&fx, "t", "name", 1), "b");
}

// Each COMMIT that updates `t` waits for advisory lock 7, which a test can hold.
const HELD: &str = "CREATE TABLE t(id int PRIMARY KEY, name text, note text); \
    INSERT INTO t VALUES (1, 'first', 'n'), (2, 'second', 'n'); \
    CREATE FUNCTION held() RETURNS trigger LANGUAGE plpgsql AS \
    $$ BEGIN PERFORM pg_advisory_xact_lock(7); RETURN NULL; END $$; \
    CREATE CONSTRAINT TRIGGER held AFTER UPDATE ON t DEFERRABLE INITIALLY DEFERRED \
    FOR EACH ROW EXECUTE FUNCTION held();";

/// Asks for a run of `sql` and discards the edits it asks about.
fn run_discarding(cx: &mut TestAppContext, m: &Entity<TabModel>, sql: &str) {
    m.update(cx, |m, cx| {
        assert!(!m.request_run(sql.to_owned(), cx), "asks first");
        let id = m.discard_question().unwrap().id;
        assert!(m.answer_discard(id, true, cx).is_some(), "runs");
        assert!(m.running(), "the run is under way");
    });
}
fn ended(cx: &mut TestAppContext, m: &Entity<TabModel>) {
    wait_real(cx, "the run", |cx| m.read_with(cx, |m, _| !m.running()));
}
fn said(cx: &mut TestAppContext, m: &Entity<TabModel>) -> Option<String> {
    m.read_with(cx, |m, _| m.notice().map(str::to_owned))
}

/// The commit moves the second row's key onto the first one's, while the rows shown still have
/// the old keys. A run of other SQL has no rows to save, so nothing is said.
#[gpui_kit::test]
fn rows_run_during_a_commit_take_no_save(cx: &mut TestAppContext) {
    init_tokio(cx);
    let rt = cx.update(|cx| dbento_app::tokio_bridge::handle(cx));
    let _enter = rt.enter();
    for browses in [true, false] {
        let (db, _dir, m) = pg_ready(cx, &rt, HELD, "t");
        let sql = m.read_with(cx, |m, _| m.browse().unwrap().sql().to_owned());
        let other = rt.block_on(db.admin());
        let does = |sql: &str| rt.block_on(other.batch_execute(sql)).unwrap();
        let count = |sql: &str| -> i64 { rt.block_on(other.query_one(sql, &[])).unwrap().get(0) };
        m.update(cx, |m, cx| {
            assert!(m.stage_cell(0, 0, "3", cx) && m.stage_cell(1, 0, "1", cx));
            assert!(m.save(cx), "applies");
        });
        wait_prompt(cx, &m);
        does("SELECT pg_advisory_lock(7)");
        let run = m.read_with(cx, |m, _| m.run_id());
        m.update(cx, |m, cx| m.commit(cx));
        let waits = "SELECT count(*) FROM pg_locks WHERE locktype = 'advisory' AND NOT granted \
                     AND database = (SELECT oid FROM pg_database WHERE datname = current_database())";
        wait_real(cx, "the COMMIT to wait", |_| count(waits) == 1);
        run_discarding(cx, &m, if browses { &sql } else { "SELECT 1" });
        ended(cx, &m);
        let state = m.read_with(cx, |m, _| m.save_state());
        assert_eq!(state, SaveState::Finishing, "still committing");
        does("SELECT pg_advisory_unlock(7)");
        wait_idle(cx, &m);
        assert_eq!(
            count("SELECT count(*) FROM t WHERE id = 1 AND name = 'second'"),
            1
        );
        assert_eq!(m.read_with(cx, |m, _| m.run_id()), run + 1, "the run stays");
        if !browses {
            assert_eq!(said(cx, &m), None, "no rows to save");
            continue;
        }
        assert_eq!(cell(cx, &m, 0, 1).as_deref(), Some("first"), "the old row");
        assert!(
            m.update(cx, |m, cx| m.stage_cell(0, 2, "typed", cx)),
            "stages"
        );
        assert!(!m.update(cx, |m, cx| m.save(cx)), "refused");
        assert_eq!(said(cx, &m).as_deref(), Some(ROWS_BEFORE_COMMIT));
        assert_eq!(count("SELECT count(*) FROM t WHERE note <> 'n'"), 0);
        run_discarding(cx, &m, &sql);
        ended(cx, &m);
        assert!(
            m.update(cx, |m, cx| m.stage_cell(0, 2, "typed", cx)),
            "stages"
        );
        assert!(m.update(cx, |m, cx| m.save(cx)), "saves");
        wait_prompt(cx, &m);
        m.update(cx, |m, cx| m.commit(cx));
        wait_idle(cx, &m);
        let new = "SELECT count(*) FROM t WHERE name = 'second' AND note = 'typed'";
        assert_eq!(count(new), 1, "the row shown");
    }
}

/// The notice comes with the commit, and the end of a run that outlasts it leaves it there.
#[gpui_kit::test]
fn a_run_that_outlasts_the_commit_says_that_saving_is_off(cx: &mut TestAppContext) {
    init_tokio(cx);
    let rt = cx.update(|cx| dbento_app::tokio_bridge::handle(cx));
    let _enter = rt.enter();
    let (db, _dir, m) = pg_ready(cx, &rt, HELD, "t");
    let sql = m.read_with(cx, |m, _| m.browse().unwrap().sql().to_owned());
    let other = rt.block_on(db.admin());
    let does = |sql: &str| rt.block_on(other.batch_execute(sql)).unwrap();
    m.update(cx, |m, cx| {
        assert!(m.stage_cell(0, 1, "z", cx) && m.save(cx), "applies");
    });
    wait_prompt(cx, &m);
    m.update(cx, |m, cx| m.commit(cx));
    // Granted once the commit lets go of `t`, which the tab hears of only when it is parked below.
    does("BEGIN; LOCK TABLE t IN ACCESS EXCLUSIVE MODE");
    run_discarding(cx, &m, &sql);
    wait_idle(cx, &m);
    assert!(m.read_with(cx, |m, _| m.running()), "the run waits for t");
    assert_eq!(said(cx, &m).as_deref(), Some(ROWS_BEFORE_COMMIT));
    does("ROLLBACK");
    ended(cx, &m);
    assert_eq!(said(cx, &m).as_deref(), Some(ROWS_BEFORE_COMMIT));
    assert!(!m.read_with(cx, |m, _| m.save_ready()), "saving is off");
    m.update(cx, |m, cx| m.run(sql, cx));
    ended(cx, &m);
    assert!(m.read_with(cx, |m, _| m.save_ready()), "a later run is new");
}
