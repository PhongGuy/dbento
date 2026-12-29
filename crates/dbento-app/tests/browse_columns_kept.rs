//! Column filters across Back and Forward, followed keys and a restart.
use crate::support::filter::{conditions, landed};
use crate::support::{Opened, label_of, launched, present, wait_real};
use dbento_app::app::{AppPaths, SavedState};
use dbento_app::launch::Target;
use dbento_app::persist::{load_json, save_json};
use dbento_app::schema_tree::select_sql;
use dbento_app::shell::Shell;
use dbento_app::tab_model::TabModel;
use dbento_core::{Browse, ColumnFilter, Engine, RelationKind, RelationRef, Sort};
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{AnyWindowHandle, AppContext as _, Entity, TestAppContext, Window};

const T: &str = "CREATE TABLE a(id INTEGER PRIMARY KEY, name TEXT); \
                 INSERT INTO a VALUES (1, 'ann'), (2, 'bob'), (3, 'Joanna'); \
                 CREATE TABLE b(id INTEGER PRIMARY KEY, a_id INTEGER REFERENCES a(id)); \
                 INSERT INTO b VALUES (1, 1), (2, 2);";

fn a(cx: &mut TestAppContext) -> Opened {
    let o = launched(cx, T, "");
    o.open_relation(cx, "a", RelationKind::Table);
    landed(cx, &o, 3);
    o
}
fn filter(cx: &mut TestAppContext, o: &Opened, column: &str, text: &str, rows: u64) {
    o.model(cx).update(cx, |m, cx| {
        m.set_column_draft(column, text, cx);
        assert!(m.apply_filters("", cx), "{column} {text}: applies");
    });
    landed(cx, o, rows);
}
fn shell<R>(
    cx: &mut TestAppContext,
    o: &Opened,
    f: impl FnOnce(&mut Shell, &mut Window, &mut gpui_kit::Context<Shell>) -> R,
) -> R {
    let shell = o.shell.clone();
    let r = cx
        .update_window(o.win, |_, w, cx| shell.update(cx, |s, cx| f(s, w, cx)))
        .unwrap();
    cx.run_until_parked();
    r
}
fn follow(cx: &mut TestAppContext, o: &Opened, table: &str, filter: &str) {
    let rel = RelationRef::new("main", table);
    assert!(
        shell(cx, o, |s, w, cx| {
            s.open_filtered("lite", &rel, filter.to_owned(), w, cx)
        }),
        "the follow opens"
    );
}

#[gpui_kit::test]
fn a_followed_key_starts_without_the_filters_and_back_restores_them(cx: &mut TestAppContext) {
    let o = a(cx);
    filter(cx, &o, "name", "ann", 2);
    follow(cx, &o, "a", "id = 2");
    landed(cx, &o, 1);
    assert_eq!(conditions(cx, &o), [""; 0]);
    assert!(shell(cx, &o, |s, w, cx| s.nav_back(w, cx)));
    landed(cx, &o, 2);
    assert_eq!(conditions(cx, &o), ["name ann"]);
    assert!(shell(cx, &o, |s, w, cx| s.nav_forward(w, cx)));
    landed(cx, &o, 1);
    assert_eq!(conditions(cx, &o), [""; 0]);
}

fn restart(cx: &mut TestAppContext, o: &Opened) -> (AnyWindowHandle, Entity<Shell>) {
    let target = Target::Workspace(o.fx.dir.path().into());
    let services = crate::support::services(o.files.path());
    let (win, shell) = crate::support::start(cx, services, Some(target)).unwrap();
    assert!(present(cx, win, "connection-list"), "the workspace opens");
    (win, shell)
}
fn run_all(cx: &mut TestAppContext, win: AnyWindowHandle, shell: &Entity<Shell>, rows: u64) {
    cx.update_window(win, |_, w, cx| w.click("run-all", cx))
        .unwrap();
    cx.run_until_parked();
    let model = shell.read_with(cx, |s, cx| s.tab().unwrap().read(cx).model().clone());
    wait_real(cx, "the restored rows", |cx| {
        model.read_with(cx, |m, _| {
            m.browse_result() && !m.running() && m.results()[0].store.rows() == rows
        })
    });
}

