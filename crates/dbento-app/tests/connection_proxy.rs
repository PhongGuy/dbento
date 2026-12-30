//! The app with a proxied connection: the runner connects through it, a missing password
//! names its fix, and Duplicate and an in-app rename keep the proxy and its password.
use crate::support::{
    self, click_id, fill, here, label_of, launched, next_event, pg_spec, present, run_cmd,
    wait_real,
};
use dbento_app::connection_dialog::Field;
use dbento_app::explorer::connection_id;
use dbento_app::launch::Target;
use dbento_app::runner::{Event, RunnerSpec, spawn_on};
use dbento_app::ssh::SshContext;
use dbento_core::{MemoryStore, Secret, SecretKey, SecretStore, Workspace};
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
        untrusted_file: false,
    };
    let r = spawn_on(&here(), spec);
    let ev = r.events();
    r.send(run_cmd(1, "SELECT 1", None));
    let first = next_event(&ev).await;
    let Event::ConnectFailed { message, fix, .. } = &first else {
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
    let (win, shell) =
        support::start(cx, services, Some(Target::Workspace(fx.dir.path().into()))).unwrap();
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
    use dbento_core::{ConnectError, ConnectReason};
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
        cause: ConnectReason::Other,
    };
    assert_eq!(
        proxy_hint("my-pg", &down),
        None,
        "only a refused login has a fix"
    );
}

fn store_of(cx: &mut TestAppContext, o: &support::Opened) -> Arc<dyn SecretStore> {
    o.shell
        .read_with(cx, |s, _| Arc::clone(&s.services().store))
}

fn edit_px(cx: &mut TestAppContext, o: &support::Opened) {
    support::gear(cx, o.win, "px");
    wait_real(cx, "the dialog", |cx| present(cx, o.win, "conn-name"));
}

fn typed_proxy(cx: &mut TestAppContext, o: &support::Opened) -> String {
    let f = support::form(cx, o);
    f.read_with(cx, |f, cx| {
        f.input(Field::ProxyPassword).read(cx).value().to_string()
    })
}

#[gpui_kit::test]
fn the_typed_proxy_password_is_cleared_when_the_dialog_closes(cx: &mut TestAppContext) {
    let o = launched(cx, "", PX);
    edit_px(cx, &o);
    let cancelled = support::form(cx, &o);
    fill(cx, &o, Field::ProxyPassword, "cancelled-pw");
    assert_eq!(typed_proxy(cx, &o), "cancelled-pw");
    click_id(cx, o.win, "conn-cancel");
    click_id(cx, o.win, "discard-close");
    let left = cancelled.read_with(cx, |f, cx| {
        f.input(Field::ProxyPassword).read(cx).value().to_string()
    });
    assert_eq!(left, "", "cleared on Cancel");

    edit_px(cx, &o);
    let saved = support::form(cx, &o);
    fill(cx, &o, Field::ProxyPassword, PW);
    click_id(cx, o.win, "conn-save");
    let left = saved.read_with(cx, |f, cx| {
        f.input(Field::ProxyPassword).read(cx).value().to_string()
    });
    assert_eq!(left, "", "cleared on Save");
}

#[gpui_kit::test]
fn a_typed_proxy_password_goes_to_its_pinned_entry_only(cx: &mut TestAppContext) {
    let o = launched(cx, "", PX);
    let store = store_of(cx, &o);
    edit_px(cx, &o);
    fill(cx, &o, Field::ProxyPassword, PW);
    click_id(cx, o.win, "conn-save");
    let key = o.fx.ws.proxy_password_target("px").unwrap();
    wait_real(cx, "the stored proxy password", |_| {
        store.get(&key).unwrap().is_some()
    });
    assert_eq!(store.get(&key).unwrap().unwrap().expose(), PW);
    let text = std::fs::read_to_string(o.fx.dir.path().join("dbento.toml")).unwrap();
    assert!(!text.contains(PW), "never in the file: {text}");
}

