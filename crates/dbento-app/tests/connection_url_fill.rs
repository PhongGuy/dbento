//! Filling the connection form from a URL: what changes, what stays, and Undo.
use crate::support::{self, click_id, fill, form, label_of, opened};
use dbento_app::connection_dialog::{ConnectionForm, Field, PIN_NOTE};
use dbento_core::{
    ConnectionSpec, Engine, ProxyKind, ProxySpec, SecretKey, SecretSource, SshSpec, TlsMode,
};
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{AnyWindowHandle, AppContext as _, Entity, TestAppContext};

type Form = (AnyWindowHandle, Entity<ConnectionForm>);

fn open(cx: &mut TestAppContext, existing: Option<ConnectionSpec>) -> Form {
    support::init(cx);
    window(cx, existing)
}
fn window(cx: &mut TestAppContext, existing: Option<ConnectionSpec>) -> Form {
    let existing = existing.map(|s| ("old".to_owned(), s));
    support::open_window(cx, Default::default(), move |window, cx| {
        cx.new(|cx| ConnectionForm::new(existing, Vec::new(), false, window, cx))
    })
    .unwrap()
}
fn paste(cx: &mut TestAppContext, (win, f): &Form, url: &str) {
    cx.update_window(*win, |_, w, cx| {
        f.update(cx, |f, cx| f.fill_from_url(url, w, cx))
    })
    .unwrap();
    cx.run_until_parked();
}
fn undo(cx: &mut TestAppContext, (win, f): &Form) {
    cx.update_window(*win, |_, w, cx| {
        f.update(cx, |f, cx| f.undo_url_fill(w, cx))
    })
    .unwrap();
    cx.run_until_parked();
}
fn set(cx: &mut TestAppContext, (win, f): &Form, field: Field, text: &str) {
    let input = f.read_with(cx, |f, _| f.input(field).clone());
    cx.update_window(*win, |_, w, cx| {
        input.update(cx, |s, cx| s.set_value(text.to_owned(), w, cx))
    })
    .unwrap();
}
fn value(cx: &mut TestAppContext, f: &Entity<ConnectionForm>, field: Field) -> String {
    let input = f.read_with(cx, |f, _| f.input(field).clone());
    input.read_with(cx, |s, _| s.value().to_string())
}
/// Name, host, port, database, user and password as the inputs hold them.
fn values(cx: &mut TestAppContext, f: &Entity<ConnectionForm>) -> [String; 6] {
    [
        Field::Name,
        Field::Host,
        Field::Port,
        Field::Database,
        Field::User,
        Field::Password,
    ]
    .map(|field| value(cx, f, field))
}
fn notes(cx: &mut TestAppContext, f: &Entity<ConnectionForm>) -> Vec<String> {
    f.read_with(cx, |f, _| f.url_notes().to_vec())
}
fn spec(cx: &mut TestAppContext, f: &Entity<ConnectionForm>) -> ConnectionSpec {
    f.read_with(cx, |f, cx| f.edit(cx)).unwrap().1
}
fn pg() -> ConnectionSpec {
    let mut s = ConnectionSpec::new(Engine::Postgres);
    (s.host, s.port) = (Some("old.co".into()), Some(6000));
    (s.database, s.user) = (Some("olddb".into()), Some("me".into()));
    s
}

#[gpui_kit::test]
fn a_url_fills_every_field_and_the_name(cx: &mut TestAppContext) {
    let form = open(cx, None);
    paste(
        cx,
        &form,
        "postgres://app:Q9z-one@db.co:5433/shop?sslmode=require",
    );
    assert_eq!(
        values(cx, &form.1),
        ["shop", "db.co", "5433", "shop", "app", "Q9z-one"]
    );
    assert_eq!(spec(cx, &form.1).tls, Some(TlsMode::Verify));
    assert_eq!(
        notes(cx, &form.1),
        ["The URL asks for sslmode=require. Dbento also checks the server's certificate."]
    );
    assert!(form.1.read_with(cx, |f, _| f.filled_from_url()));
}