#[gpui_kit::test]
fn a_restart_brings_the_column_filters_back(cx: &mut TestAppContext) {
    let o = a(cx);
    filter(cx, &o, "name", "ann", 2);
    let (win, shell) = restart(cx, &o);
    run_all(cx, win, &shell, 2);
    let model = shell.read_with(cx, |s, cx| s.tab().unwrap().read(cx).model().clone());
    assert_eq!(
        model.read_with(cx, |m, _| m.column_field("name").0.to_owned()),
        "ann"
    );
}

/// Saves one table tab with this browse as the only session.
fn write_session(o: &Opened, browse: serde_json::Value) {
    let path = AppPaths::in_dir(o.files.path()).state;
    let mut state = load_json::<SavedState>(&path).value;
    let table = serde_json::json!({ "schema": "main", "name": "a", "browse": browse });
    let tab = serde_json::json!({ "connection": "lite", "draft": "d1", "table": table });
    let raw = serde_json::json!({ "workspace": o.fx.ws.dir(), "tabs": [tab], "active": 0 });
    state.sessions = vec![serde_json::from_value(raw).unwrap()];
    save_json(&path, &state).unwrap();
}

#[gpui_kit::test]
fn a_saved_filter_that_no_longer_fits_holds_the_table_and_names_it(cx: &mut TestAppContext) {
    for (column, text, reason) in [
        ("email", "x", "no column email to filter (typed: x)"),
        (
            "id",
            "1) OR (1=1",
            "the filter on id: this column holds numbers (typed: 1) OR (1=1)",
        ),
    ] {
        let o = launched(cx, T, "");
        let columns = serde_json::json!([
            { "column": "name", "text": "ann" },
            { "column": column, "text": text },
        ]);
        write_session(
            &o,
            serde_json::json!({ "filter": null, "sort": null, "columns": columns }),
        );
        let (win, shell) = restart(cx, &o);
        let model = run_held(cx, win, &shell);
        model.read_with(cx, |m, _| {
            assert_eq!(m.column_filters().len(), 2, "{column}: every filter stays");
        });
        assert_eq!(
            label_of(cx, win, "browse-filter-error").as_deref(),
            Some(reason)
        );
    }
}

/// Presses Run All on a restored tab and waits until it holds, with no rows.
fn run_held(
    cx: &mut TestAppContext,
    win: AnyWindowHandle,
    shell: &Entity<Shell>,
) -> Entity<TabModel> {
    let model = shell.read_with(cx, |s, cx| s.tab().unwrap().read(cx).model().clone());
    assert_eq!(
        model.read_with(cx, |m, _| m.run_id()),
        0,
        "a restore runs nothing"
    );
    cx.update_window(win, |_, w, cx| w.click("run-all", cx))
        .unwrap();
    wait_real(cx, "the refusal or a run", |cx| {
        model.read_with(cx, |m, _| {
            m.filter_error().is_some() || !m.results().is_empty()
        })
    });
    assert!(
        model.read_with(cx, |m, _| m.results().is_empty()),
        "no rows show"
    );
    model
}

#[gpui_kit::test]
fn back_to_another_table_restores_its_filters(cx: &mut TestAppContext) {
    let o = a(cx);
    filter(cx, &o, "name", "ann", 2);
    follow(cx, &o, "b", "a_id = 2");
    landed(cx, &o, 1);
    assert_eq!(conditions(cx, &o), [""; 0]);
    assert!(shell(cx, &o, |s, w, cx| s.nav_back(w, cx)));
    landed(cx, &o, 2);
    assert_eq!(conditions(cx, &o), ["name ann"]);
}

// The pane was closed meanwhile, and only the pane can say why.
#[gpui_kit::test]
fn back_to_a_table_that_lost_the_column_says_so_and_shows_no_rows(cx: &mut TestAppContext) {
    let o = a(cx);
    filter(cx, &o, "name", "ann", 2);
    follow(cx, &o, "b", "a_id = 2");
    landed(cx, &o, 1);
    let m = o.model(cx);
    assert!(m.update(cx, |m, cx| m.close_result(0, cx) && m.pane_closed()));
    crate::support::exec(&o.fx, "ALTER TABLE a RENAME COLUMN name TO label");
    assert!(shell(cx, &o, |s, w, cx| s.nav_back(w, cx)));
    wait_real(cx, "the refusal or a run", |cx| {
        m.read_with(cx, |m, _| {
            m.filter_error().is_some() || m.results().iter().any(|r| !r.closed)
        })
    });
    assert!(
        m.read_with(cx, |m, _| m.results().is_empty()),
        "no rows show"
    );
    assert_eq!(
        label_of(cx, o.win, "browse-filter-error").as_deref(),
        Some("no column name to filter (typed: ann)")
    );
}

