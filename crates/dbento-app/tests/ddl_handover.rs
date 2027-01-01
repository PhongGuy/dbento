//! A dialog's SQL lands on exactly the connection it was written for, or nowhere.
use std::cell::Cell;
use std::collections::HashSet;
use std::rc::Rc;

use crate::support::{Opened, files_changed, launched, opened, rewrite, tab_sql, wait_real};
use dbento_app::ddl_handover::{HandOver, HandOverRefused};
use gpui_kit::{AppContext as _, TestAppContext};

const SQL: &str = "CREATE TABLE made(x)";

/// `lite` as the workspace held it when the app started.
fn request(o: &Opened, run: bool) -> HandOver {
    HandOver {
        config: o.fx.ws.connection("lite").unwrap().into_owned(),
        sql: SQL.into(),
        run,
        reads_only: false,
    }
}
/// The answer, and whether `accepted` was called.
fn send(cx: &mut TestAppContext, o: &Opened, req: HandOver) -> (Result<(), HandOverRefused>, bool) {
    let (shell, accepted) = (o.shell.clone(), Rc::new(Cell::new(false)));
    let flag = Rc::clone(&accepted);
    let answer = cx
        .update_window(o.win, |_, w, cx| {
            shell.update(cx, |s, cx| {
                s.hand_over(req, move |_, _| flag.set(true), w, cx)
            })
        })
        .unwrap();
    cx.run_until_parked();
    (answer, accepted.get())
}
fn tabs(cx: &mut TestAppContext, o: &Opened) -> usize {
    o.shell.read_with(cx, |s, _| s.tabs().len())
}
fn made(o: &Opened) -> bool {
    o.fx.count("SELECT count(*) FROM sqlite_master WHERE name = 'made'") == 1
}
fn refused(cx: &mut TestAppContext, o: &Opened, req: HandOver) -> HandOverRefused {
    let (answer, accepted) = send(cx, o, req);
    assert!(!accepted, "the dialog keeps its form");
    assert_eq!(tabs(cx, o), 0, "nothing opened");
    assert!(!made(o), "nothing ran");
    answer.unwrap_err()
}

#[gpui_kit::test]
fn run_opens_a_tab_on_the_connection_and_runs(cx: &mut TestAppContext) {
    let o = launched(cx, "", "");
    let req = request(&o, true);
    assert_eq!(send(cx, &o, req), (Ok(()), true));
    assert_eq!(tabs(cx, &o), 1);
    assert_eq!(tab_sql(cx, &o), SQL);
    let on = o
        .model(cx)
        .read_with(cx, |m, _| m.spec().connection.clone());
    assert_eq!(on, "lite");
    wait_real(cx, "the table", |_| made(&o));
}

#[gpui_kit::test]
fn open_only_does_not_run(cx: &mut TestAppContext) {
    let o = launched(cx, "", "");
    let req = request(&o, false);
    assert_eq!(send(cx, &o, req), (Ok(()), true));
    assert_eq!(tab_sql(cx, &o), SQL);
    let model = o.model(cx);
    assert!(model.read_with(cx, |m, _| !m.running() && m.results().is_empty()));
    let unsaved = o
        .shell
        .read_with(cx, |s, cx| s.tab().unwrap().read(cx).edited(cx));
    assert!(unsaved, "closing it unrun asks first");
}

#[gpui_kit::test]
fn a_production_connection_still_asks(cx: &mut TestAppContext) {
    let o = launched(cx, "", "color = \"red\"");
    let req = request(&o, true);
    assert_eq!(send(cx, &o, req).0, Ok(()));
    let model = o.model(cx);
    wait_real(cx, "the question", |cx| {
        model.read_with(cx, |m, _| m.confirm().is_some())
    });
    assert!(!made(&o));
}

#[gpui_kit::test]
fn a_connection_turned_red_since_still_asks(cx: &mut TestAppContext) {
    let o = launched(cx, "", "");
    let req = request(&o, true);
    rewrite(&o.fx, "color = \"red\"", "");
    files_changed(cx, &o);
    assert_eq!(send(cx, &o, req).0, Ok(()));
    let model = o.model(cx);
    wait_real(cx, "the question", |cx| {
        model.read_with(cx, |m, _| m.confirm().is_some())
    });
    assert!(!made(&o));
}