#[gpui_kit::test]
fn a_changed_proxy_login_drops_the_old_entry_and_stores_the_typed_one(cx: &mut TestAppContext) {
    let o = launched(cx, "", PX);
    let store = store_of(cx, &o);
    let old = o.fx.ws.proxy_password_target("px").unwrap();
    store.set(&old, &Secret::new("stale")).unwrap();
    edit_px(cx, &o);
    fill(cx, &o, Field::ProxyUser, "bob");
    fill(cx, &o, Field::ProxyPassword, PW);
    click_id(cx, o.win, "conn-save");
    let new = SecretKey::proxy_password(o.fx.ws.dir(), "px", "http://bob@127.0.0.1:9");
    wait_real(cx, "the new entry", |_| store.get(&new).unwrap().is_some());
    assert_eq!(store.get(&new).unwrap().unwrap().expose(), PW);
    assert!(
        store.get(&old).unwrap().is_none(),
        "the old login's entry is gone"
    );
}

#[gpui_kit::test]
fn removing_the_proxy_drops_its_entry(cx: &mut TestAppContext) {
    let o = launched(cx, "", PX);
    let store = store_of(cx, &o);
    let old = o.fx.ws.proxy_password_target("px").unwrap();
    store.set(&old, &Secret::new("stale")).unwrap();
    edit_px(cx, &o);
    support::into_view(cx, o.win, "conn-proxy");
    click_id(cx, o.win, "conn-proxy");
    click_id(cx, o.win, "conn-save");
    wait_real(cx, "the dropped entry", |_| {
        store.get(&old).unwrap().is_none()
    });
    let text = std::fs::read_to_string(o.fx.dir.path().join("dbento.toml")).unwrap();
    assert!(
        text.contains("[connections.px]") && !text.contains("[connections.px.proxy]"),
        "{text}"
    );
}

/// A Test result other than "Testing…", after a click on Test.
fn tested(cx: &mut TestAppContext, o: &support::Opened) -> String {
    click_id(cx, o.win, "conn-test");
    wait_real(cx, "the test result", |cx| {
        label_of(cx, o.win, "conn-test-result").is_some_and(|l| l != "Testing\u{2026}")
    });
    label_of(cx, o.win, "conn-test-result").unwrap()
}

#[gpui_kit::test]
fn test_uses_the_typed_proxy_password_before_the_stored_one(cx: &mut TestAppContext) {
    // The proxy runs on its own runtime, which stays alive for the whole test.
    let rt = tokio::runtime::Runtime::new().unwrap();
    let proxy = rt.block_on(ConnectProxy::start(Some(("alice", PW)), &[]));
    let conn = PX.replace(
        "[connections.px.proxy]\ntype = \"http\"\nhost = \"127.0.0.1\"\nport = 9\n",
        &format!(
            "[connections.px.proxy]\ntype = \"http\"\nhost = \"127.0.0.1\"\nport = {}\n",
            proxy.port()
        ),
    );
    let o = launched(cx, "", &conn);
    let store = store_of(cx, &o);
    let key = SecretKey::proxy_password(
        o.fx.ws.dir(),
        "px",
        format!("http://alice@127.0.0.1:{}", proxy.port()),
    );
    store.set(&key, &Secret::new("stale")).unwrap();
    edit_px(cx, &o);
    let stored = tested(cx, &o);
    assert!(
        stored.contains("refused the login"),
        "the stored password is wrong: {stored}"
    );
    fill(cx, &o, Field::ProxyPassword, PW);
    let typed = tested(cx, &o);
    assert!(
        typed.starts_with("Failed:") && !typed.contains("refused the login"),
        "{typed}"
    );
    assert!(
        proxy.targets().iter().any(|t| t == "127.0.0.1:9"),
        "past the proxy to the database port: {:?}",
        proxy.targets()
    );
    drop(rt);
}
