//! The Paste URL button and pasting a URL into Host, URI or URL.
use crate::support::{Opened, click_id, fill, form, label_of, opened, present};
use dbento_app::connection_dialog::Field;
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{AppContext as _, ClipboardItem, TestAppContext};

const PASTE: &str = if cfg!(target_os = "macos") {
    "cmd-v"
} else {
    "ctrl-v"
};
const UNDO: &str = if cfg!(target_os = "macos") {
    "cmd-z"
} else {
    "ctrl-z"
};
const REDO: &str = if cfg!(target_os = "macos") {
    "cmd-shift-z"
} else {
    "ctrl-y"
};

fn new_form(cx: &mut TestAppContext) -> Opened {
    let o = opened(cx, "", "", 0);
    show_form(cx, &o, 0);
    o
}
/// Opens the dialog for a new connection on the engine card `ix`.
fn show_form(cx: &mut TestAppContext, o: &Opened, ix: usize) {
    click_id(cx, o.win, "connection-new");
    form(cx, o);
    cx.update_window(o.win, |_, w, cx| w.within("conn-engine").click(ix, cx))
        .unwrap();
    cx.run_until_parked();
}
fn discard(cx: &mut TestAppContext, o: &Opened) {
    click_id(cx, o.win, "conn-cancel");
    click_id(cx, o.win, "discard-close");
}
fn copy(cx: &mut TestAppContext, text: &str) {
    cx.write_to_clipboard(ClipboardItem::new_string(text.to_owned()));
}
/// Focuses `field` and presses each of `keys`.
fn keys(cx: &mut TestAppContext, o: &Opened, field: Field, keys: &[&str]) {
    let input = form(cx, o).read_with(cx, |f, _| f.input(field).clone());
    cx.update_window(o.win, |_, w, cx| {
        input.update(cx, |s, cx| s.focus(w, cx));
        w.render_frame(cx);
        for key in keys {
            w.press(key, cx);
        }
    })
    .unwrap();
    cx.run_until_parked();
}
fn value(cx: &mut TestAppContext, o: &Opened, field: Field) -> String {
    let input = form(cx, o).read_with(cx, |f, _| f.input(field).clone());
    input.read_with(cx, |s, _| s.value().to_string())
}

#[gpui_kit::test]
fn the_button_fills_the_form_and_undo_empties_it(cx: &mut TestAppContext) {
    let o = new_form(cx);
    assert_eq!(
        label_of(cx, o.win, "conn-paste-url-help").as_deref(),
        Some("Fills the form from a copied connection URL.")
    );
    for id in [
        "conn-url-filled",
        "conn-url-notes",
        "conn-url-undo",
        "conn-url-error",
    ] {
        assert!(!present(cx, o.win, id), "{id} shows only when needed");
    }
    let above = cx.update_window(o.win, |_, w, _| {
        w.find("conn-paste-url").bounds().bottom() <= w.find("conn-name").bounds().top()
    });
    assert!(above.unwrap(), "the button is the first row");
    copy(
        cx,
        "postgres://app:Q9z-one@db.co/shop?sslmode=require&options=x",
    );
    click_id(cx, o.win, "conn-paste-url");
    assert_eq!(value(cx, &o, Field::Host), "db.co");
    assert_eq!(value(cx, &o, Field::Password), "Q9z-one");
    assert_eq!(
        label_of(cx, o.win, "conn-url-filled").as_deref(),
        Some("Filled from the URL.")
    );
    let stricter = "The URL asks for sslmode=require. Dbento also checks the server's certificate.";
    let ignored = "Not used from the URL: options.";
    assert_eq!(
        label_of(cx, o.win, ("conn-url-note", 0usize)).as_deref(),
        Some(stricter)
    );
    assert_eq!(
        label_of(cx, o.win, ("conn-url-note", 1usize)).as_deref(),
        Some(ignored)
    );
    assert_eq!(
        label_of(cx, o.win, "conn-url-notes"),
        Some(format!("{stricter} {ignored}"))
    );
    click_id(cx, o.win, "conn-url-undo");
    assert_eq!(value(cx, &o, Field::Host), "");
    assert_eq!(value(cx, &o, Field::Password), "");
    for id in ["conn-url-filled", "conn-url-notes", "conn-url-undo"] {
        assert!(!present(cx, o.win, id), "{id} goes with the fill");
    }
    assert_eq!(
        cx.read_from_clipboard().and_then(|c| c.text()).as_deref(),
        Some("postgres://app:Q9z-one@db.co/shop?sslmode=require&options=x"),
        "the clipboard is the user's"
    );
}

