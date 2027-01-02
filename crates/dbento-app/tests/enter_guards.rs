//! Enter alone never confirms a question that guards data, a secret or a write: neither on the
//! first frame that shows the question, before its safe button takes the focus, nor once it has,
//! nor after a click has taken the focus away again.
use std::cell::{Cell, RefCell};
use std::path::Path;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::support::team::{TeamFx, TeamStarted, touch, write};
use crate::support::{
    Opened, Started, TREE, app_sqlite, exec, file_opened, files_changed, fill, form, gear,
    label_of, launched, open_connection_row, open_saved, opened, present, rewrite, right_click,
    started, started_custom, tab_sql, wait_idle, wait_real, wait_unlocked,
};
use crate::{
    approvals, at_stake, edit_discard, file_unlock, host_key_prompt, import_dialog, left_tabs,
    open_field_asks, quit_ask, rename_secret, support, team_conflict, team_deletes, team_held_back,
    txn_prompts,
};
use dbento_app::confirm::{self, Ask};
use dbento_app::connection_dialog::Field;
use dbento_app::explorer::{connection_id, folder_id};
use dbento_app::host_keys::host_key_ask;
use dbento_app::import_data;
use dbento_app::palette::PaletteCommand;
use dbento_app::query_tab::{QueryTabEvent, analyze_ask, commit_ask};
use dbento_app::rename_secret::{Held, move_ask, waits_ask};
use dbento_app::runner::Event;
use dbento_app::shell::Shell;
use dbento_app::tab_model::TabModel;
use dbento_core::{
    Edit, Engine, EnvTargets, MemoryEnvTargets, RelationKind, RelationRef, SecretRename,
    TargetDigest, Unguarded, secret_renames,
};
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{
    AnyWindowHandle, App, AppContext as _, Context, ElementId, Entity, Focusable as _, Pixels,
    Point, Subscription, TestAppContext, Window, point, px,
};

const T: &str =
    "CREATE TABLE t(id INTEGER PRIMARY KEY, name TEXT); INSERT INTO t VALUES (1, 'a'), (2, 'b');";
/// Effect rounds to look for the question in; it opens within a few of the act that asks.
const ROUNDS: usize = 50;
/// A point on the title bar, from the window's top left corner.
const IN_BAR: Point<Pixels> = point(px(300.), px(10.));
/// A point on the SQL of a question, from its box's top left corner.
const IN_SQL: Point<Pixels> = point(px(40.), px(16.));
/// How long work on another thread gets to show up.
const LATE: Duration = Duration::from_millis(750);

/// Presses Enter on the first frame that paints `button`. The app's own focus of the safe button
/// is queued by that frame, so it has not run yet.
#[derive(Clone)]
struct FirstFrame {
    win: AnyWindowHandle,
    button: &'static str,
    looking: Rc<Cell<bool>>,
    pressed: Rc<Cell<bool>>,
}
impl FirstFrame {
    fn look(&self, cx: &mut App) {
        if !self.pressed.get() && !self.looking.replace(true) {
            self.round(ROUNDS, cx);
        }
    }
    fn round(&self, left: usize, cx: &mut App) {
        let this = self.clone();
        cx.defer(move |cx| {
            let hit = this.win.update(cx, |_, w, cx| {
                w.render_frame(cx);
                let shown = w.try_find(this.button).is_some();
                if shown {
                    this.pressed.set(true);
                    w.press("enter", cx);
                }
                shown
            });
            if left == 0 || matches!(hit, Ok(true)) {
                this.looking.set(false);
            } else {
                this.round(left - 1, cx);
            }
        });
    }
}

/// How a test opens its question, so that Enter can land on the question's first frame.
struct Opening {
    first: Option<FirstFrame>,
    win: AnyWindowHandle,
    watched: RefCell<Vec<Subscription>>,
}
impl Opening {
    /// Runs the act that asks.
    fn act(&self, cx: &mut TestAppContext, f: impl FnOnce(&mut Window, &mut App)) {
        cx.update_window(self.win, |_, w, cx| {
            if let Some(first) = &self.first {
                first.look(cx);
            }
            f(w, cx);
        })
        .unwrap();
        cx.run_until_parked();
    }
    fn click(&self, cx: &mut TestAppContext, id: impl Into<ElementId>) {
        let id = id.into();
        self.act(cx, |w, cx| w.click(id, cx));
    }
    fn shell(
        &self,
        cx: &mut TestAppContext,
        shell: &Entity<Shell>,
        f: impl FnOnce(&mut Shell, &mut Window, &mut Context<Shell>),
    ) {
        self.act(cx, |w, cx| shell.update(cx, |s, cx| f(s, w, cx)));
    }
    /// For a question that opens later, as `entity` changes.
    fn watch<T: 'static>(&self, cx: &mut TestAppContext, entity: &Entity<T>) {
        if let Some(first) = self.first.clone() {
            let sub = cx.update(|cx| cx.observe(entity, move |_, cx| first.look(cx)));
            self.watched.borrow_mut().push(sub);
        }
    }
}

fn press_enter(cx: &mut TestAppContext, win: AnyWindowHandle) {
    cx.update_window(win, |_, w, cx| w.press("enter", cx))
        .unwrap();
    cx.run_until_parked();
}

/// When Enter meets the question.
#[derive(Clone, Copy, PartialEq)]
enum Meets {
    FirstFrame,
    /// Once the safe button has the focus.
    Settled,
    /// After a click on the window's title bar, which gives the focus to the dialog itself. Its
    /// text cannot: the surface shields the dialog from the click.
    BarClicked,
    /// After a click in the SQL it shows, which takes the focus without answering to Enter.
    SqlClicked,
}
impl Meets {
    fn name(self) -> &'static str {
        match self {
            Meets::FirstFrame => "first frame",
            Meets::Settled => "settled",
            Meets::BarClicked => "title bar clicked",
            Meets::SqlClicked => "SQL clicked",
        }
    }
}

