//! The same rows on Postgres, MySQL and MariaDB: blocks whose end moves keys, and databases that
//! print a key in their own way.
use super::*;
use dbento_app::tab_model::{Discard, ParamAsk};
use tokio::runtime::Handle;

/// Loads the table in a block that swapped its keys, ends the block either way, and saves an edit
/// of the first row only after a run. `scalar` asks the server from a session of its own.
fn swaps(
    cx: &mut TestAppContext,
    m: &Entity<TabModel>,
    scalar: &dyn Fn(&str) -> Option<String>,
    what: &str,
) {
    for commit in [false, true] {
        let what = format!("{what}, commit: {commit}");
        swapped_in_block(cx, m);
        stage(cx, m);
        end(cx, m, commit);
        refuses(cx, m, ROWS_FROM_BLOCK, &what);
        assert_eq!(scalar(TYPED).as_deref(), Some("0"), "{what}");
        saves_after_a_run(cx, m);
        let held = if commit { "second" } else { "first" };
        let typed = scalar("SELECT name FROM t WHERE note = 'typed'");
        assert_eq!(typed.as_deref(), Some(held), "{what}");
        run(cx, m, "UPDATE t SET note = 'n' WHERE note = 'typed'");
    }
}

/// Runs each of `texts` over an edited table loaded in a block: whatever it does to the block, the
/// rows it read take no edit.
fn leaves_nothing_to_edit(
    cx: &mut TestAppContext,
    m: &Entity<TabModel>,
    texts: &[&str],
    what: &str,
) {
    for text in texts {
        run(cx, m, "BEGIN");
        run_table(cx, m);
        stage(cx, m);
        m.update(cx, |m, cx| m.run((*text).to_owned(), cx));
        wait_real(cx, text, |cx| {
            m.update(cx, |m, cx| {
                // DDL that would commit the block asks first.
                if m.confirm().is_some() {
                    m.answer(true, cx);
                }
                !m.running()
            })
        });
        m.update(cx, |m, cx| {
            assert!(!m.editable(), "{what}: {text}");
            assert!(!m.stage_cell(0, 2, "typed", cx), "{what}: {text}");
            assert!(!m.save(cx), "{what}: {text}");
        });
        if m.read_with(cx, |m, _| m.txn().open()) {
            end(cx, m, false);
        }
    }
}

const TEXTS: [&str; 5] = [
    "COMMIT",
    "ROLLBACK",
    "SAVEPOINT s; ROLLBACK TO SAVEPOINT s",
    "SELECT * FROM missing",
    "SELECT * FROM t; UPDATE t SET note = 'n' WHERE id = 1",
];

#[gpui_kit::test]
fn a_block_on_postgres_leaves_no_old_rows_to_edit(cx: &mut TestAppContext) {
    init_tokio(cx);
    let rt = cx.update(|cx| dbento_app::tokio_bridge::handle(cx));
    let _enter = rt.enter();
    let (db, _dir, m) = pg_ready(cx, &rt, PG_T, "t");
    leaves_nothing_to_edit(cx, &m, &TEXTS, "postgres");
    swaps(cx, &m, &|sql| rt.block_on(db.scalar(sql)), "postgres");
}

/// There DDL commits the open block, and `SET autocommit` changes the session under the rows.
#[gpui_kit::test]
fn a_block_on_mysql_and_mariadb_leaves_no_old_rows_to_edit(cx: &mut TestAppContext) {
    init_tokio(cx);
    let rt = cx.update(|cx| dbento_app::tokio_bridge::handle(cx));
    let _enter = rt.enter();
    for db in my_servers(&rt) {
        let what = format!("{:?}", db.flavor());
        for sql in [
            "CREATE TABLE t(id int PRIMARY KEY, name varchar(9), note varchar(9))",
            "INSERT INTO t VALUES (1, 'first', 'n'), (2, 'second', 'n')",
        ] {
            rt.block_on(db.scalar(sql));
        }
        let (_dir, spec) = my_spec(&db, "");
        let m = browse_on(cx, spec, RelationRef::new(db.database(), "t"));
        leaves_nothing_to_edit(cx, &m, &TEXTS, &what);
        leaves_nothing_to_edit(cx, &m, &["CREATE TABLE made(id int)"], &what);
        let made = "SELECT count(*) FROM information_schema.tables \
                    WHERE table_schema = database() AND table_name = 'made'";
        assert_eq!(rt.block_on(db.scalar(made)).as_deref(), Some("1"), "{what}");
        swaps(cx, &m, &|sql| rt.block_on(db.scalar(sql)), &what);

        run(cx, &m, "SET autocommit = 0");
        run_table(cx, &m);
        assert!(!m.read_with(cx, |m, _| m.editable()), "{what}: autocommit");
        let ws = m.read_with(cx, |m, _| Arc::clone(&m.spec().workspace));
        reconnect(cx, &m, ws);
        stage(cx, &m);
        // Those rows were read in the block that the setting opened.
        assert!(!m.update(cx, |m, cx| m.save(cx)), "{what}: autocommit");
    }
}

