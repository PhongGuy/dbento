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