#[gpui_kit::test]
fn the_button_says_why_a_text_is_no_url(cx: &mut TestAppContext) {
    let o = new_form(cx);
    for (text, says) in [
        ("", "The clipboard holds no connection URL Dbento can read."),
        (
            "shopping list",
            "The clipboard holds no connection URL Dbento can read.",
        ),
        (
            "redis://a\nredis://b",
            "The clipboard holds more than one line. Copy only the URL.",
        ),
    ] {
        copy(cx, text);
        click_id(cx, o.win, "conn-paste-url");
        assert_eq!(
            label_of(cx, o.win, "conn-url-error").as_deref(),
            Some(says),
            "{text:?}"
        );
    }
    let host = form(cx, &o).read_with(cx, |f, _| f.input(Field::Host).clone());
    cx.update_window(o.win, |_, w, cx| {
        host.update(cx, |s, cx| s.focus(w, cx));
        w.input("x", cx);
    })
    .unwrap();
    cx.run_until_parked();
    assert!(!present(cx, o.win, "conn-url-error"), "an edit clears it");
}

// The refused text changed nothing, so the fill before it is still there to undo.
#[gpui_kit::test]
fn a_refusal_takes_the_place_of_the_fill_line_and_leaves_its_undo(cx: &mut TestAppContext) {
    let o = new_form(cx);
    copy(cx, "postgres://app:Q9z-one@db.co/shop");
    click_id(cx, o.win, "conn-paste-url");
    assert!(present(cx, o.win, "conn-url-filled"));
    copy(cx, "shopping list");
    click_id(cx, o.win, "conn-paste-url");
    assert!(present(cx, o.win, "conn-url-error"));
    assert!(!present(cx, o.win, "conn-url-filled"), "it filled nothing");
    let beside = cx.update_window(o.win, |_, w, _| {
        let (says, undo) = (
            w.find("conn-url-error").bounds(),
            w.find("conn-url-undo").bounds(),
        );
        says.right() <= undo.left() && says.top() < undo.bottom() && undo.top() < says.bottom()
    });
    assert!(beside.unwrap(), "the refusal shares the line with Undo");

    keys(cx, &o, Field::Database, &["x"]);
    assert!(!present(cx, o.win, "conn-url-error"));
    assert!(
        present(cx, o.win, "conn-url-filled"),
        "the fill still holds"
    );

    click_id(cx, o.win, "conn-paste-url");
    click_id(cx, o.win, "conn-url-undo");
    assert_eq!(value(cx, &o, Field::Host), "");
    assert_eq!(value(cx, &o, Field::Password), "");
    for id in ["conn-url-error", "conn-url-filled", "conn-url-undo"] {
        assert!(!present(cx, o.win, id), "{id}");
    }
}

// Without the "Filled" line the notes would read as being about the refused text.
#[gpui_kit::test]
fn a_refusal_hides_the_notes_of_the_fill_before_it(cx: &mut TestAppContext) {
    let o = new_form(cx);
    copy(
        cx,
        "postgres://app:Q9z-one@db.co/shop?sslmode=require&options=x",
    );
    click_id(cx, o.win, "conn-paste-url");
    let notes = label_of(cx, o.win, "conn-url-notes").unwrap();
    copy(cx, "shopping list");
    click_id(cx, o.win, "conn-paste-url");
    assert!(present(cx, o.win, "conn-url-error"));
    assert!(!present(cx, o.win, "conn-url-notes"));
    keys(cx, &o, Field::Database, &["x"]);
    assert!(present(cx, o.win, "conn-url-filled"));
    assert_eq!(label_of(cx, o.win, "conn-url-notes"), Some(notes));
}

