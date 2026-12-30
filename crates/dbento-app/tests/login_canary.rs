//! Nothing the app shows, saves or logs about a connection holds a password that sits in a plain
//! field, and opening such a workspace leaves `dbento.toml` alone.
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Once};

use crate::support::{Started, label_of, open_connection_row, present, started_custom, wait_real};
use dbento_app::app::{AppPaths, SavedState};
use dbento_app::explorer::part_id;
use dbento_app::persist::load_json;
use dbento_app::query_tab::connection_chip_text;
use dbento_app::rename_secret::rename_keys;
use dbento_app::sidebar::connection_tooltip;
use dbento_core::{SshHome, Workspace, login_warnings, secret_renames};
use dbento_testkit::{
    CANARY, CANARY_SECRET, CANARY_SECRET_VARS, canary_fields, canary_toml, closed_port,
    holds_canary, texts_under,
};
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{AppContext as _, TestAppContext};

/// The log lines that hold the canary: of Dbento's own at any level, and of every crate at the
/// levels the app's own logger takes.
struct CanaryLog(Mutex<Vec<String>>);

static LOG: CanaryLog = CanaryLog(Mutex::new(Vec::new()));

impl log::Log for CanaryLog {
    fn enabled(&self, metadata: &log::Metadata) -> bool {
        metadata.level() <= log::Level::Warn || metadata.target().starts_with("dbento")
    }

    fn log(&self, record: &log::Record) {
        if self.enabled(record.metadata()) {
            let line = format!("{}: {}", record.target(), record.args());
            if holds_canary(&line) {
                self.0.lock().unwrap().push(line);
            }
        }
    }

    fn flush(&self) {}
}

/// The lines caught so far. The first call starts the capture and proves that it catches one.
fn logged() -> Vec<String> {
    static START: Once = Once::new();
    START.call_once(|| {
        log::set_logger(&LOG).unwrap();
        log::set_max_level(log::LevelFilter::Debug);
        log::debug!(target: "dbento_probe", "{CANARY}");
        let caught = std::mem::take(&mut *LOG.0.lock().unwrap());
        assert_eq!(caught.len(), 1, "the capture works");
    });
    LOG.0.lock().unwrap().clone()
}

fn workspace(toml: &str) -> Workspace {
    Workspace::from_text(PathBuf::from("/w"), Path::new("/w/dbento.toml"), toml).unwrap()
}

/// The app on `toml`, with the made-up secret in its environment.
fn app(cx: &mut TestAppContext, toml: &str) -> Started {
    started_custom(cx, toml, |s| {
        s.env = Arc::new(|v| {
            CANARY_SECRET_VARS
                .contains(&v)
                .then(|| CANARY_SECRET.to_owned())
        });
    })
}

/// Every file the app saved. Its state file holds a copy of `dbento.toml`'s connections, private to
/// the user and never shown, which pairs renamed ones; that field alone is left out.
fn saved(s: &Started) -> Vec<String> {
    let state = AppPaths::in_dir(s.files.path()).state;
    let mut kept: SavedState = load_json(&state).value;
    for session in &mut kept.sessions {
        session.seen = None;
    }
    let is_state = format!("{}: ", state.display());
    let mut texts = texts_under(s.files.path());
    texts.retain(|t| !t.starts_with(&is_state));
    texts.push(format!("{is_state}{kept:?}"));
    texts
}

fn assert_quiet(texts: &[String]) {
    let leaks: Vec<&String> = texts.iter().filter(|t| holds_canary(t)).collect();
    assert!(leaks.is_empty(), "{leaks:#?}");
}

/// What the explorer's block says, each connection it names after another. It shows three, so each
/// round corrects those three, as the user would.
fn block_texts(cx: &mut TestAppContext, s: &Started) -> Vec<String> {
    let mut left: Vec<String> = Vec::new();
    for warning in login_warnings(&workspace(&s.toml()), false) {
        if left.last().map(String::as_str) != Some(warning.connection()) {
            left.push(warning.connection().to_owned());
        }
    }
    assert!(left.len() > 3, "{left:?}");
    let sidebar = s.sidebar(cx);
    let (mut toml, mut texts) = (s.toml(), Vec::new());
    for names in left.chunks(3) {
        for id in ["login-block", "login-heading", "login-advice"] {
            texts.push(format!("{id}: {:?}", label_of(cx, s.win, id)));
        }
        for name in names {
            let row = label_of(cx, s.win, part_id("login-text", name)).unwrap();
            assert!(row.starts_with(&format!("`{name}`: `")), "{row}");
            texts.push(row);
            toml = without(&toml, name);
        }
        let next = Arc::new(workspace(&toml));
        let closed = sidebar.update(cx, |s, cx| s.set_workspace(next, cx));
        assert!(closed.is_empty(), "no catalog session was open");
    }
    assert!(!present(cx, s.win, "login-block"), "all are corrected");
    sidebar.update(cx, |sidebar, cx| {
        sidebar.set_workspace(Arc::new(workspace(&s.toml())), cx)
    });
    texts
}

