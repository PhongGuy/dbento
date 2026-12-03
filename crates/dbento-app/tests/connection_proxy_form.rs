//! The connection form's proxy state: the `proxy` table its spec carries, kept across an
//! engine switch and refilled by a reload.
use crate::support;
use dbento_app::connection_dialog::{ConnectionForm, Field};
use dbento_core::{ConnectionSpec, Engine, ProxyKind, ProxySpec};
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{AnyWindowHandle, AppContext as _, Entity, TestAppContext};

pub(crate) fn open(
    cx: &mut TestAppContext,
    existing: Option<(&str, ConnectionSpec)>,
) -> (AnyWindowHandle, Entity<ConnectionForm>) {
    support::init(cx);
    let existing = existing.map(|(n, s)| (n.to_owned(), s));
    cx.update(|cx| {
        gpui_kit::open_window(Default::default(), cx, |window, cx| {
            cx.new(|cx| ConnectionForm::new(existing, Vec::new(), false, window, cx))
        })
    })
    .unwrap()
}

pub(crate) fn set(
    cx: &mut TestAppContext,
    win: AnyWindowHandle,
    f: &Entity<ConnectionForm>,
    field: Field,
    text: &str,
) {
    let state = f.read_with(cx, |f, _| f.input(field).clone());
    cx.update_window(win, |_, w, cx| {
        state.update(cx, |s, cx| s.set_value(text.to_owned(), w, cx))
    })
    .unwrap();
    cx.run_until_parked();
}

pub(crate) fn radio(cx: &mut TestAppContext, win: AnyWindowHandle, group: &'static str, ix: usize) {
    support::into_view(cx, win, group);
    cx.update_window(win, |_, w, cx| w.within(group).click(ix, cx))
        .unwrap();
    cx.run_until_parked();
}

pub(crate) fn edit(
    cx: &mut TestAppContext,
    f: &Entity<ConnectionForm>,
) -> Result<(String, ConnectionSpec), String> {
    f.read_with(cx, |f, cx| f.edit(cx))
}

pub(crate) fn value(cx: &mut TestAppContext, f: &Entity<ConnectionForm>, field: Field) -> String {
    f.read_with(cx, |f, cx| f.input(field).read(cx).value().to_string())
}

fn tick(cx: &mut TestAppContext, f: &Entity<ConnectionForm>, on: bool) {
    f.update(cx, |f, cx| f.set_proxy_on(on, cx));
    cx.run_until_parked();
}

pub(crate) fn table() -> ProxySpec {
    let mut p = ProxySpec::new(ProxyKind::HttpConnect, "proxy.corp", 3128);
    p.user = Some("alice".into());
    p
}

pub(crate) fn nopg() -> ConnectionSpec {
    let mut s = ConnectionSpec::new(Engine::Postgres);
    (s.host, s.port, s.database, s.user) = (
        Some("127.0.0.1".into()),
        Some(9),
        Some("x".into()),
        Some("x".into()),
    );
    s
}

pub(crate) fn px() -> ConnectionSpec {
    let mut s = nopg();
    s.proxy = Some(table());
    s
}

#[gpui_kit::test]
fn a_new_proxy_is_written_from_the_rows(cx: &mut TestAppContext) {
    let (win, f) = open(cx, None);
    for (field, text) in [
        (Field::Name, "pg"),
        (Field::Host, "127.0.0.1"),
        (Field::Port, "9"),
        (Field::Database, "x"),
        (Field::User, "x"),
    ] {
        set(cx, win, &f, field, text);
    }
    tick(cx, &f, true);
    f.update(cx, |f, cx| f.set_proxy_kind(ProxyKind::HttpConnect, cx));
    set(cx, win, &f, Field::ProxyHost, "proxy.corp");
    set(cx, win, &f, Field::ProxyPort, "3128");
    set(cx, win, &f, Field::ProxyUser, "alice");
    assert_eq!(edit(cx, &f), Ok(("pg".into(), px())));
}

#[gpui_kit::test]
fn an_untouched_proxied_form_returns_the_loaded_spec(cx: &mut TestAppContext) {
    let (_win, f) = open(cx, Some(("px", px())));
    assert_eq!(value(cx, &f, Field::ProxyHost), "proxy.corp");
    assert_eq!(value(cx, &f, Field::ProxyPort), "3128");
    assert_eq!(value(cx, &f, Field::ProxyUser), "alice");
    assert_eq!(edit(cx, &f), Ok(("px".into(), px())));
    assert!(
        f.read_with(cx, |f, cx| f.proxy_password(cx)).is_none(),
        "never prefilled"
    );
}

#[gpui_kit::test]
fn an_empty_host_or_port_is_refused(cx: &mut TestAppContext) {
    let (win, f) = open(cx, Some(("px", px())));
    set(cx, win, &f, Field::ProxyHost, "");
    assert_eq!(edit(cx, &f), Err("Enter the proxy host".into()));
    set(cx, win, &f, Field::ProxyHost, "proxy.corp");
    set(cx, win, &f, Field::ProxyPort, "");
    assert_eq!(edit(cx, &f), Err("Enter the proxy port".into()));
}

#[gpui_kit::test]
fn the_typed_password_counts_only_while_ticked(cx: &mut TestAppContext) {
    let (win, f) = open(cx, Some(("px", px())));
    set(cx, win, &f, Field::ProxyPassword, "pw");
    let typed = f.read_with(cx, |f, cx| {
        f.proxy_password(cx).map(|s| s.expose().to_owned())
    });
    assert_eq!(typed.as_deref(), Some("pw"));
    tick(cx, &f, false);
    assert!(f.read_with(cx, |f, cx| f.proxy_password(cx)).is_none());
    let (_, spec) = edit(cx, &f).unwrap();
    assert_eq!(spec.proxy, None, "unticking removes the table");
}

#[gpui_kit::test]
fn switching_to_sqlite_keeps_the_proxy_until_unticked(cx: &mut TestAppContext) {
    let (win, f) = open(cx, Some(("px", px())));
    radio(cx, win, "conn-engine", 1);
    set(cx, win, &f, Field::Path, "data/app.db");
    let (_, spec) = edit(cx, &f).unwrap();
    assert_eq!((spec.engine, spec.proxy), (Engine::Sqlite, Some(table())));
    radio(cx, win, "conn-engine", 0);
    assert_eq!(
        value(cx, &f, Field::ProxyHost),
        "proxy.corp",
        "inputs keep their text"
    );
    radio(cx, win, "conn-engine", 1);
    tick(cx, &f, false);
    let (_, spec) = edit(cx, &f).unwrap();
    assert_eq!(spec.proxy, None);
}

#[gpui_kit::test]
fn a_reload_refills_untouched_proxy_rows(cx: &mut TestAppContext) {
    let (win, f) = open(cx, Some(("px", px())));
    let mut now = px();
    now.proxy.as_mut().unwrap().port = 8080;
    cx.update_window(win, |_, w, cx| {
        f.update(cx, |f, cx| f.rebase(Some(now.clone()), Vec::new(), w, cx))
    })
    .unwrap();
    cx.run_until_parked();
    assert_eq!(value(cx, &f, Field::ProxyPort), "8080");
    assert_eq!(edit(cx, &f), Ok(("px".into(), now)));
    cx.update_window(win, |_, w, cx| {
        f.update(cx, |f, cx| f.rebase(Some(nopg()), Vec::new(), w, cx))
    })
    .unwrap();
    cx.run_until_parked();
    let (_, spec) = edit(cx, &f).unwrap();
    assert_eq!(spec.proxy, None, "the table went, so the tick did");
}