#[gpui_kit::test]
fn a_refused_paste_replaces_the_message_of_the_one_before(cx: &mut TestAppContext) {
    let o = new_form(cx);
    click_id(cx, o.win, "conn-ssh");
    copy(cx, "u:Q9@z@h/db");
    for _ in 0..2 {
        keys(cx, &o, Field::SshHost, &[PASTE]);
        assert!(present(cx, o.win, "conn-error"));
        assert!(!present(cx, o.win, "conn-url-error"));
        keys(cx, &o, Field::Host, &[PASTE]);
        assert!(present(cx, o.win, "conn-url-error"));
        assert!(!present(cx, o.win, "conn-error"));
        let at = form(cx, &o).read_with(cx, |f, _| f.error_field());
        assert_eq!(at, None);
    }
}

#[gpui_kit::test]
fn the_help_stands_beside_the_button(cx: &mut TestAppContext) {
    let o = new_form(cx);
    let (button, help) = cx
        .update_window(o.win, |_, w, _| {
            (
                w.find("conn-paste-url").bounds(),
                w.find("conn-paste-url-help").bounds(),
            )
        })
        .unwrap();
    assert!(help.left() >= button.right(), "{button:?} {help:?}");
    assert!(
        help.top() >= button.top() && help.bottom() <= button.bottom(),
        "{button:?} {help:?}"
    );
}

#[gpui_kit::test]
fn a_fill_and_its_undo_mask_a_shown_password(cx: &mut TestAppContext) {
    let o = new_form(cx);
    fill(cx, &o, Field::Password, "old");
    let masked = |cx: &mut TestAppContext| {
        let input = form(cx, &o).read_with(cx, |f, _| f.input(Field::Password).clone());
        input.read_with(cx, |s, _| s.presentation().is_masked())
    };
    let open_eye = |cx: &mut TestAppContext| {
        cx.update_window(o.win, |_, w, cx| {
            w.within("conn-password").click("toggle-mask", cx);
        })
        .unwrap();
        cx.run_until_parked();
    };
    open_eye(cx);
    assert!(!masked(cx), "the eye shows the password");
    copy(cx, "postgres://app:Q9z-one@db.co/shop");
    click_id(cx, o.win, "conn-paste-url");
    assert_eq!(value(cx, &o, Field::Password), "Q9z-one");
    assert!(masked(cx), "a pasted password is not in sight");
    open_eye(cx);
    assert!(!masked(cx));
    click_id(cx, o.win, "conn-url-undo");
    assert_eq!(value(cx, &o, Field::Password), "old");
    assert!(masked(cx), "nor is the one Undo puts back");
}

#[gpui_kit::test]
fn a_url_pasted_into_a_field_fills_the_form(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    for (ix, field, url, shows) in [
        (0, Field::Host, "postgres://app:Q9z-one@db.co/shop", "db.co"),
        (
            6,
            Field::Uri,
            "mongodb://app:Q9z-one@h/shop",
            "mongodb://app@h/shop",
        ),
        (
            10,
            Field::Url,
            "libsql://a.co?authToken=Q9z-one",
            "libsql://a.co",
        ),
    ] {
        show_form(cx, &o, ix);
        copy(cx, url);
        keys(cx, &o, field, &[PASTE]);
        assert_eq!(value(cx, &o, field), shows);
        assert_eq!(value(cx, &o, Field::Password), "Q9z-one");
        // The input's own undo knows neither the URL nor the password.
        keys(cx, &o, field, &[UNDO, UNDO]);
        assert!(!value(cx, &o, field).contains("Q9z"), "{field:?}");
        keys(cx, &o, Field::Password, &[UNDO, UNDO]);
        assert_eq!(value(cx, &o, Field::Password), "Q9z-one");
        discard(cx, &o);
    }
}

