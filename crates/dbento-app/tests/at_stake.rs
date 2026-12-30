//! Closing the window, switching workspaces and a late pick name everything they would end in
//! one question: what is typed in a dialog, what is written to a file and what is imported.
use crate::support::{Opened, click_id, fill, form, gear, label_of, launched, present, wait_real};
use dbento_app::connection_dialog::Field;
use dbento_app::explorer::connection_id;
use dbento_app::shell::Shell;
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{AnyWindowHandle, AppContext as _, Context, Entity, TestAppContext, Window};

fn act(
    cx: &mut TestAppContext,
    win: AnyWindowHandle,
    shell: &Entity<Shell>,
    f: impl FnOnce(&mut Shell, &mut Window, &mut Context<Shell>),
) {
    let shell = shell.clone();
    cx.update_window(win, |_, w, cx| shell.update(cx, |s, cx| f(s, w, cx)))
        .unwrap();
    cx.run_until_parked();
}
fn close(cx: &mut TestAppContext, o: &Opened) {
    act(cx, o.win, &o.shell, |s, w, cx| s.title_close(w, cx));
}
/// The question's sentences, or None while none is up. A prompt to commit may lie beside it, so
/// the detail is the one that shares most of its path with the question's own button.
fn asked(cx: &mut TestAppContext, win: AnyWindowHandle) -> Option<String> {
    cx.run_until_parked();
    cx.update_window(win, |_, w, cx| {
        w.render_frame(cx);
        let keep = w.try_find("discard-keep")?;
        let shared = |e: &gpui_kit::test::ElementSnapshot| {
            let both = e.path().iter().zip(keep.path());
            both.take_while(|(a, b)| a == b).count()
        };
        let details = w.find_all("confirm-detail").into_iter();
        let detail = details.max_by_key(shared)?;
        detail.label().map(str::to_owned)
    })
    .unwrap()
}
fn closed(cx: &mut TestAppContext) -> bool {
    cx.update(|cx| cx.windows().is_empty())
}
fn type_text(cx: &mut TestAppContext, win: AnyWindowHandle, text: &str) {
    cx.update_window(win, |_, w, cx| w.input(text, cx)).unwrap();
    cx.run_until_parked();
}

const FORM: &str = "Closing Dbento drops unsaved changes in the connection form.";

#[gpui_kit::test]
fn closing_the_window_asks_about_a_typed_connection_form(cx: &mut TestAppContext) {
    let o = launched(cx, "", "");
    let opens: [fn(&mut TestAppContext, &Opened); 3] = [
        |cx, o| click_id(cx, o.win, "connection-new"),
        |cx, o| gear(cx, o.win, "nopg"),
        |cx, o| {
            cx.update_window(o.win, |_, w, cx| w.right_click(connection_id("nopg"), cx))
                .unwrap();
            cx.run_until_parked();
            click_id(cx, o.win, "menu-duplicate");
        },
    ];
    for (ix, open) in opens.into_iter().enumerate() {
        open(cx, &o);
        let name = form(cx, &o).read_with(cx, |f, _| f.input(Field::Name).clone());
        cx.update_window(o.win, |_, w, cx| {
            name.update(cx, |i, cx| i.focus(w, cx));
            w.render_frame(cx);
            w.press("ctrl-a", cx);
            w.input("mine", cx);
        })
        .unwrap();
        cx.run_until_parked();
        close(cx, &o);
        assert_eq!(asked(cx, o.win).as_deref(), Some(FORM), "form {ix}");
        click_id(cx, o.win, "discard-keep");
        type_text(cx, o.win, "!");
        let text = name.read_with(cx, |i, _| i.value().to_string());
        assert_eq!(text, "mine!", "form {ix} keeps its text and its focus");
        click_id(cx, o.win, "conn-cancel");
        click_id(cx, o.win, "discard-close");
        assert!(!present(cx, o.win, "conn-name"), "form {ix} is closed");
    }
    click_id(cx, o.win, "connection-new");
    form(cx, &o);
    fill(cx, &o, Field::Name, "mine");
    close(cx, &o);
    click_id(cx, o.win, "discard-close");
    wait_real(cx, "the window to close", closed);
}

#[gpui_kit::test]
fn a_typed_password_is_never_in_the_question(cx: &mut TestAppContext) {
    let o = launched(cx, "", "");
    gear(cx, o.win, "nopg");
    let password = form(cx, &o).read_with(cx, |f, _| f.input(Field::Password).clone());
    fill(cx, &o, Field::Password, "Q9z-secret");
    close(cx, &o);
    assert_eq!(asked(cx, o.win).as_deref(), Some(FORM));
    let title = label_of(cx, o.win, "confirm-dialog").unwrap_or_default();
    assert!(!title.contains("Q9z"), "{title}");
    let typed = |cx: &mut TestAppContext| password.read_with(cx, |i, _| i.value().to_string());
    assert_eq!(typed(cx), "Q9z-secret", "nothing goes before the answer");
    click_id(cx, o.win, "discard-close");
    wait_real(cx, "the window to close", closed);
    assert_eq!(typed(cx), "", "the password is emptied");
}
