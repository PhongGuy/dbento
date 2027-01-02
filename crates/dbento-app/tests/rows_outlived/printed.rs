//! Rows that a session prints in another way than their table was described in take no save, however
//! the setting changed: in a function, as the database's default, or while the rows were read.
use super::*;

pub(super) const WHY: &str = "These rows may have been read under other session settings than the table was described \
    under. Saving is off so no edit lands in the wrong row; copy what you typed, then run the \
    table again.";

const DMY: &str = "CREATE FUNCTION tidy() RETURNS text LANGUAGE plpgsql AS \
    $$ BEGIN RETURN set_config('DateStyle', 'SQL, DMY', false); END $$; \
    CREATE FUNCTION keep(text) RETURNS boolean LANGUAGE plpgsql AS \
    $$ BEGIN PERFORM tidy(); RETURN true; END $$;";

/// The rows shown take no edit, and the next run saves the row it names.
fn refuses_then_saves(
    cx: &mut TestAppContext,
    rt: &tokio::runtime::Handle,
    db: &PgDb,
    m: &Entity<TabModel>,
    what: &str,
) {
    assert_eq!(name(cx, m, 0).as_deref(), Some("first"), "{what}");
    stage(cx, m);
    try_save(cx, m);
    assert_eq!(pg_typed(rt, db), "", "{what}: nothing is saved");
    refuses(cx, m, WHY, what);
    saves_after_a_run(cx, m);
    assert_eq!(pg_typed(rt, db), "first", "{what}");
}

/// A tab on `t` of a database built by `setup`, parked at a cap of two rows.
fn parked(
    cx: &mut TestAppContext,
    rt: &tokio::runtime::Handle,
    setup: &str,
    filter: Option<&str>,
) -> (PgDb, tempfile::TempDir, Entity<TabModel>) {
    let (db, dir, spec) = rt.block_on(pg_spec(""));
    rt.block_on(async { db.admin().await.batch_execute(setup).await.unwrap() });
    let m = tab_on(cx, spec);
    m.update(cx, |m, cx| {
        m.set_max_rows(Some(2));
        let browse = Browse::new(filter.map(str::to_owned), None);
        m.load_target_browse(RelationRef::new("public", "t"), browse, cx);
    });
    parks(cx, &m);
    (db, dir, m)
}
/// Whether the run is over, and not only paused or parked.
pub(super) fn ended(m: &TabModel) -> bool {
    !m.running() && m.results().first().is_some_and(|r| r.store.end().is_some())
}
/// Saves, and commits if it comes to that.
pub(super) fn save_settles(cx: &mut TestAppContext, m: &Entity<TabModel>) {
    m.update(cx, |m, cx| m.save(cx));
    settles(cx, m);
}
fn settles(cx: &mut TestAppContext, m: &Entity<TabModel>) {
    wait_real(cx, "the save to end", |cx| {
        m.update(cx, |m, cx| {
            if m.apply_prompt().is_some() {
                m.commit(cx);
            }
            m.save_state() == SaveState::Idle
        })
    });
}
pub(super) fn parks(cx: &mut TestAppContext, m: &Entity<TabModel>) {
    wait_real(cx, "the cap", |cx| {
        m.read_with(cx, |m, _| m.parked_at_cap().is_some())
    });
}

#[gpui_kit::test]
fn a_date_style_set_by_a_function_takes_no_save(cx: &mut TestAppContext) {
    init_tokio(cx);
    let rt = cx.update(|cx| dbento_app::tokio_bridge::handle(cx));
    let _enter = rt.enter();
    for call in [
        "SELECT set_config('DateStyle', 'SQL, DMY', false)",
        "SELECT tidy()",
    ] {
        let (db, _dir, m) = pg_ready(cx, &rt, &format!("{DATES} {DMY}"), "t");
        run(cx, &m, call);
        run_table(cx, &m);
        assert_eq!(said(cx, &m).as_deref(), Some(WHY), "{call}");
        refuses_then_saves(cx, &rt, &db, &m, call);
    }
}