#[gpui_kit::test]
fn a_refused_url_never_lands_in_the_field(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    for (ix, field, text) in [
        (0, Field::Host, "postgres://u:Q9z@ss/w@host"),
        (0, Field::Host, "cockroachdb://u:Q9z@h"),
        (0, Field::Host, "psql 'postgres://u:Q9z@h/db'"),
        (0, Field::Host, "cockroachdb://h/shop?user=u&password=Q9z"),
        (0, Field::Host, "url: jdbc:postgresql:shop?password=Q9z"),
        (6, Field::Uri, "mongodb://u:Q9z@ss/w@host"),
        (10, Field::Url, "https://db.turso.io?authToken=Q9z"),
    ] {
        show_form(cx, &o, ix);
        fill(cx, &o, field, "kept");
        copy(cx, text);
        keys(cx, &o, field, &[PASTE]);
        assert_eq!(value(cx, &o, field), "kept", "{text}");
        let says = label_of(cx, o.win, "conn-url-error").unwrap();
        assert!(!says.contains("Q9z"), "{says}");
        discard(cx, &o);
    }
}

#[gpui_kit::test]
fn other_text_pastes_as_before(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    for (ix, field, text) in [
        (0, Field::Host, "db.co"),
        (0, Field::Host, "redis:6379"),
        (10, Field::Url, "https://db.turso.io"),
        // Only Host, URI and URL take a URL as one; Name is not a server field.
        (0, Field::Name, "postgres://h"),
    ] {
        show_form(cx, &o, ix);
        copy(cx, text);
        keys(cx, &o, field, &[PASTE]);
        assert_eq!(value(cx, &o, field), text);
        assert!(!present(cx, o.win, "conn-url-filled"));
        assert!(!present(cx, o.win, "conn-url-error"));
        discard(cx, &o);
    }
}

/// Pastes `text` into `field`, which holds `kept`, and checks that it stays out for good.
fn stays_out(cx: &mut TestAppContext, o: &Opened, field: Field, text: &str) {
    fill(cx, o, field, "kept");
    copy(cx, text);
    keys(cx, o, field, &[PASTE]);
    assert_eq!(value(cx, o, field), "kept", "{field:?}: {text}");
    assert_eq!(value(cx, o, Field::Password), "", "{field:?}: {text}");
    keys(cx, o, field, &[UNDO, UNDO]);
    assert!(!value(cx, o, field).contains("Q9"), "{field:?}: {text}");
    let copied = cx.read_from_clipboard().and_then(|c| c.text());
    assert_eq!(copied.as_deref(), Some(text), "the clipboard is the user's");
}

#[gpui_kit::test]
fn a_string_that_cannot_be_read_never_lands(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    let server: &[&str] = &[
        "Host=h;Username=u;Password=Q9z;Database=d",
        "Server=h;Database=d;User Id=u;Password=Q9z",
        "Server=h,1;User=u;Password=\"Q9z",
        "u:Q9@z@h/db",
        "u:Q9z@h1,h2/db",
        "sqlite:///x.db&key=Q9z",
        "x.redis.cache.windows.net:6380,password=Q9z,ssl=True",
        "DB_PASSWORD=Q9z",
    ];
    let file: &[&str] = &[
        "Host=h;Username=u;Password=Q9z;Database=d",
        "Filename=x.db;Password=Q9z",
        "Server=h;Database=d;User Id=u;Password=Q9z",
        "postgres://u:Q9z@ss/w@host",
        "sqlite:///x.db&key=Q9z",
        "sqlite:///x.db;password=Q9z",
    ];
    for (ix, field, texts) in [
        (0, Field::Host, server),
        (6, Field::Uri, server),
        (10, Field::Url, server),
        (1, Field::Path, file),
        (3, Field::Path, file),
    ] {
        show_form(cx, &o, ix);
        for text in texts {
            stays_out(cx, &o, field, text);
            let says = label_of(cx, o.win, "conn-url-error").expect(text);
            assert!(!says.contains("Q9"), "{says}");
            assert!(!present(cx, o.win, "conn-url-filled"), "{text}");
        }
        discard(cx, &o);
    }
}