// The column is renamed before the followed key describes the table again, so the walk back
// within the same table knows that the recorded filter has no column.
#[gpui_kit::test]
fn back_within_a_table_that_lost_the_column_holds_unless_edits_are_staged(cx: &mut TestAppContext) {
    for staged in [false, true] {
        let o = a(cx);
        filter(cx, &o, "name", "ann", 2);
        crate::support::exec(&o.fx, "ALTER TABLE a RENAME COLUMN name TO label");
        follow(cx, &o, "a", "id = 2");
        landed(cx, &o, 1);
        let m = o.model(cx);
        // A staged edit clears the history once the shell hears of it, so only a step taken in
        // the same update still finds a hop to walk to.
        assert!(
            shell(cx, &o, |s, w, cx| {
                if staged {
                    assert!(m.update(cx, |m, cx| m.stage_cell(0, 1, "z", cx)), "stages");
                }
                s.nav_back(w, cx)
            }),
            "steps back"
        );
        wait_real(cx, "the refusal", |cx| {
            m.read_with(cx, |m, _| m.filter_error().is_some())
        });
        assert_eq!(
            label_of(cx, o.win, "browse-filter-error").as_deref(),
            Some("no column name to filter (typed: ann)")
        );
        m.read_with(cx, |m, _| {
            assert_eq!(m.deferred_target().is_some(), !staged);
            assert_eq!(m.edits().len(), usize::from(staged), "the edit stays");
            let rows = m.results().first().map(|r| r.store.rows());
            assert_eq!(rows, staged.then_some(1));
        });
        let held = if staged { vec![] } else { vec!["name ann"] };
        assert_eq!(conditions(cx, &o), held);
    }
}

const HELD: &str = "no column gone to filter (typed: x)";
/// A restored tab on `a` with a WHERE text, a sort, one good filter and one that has no column.
fn held_session(cx: &mut TestAppContext) -> Opened {
    let o = launched(cx, T, "");
    write_session(
        &o,
        serde_json::json!({
            "filter": "id > 0",
            "sort": { "column": "name", "descending": true },
            "columns": [
                { "column": "name", "text": "ann" },
                { "column": "gone", "text": "x" },
            ],
        }),
    );
    o
}

#[gpui_kit::test]
fn a_held_tab_keeps_every_filter_over_a_restart_and_holds_again(cx: &mut TestAppContext) {
    let o = held_session(cx);
    for start in ["first", "second"] {
        let (win, shell) = restart(cx, &o);
        let model = shell.read_with(cx, |s, cx| s.tab().unwrap().read(cx).model().clone());
        let reason = model.read_with(cx, |m, _| m.filter_error().map(str::to_owned));
        assert_eq!(reason, None, "{start}: the reason is not saved");
        let model = run_held(cx, win, &shell);
        model.read_with(cx, |m, _| {
            assert_eq!(m.filter_error(), Some(HELD), "{start}");
            let b = m.browse_settings().unwrap();
            assert_eq!(b.filter.as_deref(), Some("id > 0"), "{start}");
            assert_eq!(b.sort, Some(Sort::new("name", true)), "{start}");
            let columns = [
                ColumnFilter::new("name", "ann"),
                ColumnFilter::new("gone", "x"),
            ];
            assert_eq!(b.columns, columns, "{start}");
        });
        cx.run_until_parked();
    }
}

#[gpui_kit::test]
fn typing_in_a_held_tab_ends_the_browse_and_run_runs_that_text(cx: &mut TestAppContext) {
    let o = held_session(cx);
    let (win, shell) = restart(cx, &o);
    let model = run_held(cx, win, &shell);
    let editor = shell.read_with(cx, |s, cx| s.tab().unwrap().read(cx).editor().clone());
    cx.update_window(win, |_, w, cx| {
        editor.update(cx, |e, cx| e.focus(w, cx));
        w.press("ctrl-a", cx);
        w.input("SELECT 7", cx);
    })
    .unwrap();
    cx.run_until_parked();
    model.read_with(cx, |m, _| {
        assert!(m.browse_settings().is_none() && m.column_filters().is_empty());
        assert_eq!(m.filter_error(), None);
    });
    cx.update_window(win, |_, w, cx| w.click("run-all", cx))
        .unwrap();
    wait_real(cx, "the typed statement", |cx| {
        model.read_with(cx, |m, _| {
            !m.running() && m.results().first().is_some_and(|r| r.store.end().is_some())
        })
    });
    model.read_with(cx, |m, _| {
        assert_eq!(m.results()[0].sql.trim(), "SELECT 7");
        assert_eq!(m.results()[0].store.rows(), 1);
    });
}