/// Clicks at `at` in the element `on` of the dialog that holds `button`, and checks that the
/// focus leaves the buttons, so Enter gets the dialog's default answer.
fn click_away(
    cx: &mut TestAppContext,
    win: AnyWindowHandle,
    button: &'static str,
    on: &'static str,
    at: Point<Pixels>,
) {
    let safe = cx
        .update_window(win, |_, w, cx| {
            w.render_frame(cx);
            let path = w.find(button).path().to_vec();
            let dialog = path
                .into_iter()
                .rfind(|id| matches!(id, ElementId::NamedInteger(n, _) if n == "dialog-instance"))
                .expect("a dialog around the button");
            let safe = w.focused(cx).expect("the safe button's focus");
            w.within(dialog).click_at(on, at, cx);
            safe
        })
        .unwrap();
    cx.run_until_parked();
    cx.update_window(win, |_, w, cx| {
        w.render_frame(cx);
        assert!(!safe.is_focused(w), "the safe button lets go");
        assert_eq!(w.find(button).focused(), Some(false), "{button}");
    })
    .unwrap();
}

/// Opens the question once and answers it with Enter alone. The kit ignores an Enter that comes
/// before a dialog's first focus has settled, so a question still up gets a second one.
fn enter_once(
    cx: &mut TestAppContext,
    win: AnyWindowHandle,
    button: &'static str,
    meets: Meets,
    open: impl FnOnce(&mut TestAppContext, &Opening),
) {
    // The press that closed the last question had its release go unheard, so Enter counts as held
    // for a second more.
    cx.executor().advance_clock(Duration::from_secs(1));
    let first = (meets == Meets::FirstFrame).then(|| FirstFrame {
        win,
        button,
        looking: Rc::default(),
        pressed: Rc::default(),
    });
    let pressed = first.as_ref().map(|f| Rc::clone(&f.pressed));
    let opening = Opening {
        first,
        win,
        watched: RefCell::default(),
    };
    open(cx, &opening);
    match pressed {
        Some(pressed) => wait_real(cx, "Enter on the first frame", |_| pressed.get()),
        None => wait_real(cx, "the question", |cx| present(cx, win, button)),
    }
    match meets {
        Meets::FirstFrame | Meets::Settled => {}
        Meets::BarClicked => click_away(cx, win, button, "dialog", IN_BAR),
        Meets::SqlClicked => click_away(cx, win, button, "confirm-sql-editor", IN_SQL),
    }
    if present(cx, win, button) {
        press_enter(cx, win);
    }
    wait_real(cx, "the question to close", |cx| !present(cx, win, button));
}

/// [`enter_once`] each way Enter can meet the question; `intact` checks that what the
/// question guards is still there. `button` is the one that would confirm.
fn enter_keeps(
    cx: &mut TestAppContext,
    win: AnyWindowHandle,
    button: &'static str,
    open: impl Fn(&mut TestAppContext, &Opening),
    intact: impl Fn(&mut TestAppContext, &str),
) {
    for meets in [Meets::FirstFrame, Meets::Settled, Meets::BarClicked] {
        enter_once(cx, win, button, meets, &open);
        intact(cx, meets.name());
    }
}