#[gpui_kit::test]
fn a_string_and_a_file_url_fill_the_form_from_a_field(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    for (ix, into, text, field, shows, password) in [
        (
            0,
            Field::Host,
            "Server=tcp:db.co,1433;Initial Catalog=shop;User ID=app;Password=Q9z-one;Encrypt=True",
            Field::Host,
            "db.co",
            "Q9z-one",
        ),
        (
            0,
            Field::Host,
            "app:Q9z-one@db.co/shop",
            Field::Host,
            "db.co",
            "Q9z-one",
        ),
        (
            1,
            Field::Path,
            "sqlite:///data/x.db",
            Field::Path,
            "/data/x.db",
            "",
        ),
        (
            1,
            Field::Path,
            "postgres://app:Q9z-one@db.co/shop",
            Field::Host,
            "db.co",
            "Q9z-one",
        ),
    ] {
        show_form(cx, &o, ix);
        copy(cx, text);
        keys(cx, &o, into, &[PASTE]);
        assert_eq!(value(cx, &o, field), shows, "{text}");
        assert_eq!(value(cx, &o, Field::Password), password, "{text}");
        assert!(present(cx, o.win, "conn-url-filled"), "{text}");
        keys(cx, &o, into, &[UNDO, UNDO]);
        assert!(!value(cx, &o, into).contains("Q9z"), "{text}");
        assert!(!value(cx, &o, into).contains("://"), "{text}");
        discard(cx, &o);
    }
}

#[gpui_kit::test]
fn the_other_server_fields_refuse_a_login(cx: &mut TestAppContext) {
    const SAYS: &str =
        "The pasted text may hold a password, so it was left out. Type the fields by hand.";
    let o = opened(cx, "", "", 0);
    cx.simulate_window_resize(
        o.win,
        gpui_kit::size(gpui_kit::px(1440.), gpui_kit::px(1600.)),
    );
    for (ix, field) in [
        (0, Field::SshHost),
        (0, Field::ProxyHost),
        (8, Field::Endpoint),
        (9, Field::Endpoint),
    ] {
        show_form(cx, &o, ix);
        if field == Field::SshHost {
            click_id(cx, o.win, "conn-ssh");
        }
        if field == Field::ProxyHost {
            form(cx, &o).update(cx, |f, cx| f.set_proxy_on(true, cx));
        }
        for text in [
            "postgres://u:Q9z@h/db",
            "u:Q9z@h",
            "Host=h;Username=u;Password=Q9z",
            "Server=tcp:h,1433;User ID=u;Password=Q9z",
            "https://u:Q9z@h",
        ] {
            stays_out(cx, &o, field, text);
            assert_eq!(label_of(cx, o.win, "conn-error").as_deref(), Some(SAYS));
            let at = form(cx, &o).read_with(cx, |f, _| f.error_field());
            assert_eq!(at, Some(field), "{text}");
            assert!(!present(cx, o.win, "conn-url-filled"), "it fills nothing");
            assert_eq!(value(cx, &o, Field::Host), "", "{text}");
        }
        let input = form(cx, &o).read_with(cx, |f, _| f.input(field).clone());
        cx.update_window(o.win, |_, w, cx| {
            input.update(cx, |s, cx| s.focus(w, cx));
            w.input("x", cx);
        })
        .unwrap();
        cx.run_until_parked();
        assert!(!present(cx, o.win, "conn-error"), "an edit clears it");
        discard(cx, &o);
    }
}