// A session written before column filters were saved has no list of them.
#[gpui_kit::test]
fn a_session_saved_without_column_filters_still_loads(cx: &mut TestAppContext) {
    let o = launched(cx, T, "");
    write_session(&o, serde_json::json!({ "filter": "id > 1", "sort": null }));
    let (win, shell) = restart(cx, &o);
    run_all(cx, win, &shell, 2);
    let model = shell.read_with(cx, |s, cx| s.tab().unwrap().read(cx).model().clone());
    model.read_with(cx, |m, _| {
        assert!(m.column_filters().is_empty());
        assert_eq!(
            m.browse_settings().unwrap().filter.as_deref(),
            Some("id > 1")
        );
    });
}

/// What the state file holds of the active tab: its table, and the browse's WHERE text and columns.
type Saved = (String, Option<(Option<String>, Vec<(String, String)>)>);
fn saved(cx: &mut TestAppContext, o: &Opened) -> Saved {
    cx.run_until_parked();
    let state = load_json::<SavedState>(&AppPaths::in_dir(o.files.path()).state).value;
    let session = &state.sessions[0];
    let table = session.tabs[session.active.unwrap()].table.clone().unwrap();
    let browse = table.browse.map(|b| {
        let columns = b.columns.into_iter().map(|c| (c.column, c.text));
        (b.filter, columns.collect())
    });
    (table.name, browse)
}
/// Filters `a` by its column name and its WHERE bar.
fn filter_both(cx: &mut TestAppContext, o: &Opened) {
    o.model(cx).update(cx, |m, cx| {
        let columns = vec![ColumnFilter::new("name", "ann")];
        assert!(m.replace_filters("id > 0", columns, cx), "applies");
    });
    landed(cx, o, 2);
}
/// Points the tab at `table` without a filter, as opening it there would.
fn point(cx: &mut TestAppContext, o: &Opened, table: &str) {
    let tab = o.shell.read_with(cx, |s, _| s.tab().unwrap().clone());
    let rel = RelationRef::new("main", table);
    cx.update_window(o.win, |_, w, cx| {
        tab.update(cx, |t, cx| {
            t.set_origin(rel.clone());
            t.set_sql(&select_sql(Engine::Sqlite, &rel), w, cx);
            t.mark_saved(cx);
            t.model().clone().update(cx, |m, cx| m.load_target(rel, cx));
        })
    })
    .unwrap();
}

#[gpui_kit::test]
fn a_table_that_fails_to_load_is_saved_without_the_filters_before(cx: &mut TestAppContext) {
    for table in ["gone", "a"] {
        let o = a(cx);
        filter_both(cx, &o);
        crate::support::exec(&o.fx, "DROP TABLE b; ALTER TABLE a RENAME TO moved;");
        point(cx, &o, table);
        let m = o.model(cx);
        let plain = select_sql(Engine::Sqlite, &RelationRef::new("main", table));
        wait_real(cx, "the plain query", |cx| {
            m.read_with(cx, |m, _| {
                !m.running() && m.results().first().is_some_and(|r| r.sql == plain)
            })
        });
        assert_eq!(saved(cx, &o), (table.to_owned(), None));
    }
}