/// `toml` without connection `name`'s table.
fn without(toml: &str, name: &str) -> String {
    let start = toml.find(&format!("[connections.{name}]\n")).unwrap();
    let end = toml[start + 1..]
        .find("[connections.")
        .map_or(toml.len(), |at| start + 1 + at);
    format!("{}{}", &toml[..start], &toml[end..])
}

#[gpui_kit::test]
fn no_field_leaks_its_canary(cx: &mut TestAppContext) {
    assert_eq!(logged(), Vec::<String>::new());
    let port = closed_port();
    let toml = canary_toml(port);
    let s = app(cx, &toml);
    let ws = workspace(&toml);
    let mut texts = block_texts(cx, &s);
    for field in canary_fields(port) {
        let name = field.name.as_str();
        let conn = ws.declared(name).unwrap();
        texts.push(format!("{name} chip: {}", connection_chip_text(conn)));
        let tip = connection_tooltip(conn);
        let may = conn.login_fields().iter().any(|f| !f.is_sure());
        assert_eq!(tip.contains("may hold a password"), may, "{tip}");
        texts.push(format!("{name} tooltip: {tip}"));
        if !field.opens {
            continue;
        }
        open_connection_row(cx, s.win, name);
        wait_real(cx, name, |cx| present(cx, s.win, "connect-error-message"));
        let shown = label_of(cx, s.win, "status-connection").unwrap();
        assert!(shown.starts_with(name), "the tab of {name}: {shown}");
        for id in [
            "status-connection",
            "connect-error",
            "connect-error-message",
            "connect-error-hint",
        ] {
            let label = label_of(cx, s.win, id).unwrap_or_default();
            texts.push(format!("{name} {id}: {label}"));
        }
    }
    let dialled = |t: &String| t.starts_with("region ") && t.contains("could not connect");
    assert!(texts.iter().any(dialled), "{texts:#?}");
    texts.extend(saved(&s));
    texts.extend(logged());
    assert_quiet(&texts);
    assert_eq!(s.toml(), toml);
}

/// A file named like a URL opens, so its statement reaches the history.
#[cfg(unix)]
#[gpui_kit::test]
fn the_saved_history_holds_no_canary(cx: &mut TestAppContext) {
    let toml = format!(
        "dbento = 1\n[connections.lite]\nengine = \"sqlite\"\npath = \"md://u:{CANARY}@h\"\n"
    );
    let s = app(cx, &toml);
    std::fs::create_dir(s.dir.path().join("md:")).unwrap();
    std::fs::write(s.dir.path().join(format!("md:/u:{CANARY}@h")), "").unwrap();
    open_connection_row(cx, s.win, "lite");
    let tab = s.shell.read_with(cx, |s, _| s.tab().unwrap().clone());
    cx.update_window(s.win, |_, w, cx| {
        tab.update(cx, |t, cx| t.set_sql("SELECT * FROM missing", w, cx));
        w.click("run-all", cx);
    })
    .unwrap();
    wait_real(cx, "the history entry", |_| {
        saved(&s)
            .iter()
            .any(|t| t.contains("SELECT * FROM missing"))
    });
    let mut texts = saved(&s);
    texts.push(label_of(cx, s.win, "status-connection").unwrap());
    assert_quiet(&texts);
}

#[test]
fn a_rename_that_changes_a_flagged_ssh_login_names_no_password() {
    let table = |name: &str, user: &str| {
        workspace(&format!(
            "dbento = 1\n[connections.{name}]\nengine = \"postgres\"\nhost = \"h\"\nuser = \"u\"\ndatabase = \"d\"\nssh = {{ host = \"jump\", user = \"{user}\" }}\n"
        ))
    };
    let home = tempfile::tempdir().unwrap();
    let home = SshHome::new(home.path(), "tester");
    let (old, new) = (table("a", &format!("u:{CANARY}")), table("b", "dev"));
    let renamed = secret_renames(&old, &new).remove(0);
    let (_, why) = rename_keys(&old, &new, &renamed, Some(&home))
        .ssh_password_stays
        .unwrap();
    assert_eq!(
        why,
        "the SSH login changed from (withheld)@jump:22 to dev@jump:22"
    );
}