#[gpui_kit::test]
fn a_date_style_changed_for_the_database_takes_no_save_after_a_reconnect(cx: &mut TestAppContext) {
    init_tokio(cx);
    let rt = cx.update(|cx| dbento_app::tokio_bridge::handle(cx));
    let _enter = rt.enter();
    let (db, _dir, m) = pg_ready(cx, &rt, DATES, "t");
    let set = format!(
        "ALTER DATABASE \"{}\" SET DateStyle = 'SQL, DMY'",
        db.database()
    );
    rt.block_on(async { db.admin().await.batch_execute(&set).await.unwrap() });
    let ws = m.read_with(cx, |m, _| Arc::clone(&m.spec().workspace));
    reconnect(cx, &m, ws);
    run_table(cx, &m);
    refuses_then_saves(cx, &rt, &db, &m, "the default");
}

/// Two floats that print alike in fewer digits.
#[gpui_kit::test]
fn rows_printed_in_the_fewer_float_digits_a_function_set_take_no_save(cx: &mut TestAppContext) {
    init_tokio(cx);
    let rt = cx.update(|cx| dbento_app::tokio_bridge::handle(cx));
    let _enter = rt.enter();
    let setup = "CREATE TABLE t(id float8 PRIMARY KEY, name text, note text); \
        INSERT INTO t VALUES (-0.30000000000000004, 'first', 'n'), (-0.3, 'second', 'n'); \
        CREATE FUNCTION tidy() RETURNS text LANGUAGE plpgsql AS \
        $$ BEGIN RETURN set_config('extra_float_digits', '0', false); END $$;";
    let (db, _dir, m) = pg_ready(cx, &rt, setup, "t");
    run(cx, &m, "SELECT tidy()");
    run_table(cx, &m);
    assert_eq!(name(cx, &m, 0).as_deref(), Some("first"));
    stage(cx, &m);
    save_settles(cx, &m);
    refuses(cx, &m, WHY, "float digits");
    assert_eq!(pg_typed(&rt, &db), "");
}

/// The filter's own function changes the setting as the rows are read, after the first look.
#[gpui_kit::test]
fn a_filter_that_changes_the_date_style_takes_no_save_from_its_cap(cx: &mut TestAppContext) {
    init_tokio(cx);
    let rt = cx.update(|cx| dbento_app::tokio_bridge::handle(cx));
    let _enter = rt.enter();
    let setup = format!("{DATES} {MANY_DATES} {DMY}");
    let (db, _dir, m) = parked(cx, &rt, &setup, Some("keep(name)"));
    stage(cx, &m);
    save_settles(cx, &m);
    assert_eq!(pg_typed(&rt, &db), "", "nothing is saved");
    refuses(cx, &m, WHY, "the filter");
    let sql = m.read_with(cx, |m, _| m.browse().unwrap().sql().to_owned());
    m.update(cx, |m, cx| m.run(sql, cx));
    wait_real(cx, "the rows again", |cx| {
        m.read_with(cx, |m, _| {
            m.target_pending().is_none() && m.parked_at_cap().is_some()
        })
    });
    stage(cx, &m);
    save_settles(cx, &m);
    assert_eq!(pg_typed(&rt, &db), "first");
}

/// Cancelling the statement takes back what its filter did to the setting, so the settings read as
/// they were although the rows print otherwise.
#[gpui_kit::test]
fn a_cancelled_statement_that_changed_the_date_style_takes_no_save(cx: &mut TestAppContext) {
    init_tokio(cx);
    let rt = cx.update(|cx| dbento_app::tokio_bridge::handle(cx));
    let _enter = rt.enter();
    // The later rows are slow, so the Stop meets the statement as it runs; no sort holds back the
    // earlier ones.
    let setup = format!(
        "{DATES} {DMY} INSERT INTO t SELECT date '2030-01-01' + g, repeat('x', 100), 'n' \
            FROM generate_series(1, 3000) g; \
         CREATE FUNCTION slow(date) RETURNS boolean LANGUAGE plpgsql AS \
         $$ BEGIN PERFORM tidy(); IF $1 > '2035-01-01' THEN PERFORM pg_sleep(0.2); END IF; \
            RETURN true; END $$; \
         DO $$ BEGIN EXECUTE format('ALTER DATABASE %I SET enable_sort = off', \
            current_database()); END $$;"
    );
    let (db, _dir, spec) = rt.block_on(pg_spec(""));
    rt.block_on(async { db.admin().await.batch_execute(&setup).await.unwrap() });
    // A read that may write is only cancelled once its drain has run out.
    let tuning = RunnerTuning {
        options: |o| o.bounds.drain = Some(Duration::from_millis(200)),
        ..RunnerTuning::default()
    };
    let m = tuned_tab(cx, spec, tuning);
    m.update(cx, |m, cx| {
        m.set_max_rows(Some(1));
        m.load_target(RelationRef::new("public", "t"), cx);
    });
    parks(cx, &m);
    m.update(cx, |m, cx| {
        m.set_max_rows(None);
        assert!(m.apply_filter("slow(id)", cx));
    });
    wait_real(cx, "the first rows", |cx| {
        m.update(cx, |m, _| {
            m.pull();
            m.results().first().is_some_and(|r| r.store.rows() > 0)
        })
    });
    m.update(cx, |m, _| m.cancel());
    wait_real(cx, "the stop", |cx| m.read_with(cx, |m, _| ended(m)));
    assert_eq!(name(cx, &m, 0).as_deref(), Some("first"));
    stage(cx, &m);
    save_settles(cx, &m);
    refuses(cx, &m, WHY, "cancelled");
    assert_eq!(pg_typed(&rt, &db), "");
}