#[gpui_kit::test]
fn plain_servers_and_files_still_land(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    for (ix, field, texts) in [
        (
            0,
            Field::Host,
            &["h,1433", "H\\INST", "::1", "[fe80::1]:5432", "/run/x:y@z"][..],
        ),
        (
            1,
            Field::Path,
            &[
                "//server/share/a:b@c.db",
                "///tmp/a:b@c.db",
                "/a/b@c.db",
                "a:b@c.db",
                "/R&D=1/x.db",
                "/d/x;password=1.db",
                "C:\\x=y.db",
            ],
        ),
        (0, Field::SshHost, &["jump", "ops@jump"]),
        (0, Field::ProxyHost, &["proxy.corp"]),
        (8, Field::Endpoint, &["http://127.0.0.1:5000"]),
    ] {
        show_form(cx, &o, ix);
        if field == Field::SshHost {
            click_id(cx, o.win, "conn-ssh");
        }
        if field == Field::ProxyHost {
            form(cx, &o).update(cx, |f, cx| f.set_proxy_on(true, cx));
        }
        for text in texts {
            fill(cx, &o, field, "");
            copy(cx, text);
            keys(cx, &o, field, &[PASTE]);
            assert_eq!(value(cx, &o, field), *text, "{field:?}");
            assert!(!present(cx, o.win, "conn-url-error"), "{text}");
            assert!(!present(cx, o.win, "conn-error"), "{text}");
        }
        discard(cx, &o);
    }
}

#[gpui_kit::test]
fn save_and_test_refuse_a_login_typed_as_a_server_or_file(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    cx.simulate_window_resize(
        o.win,
        gpui_kit::size(gpui_kit::px(1440.), gpui_kit::px(1600.)),
    );
    let file = o.fx.dir.path().join("dbento.toml");
    let before = std::fs::read_to_string(&file).unwrap();
    for (ix, field, text) in [
        (0, Field::Host, "app:Q9z@db.co"),
        (0, Field::Host, "postgres://app:Q9z@db.co/shop"),
        (1, Field::Path, "Filename=x.db;Password=Q9z"),
        (0, Field::Host, "ada@corp.com:Q9z@db.co"),
        (0, Field::SshHost, "ops:Q9z@jump"),
        (0, Field::SshHost, "ops@corp:Q9z@jump"),
        (0, Field::SshHost, "ssh://ops:Q9z@jump:22"),
        (0, Field::ProxyHost, "ada:Q9z@proxy.corp"),
        (0, Field::ProxyHost, "ada@corp.com:Q9z@proxy"),
        (0, Field::ProxyHost, "socks5://ada:Q9z@proxy.corp"),
        (8, Field::Endpoint, "https://key:Q9z@db.co"),
        (9, Field::Endpoint, "https://key:Q9z@s3.co"),
        (9, Field::Endpoint, "key:Q9z@s3.co"),
    ] {
        show_form(cx, &o, ix);
        if field == Field::SshHost {
            click_id(cx, o.win, "conn-ssh");
        }
        if field == Field::ProxyHost {
            form(cx, &o).update(cx, |f, cx| f.set_proxy_on(true, cx));
            fill(cx, &o, Field::ProxyPort, "1080");
        }
        fill(cx, &o, Field::Name, "typed");
        if ix == 0 {
            fill(cx, &o, Field::Host, "db.co");
            fill(cx, &o, Field::Database, "d");
            fill(cx, &o, Field::User, "u");
        }
        fill(cx, &o, field, text);
        click_id(cx, o.win, "conn-test");
        let failed = label_of(cx, o.win, "conn-test-result").unwrap();
        assert!(failed.contains("may hold a password"), "{failed}");
        assert!(!failed.contains("Q9z"), "{failed}");
        click_id(cx, o.win, "conn-save");
        let says = label_of(cx, o.win, "conn-error").unwrap();
        assert!(says.contains("may hold a password"), "{says}");
        assert!(!says.contains("Q9z"), "{says}");
        // Paste URL refuses some of these texts too, so no message may send the user there.
        assert!(!says.contains("Paste URL"), "{field:?}: {says}");
        let alone = if field == Field::Path {
            "Type only the file's path here."
        } else if field == Field::Endpoint {
            "Type the address alone."
        } else {
            "Type only the host here;"
        };
        assert!(says.contains(alone), "{field:?}: {says}");
        let at = form(cx, &o).read_with(cx, |f, _| f.error_field());
        assert_eq!(at, Some(field), "{text}");
        assert_eq!(std::fs::read_to_string(&file).unwrap(), before);
        discard(cx, &o);
    }
}

