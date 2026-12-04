//! The connection dialog's proxy section as shown: the tick, its rows and notes, and the
//! refusals Save shows in the workspace rules' own words.
use crate::connection_proxy_form::{edit, open, px, radio, set};
use crate::support::{self, click_id, fill, into_view, label_of, launched, present, wait_real};
use dbento_app::connection_dialog::{Field, PIN_NOTE};
use dbento_app::proxy_form::{PROXY_NOTE, PROXY_PASSWORD_AGAIN, PROXY_SSH_NOTE};
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{AnyWindowHandle, AppContext as _, TestAppContext};

fn click(cx: &mut TestAppContext, win: AnyWindowHandle, id: &'static str) {
    into_view(cx, win, id);
    cx.update_window(win, |_, w, cx| w.click(id, cx)).unwrap();
    cx.run_until_parked();
}

#[gpui_kit::test]
fn the_tick_opens_every_proxy_row_with_its_note(cx: &mut TestAppContext) {
    let (win, _f) = open(cx, None);
    assert!(present(cx, win, "conn-proxy"), "Postgres takes a proxy");
    assert!(
        !present(cx, win, "conn-proxy-host"),
        "rows wait for the tick"
    );
    click(cx, win, "conn-proxy");
    for id in [
        "conn-proxy-type",
        "conn-proxy-host",
        "conn-proxy-port",
        "conn-proxy-user",
        "conn-proxy-password",
        "conn-proxy-note",
    ] {
        assert!(present(cx, win, id), "{id}");
    }
    assert_eq!(
        label_of(cx, win, "conn-proxy-note").as_deref(),
        Some(PROXY_NOTE)
    );
    assert!(!present(cx, win, "conn-proxy-password-note"));
}

#[gpui_kit::test]
fn the_type_segment_picks_http(cx: &mut TestAppContext) {
    let (win, f) = open(cx, Some(("px", px())));
    radio(cx, win, "conn-proxy-type", 0);
    let (_, spec) = edit(cx, &f).unwrap();
    assert_eq!(spec.proxy.unwrap().kind, dbento_core::ProxyKind::Socks5);
    radio(cx, win, "conn-proxy-type", 1);
    assert_eq!(edit(cx, &f), Ok(("px".into(), px())));
}

#[gpui_kit::test]
fn a_fresh_file_engine_form_shows_no_tick(cx: &mut TestAppContext) {
    let (win, _f) = open(cx, None);
    radio(cx, win, "conn-engine", 1);
    assert!(!present(cx, win, "conn-proxy"), "SQLite has no TCP server");
}

#[gpui_kit::test]
fn a_ticked_proxy_stays_shown_on_sqlite_until_unticked(cx: &mut TestAppContext) {
    let (win, _f) = open(cx, Some(("px", px())));
    radio(cx, win, "conn-engine", 1);
    assert!(
        present(cx, win, "conn-proxy-host"),
        "a proxy is never dropped silently"
    );
    click(cx, win, "conn-proxy");
    assert!(!present(cx, win, "conn-proxy"), "off on SQLite, so hidden");
}

#[gpui_kit::test]
fn a_password_without_a_user_is_refused(cx: &mut TestAppContext) {
    let (win, f) = open(cx, Some(("px", px())));
    set(cx, win, &f, Field::ProxyUser, "");
    set(cx, win, &f, Field::ProxyPassword, "pw");
    assert_eq!(
        edit(cx, &f),
        Err("Enter the proxy user to store a password".into())
    );
}

#[gpui_kit::test]
fn a_changed_login_asks_for_the_password_again(cx: &mut TestAppContext) {
    let (win, f) = open(cx, Some(("px", px())));
    set(cx, win, &f, Field::ProxyUser, "bob");
    into_view(cx, win, "conn-proxy-password-note");
    assert_eq!(
        label_of(cx, win, "conn-proxy-password-note").as_deref(),
        Some(PROXY_PASSWORD_AGAIN)
    );
    set(cx, win, &f, Field::ProxyPassword, "pw");
    assert!(
        !present(cx, win, "conn-proxy-password-note"),
        "a typed password is stored"
    );
}

const PX: &str = "[connections.px]\nengine = \"postgres\"\nhost = \"127.0.0.1\"\nport = 9\ndatabase = \"x\"\nuser = \"x\"\n[connections.px.proxy]\ntype = \"http\"\nhost = \"127.0.0.1\"\nport = 9\nuser = \"alice\"\n";

#[gpui_kit::test]
fn save_writes_a_proxy_beside_ssh(cx: &mut TestAppContext) {
    let o = launched(cx, "", PX);
    let file = o.fx.dir.path().join("dbento.toml");
    support::gear(cx, o.win, "px");
    wait_real(cx, "the dialog", |cx| present(cx, o.win, "conn-name"));
    click(cx, o.win, "conn-ssh");
    fill(cx, &o, Field::SshHost, "bastion");
    click_id(cx, o.win, "conn-save");
    wait_real(cx, "both tables", |_| {
        let text = std::fs::read_to_string(&file).unwrap();
        text.contains("[connections.px.proxy]")
            && text.contains("[connections.px.ssh]\nhost = \"bastion\"\n")
    });
}

#[gpui_kit::test]
fn save_shows_the_workspace_rules_own_words(cx: &mut TestAppContext) {
    let o = launched(cx, "", PX);
    let file = o.fx.dir.path().join("dbento.toml");
    let before = std::fs::read_to_string(&file).unwrap();
    support::gear(cx, o.win, "px");
    wait_real(cx, "the dialog", |cx| present(cx, o.win, "conn-name"));
    radio(cx, o.win, "conn-engine", 1);
    fill(cx, &o, Field::Path, "data/app.db");
    click_id(cx, o.win, "conn-save");
    let says = label_of(cx, o.win, "conn-error").unwrap_or_default();
    assert!(says.contains("`proxy` is not valid for sqlite"), "{says}");
    assert_eq!(
        std::fs::read_to_string(&file).unwrap(),
        before,
        "nothing written"
    );
}

#[gpui_kit::test]
fn adding_a_proxy_moves_the_saved_database_password_pin(cx: &mut TestAppContext) {
    let o = launched(cx, "", "");
    support::gear(cx, o.win, "nopg");
    wait_real(cx, "the dialog", |cx| present(cx, o.win, "conn-name"));
    assert!(!present(cx, o.win, "conn-pin-note"));
    fill(cx, &o, Field::ProxyHost, "proxy.corp");
    fill(cx, &o, Field::ProxyPort, "1080");
    click(cx, o.win, "conn-proxy");
    assert_eq!(
        label_of(cx, o.win, "conn-pin-note").as_deref(),
        Some(PIN_NOTE)
    );
}

#[gpui_kit::test]
fn with_ssh_ticked_the_note_says_the_proxy_resolves_the_ssh_server(cx: &mut TestAppContext) {
    let (win, _f) = open(cx, Some(("px", px())));
    assert_eq!(
        label_of(cx, win, "conn-proxy-note").as_deref(),
        Some(PROXY_NOTE)
    );
    click(cx, win, "conn-ssh");
    assert_eq!(
        label_of(cx, win, "conn-proxy-note").as_deref(),
        Some(
            "The SSH server's host is resolved by the proxy; the database host by the SSH server."
        )
    );
    assert_eq!(
        label_of(cx, win, "conn-proxy-note").as_deref(),
        Some(PROXY_SSH_NOTE)
    );
    click(cx, win, "conn-ssh");
    assert_eq!(
        label_of(cx, win, "conn-proxy-note").as_deref(),
        Some(PROXY_NOTE)
    );
}