/// A table far over the row limit or the memory budget, whose unread rest may outlast the time a
/// cut result may drain: then Dbento closes the session itself, and the rows still take a save.
#[gpui_kit::test]
fn a_big_table_cut_at_a_limit_saves(cx: &mut TestAppContext) {
    init_tokio(cx);
    let rt = cx.update(|cx| dbento_app::tokio_bridge::handle(cx));
    let _enter = rt.enter();
    let setup = format!(
        "{DATES} ALTER TABLE t ADD pad text; \
         INSERT INTO t SELECT date '2025-01-01' + g, 'x', 'n', repeat('x', 400) \
            FROM generate_series(1, 200000) g;"
    );
    for (closes, by_rows) in [(false, true), (false, false), (true, true), (true, false)] {
        let what = format!("closes: {closes}, by rows: {by_rows}");
        let (db, _dir, spec) = rt.block_on(pg_spec(""));
        rt.block_on(async { db.admin().await.batch_execute(&setup).await.unwrap() });
        let mut tuning = RunnerTuning {
            park_at_cap: Duration::from_millis(100),
            ..RunnerTuning::default()
        };
        if closes {
            tuning.options = |o| o.bounds.drain = Some(Duration::from_millis(1));
        }
        let m = tuned_tab(cx, spec, tuning);
        m.update(cx, |m, cx| {
            if by_rows {
                m.set_max_rows(Some(500));
            } else {
                m.set_max_rows(None);
                m.set_max_result_bytes(1 << 20);
            }
            m.load_target(RelationRef::new("public", "t"), cx);
        });
        wait_real(cx, &what, |cx| {
            m.update(cx, |m, _| {
                m.pull();
                m.editable() && ended(m)
            })
        });
        let notice = said(cx, &m).unwrap_or_default();
        assert!(!notice.contains(WHY), "{what}: {notice}");
        stage(cx, &m);
        save_settles(cx, &m);
        assert_eq!(pg_typed(&rt, &db), "first", "{what}");
    }
}

/// Defaults, an identity key and a trigger run only on a write, so they do not cost a cut read its
/// saves.
#[gpui_kit::test]
fn an_ordinary_table_cut_at_the_row_limit_saves(cx: &mut TestAppContext) {
    init_tokio(cx);
    let rt = cx.update(|cx| dbento_app::tokio_bridge::handle(cx));
    let _enter = rt.enter();
    let (db, _dir, spec) = rt.block_on(pg_spec(""));
    let setup = "CREATE TABLE t(id int GENERATED ALWAYS AS IDENTITY PRIMARY KEY, name text, \
            note text, made timestamptz DEFAULT now(), pad text DEFAULT repeat('x', 400)); \
        CREATE FUNCTION touch() RETURNS trigger LANGUAGE plpgsql AS \
        $$ BEGIN NEW.made := clock_timestamp(); RETURN NEW; END $$; \
        CREATE TRIGGER touch BEFORE UPDATE ON t FOR EACH ROW EXECUTE FUNCTION touch(); \
        INSERT INTO t(name, note) VALUES ('first', 'n'); \
        INSERT INTO t(name, note) SELECT 'x', 'n' FROM generate_series(1, 200000);";
    rt.block_on(async { db.admin().await.batch_execute(setup).await.unwrap() });
    let tuning = RunnerTuning {
        park_at_cap: Duration::from_millis(100),
        options: |o| o.bounds.drain = Some(Duration::from_millis(1)),
        ..RunnerTuning::default()
    };
    let m = tuned_tab(cx, spec, tuning);
    m.update(cx, |m, cx| {
        m.set_max_rows(Some(500));
        m.load_target(RelationRef::new("public", "t"), cx);
    });
    wait_real(cx, "the cut", |cx| {
        m.update(cx, |m, _| {
            m.pull();
            m.editable() && ended(m)
        })
    });
    stage(cx, &m);
    save_settles(cx, &m);
    assert_eq!(pg_typed(&rt, &db), "first");
}

