//! The app with a proxied connection: the runner connects through it, a missing password
//! names its fix, and Duplicate and an in-app rename keep the proxy and its password.
use crate::support::{
    self, click_id, here, launched, next_event, pg_spec, present, run_cmd, wait_real,
};
use dbento_app::app::start;
use dbento_app::connection_dialog::Field;
use dbento_app::explorer::connection_id;
use dbento_app::launch::Target;
use dbento_app::runner::{Event, RunnerSpec, spawn_on};
use dbento_app::ssh::SshContext;
use dbento_core::{MemoryStore, Secret, SecretStore, Workspace};
use dbento_testkit::{ConnectProxy, SECRET_VAR};
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{AppContext as _, TestAppContext};
use std::sync::Arc;

const PW: &str = "app-proxy-Pw";
const PX: &str = "[connections.px]\nengine = \"postgres\"\nhost = \"127.0.0.1\"\nport = 9\ndatabase = \"x\"\nuser = \"x\"\n[connections.px.proxy]\ntype = \"http\"\nhost = \"127.0.0.1\"\nport = 9\nuser = \"alice\"\n";

fn proxy_table(port: u16) -> String {
    format!(
        "[connections.pg.proxy]\ntype = \"http\"\nhost = \"127.0.0.1\"\nport = {port}\nuser = \"alice\"\n"
    )
}

#[tokio::test(flavor = "multi_thread")]
async fn the_runner_connects_through_the_proxy_with_the_password_from_the_env() {
    let proxy = ConnectProxy::start(Some(("alice", PW)), &[]).await;
    let (db, _dir, mut spec) = pg_spec(&proxy_table(proxy.port())).await;
    let password = db.password().to_owned();
    spec.env = Arc::new(move |v| match v {
        "DBENTO_PROXY_PASSWORD_PG" => Some(PW.to_owned()),
        v if v == SECRET_VAR => Some(password.clone()),
        _ => None,
    });
    let r = spawn_on(&here(), spec);
    let ev = r.events();
    r.send(run_cmd(1, "SELECT 41 + 1", None));
    let first = next_event(&ev).await;
    assert!(matches!(first, Event::Connected { .. }), "{first:?}");
    let want = format!("{}:{}", db.host(), db.port());
    let t = proxy.targets();
    assert!(!t.is_empty() && t.iter().all(|t| *t == want), "{t:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_missing_proxy_password_names_its_fix() {
    let proxy = ConnectProxy::start(Some(("alice", PW)), &[]).await;
    // A keychain password that is not saved either, so the database-secret hint exists and
    // must stay out; the proxy refuses before any database is reached.
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("dbento.toml"),
        format!(
            "dbento = 1\n[connections.pg]\nengine = \"postgres\"\nhost = \"127.0.0.1\"\nport = 9\ndatabase = \"x\"\nuser = \"x\"\n{}",
            proxy_table(proxy.port())
        ),
    )
    .unwrap();
    let spec = RunnerSpec {
        workspace: Arc::new(Workspace::open(dir.path()).unwrap()),
        connection: "pg".into(),
        store: Arc::new(MemoryStore::new()),
        env: Arc::new(|_| None),
        ssh: SshContext::none(),
    };
    let r = spawn_on(&here(), spec);
    let ev = r.events();
    r.send(run_cmd(1, "SELECT 1", None));
    let first = next_event(&ev).await;
    let Event::ConnectFailed { message, fix } = &first else {
        panic!("{first:?}")
    };
    assert!(message.contains("refused the login"), "{message}");
    assert!(
        !message.contains("hint:"),
        "no database-secret hint: {message}"
    );
    let fix = fix.as_deref().expect("a fix");
    assert!(
        fix.contains("--proxy-password") && fix.contains("DBENTO_PROXY_PASSWORD_PG"),
        "{fix}"
    );
}

#[gpui_kit::test]
fn duplicate_keeps_the_proxy_table(cx: &mut TestAppContext) {
    let o = launched(cx, "", PX);
    cx.update_window(o.win, |_, w, cx| w.right_click(connection_id("px"), cx))
        .unwrap();
    cx.run_until_parked();
    click_id(cx, o.win, "menu-duplicate");
    click_id(cx, o.win, "conn-save");
    let path = o.fx.dir.path().join("dbento.toml");
    wait_real(cx, "the copy", |_| {
        std::fs::read_to_string(&path)
            .unwrap()
            .contains("[connections.px-copy.proxy]")
    });
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(
        text.contains("[connections.px-copy.proxy]\ntype = \"http\"\nhost = \"127.0.0.1\"\nport = 9\nuser = \"alice\"\n"),
        "{text}"
    );
}

#[gpui_kit::test]
fn an_in_app_rename_moves_the_proxy_password(cx: &mut TestAppContext) {
    support::init(cx);
    support::init_tokio(cx);
    let fx = support::fixture("", PX);
    let store: Arc<dyn SecretStore> = Arc::new(MemoryStore::new());
    let old = fx.ws.proxy_password_target("px").unwrap();
    store.set(&old, &Secret::new(PW)).unwrap();
    let files = tempfile::tempdir().unwrap();
    let mut services = support::services(files.path());
    services.store = Arc::clone(&store);
    let (win, shell) = cx
        .update(|cx| start(services, Some(Target::Workspace(fx.dir.path().into())), cx))
        .unwrap();
    present(cx, win, "connection-list");
    support::gear(cx, win, "px");
    wait_real(cx, "the dialog", |cx| present(cx, win, "conn-name"));
    let f = shell.read_with(cx, |s, _| s.connection_form().cloned().unwrap());
    let state = f.read_with(cx, |f, _| f.input(Field::Name).clone());
    cx.update_window(win, |_, w, cx| {
        state.update(cx, |s, cx| s.set_value("px2".to_owned(), w, cx))
    })
    .unwrap();
    cx.run_until_parked();
    click_id(cx, win, "conn-save");
    let new = old.renamed("px2");
    wait_real(cx, "the moved proxy password", |_| {
        store.get(&new).unwrap().is_some()
    });
    assert!(store.get(&old).unwrap().is_none(), "the old entry is gone");
}

#[test]
fn the_proxy_hint_names_the_owner() {
    use dbento_app::link::proxy_hint;
    use dbento_core::ConnectError;
    let auth = ConnectError::ProxyAuth {
        address: "p:1".into(),
    };
    let hint = proxy_hint("my-pg", &auth).unwrap();
    assert!(
        hint.contains("dbento secret set my-pg --proxy-password")
            && hint.contains("DBENTO_PROXY_PASSWORD_MY_PG"),
        "{hint}"
    );
    let down = ConnectError::ProxyConnect {
        address: "p:1".into(),
        message: "timed out".into(),
    };
    assert_eq!(
        proxy_hint("my-pg", &down),
        None,
        "only a refused login has a fix"
    );
}