/// Holds `same` to being true for a while: a yes that works on another thread lands late, and
/// nothing tells that it is on its way.
fn stays(cx: &mut TestAppContext, what: &str, mut same: impl FnMut() -> bool) {
    let until = Instant::now() + LATE;
    while Instant::now() < until {
        cx.run_until_parked();
        assert!(same(), "{what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// A question whose own act is out of a test's reach, asked as the app asks it.
fn enter_answers_first(cx: &mut TestAppContext, spec: Ask) {
    let o = opened(cx, "", "", 0);
    let (button, answer) = (spec.choices.last().unwrap().id, RefCell::new(None));
    enter_keeps(
        cx,
        o.win,
        button,
        |cx, q| {
            q.act(cx, |w, cx| {
                *answer.borrow_mut() = Some(confirm::ask(spec.clone(), w, cx))
            })
        },
        |_, when| {
            let got = answer.borrow().as_ref().unwrap().try_recv();
            assert!(matches!(got, Ok(0) | Err(_)), "{button}, {when}: {got:?}");
        },
    );
}

/// An inline question takes no focus, so Enter as it appears and after leaves it unanswered.
fn enter_leaves_up(cx: &mut TestAppContext, win: AnyWindowHandle, button: impl Into<ElementId>) {
    let button = button.into();
    for _ in 0..2 {
        assert!(present(cx, win, button.clone()), "{button:?}");
        press_enter(cx, win);
        assert!(!present(cx, win, "confirm-dialog"), "{button:?} pressed");
    }
    assert!(present(cx, win, button.clone()), "{button:?} still asks");
}

fn running(cx: &mut TestAppContext, o: &Opened) -> bool {
    o.model(cx).read_with(cx, |m, _| m.running())
}
fn tabs(cx: &mut TestAppContext, o: &Opened) -> usize {
    o.shell.read_with(cx, |s, _| s.tabs().len())
}
fn set_sql(cx: &mut TestAppContext, o: &Opened, sql: &str) {
    let tab = o.shell.read_with(cx, |s, _| s.tab().unwrap().clone());
    cx.update_window(o.win, |_, w, cx| {
        tab.update(cx, |t, cx| t.set_sql(sql, w, cx))
    })
    .unwrap();
    cx.run_until_parked();
}
fn focus_editor(cx: &mut TestAppContext, o: &Opened) {
    let e = o
        .shell
        .read_with(cx, |s, cx| s.tab().unwrap().read(cx).editor().clone());
    cx.update_window(o.win, |_, w, cx| e.update(cx, |e, cx| e.focus(w, cx)))
        .unwrap();
    cx.run_until_parked();
}

/// `sql` on a connection with `extra` asks with `button`, and Enter runs none of it.
fn runs_nothing(cx: &mut TestAppContext, extra: &str, sql: &str, button: &'static str) {
    let o = opened(cx, T, extra, 0);
    let m = o.model(cx);
    set_sql(cx, &o, sql);
    let open = |cx: &mut TestAppContext, q: &Opening| {
        q.watch(cx, &m);
        q.click(cx, "run-all");
    };
    let intact = |cx: &mut TestAppContext, when: &str| {
        o.idle(cx);
        let same =
            o.fx.count("SELECT count(*) FROM t WHERE name IN ('a', 'b')");
        assert_eq!(same, 2, "{when}");
    };
    enter_keeps(cx, o.win, button, open, intact);
    enter_once(cx, o.win, button, Meets::SqlClicked, open);
    intact(cx, Meets::SqlClicked.name());
}

#[gpui_kit::test]
fn a_delete_without_where_does_not_run(cx: &mut TestAppContext) {
    runs_nothing(cx, "", "DELETE FROM t", "confirm-run");
}

#[gpui_kit::test]
fn an_update_without_where_does_not_run(cx: &mut TestAppContext) {
    runs_nothing(cx, "", "UPDATE t SET name = 'z'", "confirm-run");
}

#[gpui_kit::test]
fn a_drop_does_not_run(cx: &mut TestAppContext) {
    runs_nothing(cx, "", "DROP TABLE t", "confirm-run");
}

#[gpui_kit::test]
fn a_production_write_does_not_run(cx: &mut TestAppContext) {
    let sql = "DELETE FROM t WHERE id = 1";
    runs_nothing(cx, "color = \"red\"", sql, "confirm-run");
}

#[gpui_kit::test]
fn a_write_on_a_connection_that_confirms_writes_does_not_run(cx: &mut TestAppContext) {
    let sql = "UPDATE t SET name = 'z' WHERE id = 1";
    runs_nothing(cx, "confirm_writes = true", sql, "confirm-run-all");
}

/// A run that waits for an answer asks `analyze` or `commits_open` in place of its own question,
/// since SQLite raises neither. A yes still reaches the waiting DELETE; Enter lets none through.
fn the_runs_question_runs_nothing(
    cx: &mut TestAppContext,
    analyze: bool,
    commits_open: Option<u64>,
    says: &str,
) {
    const SQL: &str = "DELETE FROM t";
    let o = opened(cx, T, "", 0);
    let m = o.model(cx);
    let tell = |cx: &mut App, event: Event| {
        m.update(cx, |m: &mut TabModel, cx| {
            m.apply(event);
            cx.notify();
        })
    };
    enter_keeps(
        cx,
        o.win,
        "confirm-run",
        |cx, q| {
            o.run(cx, SQL);
            wait_real(cx, "the run's own question", |cx| {
                present(cx, o.win, "confirm-run")
            });
            let (run_id, stmt) = m.read_with(cx, |m, _| {
                let asked = m.confirm().unwrap();
                (asked.run_id, asked.stmt)
            });
            // The tab drops its question unanswered, while the runner goes on waiting for one.
            cx.update(|cx| tell(cx, Event::RunDone { run_id }));
            wait_real(cx, "the own question to close", |cx| {
                !present(cx, o.win, "confirm-dialog")
            });
            q.act(cx, |_, cx| {
                tell(
                    cx,
                    Event::NeedsConfirm {
                        run_id,
                        stmt,
                        sql: SQL.into(),
                        kinds: vec![Unguarded::DeleteWithoutWhere],
                        analyze,
                        write: None,
                        commits_open,
                    },
                )
            });
            if q.first.is_none() {
                let detail = label_of(cx, o.win, "confirm-detail").unwrap();
                assert!(detail.contains(says), "{detail}");
            }
        },
        |cx, when| {
            // The runner takes commands in order, so a DELETE let through has run before this.
            o.run(cx, "SELECT 1");
            o.idle(cx);
            assert_eq!(o.fx.count("SELECT count(*) FROM t"), 2, "{when}");
        },
    );
}

#[gpui_kit::test]
fn a_run_asking_to_commit_the_open_transaction_does_not_go_on(cx: &mut TestAppContext) {
    let says = dbento_app::txn::commits_text(2);
    the_runs_question_runs_nothing(cx, false, Some(2), &says);
}

#[gpui_kit::test]
fn a_run_asking_for_analyze_does_not_go_on(cx: &mut TestAppContext) {
    the_runs_question_runs_nothing(cx, true, None, "ANALYZE executes the statement");
}

#[gpui_kit::test]
fn a_statement_that_commits_the_open_transaction_does_not_run(cx: &mut TestAppContext) {
    let sql = "ALTER TABLE t ADD y INT";
    enter_answers_first(cx, commit_ask(2, None, true, Engine::Mysql, "my", sql));
}

#[gpui_kit::test]
fn explain_analyze_does_not_run(cx: &mut TestAppContext) {
    let kinds = [Unguarded::DeleteWithoutWhere];
    enter_answers_first(cx, analyze_ask(&kinds, true, "prod", "DELETE FROM t"));
}

#[gpui_kit::test]
fn the_apply_prompt_does_not_commit(cx: &mut TestAppContext) {
    let o = edit_discard::t(cx);
    edit_discard::stage_z(cx, &o);
    let m = o.model(cx);
    enter_keeps(
        cx,
        o.win,
        "apply-commit",
        |cx, q| {
            q.watch(cx, &m);
            q.click(cx, "save-edits");
        },
        |cx, when| {
            wait_unlocked(cx, &o.fx);
            wait_idle(cx, &m);
            let written = o.fx.count("SELECT count(*) FROM t WHERE name = 'z'");
            assert_eq!(written, 0, "{when}");
            let staged = m.read_with(cx, |m, _| m.edits().len());
            assert_eq!(staged, 1, "{when}: the edit stays staged");
        },
    );
}

#[gpui_kit::test]
fn a_run_over_staged_edits_does_not_drop_them(cx: &mut TestAppContext) {
    let o = edit_discard::t(cx);
    edit_discard::stage_z(cx, &o);
    let m = o.model(cx);
    enter_keeps(
        cx,
        o.win,
        "discard-edits",
        |cx, q| {
            q.watch(cx, &m);
            q.act(cx, |_, cx| {
                assert!(!m.update(cx, |m, cx| m.request_run("SELECT 1".into(), cx)));
            });
        },
        |cx, when| assert_eq!(m.read_with(cx, |m, _| m.edits().len()), 1, "{when}"),
    );
}

#[gpui_kit::test]
fn a_save_over_a_changed_file_writes_nothing(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    let file = open_saved(cx, &o, "lite", "SELECT 1");
    std::fs::write(&file, "SELECT 9").unwrap();
    set_sql(cx, &o, "SELECT 2");
    enter_keeps(
        cx,
        o.win,
        "save-conflict-overwrite",
        |cx, q| {
            focus_editor(cx, &o);
            q.watch(cx, &o.shell);
            q.act(cx, |w, cx| w.press("ctrl-s", cx));
        },
        |cx, when| {
            assert_eq!(
                std::fs::read_to_string(&file).unwrap(),
                "SELECT 9",
                "{when}"
            );
            assert_eq!(tab_sql(cx, &o), "SELECT 2", "{when}: the typed text stays");
        },
    );
}

#[gpui_kit::test]
fn saving_under_a_taken_name_does_not_overwrite(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    let file = o.fx.dir.path().join("queries/lite/top.sql");
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(&file, "SELECT 0").unwrap();
    set_sql(cx, &o, "SELECT 1");
    focus_editor(cx, &o);
    cx.update_window(o.win, |_, w, cx| w.press("ctrl-s", cx))
        .unwrap();
    wait_real(cx, "the name dialog", |cx| present(cx, o.win, "save-name"));
    cx.update_window(o.win, |_, w, cx| {
        w.press("ctrl-a", cx);
        w.input("top", cx);
        // The first Enter gives the name and raises the question, the second meets its first
        // frame.
        w.press("enter", cx);
        w.press("enter", cx);
    })
    .unwrap();
    for when in ["first frame", "settled"] {
        assert!(present(cx, o.win, "save-name-confirm"), "{when}");
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            "SELECT 0",
            "{when}"
        );
        press_enter(cx, o.win);
    }
    assert!(present(cx, o.win, "save-name-confirm"), "it still asks");
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "SELECT 0");
}

#[gpui_kit::test]
fn a_reconnect_keeps_the_session(cx: &mut TestAppContext) {
    let o = opened(cx, T, "", 0);
    rewrite(&o.fx, "statement_timeout = \"5s\"", "");
    files_changed(cx, &o);
    enter_keeps(
        cx,
        o.win,
        "reconnect-ok",
        |cx, q| q.click(cx, "conn-reconnect"),
        |cx, when| assert!(present(cx, o.win, "conn-reconnect"), "{when}"),
    );
}

/// A way out of the active tab, given another workspace to go to.
type Way = fn(&mut Shell, &Path, &mut Window, &mut Context<Shell>);

/// Enter neither commits nor rolls back the transaction that `act` would end.
fn leaving_keeps_txn(cx: &mut TestAppContext, act: Way) {
    let other = support::fixture("", "");
    let o = txn_prompts::open_txn(cx);
    let m = o.model(cx);
    enter_keeps(
        cx,
        o.win,
        "txn-ask-commit",
        |cx, q| {
            q.watch(cx, &o.shell);
            q.shell(cx, &o.shell, |s, w, cx| act(s, other.dir.path(), w, cx));
        },
        |cx, when| {
            assert_eq!(txn_prompts::tabs(cx, &o), 1, "{when}");
            // An end under way shows before the runner has carried it out.
            let txn = m.read_with(cx, |m, _| (m.txn().open(), m.txn().ending_commit()));
            assert_eq!(txn, (true, None), "{when}: the transaction stays open");
            assert_eq!(txn_prompts::rows(&o), 1, "{when}");
        },
    );
}

#[gpui_kit::test]
fn an_open_transaction_survives_closing_the_tab(cx: &mut TestAppContext) {
    leaving_keeps_txn(cx, |s, _, w, cx| s.close_tab_at(0, w, cx));
}

#[gpui_kit::test]
fn an_open_transaction_survives_disconnecting(cx: &mut TestAppContext) {
    leaving_keeps_txn(cx, |s, _, w, cx| s.disconnect("lite", w, cx));
}

#[gpui_kit::test]
fn an_open_transaction_survives_switching_workspace(cx: &mut TestAppContext) {
    leaving_keeps_txn(cx, |s, to, w, cx| {
        s.switch_workspace(to.to_path_buf(), w, cx)
    });
}

#[gpui_kit::test]
fn an_open_transaction_survives_closing_the_window(cx: &mut TestAppContext) {
    leaving_keeps_txn(cx, |s, _, w, cx| s.title_close(w, cx));
}

#[gpui_kit::test]
fn an_open_transaction_survives_switching_connection(cx: &mut TestAppContext) {
    leaving_keeps_txn(cx, |s, _, w, cx| {
        let tab = s.tab().unwrap().clone();
        s.switch_tab_connection(&tab, "nopg", w, cx);
    });
}

#[gpui_kit::test]
fn a_secret_is_not_allowed_to_a_new_target(cx: &mut TestAppContext) {
    const VAR: &str = "DBENTO_SECRET_E";
    let toml = "dbento = 1\n[connections.e]\nengine = \"postgres\"\nhost = \"127.0.0.1\"\nport = 1\ndatabase = \"d\"\nuser = \"u\"\nsecret = { env = \"DBENTO_SECRET_E\" }\n";
    let targets = Arc::new(MemoryEnvTargets::new());
    targets.add(VAR, &TargetDigest::of("elsewhere")).unwrap();
    let seen = Arc::clone(&targets);
    let s = started_custom(cx, toml, |sv| {
        sv.env = Arc::new(|v| (v == VAR).then(|| "pw".to_owned()));
        sv.ssh.env_targets = seen;
    });
    open_connection_row(cx, s.win, "e");
    wait_real(cx, "the refusal", |cx| {
        present(cx, s.win, "connect-error-retarget")
    });
    enter_keeps(
        cx,
        s.win,
        "env-retarget-confirm",
        |cx, q| q.click(cx, "connect-error-retarget"),
        |cx, when| stays(cx, when, || targets.trusted(VAR).unwrap().len() == 1),
    );
}

#[gpui_kit::test]
fn comparing_with_the_disk_takes_neither_side(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    let file = open_saved(cx, &o, "lite", "SELECT 1");
    set_sql(cx, &o, "SELECT 1 -- mine");
    std::fs::write(&file, "SELECT 2").unwrap();
    files_changed(cx, &o);
    enter_keeps(
        cx,
        o.win,
        "disk-compare-reload",
        |cx, q| q.click(cx, "disk-compare"),
        |cx, when| {
            assert_eq!(tab_sql(cx, &o), "SELECT 1 -- mine", "{when}");
            assert!(present(cx, o.win, "disk-banner"), "{when}: still unsettled");
        },
    );
}

#[gpui_kit::test]
fn reloading_a_changed_workspace_file_waits_for_a_yes(cx: &mut TestAppContext) {
    let s = started(cx, TREE);
    std::fs::write(
        s.dir.path().join("dbento.toml"),
        format!("{TREE}# by hand\n"),
    )
    .unwrap();
    enter_keeps(
        cx,
        s.win,
        "edit-reload",
        |cx, q| {
            q.watch(cx, &s.shell);
            let edit = Edit::PutFolder {
                path: "new".parse().unwrap(),
                color: None,
            };
            q.shell(cx, &s.shell, |s, w, cx| {
                s.apply_edit(edit, w, cx);
            });
        },
        |cx, when| {
            let text = s
                .shell
                .read_with(cx, |sh, _| sh.workspace().unwrap().source_text().to_owned());
            assert_eq!(text, TREE, "{when}");
        },
    );
}

fn deletes_nothing(cx: &mut TestAppContext, s: &Started, row: ElementId) {
    let before = s.toml();
    enter_keeps(
        cx,
        s.win,
        "delete-ok",
        |cx, q| {
            right_click(cx, s, row.clone());
            q.click(cx, "menu-delete");
        },
        |_, when| assert_eq!(s.toml(), before, "{when}"),
    );
}

#[gpui_kit::test]
fn a_folder_is_not_deleted(cx: &mut TestAppContext) {
    let s = started(cx, TREE);
    deletes_nothing(cx, &s, folder_id(&"team".parse().unwrap()));
}

#[gpui_kit::test]
fn a_connection_is_not_deleted(cx: &mut TestAppContext) {
    let s = started(cx, TREE);
    deletes_nothing(cx, &s, connection_id("top"));
}

#[gpui_kit::test]
fn a_connection_is_not_deleted_from_its_form(cx: &mut TestAppContext) {
    let o = launched(cx, "", "");
    let toml = o.fx.dir.path().join("dbento.toml");
    let before = std::fs::read_to_string(&toml).unwrap();
    gear(cx, o.win, "nopg");
    form(cx, &o);
    enter_keeps(
        cx,
        o.win,
        "delete-ok",
        |cx, q| q.click(cx, "conn-delete"),
        |cx, when| {
            assert_eq!(std::fs::read_to_string(&toml).unwrap(), before, "{when}");
            assert!(present(cx, o.win, "conn-name"), "{when}: the form stays");
        },
    );
}

/// Enter drops no edit that `act` would.
fn leaving_keeps_edits(cx: &mut TestAppContext, act: Way) {
    let other = support::fixture("", "");
    let o = edit_discard::t(cx);
    edit_discard::stage_z(cx, &o);
    let m = o.model(cx);
    enter_keeps(
        cx,
        o.win,
        "discard-close",
        |cx, q| {
            q.watch(cx, &o.shell);
            q.shell(cx, &o.shell, |s, w, cx| act(s, other.dir.path(), w, cx));
        },
        |cx, when| {
            assert_eq!(tabs(cx, &o), 1, "{when}");
            let staged = m.read_with(cx, |m, _| (m.edits().len(), m.closed()));
            assert_eq!(staged, (1, false), "{when}");
        },
    );
}

#[gpui_kit::test]
fn staged_edits_survive_closing_the_tab(cx: &mut TestAppContext) {
    leaving_keeps_edits(cx, |s, _, w, cx| s.close_tab_at(0, w, cx));
}

#[gpui_kit::test]
fn staged_edits_survive_disconnecting(cx: &mut TestAppContext) {
    leaving_keeps_edits(cx, |s, _, w, cx| s.disconnect("lite", w, cx));
}

#[gpui_kit::test]
fn staged_edits_survive_switching_workspace(cx: &mut TestAppContext) {
    leaving_keeps_edits(cx, |s, to, w, cx| {
        s.switch_workspace(to.to_path_buf(), w, cx)
    });
}

#[gpui_kit::test]
fn staged_edits_survive_closing_the_window(cx: &mut TestAppContext) {
    leaving_keeps_edits(cx, |s, _, w, cx| s.title_close(w, cx));
}

#[gpui_kit::test]
fn staged_edits_survive_closing_every_tab(cx: &mut TestAppContext) {
    leaving_keeps_edits(cx, |s, _, w, cx| s.close_tabs_except(None, w, cx));
}

#[gpui_kit::test]
fn a_typed_query_is_not_dropped_by_closing_its_tab(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    open_saved(cx, &o, "lite", "SELECT 1");
    set_sql(cx, &o, "SELECT 2");
    let (ix, before) = (
        o.shell.read_with(cx, |s, _| s.active().unwrap()),
        tabs(cx, &o),
    );
    enter_keeps(
        cx,
        o.win,
        "discard-close",
        |cx, q| q.shell(cx, &o.shell, |s, w, cx| s.close_tab_at(ix, w, cx)),
        |cx, when| {
            assert_eq!(tabs(cx, &o), before, "{when}");
            assert_eq!(tab_sql(cx, &o), "SELECT 2", "{when}");
        },
    );
}

#[gpui_kit::test]
fn a_reconnect_does_not_cancel_a_running_statement(cx: &mut TestAppContext) {
    let o = quit_ask::running_long(cx);
    rewrite(&o.fx, "statement_timeout = \"5s\"", "");
    files_changed(cx, &o);
    enter_keeps(
        cx,
        o.win,
        "reconnect-ok",
        |cx, q| q.click(cx, "conn-reconnect"),
        |cx, when| assert!(running(cx, &o), "{when}"),
    );
}

#[gpui_kit::test]
fn a_retry_does_not_cancel_a_running_export(cx: &mut TestAppContext) {
    let o = opened(cx, "", "read_only = true", 0);
    let m = o.model(cx);
    at_stake::export_whole(cx, &m, o.files.path().join("a.csv"));
    let tab = o.shell.read_with(cx, |s, _| s.tab().unwrap().clone());
    enter_keeps(
        cx,
        o.win,
        "discard-close",
        |cx, q| {
            q.act(cx, |_, cx| {
                tab.update(cx, |_, cx| cx.emit(QueryTabEvent::Retry))
            })
        },
        |cx, when| {
            let exporting = m.read_with(cx, |m, _| m.exporting().is_some());
            assert!(exporting, "{when}");
        },
    );
}

#[gpui_kit::test]
fn a_file_is_not_unlocked_over_a_running_statement(cx: &mut TestAppContext) {
    let d = tempfile::tempdir().unwrap();
    let o = file_opened(cx, &file_unlock::sqlite(d.path()));
    o.tab_on(cx, "app");
    o.run(cx, support::LONG);
    enter_keeps(
        cx,
        o.win,
        "discard-close",
        |cx, q| q.click(cx, "unlock-file"),
        |cx, when| {
            let badge = label_of(cx, o.win, "file-mode");
            assert_eq!(badge.as_deref(), Some("Read-only"), "{when}");
            let running = o.shell.read_with(cx, |s, cx| {
                s.tab().unwrap().read(cx).model().read(cx).running()
            });
            assert!(running, "{when}");
        },
    );
}

#[gpui_kit::test]
fn a_followed_link_does_not_drop_a_typed_field(cx: &mut TestAppContext) {
    let o = open_field_asks::followed(cx);
    let sql = tab_sql(cx, &o);
    enter_keeps(
        cx,
        o.win,
        "discard-close",
        |cx, q| {
            q.shell(cx, &o.shell, |s, w, cx| {
                let rel = RelationRef::new("main", "b");
                s.open_filtered("lite", &rel, "id = 2".to_owned(), w, cx);
            })
        },
        |cx, when| {
            assert_eq!(tab_sql(cx, &o), sql, "{when}: nothing is followed");
            let typed = crate::open_editors::inspected(cx, &o);
            assert_eq!(typed, Some((2, "zz".to_owned())), "{when}");
        },
    );
}

#[gpui_kit::test]
fn a_typed_connection_form_is_not_dropped(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    gear(cx, o.win, "nopg");
    fill(cx, &o, Field::Host, "db.example");
    enter_keeps(
        cx,
        o.win,
        "discard-close",
        |cx, q| q.click(cx, "conn-cancel"),
        |cx, when| {
            let host = form(cx, &o).read_with(cx, |f, cx| f.input(Field::Host).read(cx).value());
            assert_eq!(host, "db.example", "{when}");
        },
    );
}

#[gpui_kit::test]
fn left_closed_tabs_are_not_discarded(cx: &mut TestAppContext) {
    let a = left_tabs::two_left(cx);
    enter_keeps(
        cx,
        a.win,
        "discard-left-tabs",
        |cx, q| {
            q.shell(cx, &a.shell, |s, w, cx| {
                s.run_palette_command(PaletteCommand::DiscardLeftTabs, w, cx)
            })
        },
        |_, when| assert_eq!(a.kept(), ["d0", "d1", "d2"], "{when}"),
    );
}

/// Sends one more file to the team, so whatever the sync was told before has been done.
fn sync_once(cx: &mut TestAppContext, fx: &TeamFx, s: &TeamStarted, when: &str) {
    let file = format!("queries/{}.sql", when.replace(' ', "_"));
    write(&fx.ws, &file, "select 1;\n");
    touch(cx, s);
    wait_real(cx, "the next sync", |_| fx.origin_show(&file).is_some());
}

#[gpui_kit::test]
fn files_kept_here_are_not_shared(cx: &mut TestAppContext) {
    const OWN: &str = "queries/private/own.sql";
    let (fx, s, _) = team_held_back::asked(cx, 2);
    enter_leaves_up(cx, s.win, "team-held-back-share");
    assert_eq!(fx.origin_show(OWN), None, "from the banner");
    enter_keeps(
        cx,
        s.win,
        "team-share-confirm",
        |cx, q| q.click(cx, "team-held-back-share"),
        |cx, when| {
            sync_once(cx, &fx, &s, when);
            assert!(present(cx, s.win, "team-held-back"), "{when}");
            assert_eq!(fx.origin_show(OWN), None, "{when}");
        },
    );
}

#[gpui_kit::test]
fn a_conflict_is_settled_neither_from_its_row_nor_from_compare(cx: &mut TestAppContext) {
    const A: &str = "queries/a.sql";
    let (fx, s) = team_conflict::changed_since(cx, "newer\n");
    let [keep, compare] = ["team-conflict-keep", "team-conflict-compare"]
        .map(|part| team_conflict::id(cx, &s, part, 0));
    enter_leaves_up(cx, s.win, keep.clone());
    enter_keeps(
        cx,
        s.win,
        "team-compare-theirs",
        |cx, q| q.click(cx, compare.clone()),
        |cx, when| {
            sync_once(cx, &fx, &s, when);
            assert!(present(cx, s.win, keep.clone()), "{when}: still open");
            let here = team_conflict::on_disk(&fx, A);
            assert_eq!(here.as_deref(), Some("newer\n"), "{when}");
        },
    );
}

#[gpui_kit::test]
fn the_teams_files_are_not_deleted(cx: &mut TestAppContext) {
    let fx = support::team::team_fx("write");
    let s = team_deletes::asked(cx, &fx);
    enter_leaves_up(cx, s.win, "team-deletes-confirm");
    for file in ["queries/a.sql", "queries/b.sql"] {
        assert!(fx.origin_show(file).is_some(), "{file}");
    }
}

#[gpui_kit::test]
fn a_host_key_is_not_trusted(cx: &mut TestAppContext) {
    enter_answers_first(
        cx,
        host_key_ask("tun", "127.0.0.1", 2222, "SHA256:abc", &[], None),
    );
}

#[gpui_kit::test]
fn a_host_key_met_while_connecting_is_not_trusted(cx: &mut TestAppContext) {
    let rt = host_key_prompt::runtime(cx);
    let _enter = rt.enter();
    let f = rt.block_on(dbento_testkit::ssh_net());
    let toml = host_key_prompt::tunnelled(&f, "tun", f.db_host());
    let r = host_key_prompt::run(cx, &f, &toml, "");
    enter_once(cx, r.win, "host-key-trust", Meets::Settled, |cx, _| {
        r.open(cx, "tun")
    });
    wait_real(cx, "the failure", |cx| {
        present(cx, r.win, "connect-error-hint")
    });
    assert!(!r.known_hosts.exists(), "nothing was written");
}

#[gpui_kit::test]
fn an_import_into_production_does_not_start(cx: &mut TestAppContext) {
    let o = import_dialog::opened(cx, "color = \"red\"");
    enter_once(cx, o.win, "import-ask-run", Meets::Settled, |cx, _| {
        import_dialog::run(cx, &o, "id,name\n1,a\n");
    });
    assert!(!present(cx, o.win, "import-progress"));
    assert!(!present(cx, o.win, "apply-commit"));
}

#[gpui_kit::test]
fn an_import_is_not_committed(cx: &mut TestAppContext) {
    let o = import_dialog::opened(cx, "");
    enter_once(cx, o.win, "apply-commit", Meets::Settled, |cx, _| {
        import_dialog::run(cx, &o, "id,name\n1,a\n");
    });
    wait_real(cx, "the import to end", |_| {
        let c = rusqlite::Connection::open(support::db(&o.fx)).unwrap();
        c.execute_batch("BEGIN IMMEDIATE; ROLLBACK").is_ok()
    });
    assert_eq!(import_dialog::table(&o), "");
}

#[gpui_kit::test]
fn the_production_import_question_answers_no(cx: &mut TestAppContext) {
    let rel = RelationRef::new("main", "t");
    enter_answers_first(cx, import_data::production_ask("lite", &rel));
}

#[gpui_kit::test]
fn the_import_commit_question_answers_no(cx: &mut TestAppContext) {
    let rel = RelationRef::new("main", "t");
    enter_answers_first(cx, import_data::commit_ask(&rel, 1, Some("lite")));
}

fn renames() -> Vec<SecretRename> {
    let pg = rename_secret::pg;
    let (old, new) = (pg("a", "x", "x", ""), pg("b", "x", "y", ""));
    secret_renames(&rename_secret::at_w(&old), &rename_secret::at_w(&new))
}

#[gpui_kit::test]
fn the_renamed_secret_question_answers_keep(cx: &mut TestAppContext) {
    let held = Held {
        password: true,
        ..Held::default()
    };
    enter_answers_first(cx, move_ask(&renames()[0], held));
}

#[gpui_kit::test]
fn the_waiting_secret_question_answers_not_now(cx: &mut TestAppContext) {
    enter_answers_first(
        cx,
        waits_ask(&renames(), &[], &rename_secret::unavailable()),
    );
}

#[gpui_kit::test]
fn a_saved_secret_does_not_move_to_another_login(cx: &mut TestAppContext) {
    let pg = rename_secret::pg;
    let a = rename_secret::app(
        cx,
        &pg("nopg", "x", "x", ""),
        rename_secret::memory(),
        rename_secret::no_env(),
    );
    a.save(&a.password("nopg"));
    enter_once(cx, a.win, "rename-secret-move", Meets::Settled, |cx, _| {
        a.outside(cx, &pg("pg2", "x", "y", ""));
    });
    assert!(a.holds(&a.password("nopg")) && !a.holds(&a.password("pg2")));
}

#[gpui_kit::test]
fn a_waiting_secret_is_not_left_behind(cx: &mut TestAppContext) {
    let pg = rename_secret::pg;
    let (store, shared) = rename_secret::shared(rename_secret::Broken::default());
    let a = rename_secret::app(
        cx,
        &pg("nopg", "x", "x", ""),
        shared,
        rename_secret::no_env(),
    );
    a.save(&a.password("nopg"));
    store.set_get(Some(rename_secret::unavailable()));
    enter_once(cx, a.win, "rename-waits-leave", Meets::Settled, |cx, _| {
        a.outside(cx, &pg("pg2", "x", "x", ""));
    });
    store.set_get(None);
    assert!(a.holds(&a.password("nopg")));
    a.remembers(cx, "nopg");
}

#[gpui_kit::test]
fn a_changed_file_banner_keeps_the_typed_text(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    let file = open_saved(cx, &o, "lite", "SELECT 1");
    set_sql(cx, &o, "SELECT 1 -- mine");
    focus_editor(cx, &o);
    std::fs::write(&file, "SELECT 2").unwrap();
    files_changed(cx, &o);
    enter_leaves_up(cx, o.win, "disk-reload");
    assert!(tab_sql(cx, &o).contains("-- mine"));
}

#[gpui_kit::test]
fn an_edit_conflict_drops_no_row(cx: &mut TestAppContext) {
    let o = launched(cx, T, "");
    o.open_relation(cx, "t", RelationKind::Table);
    o.wait_browse(cx, "SELECT *\nFROM main.t\nORDER BY id ASC");
    let m = o.model(cx);
    assert!(m.update(cx, |m, cx| m.stage_cell(0, 1, "z", cx)));
    assert!(m.update(cx, |m, cx| m.stage_cell(1, 1, "y", cx)));
    exec(&o.fx, "DELETE FROM t WHERE id = 1");
    assert!(m.update(cx, |m, cx| m.save(cx)));
    wait_idle(cx, &m);
    // In the SQL editor Enter is typing, which asks a question of its own.
    let table = o.shell.read_with(cx, |s, cx| {
        let pane = s.tab().unwrap().read(cx).results_pane().clone();
        pane.read(cx).table().focus_handle(cx)
    });
    cx.update_window(o.win, |_, w, cx| table.focus(w, cx))
        .unwrap();
    cx.run_until_parked();
    enter_leaves_up(cx, o.win, "edit-banner-drop");
    enter_leaves_up(cx, o.win, "edit-banner-reload");
    assert_eq!(m.read_with(cx, |m, _| m.edits().len()), 2);
}

#[gpui_kit::test]
fn the_open_transactions_own_buttons_wait_for_a_click(cx: &mut TestAppContext) {
    let o = txn_prompts::open_txn(cx);
    let m = o.model(cx);
    enter_leaves_up(cx, o.win, "txn-commit");
    let txn = m.read_with(cx, |m, _| (m.txn().open(), m.txn().ending_commit()));
    assert_eq!(txn, (true, None), "no end is under way");
    assert_eq!(txn_prompts::rows(&o), 1, "nothing is committed");
}

#[gpui_kit::test]
fn a_file_added_to_a_workspace_does_not_open_it(cx: &mut TestAppContext) {
    let (ws, d) = (support::fixture("", ""), tempfile::tempdir().unwrap());
    let file = app_sqlite(d.path());
    let files = tempfile::tempdir().unwrap();
    support::seed_state(files.path(), &[ws.dir.path()], &[], &[]);
    let o = support::file_opened_in(cx, files, &file);
    enter_once(cx, o.win, "added-open", Meets::Settled, |cx, q| {
        q.click(cx, "add-to-workspace");
        wait_real(cx, "the picker", |cx| present(cx, o.win, "target-dialog"));
        q.click(cx, ("target-row", 0usize));
    });
    assert!(o.shell.read_with(cx, |s, _| s.file().is_some()));
}

#[gpui_kit::test]
fn an_ai_write_is_not_approved_on_the_first_frame(cx: &mut TestAppContext) {
    let s = started(cx, approvals::TOML);
    let sql = "INSERT INTO t VALUES (1)";
    let r = approvals::file(&s, "calm", sql, vec![], 1);
    let first = FirstFrame {
        win: s.win,
        button: "approval-approve",
        looking: Rc::default(),
        pressed: Rc::default(),
    };
    let look = first.clone();
    let _watch = cx.update(|cx| cx.observe(&s.shell, move |_, cx| look.look(cx)));
    approvals::tick(cx);
    wait_real(cx, "Enter on the first frame", |_| first.pressed.get());
    assert!(present(cx, s.win, "approval-dialog"), "it still asks");
    assert!(!approvals::store(&s).answered(r.id()).unwrap());
}

#[gpui_kit::test]
fn an_ai_write_is_not_approved_from_its_reason(cx: &mut TestAppContext) {
    let s = started(cx, approvals::TOML);
    let r = approvals::file(&s, "calm", "INSERT INTO t VALUES (1)", vec![], 1);
    approvals::tick(cx);
    support::click_id(cx, s.win, "approval-reason");
    cx.update_window(s.win, |_, w, cx| w.input("looks fine", cx))
        .unwrap();
    press_enter(cx, s.win);
    approvals::tick(cx);
    assert!(present(cx, s.win, "approval-dialog"), "it still asks");
    assert!(!approvals::store(&s).answered(r.id()).unwrap());
}