/// Every field but Password, which is masked.
const IN_SIGHT: [Field; 30] = [
    Field::Name,
    Field::Path,
    Field::Host,
    Field::Port,
    Field::Uri,
    Field::Url,
    Field::Namespace,
    Field::Database,
    Field::User,
    Field::EnvVar,
    Field::TlsCa,
    Field::TlsCert,
    Field::TlsKey,
    Field::KeyPassphrase,
    Field::ReadOnlyUser,
    Field::AuthLevel,
    Field::Region,
    Field::Endpoint,
    Field::Profile,
    Field::AccessKeyId,
    Field::Buckets,
    Field::Timeout,
    Field::Folder,
    Field::SshHost,
    Field::SshPort,
    Field::SshUser,
    Field::SshIdentity,
    Field::ProxyHost,
    Field::ProxyPort,
    Field::ProxyUser,
];

/// The fields and messages that show a piece of the invented password.
fn showing(cx: &mut TestAppContext, o: &Opened) -> Vec<String> {
    let mut found = Vec::new();
    for field in IN_SIGHT {
        if value(cx, o, field).contains("Q9") {
            found.push(format!("{field:?}"));
        }
    }
    for id in [
        "conn-error",
        "conn-url-error",
        "conn-url-notes",
        "conn-test-result",
    ] {
        if label_of(cx, o.win, id).is_some_and(|says| says.contains("Q9")) {
            found.push(id.to_owned());
        }
    }
    found
}

/// Where a login may be put: the engine card, the field, and a plain value for it.
const LOGIN_PLACES: [(usize, Field, &str); 8] = [
    (0, Field::Host, "127.0.0.1"),
    (5, Field::Host, "127.0.0.1"),
    (0, Field::SshHost, "127.0.0.1"),
    (0, Field::ProxyHost, "127.0.0.1"),
    (8, Field::Endpoint, "http://127.0.0.1:9"),
    (9, Field::Endpoint, "http://127.0.0.1:9"),
    (1, Field::Path, "kept.db"),
    (3, Field::Path, "kept.duckdb"),
];

/// A form that Save would take, with `kept` in `field`.
fn ready_form(cx: &mut TestAppContext, o: &Opened, ix: usize, field: Field, kept: &str) {
    show_form(cx, o, ix);
    if field == Field::SshHost {
        click_id(cx, o.win, "conn-ssh");
    }
    if field == Field::ProxyHost {
        form(cx, o).update(cx, |f, cx| f.set_proxy_on(true, cx));
        fill(cx, o, Field::ProxyPort, "9");
    }
    let mut rows = vec![(Field::Name, format!("typed-{ix}-{field:?}"))];
    if matches!(ix, 0 | 5) {
        rows.push((Field::Host, "127.0.0.1".to_owned()));
        rows.push((Field::Port, "9".to_owned()));
        rows.push((Field::Database, "d".to_owned()));
        rows.push((Field::User, "u".to_owned()));
    }
    if ix == 5 {
        rows.push((Field::Namespace, "n".to_owned()));
        rows.push((Field::AuthLevel, "database".to_owned()));
    }
    if field == Field::Endpoint {
        rows.push((Field::Region, "eu-north-1".to_owned()));
    }
    rows.push((field, kept.to_owned()));
    for (field, text) in rows {
        fill(cx, o, field, &text);
    }
}