#[gpui_kit::test]
fn a_table_that_lands_under_staged_edits_is_saved_with_its_own_filters(cx: &mut TestAppContext) {
    let on_a = (
        "a".to_owned(),
        Some((
            Some("id > 0".to_owned()),
            vec![("name".to_owned(), "ann".to_owned())],
        )),
    );
    let on_b = (
        "b".to_owned(),
        Some((Some("a_id = 2".to_owned()), Vec::new())),
    );
    for discard in [false, true] {
        // The first follow opens the preview the next one loads into.
        let o = launched(cx, T, "");
        o.open_relation(cx, "b", RelationKind::Table);
        landed(cx, &o, 2);
        follow(cx, &o, "a", "id > 0");
        landed(cx, &o, 3);
        filter_both(cx, &o);
        assert_eq!(saved(cx, &o), on_a);
        let m = o.model(cx);
        // Staged between the hop and the landing: before the hop it would pin the preview.
        shell(cx, &o, |s, w, cx| {
            let b = RelationRef::new("main", "b");
            s.open_filtered("lite", &b, "a_id = 2".to_owned(), w, cx);
            assert!(m.update(cx, |m, cx| m.stage_cell(0, 1, "z", cx)), "stages");
        });
        wait_real(cx, "the question", |cx| {
            m.read_with(cx, |m, _| m.discard_question().is_some())
        });
        // Showing the tab again saves the session while the question stands.
        shell(cx, &o, |s, w, cx| s.activate(1, w, cx));
        assert_eq!(saved(cx, &o), on_b, "on its way to b");
        assert_eq!(conditions(cx, &o), ["name ann"], "the rows are still a's");
        let q = m.read_with(cx, |m, _| m.discard_question().unwrap().id);
        m.update(cx, |m, cx| m.answer_discard(q, discard, cx));
        if discard {
            landed(cx, &o, 1);
            assert_eq!(conditions(cx, &o), [""; 0]);
        }
        cx.run_until_parked();
        let (table, sql) = o.shell.read_with(cx, |s, cx| {
            let t = s.tab().unwrap().read(cx);
            (t.origin().unwrap().name().to_owned(), t.sql(cx))
        });
        let want = if discard { &on_b } else { &on_a };
        assert_eq!(&saved(cx, &o), want);
        assert_eq!(table, want.0);
        assert_eq!(
            sql,
            m.read_with(cx, |m, _| m.browse().unwrap().sql().to_owned())
        );
        assert_eq!(
            m.read_with(cx, |m, _| m.edits().len()),
            usize::from(!discard)
        );
    }
}

/// Keeps every read of the file waiting until dropped.
fn gate(o: &Opened) -> rusqlite::Connection {
    let c = rusqlite::Connection::open(o.fx.dir.path().join("data/app.db")).unwrap();
    c.execute_batch("BEGIN EXCLUSIVE").unwrap();
    c
}
/// While `b` is on its way: the title, the text and the saved session are all of `b`.
fn assert_all_of_b(cx: &mut TestAppContext, o: &Opened, when: &str) {
    let pending = o
        .model(cx)
        .read_with(cx, |m, _| m.target_pending().cloned());
    assert_eq!(pending, Some(RelationRef::new("main", "b")), "{when}");
    let (title, sql) = o.shell.read_with(cx, |s, cx| {
        let t = s.tab().unwrap().read(cx);
        (t.title(), t.sql(cx))
    });
    assert_eq!(title, "main.b", "{when}");
    let words: Vec<&str> = sql.split_whitespace().collect();
    assert!(
        words.join(" ").ends_with(" b") || words.join(" ").ends_with(".b"),
        "{when}: {sql}"
    );
    // Showing the tab again saves the session.
    shell(cx, o, |s, w, cx| s.activate(0, w, cx));
    assert_eq!(
        saved(cx, o),
        ("b".to_owned(), Some((None, Vec::new()))),
        "{when}"
    );
    let (text, sort) = saved_text(cx, o);
    assert_eq!(text, sql, "{when}: the saved text");
    assert_eq!(sort, None, "{when}: the saved sort");
}
/// The browse text and the sorted column the state file holds of the only tab.
fn saved_text(cx: &mut TestAppContext, o: &Opened) -> (String, Option<String>) {
    cx.run_until_parked();
    let state = load_json::<SavedState>(&AppPaths::in_dir(o.files.path()).state).value;
    let table = state.sessions[0].tabs[0].table.clone().unwrap();
    let browse = table.browse.unwrap();
    (browse.sql.unwrap(), browse.sort.map(|s| s.column))
}

const ON_A: &str = "SELECT *\nFROM main.a\n";