/// A filter that calls an honest function, in a database whose extension left a function VOLATILE,
/// does not cost a cut read its saves.
#[gpui_kit::test]
fn a_cut_read_filtered_by_a_stable_function_saves(cx: &mut TestAppContext) {
    init_tokio(cx);
    let rt = cx.update(|cx| dbento_app::tokio_bridge::handle(cx));
    let _enter = rt.enter();
    let setup = format!(
        "{DATES} ALTER TABLE t ADD pad text; \
         INSERT INTO t SELECT date '2025-01-01' + g, 'x', 'n', repeat('x', 400) \
            FROM generate_series(1, 200000) g; \
         CREATE FUNCTION loose(int, int) RETURNS int LANGUAGE internal VOLATILE AS 'btint4cmp'; \
         CREATE OPERATOR CLASS loose_ops FOR TYPE int USING btree AS \
            OPERATOR 1 <, OPERATOR 2 <=, OPERATOR 3 =, OPERATOR 4 >=, OPERATOR 5 >, \
            FUNCTION 1 loose(int, int);"
    );
    let (db, _dir, spec) = rt.block_on(pg_spec(""));
    rt.block_on(async { db.admin().await.batch_execute(&setup).await.unwrap() });
    let tuning = RunnerTuning {
        park_at_cap: Duration::from_millis(100),
        options: |o| o.bounds.drain = Some(Duration::from_millis(1)),
        ..RunnerTuning::default()
    };
    let m = tuned_tab(cx, spec, tuning);
    m.update(cx, |m, cx| {
        m.set_max_rows(Some(500));
        let browse = Browse::new(Some("lower(name) <> 'q'".to_owned()), None);
        m.load_target_browse(RelationRef::new("public", "t"), browse, cx);
    });
    wait_real(cx, "the cut", |cx| {
        m.update(cx, |m, _| {
            m.pull();
            m.editable() && ended(m)
        })
    });
    stage(cx, &m);
    save_settles(cx, &m);
    assert_eq!(said(cx, &m).filter(|s| s.contains(WHY)), None);
    assert_eq!(pg_typed(&rt, &db), "first");
}

/// A Save over rows still parked waits for the second look, and goes through when it is alike.
#[gpui_kit::test]
fn a_save_from_the_cap_waits_for_the_look_and_goes_through(cx: &mut TestAppContext) {
    init_tokio(cx);
    let rt = cx.update(|cx| dbento_app::tokio_bridge::handle(cx));
    let _enter = rt.enter();
    let (db, _dir, m) = parked(cx, &rt, &format!("{DATES} {MANY_DATES}"), None);
    stage(cx, &m);
    assert!(m.update(cx, |m, cx| m.save(cx)), "takes the save");
    let held = m.read_with(cx, |m, _| m.save_state());
    assert_eq!(held, SaveState::Stopping, "and holds it");
    settles(cx, &m);
    assert_eq!(said(cx, &m), None);
    assert_eq!(pg_typed(&rt, &db), "first");
}

/// Rows parked under a setting that had already changed say so at once, before a Save.
#[gpui_kit::test]
fn rows_parked_under_another_date_style_say_so_at_once(cx: &mut TestAppContext) {
    init_tokio(cx);
    let rt = cx.update(|cx| dbento_app::tokio_bridge::handle(cx));
    let _enter = rt.enter();
    let setup = format!("{DATES} {MANY_DATES} {DMY}");
    let (db, _dir, m) = parked(cx, &rt, &setup, None);
    run(cx, &m, "SELECT tidy()");
    let sql = m.read_with(cx, |m, _| m.browse().unwrap().sql().to_owned());
    m.update(cx, |m, cx| m.run(sql, cx));
    parks(cx, &m);
    assert_eq!(said(cx, &m).as_deref(), Some(WHY));
    stage(cx, &m);
    refuses(cx, &m, WHY, "parked");
    assert_eq!(pg_typed(&rt, &db), "");
}