#[gpui_kit::test]
fn a_part_the_url_lacks_is_cleared_and_the_rest_stays(cx: &mut TestAppContext) {
    let mut old = pg();
    old.statement_timeout = Some("30s".into());
    let form = open(cx, Some(old));
    set(cx, &form, Field::Password, "Q9z-typed");
    paste(cx, &form, "mysql://db.co");
    assert_eq!(values(cx, &form.1), ["old", "db.co", "", "", "", ""]);
    assert_eq!(value(cx, &form.1, Field::Timeout), "30s");
    assert_eq!(form.1.read_with(cx, |f, _| f.engine()), Engine::Mysql);
    assert_eq!(
        notes(cx, &form.1),
        ["The URL names no user. Fill it in before saving."]
    );
}

#[gpui_kit::test]
fn a_refused_url_changes_nothing(cx: &mut TestAppContext) {
    let form = open(cx, Some(pg()));
    set(cx, &form, Field::Password, "Q9z-typed");
    let before = values(cx, &form.1);
    paste(cx, &form, "mysql://u:p@ss/w@host");
    assert_eq!(values(cx, &form.1), before);
    let (engine, filled) = form
        .1
        .read_with(cx, |f, _| (f.engine(), f.filled_from_url()));
    assert_eq!((engine, filled), (Engine::Postgres, false));
    let error = form
        .1
        .read_with(cx, |f, _| f.url_error().map(str::to_owned));
    assert!(
        error
            .unwrap()
            .starts_with("The password seems to hold characters a URL must encode")
    );
    undo(cx, &form);
    assert_eq!(values(cx, &form.1), before, "nothing to undo");
    let host = form.1.read_with(cx, |f, _| f.input(Field::Host).clone());
    cx.update_window(form.0, |_, w, cx| {
        host.update(cx, |s, cx| s.focus(w, cx));
        w.input("x", cx);
    })
    .unwrap();
    cx.run_until_parked();
    assert_eq!(
        form.1
            .read_with(cx, |f, _| f.url_error().map(str::to_owned)),
        None
    );
}

#[gpui_kit::test]
fn two_fills_undo_one_at_a_time(cx: &mut TestAppContext) {
    let form = open(cx, None);
    set(cx, &form, Field::Host, "typed.co");
    set(cx, &form, Field::Password, "Q9z-typed");
    let first = values(cx, &form.1);
    paste(cx, &form, "postgres://app:Q9z-one@db.co/shop");
    let second = values(cx, &form.1);
    paste(cx, &form, "mysql://bob:Q9z-two@db2.co/two?sslMode=REQUIRED");
    assert_eq!(
        values(cx, &form.1),
        ["shop", "db2.co", "", "two", "bob", "Q9z-two"]
    );
    set(cx, &form, Field::Host, "later.co");
    undo(cx, &form);
    assert_eq!(
        values(cx, &form.1),
        second,
        "a later edit to a filled field goes too"
    );
    assert_eq!(form.1.read_with(cx, |f, _| f.engine()), Engine::Postgres);
    assert_eq!(
        notes(cx, &form.1),
        Vec::<String>::new(),
        "the second fill's note is gone"
    );
    undo(cx, &form);
    assert_eq!(values(cx, &form.1), first);
    assert!(!form.1.read_with(cx, |f, _| f.filled_from_url()));
}

#[gpui_kit::test]
fn a_reload_forgets_the_fills(cx: &mut TestAppContext) {
    let form = open(cx, Some(pg()));
    paste(cx, &form, "postgres://app:Q9z-one@db.co/shop?options=x");
    assert!(form.1.read_with(cx, |f, _| f.filled_from_url()));
    let mut now = pg();
    now.tls_ca = Some("new-ca.pem".into());
    let (win, f) = &form;
    cx.update_window(*win, |_, w, cx| {
        f.update(cx, |f, cx| f.rebase(Some(now), Vec::new(), w, cx))
    })
    .unwrap();
    cx.run_until_parked();
    assert!(!f.read_with(cx, |f, _| f.filled_from_url()));
    assert_eq!(notes(cx, f), Vec::<String>::new());
    let before = values(cx, f);
    undo(cx, &form);
    assert_eq!(values(cx, f), before, "what was pasted stays");
    assert_eq!(value(cx, f, Field::Host), "db.co");
    let ca = value(cx, f, Field::TlsCa);
    assert_eq!(ca, "new-ca.pem", "the reloaded value stays");
}