#[gpui_kit::test]
fn a_session_saved_on_the_way_holds_one_table(cx: &mut TestAppContext) {
    for way in ["held back", "prompt"] {
        let o = a(cx);
        let m = o.model(cx);
        m.update(cx, |m, cx| m.set_sort(Some(Sort::new("name", true)), cx));
        landed(cx, &o, 3);
        filter(cx, &o, "name", "ann", 2);
        let held = if way == "held back" {
            let held = gate(&o);
            // A change made while the table reloads lands with it.
            m.update(cx, |m, cx| {
                let same = m.browse_settings().unwrap();
                m.load_target_browse(RelationRef::new("main", "a"), same, cx);
                m.set_column_draft("name", "bob", cx);
                assert!(m.apply_filters("id > 0", cx));
            });
            held
        } else {
            m.update(cx, |m, cx| {
                m.set_column_draft("name", "bob", cx);
                assert!(m.apply_filters("id = ?", cx));
            });
            wait_real(cx, "the prompt for values", |cx| {
                m.read_with(cx, |m, _| m.params_ask().is_some())
            });
            gate(&o)
        };
        shell(cx, &o, |s, w, cx| s.activate(0, w, cx));
        let (filter, name) = match way {
            "held back" => (Some("id > 0".to_owned()), "bob"),
            _ => (None, "ann"),
        };
        let columns = vec![("name".to_owned(), name.to_owned())];
        let where_text = filter.clone();
        assert_eq!(
            saved(cx, &o),
            ("a".to_owned(), Some((filter, columns))),
            "{way}"
        );
        let (text, sort) = saved_text(cx, &o);
        assert!(text.starts_with(ON_A), "{way}: {text}");
        assert!(text.contains(&format!("'%{name}%'")), "{way}: {text}");
        assert_eq!(text.contains("id > 0"), where_text.is_some(), "{way}");
        assert!(text.contains("ORDER BY name DESC"), "{way}: {text}");
        assert_eq!(sort.as_deref(), Some("name"), "{way}");
        point(cx, &o, "b");
        assert_all_of_b(cx, &o, way);
        drop(held);
        landed(cx, &o, 2);
        assert_eq!(saved(cx, &o), ("b".to_owned(), Some((None, Vec::new()))));
        assert!(saved_text(cx, &o).0.starts_with("SELECT *\nFROM main.b\n"));
    }
}

#[gpui_kit::test]
fn a_held_tab_is_saved_with_the_text_of_its_own_filters(cx: &mut TestAppContext) {
    let o = a(cx);
    filter(cx, &o, "name", "ann", 2);
    let m = o.model(cx);
    crate::support::exec(&o.fx, "ALTER TABLE a RENAME COLUMN name TO label");
    m.update(cx, |m, cx| {
        let same = m.browse_settings().unwrap();
        m.load_target_browse(RelationRef::new("main", "a"), same, cx);
    });
    wait_real(cx, "the refusal", |cx| {
        m.read_with(cx, |m, _| m.filter_error().is_some())
    });
    let ann = vec![("name".to_owned(), "ann".to_owned())];
    assert_eq!(saved(cx, &o), ("a".to_owned(), Some((None, ann))));
    let (text, _) = saved_text(cx, &o);
    assert!(text.starts_with(ON_A) && text.contains("'%ann%'"), "{text}");
    // The refused WHERE text keeps the tab held once the column filter is gone.
    m.update(cx, |m, cx| {
        assert!(!m.apply_filters("id > 0) OR (id < 9", cx));
        m.clear_column_filters(cx);
    });
    assert_eq!(saved(cx, &o), ("a".to_owned(), Some((None, Vec::new()))));
    let (text, _) = saved_text(cx, &o);
    assert_eq!(
        text,
        select_sql(Engine::Sqlite, &RelationRef::new("main", "a"))
    );
}

#[gpui_kit::test]
fn a_commit_on_the_way_to_another_table_keeps_that_tables_text(cx: &mut TestAppContext) {
    let o = a(cx);
    filter_both(cx, &o);
    let m = o.model(cx);
    assert!(m.update(cx, |m, cx| m.stage_cell(0, 1, "z", cx)), "stages");
    assert!(m.update(cx, |m, cx| m.save(cx)), "saves");
    crate::support::wait_prompt(cx, &m);
    m.update(cx, |m, cx| m.commit(cx));
    // The tab hears of the commit only after it is on its way to b.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while o.fx.count("SELECT count(*) FROM a WHERE name = 'z'") == 0 {
        assert!(std::time::Instant::now() < deadline, "the commit lands");
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    let held = gate(&o);
    point(cx, &o, "b");
    crate::support::wait_idle(cx, &m);
    assert_all_of_b(cx, &o, "after the commit");
    drop(held);
    landed(cx, &o, 2);
    assert_eq!(saved(cx, &o), ("b".to_owned(), Some((None, Vec::new()))));
}