/// A session that the server ends under a parked table can no longer say how it printed the rows.
#[gpui_kit::test]
fn rows_whose_session_was_ended_while_parked_take_no_save(cx: &mut TestAppContext) {
    init_tokio(cx);
    let rt = cx.update(|cx| dbento_app::tokio_bridge::handle(cx));
    let _enter = rt.enter();
    let setup = format!(
        "{DATES} {MANY_DATES} ALTER TABLE t ADD pad text; \
         INSERT INTO t SELECT date '2025-01-01' + g, 'x', 'n', repeat('x', 400) \
            FROM generate_series(1, 200000) g;"
    );
    let (db, _dir, m) = parked(cx, &rt, &setup, None);
    stage(cx, &m);
    end_sessions(&rt, &db);
    save_settles(cx, &m);
    refuses(cx, &m, WHY, "ended");
    assert_eq!(pg_typed(&rt, &db), "");
}

/// A reconnect by the user closes a parked table's session: its rows take a save as before when
/// nothing could have changed how they print, and none when their filter calls a function.
#[gpui_kit::test]
fn parked_rows_over_a_reconnect_save_only_when_surely_alike(cx: &mut TestAppContext) {
    init_tokio(cx);
    let rt = cx.update(|cx| dbento_app::tokio_bridge::handle(cx));
    let _enter = rt.enter();
    for filter in [None, Some("keep(name)")] {
        let setup = format!("{DATES} {MANY_DATES} {DMY}");
        let (db, _dir, m) = parked(cx, &rt, &setup, filter);
        let ws = m.read_with(cx, |m, _| Arc::clone(&m.spec().workspace));
        reconnect(cx, &m, ws);
        stage(cx, &m);
        save_settles(cx, &m);
        let saved = if filter.is_none() { "first" } else { "" };
        assert_eq!(pg_typed(&rt, &db), saved, "{filter:?}");
        if filter.is_some() {
            refuses(cx, &m, WHY, "a function");
        }
    }
}

/// With the settings as they were there is nothing to tell, whether the rows came at once, from a
/// fetch or from a run that went on after them.
#[gpui_kit::test]
fn unchanged_settings_say_nothing_and_save(cx: &mut TestAppContext) {
    init_tokio(cx);
    let rt = cx.update(|cx| dbento_app::tokio_bridge::handle(cx));
    let _enter = rt.enter();
    for fetched in [false, true] {
        let (db, _dir, m) = parked(cx, &rt, &format!("{DATES} {MANY_DATES}"), None);
        if fetched {
            m.update(cx, |m, _| m.fetch_all());
        } else {
            m.update(cx, |m, _| m.cancel());
        }
        wait_real(cx, "the end", |cx| {
            m.read_with(cx, |m, _| !m.running() && m.parked_at_cap().is_none())
        });
        let sql = m.read_with(cx, |m, _| m.browse().unwrap().sql().to_owned());
        assert!(m.read_with(cx, |m, _| m.editable()), "{fetched}");
        assert_eq!(said(cx, &m), None, "{fetched}");
        stage(cx, &m);
        try_save(cx, &m);
        assert_eq!(pg_typed(&rt, &db), "first", "{fetched}");
        m.update(cx, |m, cx| {
            m.run(sql, cx);
            assert!(m.target_pending().is_none(), "{fetched}: described again");
        });
    }
}

/// A run that goes on after the rows loaded is looked at as the first one was.
#[gpui_kit::test]
fn rows_loaded_by_a_further_run_are_looked_at_too(cx: &mut TestAppContext) {
    init_tokio(cx);
    let rt = cx.update(|cx| dbento_app::tokio_bridge::handle(cx));
    let _enter = rt.enter();
    for changed in [false, true] {
        let (db, _dir, spec) = rt.block_on(pg_spec(""));
        let setup = format!("{DATES} {MANY_DATES} {DMY}");
        rt.block_on(async { db.admin().await.batch_execute(&setup).await.unwrap() });
        let tuning = RunnerTuning {
            park_at_cap: Duration::from_millis(100),
            ..RunnerTuning::default()
        };
        let m = tuned_tab(cx, spec, tuning);
        m.update(cx, |m, cx| {
            m.set_max_rows(Some(2));
            m.load_target(RelationRef::new("public", "t"), cx);
        });
        wait_real(cx, "the park to end", |cx| {
            m.read_with(cx, |m, _| m.editable() && m.continuation().is_some())
        });
        if changed {
            // The further run reads the table through a function that changes the setting.
            let swap = "ALTER TABLE t RENAME TO rows; \
                CREATE VIEW t AS SELECT * FROM rows WHERE keep(name);";
            rt.block_on(async { db.admin().await.batch_execute(swap).await.unwrap() });
        }
        stage(cx, &m);
        assert!(m.update(cx, |m, cx| m.continue_browse(cx)), "goes on");
        wait_real(cx, "its end", |cx| m.read_with(cx, |m, _| !m.running()));
        assert_eq!(m.read_with(cx, |m, _| m.results()[0].store.rows()), 4);
        if changed {
            refuses(cx, &m, WHY, "changed");
        } else {
            assert_eq!(said(cx, &m), None);
            try_save(cx, &m);
            assert_eq!(pg_typed(&rt, &db), "first");
        }
    }
}