#[gpui_kit::test]
fn a_login_pasted_with_its_slashes_never_shows_or_reaches_the_file(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    cx.simulate_window_resize(
        o.win,
        gpui_kit::size(gpui_kit::px(1440.), gpui_kit::px(1600.)),
    );
    let file = o.fx.dir.path().join("dbento.toml");
    for (ix, field, kept) in LOGIN_PLACES {
        ready_form(cx, &o, ix, field, kept);
        copy(cx, "//app:Q9z-one@127.0.0.1:9/shop");
        keys(cx, &o, field, &[PASTE]);
        let nothing = Vec::<String>::new();
        assert_eq!(showing(cx, &o), nothing, "{ix} {field:?}");
        assert_eq!(value(cx, &o, field), kept, "{ix}");
        // Postgres is the one engine here that such a login can fill.
        let fills = (ix, field) == (0, Field::Host);
        let password = if fills { "Q9z-one" } else { "" };
        assert_eq!(value(cx, &o, Field::Password), password, "{ix} {field:?}");
        assert_eq!(present(cx, o.win, "conn-url-filled"), fills);
        let own = matches!(field, Field::Host | Field::Path);
        assert_eq!(present(cx, o.win, "conn-url-error"), own && !fills);
        assert_eq!(present(cx, o.win, "conn-error"), !own);
        for key in [UNDO, UNDO, REDO, REDO] {
            keys(cx, &o, field, &[key]);
            assert_eq!(showing(cx, &o), nothing, "{ix} {field:?} after {key}");
        }
        fill(cx, &o, field, kept);
        click_id(cx, o.win, "conn-save");
        let refused = label_of(cx, o.win, "conn-error");
        assert_eq!(refused, None, "{ix} {field:?}");
        let text = std::fs::read_to_string(&file).unwrap();
        assert!(text.contains(&format!("typed-{ix}-{field:?}")), "{text}");
        assert!(!text.contains("Q9"), "{text}");
    }
}

#[gpui_kit::test]
fn a_login_typed_with_its_slashes_is_refused_by_save_and_test(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    cx.simulate_window_resize(
        o.win,
        gpui_kit::size(gpui_kit::px(1440.), gpui_kit::px(1600.)),
    );
    let file = o.fx.dir.path().join("dbento.toml");
    let before = std::fs::read_to_string(&file).unwrap();
    for (ix, field, _) in LOGIN_PLACES {
        ready_form(cx, &o, ix, field, "");
        let input = form(cx, &o).read_with(cx, |f, _| f.input(field).clone());
        cx.update_window(o.win, |_, w, cx| {
            input.update(cx, |s, cx| s.focus(w, cx));
            w.input("//app:Q9z-one@127.0.0.1:9/shop", cx);
        })
        .unwrap();
        cx.run_until_parked();
        for step in ["typed", "undone and redone"] {
            click_id(cx, o.win, "conn-test");
            let failed = label_of(cx, o.win, "conn-test-result").unwrap();
            assert!(failed.contains("may hold a password"), "{step}: {failed}");
            click_id(cx, o.win, "conn-save");
            let says = label_of(cx, o.win, "conn-error").unwrap();
            assert!(says.contains("may hold a password"), "{step}: {says}");
            let at = form(cx, &o).read_with(cx, |f, _| f.error_field());
            assert_eq!(at, Some(field), "{ix}");
            // Only the field it was typed into shows it.
            assert_eq!(showing(cx, &o), [format!("{field:?}")], "{ix} {step}");
            assert_eq!(std::fs::read_to_string(&file).unwrap(), before);
            keys(cx, &o, field, &[UNDO]);
            assert_eq!(showing(cx, &o), Vec::<String>::new(), "{ix} {field:?}");
            keys(cx, &o, field, &[REDO]);
        }
        discard(cx, &o);
    }
}