#[gpui_kit::test]
fn typing_kept_back_on_the_way_to_another_table_keeps_that_tables_text(cx: &mut TestAppContext) {
    let o = a(cx);
    filter_both(cx, &o);
    let m = o.model(cx);
    assert!(m.update(cx, |m, cx| m.stage_cell(0, 1, "z", cx)), "stages");
    let held = gate(&o);
    point(cx, &o, "b");
    let editor = o
        .shell
        .read_with(cx, |s, cx| s.tab().unwrap().read(cx).editor().clone());
    cx.update_window(o.win, |_, w, cx| {
        editor.update(cx, |e, cx| e.focus(w, cx));
        w.input("x", cx);
    })
    .unwrap();
    assert!(present(cx, o.win, "confirm-dialog"), "typing asks");
    cx.update_window(o.win, |_, w, cx| w.click("discard-keep", cx))
        .unwrap();
    cx.run_until_parked();
    assert_all_of_b(cx, &o, "after Keep");
    drop(held);
    wait_real(cx, "b's own question", |cx| {
        m.read_with(cx, |m, _| m.discard_question().is_some())
    });
}

#[gpui_kit::test]
fn a_tab_left_out_keeps_its_filters_until_its_connection_is_back(cx: &mut TestAppContext) {
    let o = a(cx);
    filter(cx, &o, "name", "ann", 2);
    let model = o.model(cx);
    model.update(cx, |m, cx| {
        assert!(m.apply_filter("id < 3", cx), "the WHERE text applies");
    });
    landed(cx, &o, 1);
    model.update(cx, |m, cx| m.set_sort(Some(Sort::new("name", true)), cx));
    landed(cx, &o, 1);
    let session = || {
        let state: SavedState = load_json(&AppPaths::in_dir(o.files.path()).state).value;
        state.session(o.fx.ws.dir()).cloned().unwrap()
    };
    let want = session().tabs[0].clone();
    let browse = want.table.as_ref().and_then(|t| t.browse.as_ref()).unwrap();
    let column = |c: &dbento_app::app::ColumnFilterSaved| (c.column.clone(), c.text.clone());
    let columns: Vec<_> = browse.columns.iter().map(column).collect();
    assert_eq!(columns, [("name".to_owned(), "ann".to_owned())]);
    assert_eq!(browse.filter.as_deref(), Some("id < 3"));
    let sort = browse.sort.as_ref().map(|s| (&*s.column, s.descending));
    assert_eq!(sort, Some(("name", true)));

    let toml = o.fx.dir.path().join("dbento.toml");
    let declared = std::fs::read_to_string(&toml).unwrap();
    let renamed = declared.replace("[connections.lite]", "[connections.other]");
    std::fs::write(&toml, renamed).unwrap();
    // The second start reads what the first one wrote, and a tab opened there saves once more.
    for start in ["first", "second"] {
        let (win, shell) = restart(cx, &o);
        assert!(shell.read_with(cx, |s, _| s.tabs().is_empty()), "{start}");
        cx.update_window(win, |_, w, cx| {
            shell.update(cx, |s, cx| {
                s.open_connection_named("other", w, cx);
                s.close_tab_at(0, w, cx);
            })
        })
        .unwrap();
        cx.run_until_parked();
        let left: Vec<_> = session().left_out.into_iter().map(|l| l.tab).collect();
        assert_eq!(left, std::slice::from_ref(&want), "{start}");
    }

    std::fs::write(&toml, declared).unwrap();
    let (win, shell) = restart(cx, &o);
    assert_eq!(session().tabs, [want]);
    assert!(session().left_out.is_empty(), "no longer carried");
    run_all(cx, win, &shell, 1);
    let model = shell.read_with(cx, |s, cx| s.tab().unwrap().read(cx).model().clone());
    let browsed = model.read_with(cx, |m, _| m.browse_settings()).unwrap();
    let want = Browse::new(Some("id < 3".into()), Some(Sort::new("name", true)))
        .with_columns(vec![ColumnFilter::new("name", "ann")]);
    assert_eq!(browsed, want);
}