#[gpui_kit::test]
fn a_password_moves_the_secret_to_the_keychain(cx: &mut TestAppContext) {
    let mut old = pg();
    let env = SecretSource::Env("DBENTO_SECRET_OLD".into());
    old.secret = Some(env.clone());
    let form = open(cx, Some(old));
    paste(cx, &form, "postgres://app@db.co/shop");
    assert_eq!(
        spec(cx, &form.1).secret,
        Some(env.clone()),
        "no password, so the source stays"
    );
    paste(cx, &form, "postgres://app:Q9z-one@db.co/shop");
    assert_eq!(spec(cx, &form.1).secret, Some(SecretSource::Keychain));
    undo(cx, &form);
    assert_eq!(spec(cx, &form.1).secret, Some(env));
}

#[gpui_kit::test]
fn a_silent_url_keeps_verify_but_not_off(cx: &mut TestAppContext) {
    support::init(cx);
    for (was, now, says) in [
        (
            TlsMode::Off,
            None,
            vec!["TLS was off and is now the default for the new server."],
        ),
        (TlsMode::Verify, Some(TlsMode::Verify), vec![]),
    ] {
        let mut old = pg();
        old.tls = Some(was);
        let form = window(cx, Some(old));
        paste(cx, &form, "postgres://app@db.co/shop");
        assert_eq!(spec(cx, &form.1).tls, now);
        assert_eq!(notes(cx, &form.1), says);
    }
}

#[gpui_kit::test]
fn a_client_certificate_goes_only_when_tls_no_longer_verifies(cx: &mut TestAppContext) {
    let mut old = pg();
    (old.tls_cert, old.tls_key) = (Some("c.pem".into()), Some("k.pem".into()));
    let form = open(cx, Some(old));
    set(cx, &form, Field::KeyPassphrase, "Q9z-phrase");
    let files = [Field::TlsCert, Field::TlsKey, Field::KeyPassphrase];
    paste(cx, &form, "postgres://app@db.co/shop");
    assert_eq!(
        files.map(|f| value(cx, &form.1, f)),
        ["c.pem", "k.pem", "Q9z-phrase"]
    );
    paste(cx, &form, "postgres://app@localhost/shop");
    assert_eq!(files.map(|f| value(cx, &form.1, f)), ["", "", ""]);
    assert_eq!(
        notes(cx, &form.1),
        ["The client certificate was cleared, because it needs TLS with Verify."]
    );
    undo(cx, &form);
    assert_eq!(
        files.map(|f| value(cx, &form.1, f)),
        ["c.pem", "k.pem", "Q9z-phrase"]
    );
}

#[gpui_kit::test]
fn read_only_is_ticked_and_undone(cx: &mut TestAppContext) {
    let form = open(cx, Some(pg()));
    paste(cx, &form, "file:a.db?mode=ro");
    assert_eq!(spec(cx, &form.1).read_only, Some(true));
    undo(cx, &form);
    assert_eq!(
        spec(cx, &form.1),
        pg(),
        "the engine and all its fields are back"
    );
}

#[gpui_kit::test]
fn an_edit_stays_an_edit_and_shows_the_pin_note(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    support::gear(cx, o.win, "nopg");
    let f = form(cx, &o);
    paste(cx, &(o.win, f.clone()), "postgres://x@db.co:9/x");
    assert_eq!(
        f.read_with(cx, |f, _| f.previous().map(str::to_owned)),
        Some("nopg".into())
    );
    assert_eq!(
        label_of(cx, o.win, "conn-pin-note").as_deref(),
        Some(PIN_NOTE)
    );
}