/// A deferred trigger moves the keys at COMMIT, after the rows were read.
#[gpui_kit::test]
fn keys_moved_by_a_postgres_commit_take_no_save(cx: &mut TestAppContext) {
    init_tokio(cx);
    let rt = cx.update(|cx| dbento_app::tokio_bridge::handle(cx));
    let _enter = rt.enter();
    let setup = format!(
        "{PG_T} CREATE TABLE kick(id int); \
         CREATE FUNCTION swaps() RETURNS trigger LANGUAGE plpgsql AS \
         $$ BEGIN UPDATE t SET id = -id; UPDATE t SET id = 3 + id; RETURN NULL; END $$; \
         CREATE CONSTRAINT TRIGGER swaps AFTER INSERT ON kick DEFERRABLE INITIALLY DEFERRED \
         FOR EACH ROW EXECUTE FUNCTION swaps();"
    );
    let (db, _dir, m) = pg_ready(cx, &rt, &setup, "t");
    run(cx, &m, "BEGIN");
    run(cx, &m, "INSERT INTO kick VALUES (1)");
    run_table(cx, &m);
    assert_eq!(name(cx, &m, 0).as_deref(), Some("first"), "not moved yet");
    stage(cx, &m);
    end(cx, &m, true);
    let holds = pg_count(&rt, &db, "SELECT name FROM t WHERE id = 1");
    assert_eq!(holds, "second", "moved");
    refuses(cx, &m, ROWS_FROM_BLOCK, "deferred");
    saves_after_a_run(cx, &m);
    assert_eq!(pg_typed(&rt, &db), "second");
}

/// A tab on `t` of one Postgres database, and its connection moved to another with the same rows
/// that prints dates the other way round.
fn moves_to_dmy(
    cx: &mut TestAppContext,
    rt: &Handle,
    setup: &str,
) -> (
    [PgDb; 2],
    tempfile::TempDir,
    Entity<TabModel>,
    Arc<Workspace>,
) {
    let (a, dir, m) = pg_ready(cx, rt, setup, "t");
    let b = rt.block_on(dbento_testkit::pg_db_at(&a.server_url()));
    let setup = format!(
        "{setup} ALTER DATABASE \"{}\" SET DateStyle = 'SQL, DMY';",
        b.database()
    );
    rt.block_on(async { b.admin().await.batch_execute(&setup).await.unwrap() });
    let toml = format!("dbento = 1\n{}", b.connection_toml("pg", ""));
    std::fs::write(dir.path().join("dbento.toml"), toml).unwrap();
    let ws = Arc::new(Workspace::open(dir.path()).unwrap());
    ([a, b], dir, m, ws)
}

/// Another database may print its keys in another way, so its table is described for itself, and
/// so is one sorted or filtered before it ran again.
#[gpui_kit::test]
fn a_database_with_its_own_date_style_saves_its_own_row(cx: &mut TestAppContext) {
    init_tokio(cx);
    let rt = cx.update(|cx| dbento_app::tokio_bridge::handle(cx));
    let _enter = rt.enter();
    let mut wrong = Vec::new();
    for how in ["run", "sort", "filter"] {
        let ([a, b], _dir, m, ws) = moves_to_dmy(cx, &rt, DATES);
        reconnect(cx, &m, ws);
        match how {
            "sort" => assert!(m.update(cx, |m, cx| m.cycle_sort("id", cx))),
            "filter" => assert!(m.update(cx, |m, cx| m.apply_filter("id IS NOT NULL", cx))),
            _ => run_table(cx, &m),
        }
        wait_real(cx, "the new rows", |cx| {
            m.read_with(cx, |m, _| {
                m.editable() && !m.running() && m.target_pending().is_none()
            })
        });
        assert_eq!(said(cx, &m), None, "{how}: nothing to tell");
        assert_eq!(name(cx, &m, 0).as_deref(), Some("first"), "{how}");
        stage(cx, &m);
        try_save(cx, &m);
        let typed = (pg_typed(&rt, &a), pg_typed(&rt, &b));
        if typed != ("".into(), "first".into()) {
            wrong.push((how, typed));
        }
    }
    assert!(wrong.is_empty(), "{wrong:?}");
}

