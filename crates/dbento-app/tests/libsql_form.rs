//! The libsql connection form: its URL, token and CA, the eleventh card, and the keys it
//! drops and restores when the engine changes.
use crate::support;
use crate::support::present;
use dbento_app::connection_dialog::{ConnectionForm, Field};
use dbento_core::{ConnectionSpec, Engine, SecretSource};
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{AnyWindowHandle, AppContext as _, Entity, TestAppContext};

fn open(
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
fn set(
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
fn radio(cx: &mut TestAppContext, win: AnyWindowHandle, ix: usize) {
    cx.update_window(win, |_, w, cx| w.within("conn-engine").click(ix, cx))
        .unwrap();
    cx.run_until_parked();
}
fn edit(
    cx: &mut TestAppContext,
    f: &Entity<ConnectionForm>,
) -> Result<(String, ConnectionSpec), String> {
    f.read_with(cx, |f, cx| f.edit(cx))
}
fn shown(cx: &mut TestAppContext, f: &Entity<ConnectionForm>, field: Field) -> String {
    let state = f.read_with(cx, |f, _| f.input(field).clone());
    state.read_with(cx, |s, _| s.value().to_string())
}
fn engine_option(
    cx: &mut TestAppContext,
    win: AnyWindowHandle,
    ix: usize,
) -> (Option<String>, Option<bool>) {
    cx.update_window(win, |_, w, cx| {
        w.render_frame(cx);
        let o = w.within("conn-engine").find(ix);
        (o.label().map(str::to_owned), o.selected())
    })
    .unwrap()
}
fn lq() -> ConnectionSpec {
    let mut s = ConnectionSpec::new(Engine::Libsql);
    (s.url, s.tls_ca, s.secret) = (
        Some("libsql://app-acme.turso.io".into()),
        Some("certs/ca.pem".into()),
        Some(SecretSource::Env("DBENTO_SECRET_EDGE".into())),
    );
    s
}

#[gpui_kit::test]
fn the_eleventh_engine_is_libsql_with_a_url_a_token_and_a_ca(cx: &mut TestAppContext) {
    let (win, f) = open(cx, None);
    assert_eq!(engine_option(cx, win, 10).0.as_deref(), Some("libSQL"));
    radio(cx, win, 10);
    for id in ["conn-url", "conn-password", "conn-secret", "conn-tls-ca"] {
        assert!(present(cx, win, id), "{id}");
    }
    for id in [
        "conn-host",
        "conn-port",
        "conn-path",
        "conn-uri",
        "conn-database",
        "conn-user",
        "conn-tls",
        "conn-tls-cert",
        "conn-region",
    ] {
        assert!(!present(cx, win, id), "{id}");
    }
    set(cx, win, &f, Field::Name, "edge");
    set(cx, win, &f, Field::Url, "libsql://app-acme.turso.io");
    set(cx, win, &f, Field::TlsCa, "certs/ca.pem");
    let mut want = lq();
    want.secret = None;
    assert_eq!(edit(cx, &f), Ok(("edge".into(), want)));
}

#[gpui_kit::test]
fn a_loaded_libsql_connection_returns_unchanged(cx: &mut TestAppContext) {
    let (win, f) = open(cx, Some(("edge", lq())));
    assert_eq!(engine_option(cx, win, 10).1, Some(true));
    assert_eq!(edit(cx, &f), Ok(("edge".into(), lq())));
}

#[gpui_kit::test]
fn a_ca_typed_under_another_engines_tls_clears_on_switching_to_libsql(cx: &mut TestAppContext) {
    // Accepted: the TLS kind owns the CA input, and an engine without `tls` clears it.
    let (win, f) = open(cx, None);
    radio(cx, win, 0);
    set(cx, win, &f, Field::TlsCa, "certs/ca.pem");
    radio(cx, win, 10);
    assert_eq!(shown(cx, &f, Field::TlsCa), "");
}

#[gpui_kit::test]
fn leaving_libsql_drops_its_url_and_ca_and_coming_back_restores_them(cx: &mut TestAppContext) {
    let (win, f) = open(cx, Some(("edge", lq())));
    radio(cx, win, 6);
    set(cx, win, &f, Field::Uri, "mongodb://u@localhost/x");
    let (_, mg) = edit(cx, &f).unwrap();
    assert_eq!(
        (mg.engine, mg.url, mg.tls_ca),
        (Engine::Mongodb, None, None),
        "MongoDB takes neither key"
    );
    radio(cx, win, 10);
    assert_eq!(edit(cx, &f), Ok(("edge".into(), lq())));
}