#[gpui_kit::test]
fn save_puts_the_password_in_the_keychain_and_not_in_the_file(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    click_id(cx, o.win, "connection-new");
    let f = form(cx, &o);
    paste(cx, &(o.win, f), "postgres://u:Q9z-Pw-9137@127.0.0.1:9/d");
    click_id(cx, o.win, "conn-save");
    let dir = o
        .shell
        .read_with(cx, |s, _| s.workspace().unwrap().dir().to_path_buf());
    support::wait_real(cx, "the saved connection", |_| {
        let text = std::fs::read_to_string(dir.join("dbento.toml")).unwrap();
        text.contains("[connections.d]")
    });
    let key = SecretKey::password(dir.clone(), "d", &support::pin_of(&dir, "d"));
    let store = o
        .shell
        .read_with(cx, |s, _| std::sync::Arc::clone(&s.services().store));
    support::wait_real(cx, "the stored secret", |_| {
        store.get(&key).unwrap().is_some()
    });
    assert_eq!(store.get(&key).unwrap().unwrap().expose(), "Q9z-Pw-9137");
    let text = std::fs::read_to_string(dir.join("dbento.toml")).unwrap();
    assert!(!text.contains("Q9z"), "{text}");
}

#[gpui_kit::test]
fn a_stored_host_or_file_that_reads_as_a_login_blocks_no_save(cx: &mut TestAppContext) {
    let mut lite = ConnectionSpec::new(Engine::Sqlite);
    lite.path = Some("Filename=x.db;Password=Q9z".into());
    let mut server = pg();
    server.host = Some("app:Q9z@db.co".into());
    server.ssh = Some(SshSpec::new("ops:Q9z@jump"));
    server.proxy = Some(ProxySpec::new(ProxyKind::Socks5, "ada:Q9z@proxy", 1080));
    let mut dynamo = ConnectionSpec::new(Engine::Dynamodb);
    dynamo.endpoint = Some("https://key:Q9z@db.co".into());
    support::init(cx);
    for mut stored in [server, lite, dynamo] {
        let form = window(cx, Some(stored.clone()));
        set(cx, &form, Field::Timeout, "30s");
        stored.statement_timeout = Some("30s".into());
        assert_eq!(spec(cx, &form.1), stored);
    }
}

#[gpui_kit::test]
fn real_ssh_proxy_and_endpoint_values_are_saved(cx: &mut TestAppContext) {
    support::init(cx);
    let mut stored = pg();
    stored.ssh = Some(SshSpec::new("old"));
    stored.proxy = Some(ProxySpec::new(ProxyKind::HttpConnect, "old", 3128));
    let form = window(cx, Some(stored));
    for host in [
        "jump",
        "jump.corp.example",
        "prod_db-bastion",
        "ops@jump",
        "10.0.0.7",
        "::1",
        "[::1]",
        "2001:db8::7",
        "fe80::1%eth0",
    ] {
        set(cx, &form, Field::SshHost, host);
        set(cx, &form, Field::ProxyHost, host);
        let saved = spec(cx, &form.1);
        assert_eq!(saved.ssh.unwrap().host, host);
        assert_eq!(saved.proxy.unwrap().host, host);
    }
    for engine in [Engine::Dynamodb, Engine::S3] {
        let form = window(cx, Some(ConnectionSpec::new(engine)));
        for endpoint in [
            "http://localhost:8000",
            "http://127.0.0.1:9000",
            "http://[::1]:8000",
            "https://dynamodb.eu-north-1.amazonaws.com",
            "https://s3.eu-north-1.amazonaws.com",
            "https://bucket.vpce-0a1b-2c3d.s3.eu-north-1.vpce.amazonaws.com",
            "https://0123abcd.r2.cloudflarestorage.com",
        ] {
            set(cx, &form, Field::Endpoint, endpoint);
            assert_eq!(spec(cx, &form.1).endpoint.as_deref(), Some(endpoint));
        }
    }
}

#[gpui_kit::test]
fn closing_forgets_every_secret(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    click_id(cx, o.win, "connection-new");
    let f = form(cx, &o);
    fill(cx, &o, Field::Password, "Q9z-typed");
    fill(cx, &o, Field::SshPassword, "Q9z-ssh");
    fill(cx, &o, Field::SshKeyPassphrase, "Q9z-key");
    paste(
        cx,
        &(o.win, f.clone()),
        "postgres://u:Q9z-one@127.0.0.1:9/d",
    );
    click_id(cx, o.win, "conn-cancel");
    click_id(cx, o.win, "discard-close");
    undo(cx, &(o.win, f.clone()));
    for field in [Field::Password, Field::SshPassword, Field::SshKeyPassphrase] {
        assert_eq!(value(cx, &f, field), "", "{field:?}");
    }
}