/// A table described before the connection moved, and shown only after, is described again.
#[gpui_kit::test]
fn a_table_that_waited_over_a_reconnect_saves_its_own_row(cx: &mut TestAppContext) {
    init_tokio(cx);
    let rt = cx.update(|cx| dbento_app::tokio_bridge::handle(cx));
    let _enter = rt.enter();
    let setup =
        format!("{DATES} CREATE TABLE u(LIKE t INCLUDING ALL); INSERT INTO u SELECT * FROM t;");
    let ([_a, b], _dir, m, ws) = moves_to_dmy(cx, &rt, &setup);
    stage(cx, &m);
    m.update(cx, |m, cx| {
        m.load_target(RelationRef::new("public", "u"), cx)
    });
    let asks = |m: &TabModel| {
        (m.discard_question())
            .filter(|q| matches!(q.action, Discard::Open(_)))
            .map(|q| q.id)
    };
    wait_real(cx, "the question", |cx| {
        m.read_with(cx, |m, _| asks(m).is_some())
    });
    reconnect(cx, &m, ws);
    m.update(cx, |m, cx| {
        let id = asks(m).expect("still asks");
        assert!(m.answer_discard(id, true, cx).is_some(), "opens");
    });
    wait_real(cx, "the other table", |cx| {
        m.read_with(cx, |m, _| {
            m.editable() && !m.running() && m.target_pending().is_none()
        })
    });
    stage(cx, &m);
    try_save(cx, &m);
    let typed = "SELECT coalesce(string_agg(name, ','), '') FROM u WHERE note = 'typed'";
    assert_eq!(pg_count(&rt, &b, typed), "first");
}

/// A tab on `t` that asks for the values of a filter's placeholders, as the app does.
fn asking_tab(cx: &mut TestAppContext, spec: RunnerSpec) -> Entity<TabModel> {
    let m = cx.new(|_| TabModel::new(spec));
    cx.update(|cx| {
        cx.subscribe(&m, |m, e: &BrowseEvent, cx| {
            if let BrowseEvent::Run(sql) = e {
                let found = dbento_core::placeholders(dbento_core::Engine::Postgres, sql).unwrap();
                let sql = sql.clone();
                m.update(cx, |m, cx| {
                    if found.is_empty() {
                        m.run(sql, cx);
                    } else {
                        let ask = ParamAsk {
                            sql,
                            start: 0,
                            placeholders: found,
                        };
                        m.ask_params(ask, cx);
                    }
                });
            }
        })
        .detach();
    });
    m.update(cx, |m, cx| {
        m.load_target(RelationRef::new("public", "t"), cx)
    });
    wait_real(cx, "an editable browse", |cx| {
        m.read_with(cx, |m, _| m.editable() && !m.running())
    });
    m
}
/// Runs the table of the second database and saves an edit of its first row there.
fn saves_in_the_second(
    cx: &mut TestAppContext,
    rt: &Handle,
    m: &Entity<TabModel>,
    dbs: [&PgDb; 2],
) {
    run_table(cx, m);
    assert_eq!(name(cx, m, 0).as_deref(), Some("first"), "the rows");
    stage(cx, m);
    try_save(cx, m);
    let typed = dbs.map(|db| pg_typed(rt, db));
    assert_eq!(typed, [String::new(), "first".into()], "[before, now]");
}

/// A filter whose values were asked for and not given puts back the browse before it, which was
/// described for the connection before.
#[gpui_kit::test]
fn a_filter_given_up_after_a_reconnect_saves_its_own_row(cx: &mut TestAppContext) {
    init_tokio(cx);
    let rt = cx.update(|cx| dbento_app::tokio_bridge::handle(cx));
    let _enter = rt.enter();
    let ([a, b], _dir, other, ws) = moves_to_dmy(cx, &rt, DATES);
    let m = asking_tab(cx, other.read_with(cx, |m, _| m.spec().clone()));
    assert!(m.update(cx, |m, cx| m.apply_filter("name <> $1", cx)));
    cx.run_until_parked();
    assert!(m.read_with(cx, |m, _| m.params_ask().is_some()), "asks");
    reconnect(cx, &m, ws);
    m.update(cx, |m, cx| m.answer_params(None, cx));
    saves_in_the_second(cx, &rt, &m, [&a, &b]);
}

/// So does a filter that waited on a table which then did not open.
#[gpui_kit::test]
fn a_filter_lost_with_a_table_over_a_reconnect_saves_its_own_row(cx: &mut TestAppContext) {
    init_tokio(cx);
    let rt = cx.update(|cx| dbento_app::tokio_bridge::handle(cx));
    let _enter = rt.enter();
    let ([a, b], _dir, m, ws) = moves_to_dmy(cx, &rt, DATES);
    let admin = rt.block_on(b.admin());
    let does = |sql: &str| rt.block_on(admin.batch_execute(sql)).unwrap();
    does("ALTER TABLE t RENAME TO gone");
    m.update(cx, |m, cx| {
        let hop = Browse::new(Some("id IS NOT NULL".into()), None);
        m.load_target_browse(RelationRef::new("public", "t"), hop, cx);
        m.stay_if_unfound();
        assert!(m.apply_filter("name <> 'x'", cx), "changes the filter");
    });
    m.update(cx, |m, cx| drop(m.reconnect(ws, cx)));
    wait_real(cx, "the failure", |cx| {
        m.read_with(cx, |m, _| !m.running() && m.target_pending().is_none())
    });
    does("ALTER TABLE gone RENAME TO t");
    saves_in_the_second(cx, &rt, &m, [&a, &b]);
}
