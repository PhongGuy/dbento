//! The proxy section's values as dbento.toml gets them: an untouched table comes back as loaded.
use dbento_app::proxy_form::{
    PROXY_PASSWORD_AGAIN, ProxyField, ProxyTyped, password_again, proxy_shown, proxy_spec,
};
use dbento_core::{ProxyKind, ProxySpec};

fn loaded() -> ProxySpec {
    let mut p = ProxySpec::new(ProxyKind::HttpConnect, "proxy.corp", 3128);
    p.user = Some("alice".into());
    p
}

fn typed(host: &str, port: &str) -> ProxyTyped {
    ProxyTyped {
        on: true,
        kind: ProxyKind::Socks5,
        host: host.into(),
        port: port.into(),
        user: String::new(),
    }
}

fn refused(field: ProxyField, says: &str) -> Result<Option<ProxySpec>, (ProxyField, String)> {
    Err((field, says.to_owned()))
}

#[test]
fn nothing_loaded_shows_unticked_socks5_and_empty_rows() {
    let want = ProxyTyped {
        on: false,
        ..typed("", "")
    };
    assert_eq!(proxy_shown(None), want);
}

#[test]
fn a_loaded_table_shows_every_key() {
    let want = ProxyTyped {
        on: true,
        kind: ProxyKind::HttpConnect,
        host: "proxy.corp".into(),
        port: "3128".into(),
        user: "alice".into(),
    };
    assert_eq!(proxy_shown(Some(&loaded())), want);
}

#[test]
fn unticked_writes_no_table_and_drops_a_loaded_one() {
    let off = ProxyTyped {
        on: false,
        ..typed("p", "1080")
    };
    assert_eq!(proxy_spec(None, &off), Ok(None));
    assert_eq!(proxy_spec(Some(&loaded()), &off), Ok(None));
}

#[test]
fn an_untouched_table_comes_back_exactly_as_loaded() {
    let l = loaded();
    assert_eq!(
        proxy_spec(Some(&l), &proxy_shown(Some(&l))),
        Ok(Some(l.clone()))
    );
    let mut padded = proxy_shown(Some(&l));
    padded.host = " proxy.corp ".into();
    assert_eq!(
        proxy_spec(Some(&l), &padded),
        Ok(Some(l)),
        "padding is no change"
    );
}

#[test]
fn a_partial_edit_changes_only_that_key() {
    let l = loaded();
    let mut t = proxy_shown(Some(&l));
    t.port = "8080".into();
    let mut want = l.clone();
    want.port = 8080;
    assert_eq!(proxy_spec(Some(&l), &t), Ok(Some(want)));

    let mut t = proxy_shown(Some(&l));
    t.kind = ProxyKind::Socks5;
    t.user = "  ".into();
    let mut want = l.clone();
    (want.kind, want.user) = (ProxyKind::Socks5, None);
    assert_eq!(proxy_spec(Some(&l), &t), Ok(Some(want)));
}

#[test]
fn a_new_table_is_written_trimmed() {
    let t = ProxyTyped {
        kind: ProxyKind::HttpConnect,
        user: " bob ".into(),
        ..typed(" p.corp ", " 3128 ")
    };
    let mut want = ProxySpec::new(ProxyKind::HttpConnect, "p.corp", 3128);
    want.user = Some("bob".into());
    assert_eq!(proxy_spec(None, &t), Ok(Some(want)));
}

#[test]
fn an_empty_host_is_refused_under_the_host() {
    assert_eq!(
        proxy_spec(None, &typed("  ", "")),
        refused(ProxyField::Host, "Enter the proxy host")
    );
    let mut t = proxy_shown(Some(&loaded()));
    t.host = String::new();
    assert_eq!(
        proxy_spec(Some(&loaded()), &t),
        refused(ProxyField::Host, "Enter the proxy host")
    );
}

#[test]
fn the_port_has_no_default_and_must_be_a_port() {
    assert_eq!(
        proxy_spec(None, &typed("p", " ")),
        refused(ProxyField::Port, "Enter the proxy port")
    );
    let mut t = proxy_shown(Some(&loaded()));
    t.port = String::new();
    assert_eq!(
        proxy_spec(Some(&loaded()), &t),
        refused(ProxyField::Port, "Enter the proxy port")
    );
    for bad in ["0", "65536", "80a", "-1"] {
        assert_eq!(
            proxy_spec(None, &typed("p", bad)),
            refused(ProxyField::Port, "Port must be a number from 1 to 65535"),
            "{bad}"
        );
    }
}

#[test]
fn the_password_is_asked_again_only_when_a_saved_login_changed_and_none_is_typed() {
    let l = loaded();
    let mut moved = l.clone();
    moved.port = 8080;
    assert!(password_again(Some(&l), Some(&moved), false));
    assert!(
        !password_again(Some(&l), Some(&moved), true),
        "a typed password is stored"
    );
    assert!(!password_again(Some(&l), Some(&l), false), "same login");
    assert!(
        !password_again(None, Some(&moved), false),
        "nothing was saved before"
    );
    let mut no_user = moved.clone();
    no_user.user = None;
    assert!(
        !password_again(Some(&l), Some(&no_user), false),
        "no user, no password"
    );
    assert!(!password_again(Some(&l), None, false), "proxy removed");
    assert_eq!(PROXY_PASSWORD_AGAIN, "Enter the proxy password again");
}