/// Settings that cannot be read add no error of their own: not in a transaction that has failed,
/// and not after a Stop.
#[gpui_kit::test]
fn settings_that_cannot_be_read_add_no_error(cx: &mut TestAppContext) {
    init_tokio(cx);
    let rt = cx.update(|cx| dbento_app::tokio_bridge::handle(cx));
    let _enter = rt.enter();
    let setup = format!("{DATES} CREATE TABLE late(n int); INSERT INTO late VALUES (0);");
    let (db, _dir, m) = pg_ready(cx, &rt, &setup, "t");
    run(cx, &m, "BEGIN");
    run(cx, &m, "SELECT * FROM missing");
    run_table(cx, &m);
    assert_eq!(said(cx, &m), None, "a failed block");
    end(cx, &m, false);

    // The statement itself fails its block.
    let fails = "1 / (SELECT n FROM late) > 0";
    m.update(cx, |m, cx| assert!(m.apply_filter(fails, cx)));
    wait_real(cx, "the failure", |cx| m.read_with(cx, |m, _| !m.running()));
    run(cx, &m, "BEGIN");
    run_table(cx, &m);
    assert_eq!(said(cx, &m), None, "a failed statement");
    end(cx, &m, false);

    m.update(cx, |m, cx| {
        assert!(m.apply_filter("pg_sleep(30) IS NULL", cx))
    });
    wait_real(cx, "the statement", |cx| {
        m.read_with(cx, |m, _| m.running() && !m.results().is_empty())
    });
    m.update(cx, |m, _| m.cancel());
    wait_real(cx, "the stop", |cx| m.read_with(cx, |m, _| !m.running()));
    assert_eq!(said(cx, &m), None, "a stopped run");
    assert_eq!(m.read_with(cx, |m, _| m.error().map(str::to_owned)), None);
    m.update(cx, |m, cx| assert!(m.apply_filter("", cx)));
    wait_real(cx, "the table", |cx| {
        m.read_with(cx, |m, _| m.editable() && !m.running())
    });
    saves_after_a_run(cx, &m);
    assert_eq!(pg_typed(&rt, &db), "first");
}

/// A Stop while the statement and the first look still wait ends the run.
#[gpui_kit::test]
fn a_stop_before_the_statement_runs_ends_the_run(cx: &mut TestAppContext) {
    init_tokio(cx);
    let rt = cx.update(|cx| dbento_app::tokio_bridge::handle(cx));
    let _enter = rt.enter();
    let (db, _dir, m) = pg_ready(cx, &rt, DATES, "t");
    let admin = rt.block_on(db.admin());
    let does = |sql: &str| rt.block_on(admin.batch_execute(sql)).unwrap();
    does("BEGIN; LOCK TABLE t IN ACCESS EXCLUSIVE MODE");
    let sql = m.read_with(cx, |m, _| m.browse().unwrap().sql().to_owned());
    m.update(cx, |m, cx| m.run(sql, cx));
    let waits = "SELECT count(*) FROM pg_locks WHERE NOT granted AND relation = 't'::regclass";
    wait_real(cx, "the lock", |_| pg_count(&rt, &db, waits) == "1");
    m.update(cx, |m, _| m.cancel());
    wait_real(cx, "the stop", |cx| m.read_with(cx, |m, _| !m.running()));
    assert_eq!(said(cx, &m), None);
    does("ROLLBACK");
    saves_after_a_run(cx, &m);
    assert_eq!(pg_typed(&rt, &db), "first");
}