#[gpui_kit::test]
fn a_removed_connection_opens_nothing(cx: &mut TestAppContext) {
    let o = launched(cx, "", "");
    let req = request(&o, true);
    let toml = "dbento = 1\n[connections.other]\nengine = \"sqlite\"\npath = \"data/app.db\"\n";
    std::fs::write(o.fx.dir.path().join("dbento.toml"), toml).unwrap();
    files_changed(cx, &o);
    assert_eq!(refused(cx, &o, req), HandOverRefused::Gone("lite".into()));
}

#[gpui_kit::test]
fn a_retargeted_connection_opens_nothing(cx: &mut TestAppContext) {
    let o = launched(cx, "", "");
    let req = request(&o, true);
    let toml = "dbento = 1\n[connections.lite]\nengine = \"sqlite\"\npath = \"data/else.db\"\n";
    std::fs::write(o.fx.dir.path().join("dbento.toml"), toml).unwrap();
    files_changed(cx, &o);
    assert_eq!(
        refused(cx, &o, req),
        HandOverRefused::Changed("lite".into())
    );
}

#[gpui_kit::test]
fn a_connection_made_read_only_opens_nothing(cx: &mut TestAppContext) {
    let o = launched(cx, "", "");
    let req = request(&o, true);
    rewrite(&o.fx, "read_only = true", "");
    files_changed(cx, &o);
    let e = refused(cx, &o, req);
    assert_eq!(e, HandOverRefused::ReadOnly("lite".into()));
    assert_eq!(
        e.to_string(),
        "lite is now read-only, so nothing was opened."
    );
}

#[gpui_kit::test]
fn a_changed_transaction_mode_opens_nothing(cx: &mut TestAppContext) {
    let o = launched(cx, "", "");
    let req = request(&o, true);
    rewrite(&o.fx, "transaction_mode = \"manual\"", "");
    files_changed(cx, &o);
    assert_eq!(refused(cx, &o, req), HandOverRefused::Mode("lite".into()));
}

#[gpui_kit::test]
fn a_new_colour_is_no_reason_to_refuse(cx: &mut TestAppContext) {
    let o = launched(cx, "", "");
    let req = request(&o, false);
    rewrite(&o.fx, "color = \"blue\"", "");
    files_changed(cx, &o);
    assert_eq!(send(cx, &o, req).0, Ok(()));
}

// A login can turn out read-only only once connected, with nothing changed in dbento.toml.
#[gpui_kit::test]
fn a_session_found_read_only_opens_nothing(cx: &mut TestAppContext) {
    let o = launched(cx, "", "");
    let req = request(&o, true);
    let (answer, accepted) = cx
        .update_window(o.win, |_, w, cx| {
            o.shell.update(cx, |s, cx| {
                let sidebar = s.sidebar().unwrap().clone();
                sidebar.update(cx, |b, cx| {
                    b.set_session_read_only(HashSet::from(["lite".to_owned()]), cx)
                });
                let mut accepted = false;
                let answer = s.hand_over(req, |_, _| accepted = true, w, cx);
                (answer, accepted)
            })
        })
        .unwrap();
    assert_eq!(answer, Err(HandOverRefused::ReadOnly("lite".into())));
    assert!(!accepted);
    assert_eq!(tabs(cx, &o), 0);
}

#[gpui_kit::test]
fn a_closing_window_opens_nothing(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    let req = request(&o, true);
    let (answer, accepted, tabs) = cx
        .update_window(o.win, |_, w, cx| {
            o.shell.update(cx, |s, cx| {
                assert!(!s.request_close(w, cx), "the open tab keeps the window");
                let mut accepted = false;
                let answer = s.hand_over(req, |_, _| accepted = true, w, cx);
                (answer, accepted, s.tabs().len())
            })
        })
        .unwrap();
    assert_eq!(answer, Err(HandOverRefused::NoTab));
    assert!(!accepted, "the dialog keeps its form");
    assert_eq!(tabs, 1, "only the tab that was open");
}
