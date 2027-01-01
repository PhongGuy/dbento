//! A secret the app dropped stays gone: undo and redo never bring it back, whether the box was
//! full, emptied by hand or undone by hand when the app let go of it.
use crate::connection_secrets::TUNNELLED;
use crate::support::team::{TeamStarted, start_on, team_fx_with};
use crate::support::{self, Opened, click_id, form, gear, open_window, opened, present, wait_real};
use dbento_app::ai_check::ask_ai_password;
use dbento_app::confirm::{self, Ask, Choice};
use dbento_app::connection_dialog::{Field, JumpHosts, JumpSecret};
use dbento_app::ssh_prompt::ask_ssh_prompt;
use dbento_app::team_dialog::{TeamDialogMode, TeamField, TeamStep};
use dbento_core::SshPromptRequest;
use dbento_testkit::potluck::Reply;
use gpui_kit::component::WindowExt as _;
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{
    AnyWindowHandle, AppContext as _, ClipboardItem, Context, Entity, IntoElement, Render,
    TestAppContext, Window, div,
};

const MAC: bool = cfg!(target_os = "macos");
const UNDO: &str = if MAC { "cmd-z" } else { "ctrl-z" };
/// Every step back and forward a user can press, undo first and last.
const HISTORY: &[&str] = if MAC {
    &["cmd-z", "cmd-z", "cmd-shift-z", "cmd-z"]
} else {
    &["ctrl-z", "ctrl-z", "ctrl-shift-z", "ctrl-y", "ctrl-z"]
};
/// The keys that redo in an input.
const REDO: &[&str] = if MAC {
    &["cmd-shift-z"]
} else {
    &["ctrl-shift-z", "ctrl-y"]
};
const PROXIED: &str = "[connections.px]\nengine = \"postgres\"\nhost = \"127.0.0.1\"\nport = 9\ndatabase = \"x\"\nuser = \"x\"\n[connections.px.proxy]\ntype = \"http\"\nhost = \"127.0.0.1\"\nport = 9\nuser = \"alice\"\n";

type Secret = Entity<InputState>;

/// What the box holds when the app drops it; each leaves the secret in the box's own history.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Left {
    Full,
    Emptied,
    Undone,
}
const WAYS: [Left; 3] = [Left::Full, Left::Emptied, Left::Undone];

/// Types a secret with the keyboard into the drawn `input` and leaves it as `left` says.
fn type_secret(cx: &mut TestAppContext, win: AnyWindowHandle, input: &Secret, left: Left) {
    type_text(cx, win, input, "Q9z", left);
}
fn type_text(
    cx: &mut TestAppContext,
    win: AnyWindowHandle,
    input: &Secret,
    text: &str,
    left: Left,
) {
    cx.update_window(win, |_, w, cx| {
        input.update(cx, |s, cx| s.focus(w, cx));
        w.render_frame(cx);
        w.input(text, cx);
        assert_eq!(input.read(cx).value(), text, "typed");
        match left {
            Left::Full => return,
            Left::Emptied => text.chars().for_each(|_| w.press("backspace", cx)),
            Left::Undone => w.press(UNDO, cx),
        }
        assert_eq!(input.read(cx).value(), "", "{left:?}");
    })
    .unwrap();
    cx.run_until_parked();
}

/// Presses every history key in the drawn `input`; its text must stay `want` throughout.
fn history_keeps(
    cx: &mut TestAppContext,
    win: AnyWindowHandle,
    input: &Secret,
    want: &str,
    when: &str,
) {
    cx.update_window(win, |_, w, cx| {
        input.update(cx, |s, cx| s.focus(w, cx));
        w.render_frame(cx);
        for key in HISTORY {
            w.press(key, cx);
            assert_eq!(input.read(cx).value(), want, "{when}, after {key}");
        }
    })
    .unwrap();
    // Again once deferred work has run, which could still fill the box.
    cx.run_until_parked();
    let text = input.read_with(cx, |s, _| s.value().to_string());
    assert_eq!(text, want, "{when}, settled");
}

/// Shows an input whose dialog is gone, so the keys can reach it once more.
struct Again(Secret);
impl Render for Again {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        Input::new(&self.0)
    }
}
/// The history keys bring nothing back into a box that left the screen.
fn gone(cx: &mut TestAppContext, input: &Secret, when: &str) {
    let text = input.read_with(cx, |s, _| s.value().to_string());
    assert_eq!(text, "", "{when}, dropped");
    let shown = input.clone();
    let (win, _) = open_window(cx, Default::default(), move |_, cx| {
        cx.new(|_| Again(shown))
    })
    .unwrap();
    history_keeps(cx, win, input, "", when);
    // The box still takes text, undoes and redoes it, so the keys above did reach it.
    cx.update_window(win, |_, w, cx| {
        w.input("new", cx);
        assert_eq!(input.read(cx).value(), "new", "{when}, still a live box");
        w.press(UNDO, cx);
        assert_eq!(input.read(cx).value(), "", "{when}, undo reaches the box");
        for key in REDO {
            w.press(key, cx);
            assert_eq!(
                input.read(cx).value(),
                "new",
                "{when}, {key} reaches the box"
            );
            w.press(UNDO, cx);
            assert_eq!(input.read(cx).value(), "", "{when}, undone after {key}");
        }
        w.remove_window();
    })
    .unwrap();
    cx.run_until_parked();
}

fn field(cx: &mut TestAppContext, o: &Opened, field: Field) -> Secret {
    form(cx, o).read_with(cx, |f, _| f.input(field).clone())
}
/// The form's tunnelled connection, with a secret left in each of the eight boxes it draws.
fn tunnelled(cx: &mut TestAppContext, o: &Opened, left: Left) -> Vec<Secret> {
    gear(cx, o.win, "tun");
    wait_real(cx, "the jump hosts", |cx| {
        present(cx, o.win, "conn-jump-hosts")
    });
    let inputs: Vec<Secret> = form(cx, o).read_with(cx, |f, _| {
        let own = [
            Field::Password,
            Field::KeyPassphrase,
            Field::SshPassword,
            Field::SshKeyPassphrase,
        ]
        .map(|field| f.input(field).clone());
        let hops = [1, 2].into_iter().flat_map(|n| {
            [JumpSecret::Password, JumpSecret::KeyPassphrase]
                .map(|which| f.jump_input(n, which).unwrap())
        });
        own.into_iter().chain(hops).collect()
    });
    for input in &inputs {
        type_secret(cx, o.win, input, left);
    }
    inputs
}
/// Cancel, and Discard where the form asks.
fn cancel(cx: &mut TestAppContext, o: &Opened) {
    click_id(cx, o.win, "conn-cancel");
    if present(cx, o.win, "discard-close") {
        click_id(cx, o.win, "discard-close");
    }
    closed(cx, o);
}
fn closed(cx: &mut TestAppContext, o: &Opened) {
    wait_real(cx, "the dialog closes", |cx| {
        !present(cx, o.win, "conn-dialog")
    });
}
fn all_gone(cx: &mut TestAppContext, inputs: &[Secret], when: &str) {
    for (ix, input) in inputs.iter().enumerate() {
        gone(cx, input, &format!("{when}, box {ix}"));
    }
}

#[gpui_kit::test]
fn a_cancelled_connection_form_keeps_no_secret_to_undo(cx: &mut TestAppContext) {
    let o = opened(cx, "", &format!("{TUNNELLED}{PROXIED}"), 0);
    for left in WAYS {
        let inputs = tunnelled(cx, &o, left);
        cancel(cx, &o);
        all_gone(cx, &inputs, &format!("{left:?}, Cancel"));

        gear(cx, o.win, "px");
        let proxy = field(cx, &o, Field::ProxyPassword);
        type_secret(cx, o.win, &proxy, left);
        cancel(cx, &o);
        gone(cx, &proxy, &format!("{left:?}, the proxy password"));
    }
}

#[gpui_kit::test]
fn save_delete_and_a_closing_window_keep_no_secret_to_undo(cx: &mut TestAppContext) {
    for left in WAYS {
        let o = opened(cx, "", TUNNELLED, 0);
        let inputs = tunnelled(cx, &o, left);
        click_id(cx, o.win, "conn-save");
        closed(cx, &o);
        all_gone(cx, &inputs, &format!("{left:?}, Save"));

        let inputs = tunnelled(cx, &o, left);
        click_id(cx, o.win, "conn-delete");
        click_id(cx, o.win, "delete-ok");
        closed(cx, &o);
        all_gone(cx, &inputs, &format!("{left:?}, Delete"));

        let o = opened(cx, "", TUNNELLED, 0);
        let inputs = tunnelled(cx, &o, left);
        cx.update_window(o.win, |_, w, cx| {
            o.shell.update(cx, |sh, cx| sh.close_unasked(w, cx))
        })
        .unwrap();
        all_gone(cx, &inputs, &format!("{left:?}, the window closes"));
    }
}

#[gpui_kit::test]
fn a_secret_of_one_connection_never_shows_in_the_form_of_another(cx: &mut TestAppContext) {
    let o = opened(cx, "", TUNNELLED, 0);
    for left in WAYS {
        tunnelled(cx, &o, left);
        cancel(cx, &o);
        gear(cx, o.win, "nopg");
        for which in [Field::Password, Field::KeyPassphrase] {
            let input = field(cx, &o, which);
            history_keeps(cx, o.win, &input, "", &format!("{left:?}, {which:?}"));
        }
        cancel(cx, &o);
    }
}

#[gpui_kit::test]
fn replaced_jump_hosts_keep_no_secret_to_undo(cx: &mut TestAppContext) {
    let o = opened(cx, "", TUNNELLED, 0);
    for left in WAYS {
        let inputs = tunnelled(cx, &o, left);
        let f = form(cx, &o);
        cx.update_window(o.win, |_, w, cx| {
            f.update(cx, |f, cx| f.set_jump_hosts(JumpHosts::Loading, w, cx))
        })
        .unwrap();
        all_gone(cx, &inputs[4..], &format!("{left:?}, new jump hosts"));
        cancel(cx, &o);
    }
}

fn engine(cx: &mut TestAppContext, o: &Opened, ix: usize) {
    cx.update_window(o.win, |_, w, cx| w.within("conn-engine").click(ix, cx))
        .unwrap();
    cx.run_until_parked();
}
fn eye(cx: &mut TestAppContext, o: &Opened, row: &'static str) {
    cx.update_window(o.win, |_, w, cx| w.within(row).click("toggle-mask", cx))
        .unwrap();
    cx.run_until_parked();
}
fn masked(cx: &mut TestAppContext, input: &Secret) -> bool {
    input.read_with(cx, |s, _| s.presentation().is_masked())
}

/// Types `text` into the box on the engine card `home`, goes to the card `away` and back.
fn over_and_back(cx: &mut TestAppContext, which: Field, text: &str, (home, away): (usize, usize)) {
    let o = opened(cx, "", "", 0);
    for left in WAYS {
        click_id(cx, o.win, "connection-new");
        let input = field(cx, &o, which);
        engine(cx, &o, home);
        type_text(cx, o.win, &input, text, left);
        // In sight, so anything undo brought back could be read. Set on the state, since the
        // passphrase row's eye is scrolled out of view.
        cx.update_window(o.win, |_, w, cx| {
            input.update(cx, |s, cx| s.set_masked(false, w, cx))
        })
        .unwrap();
        engine(cx, &o, away);
        engine(cx, &o, home);
        let when = format!("{which:?} {left:?}, card {home} over {away}");
        history_keeps(cx, o.win, &input, "", &when);
        cancel(cx, &o);
    }
}

// Cards: 0 Postgres, 1 SQLite, 4 SQL Server, 6 MongoDB, 10 libSQL.
#[gpui_kit::test]
fn an_engine_without_a_password_leaves_none_to_undo(cx: &mut TestAppContext) {
    over_and_back(cx, Field::Password, "Q9z", (0, 1));
}

#[gpui_kit::test]
fn an_engine_without_a_client_key_leaves_no_passphrase_to_undo(cx: &mut TestAppContext) {
    over_and_back(cx, Field::KeyPassphrase, "Q9z", (0, 4));
}

/// A server field, its engine card, a login typed there by hand and a URL to paste over it.
type Login = (Field, usize, &'static str, &'static str);
const IN_HOST: Login = (
    Field::Host,
    0,
    "postgres://u:Q9z@h",
    "postgres://app:N3w@db.co/shop",
);
const IN_URI: Login = (
    Field::Uri,
    6,
    "mongodb://u:Q9z@h",
    "mongodb://app:N3w@db.co/shop",
);
const IN_URL: Login = (
    Field::Url,
    10,
    "https://h?authToken=Q9z",
    "libsql://db.turso.io?authToken=N3w",
);

fn login_over_and_back(cx: &mut TestAppContext, (which, home, login, _): Login) {
    over_and_back(cx, which, login, (home, 1));
}
#[gpui_kit::test]
fn an_engine_change_leaves_no_login_typed_as_host_to_undo(cx: &mut TestAppContext) {
    login_over_and_back(cx, IN_HOST);
}
#[gpui_kit::test]
fn an_engine_change_leaves_no_login_typed_as_uri_to_undo(cx: &mut TestAppContext) {
    login_over_and_back(cx, IN_URI);
}
#[gpui_kit::test]
fn an_engine_change_leaves_no_login_typed_as_url_to_undo(cx: &mut TestAppContext) {
    login_over_and_back(cx, IN_URL);
}

/// Fills the open form from the clipboard, holds the history keys to what the fill left in
/// `input`, then the same after the form's own Undo, which puts `old` back.
fn paste_and_back(cx: &mut TestAppContext, o: &Opened, input: &Secret, url: &str, old: &str) {
    cx.write_to_clipboard(ClipboardItem::new_string(url.to_owned()));
    click_id(cx, o.win, "conn-paste-url");
    assert!(present(cx, o.win, "conn-url-undo"), "{url} fills the form");
    let filled = input.read_with(cx, |s, _| s.value().to_string());
    assert!(!filled.contains("Q9z"), "{url} replaces it: {filled}");
    history_keeps(cx, o.win, input, &filled, &format!("{url}, over {old:?}"));
    click_id(cx, o.win, "conn-url-undo");
    history_keeps(cx, o.win, input, old, &format!("{url}, put back"));
}

/// Types `text` into the box of `which` on the engine card `card`, then pastes `url`.
fn pasted_over(
    cx: &mut TestAppContext,
    (which, card, text, url): (Field, usize, &'static str, &str),
) {
    let o = opened(cx, "", "", 0);
    for left in WAYS {
        click_id(cx, o.win, "connection-new");
        let input = field(cx, &o, which);
        engine(cx, &o, card);
        type_text(cx, o.win, &input, text, left);
        let old = if left == Left::Full { text } else { "" };
        paste_and_back(cx, &o, &input, url, old);
        cancel(cx, &o);
    }
}
#[gpui_kit::test]
fn a_pasted_url_leaves_no_login_typed_as_host_to_undo(cx: &mut TestAppContext) {
    pasted_over(cx, IN_HOST);
}
#[gpui_kit::test]
fn a_pasted_url_leaves_no_login_typed_as_uri_to_undo(cx: &mut TestAppContext) {
    pasted_over(cx, IN_URI);
}
#[gpui_kit::test]
fn a_pasted_url_leaves_no_login_typed_as_url_to_undo(cx: &mut TestAppContext) {
    pasted_over(cx, IN_URL);
}
#[gpui_kit::test]
fn a_url_with_its_own_certificate_leaves_no_passphrase_to_undo(cx: &mut TestAppContext) {
    let url = "postgres://app@db.co/shop?sslmode=verify-full&sslcert=/c.pem&sslkey=/k.pem";
    pasted_over(cx, (Field::KeyPassphrase, 0, "Q9z", url));
}
#[gpui_kit::test]
fn a_url_that_drops_the_client_files_leaves_no_passphrase_to_undo(cx: &mut TestAppContext) {
    let url = "postgres://app@localhost/shop";
    pasted_over(cx, (Field::KeyPassphrase, 0, "Q9z", url));
}

#[gpui_kit::test]
fn a_pasted_url_and_its_undo_button_leave_no_other_secret_to_undo(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    for left in WAYS {
        for (url, filled) in [
            ("postgres://app:N3w@db.co/shop", "N3w"),
            ("postgres://app@db.co/shop", ""),
        ] {
            let when = format!("{left:?}, {filled:?}");
            click_id(cx, o.win, "connection-new");
            let input = field(cx, &o, Field::Password);
            engine(cx, &o, 0);
            type_secret(cx, o.win, &input, left);
            let old = if left == Left::Full { "Q9z" } else { "" };
            eye(cx, &o, "conn-password");
            cx.write_to_clipboard(ClipboardItem::new_string(url.to_owned()));
            click_id(cx, o.win, "conn-paste-url");
            assert!(masked(cx, &input), "{when}, filled out of sight");
            eye(cx, &o, "conn-password");
            history_keeps(cx, o.win, &input, filled, &format!("{when}, filled"));
            click_id(cx, o.win, "conn-url-undo");
            assert!(masked(cx, &input), "{when}, put back out of sight");
            eye(cx, &o, "conn-password");
            history_keeps(cx, o.win, &input, old, &format!("{when}, put back"));
            cancel(cx, &o);
        }
    }
}

struct Blank;
impl Render for Blank {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
    }
}
/// A window with nothing in it but the prompts asked over it, which need no workspace.
fn plain_window(cx: &mut TestAppContext) -> AnyWindowHandle {
    support::init(cx);
    let (win, _) = open_window(cx, Default::default(), |_, cx| cx.new(|_| Blank)).unwrap();
    win
}

/// How a prompt ends.
#[derive(Debug, Clone, Copy)]
enum End {
    Ok,
    Cancel,
    Escape,
}
fn end(
    cx: &mut TestAppContext,
    win: AnyWindowHandle,
    how: End,
    ok: &'static str,
    no: &'static str,
) {
    match how {
        End::Ok => click_id(cx, win, ok),
        End::Cancel => click_id(cx, win, no),
        End::Escape => {
            cx.update_window(win, |_, w, cx| w.press("escape", cx))
                .unwrap();
            cx.run_until_parked();
        }
    }
}
fn focused(cx: &mut TestAppContext, win: AnyWindowHandle) -> Secret {
    cx.update_window(win, |_, w, cx| {
        w.render_frame(cx);
        let input = w.focused_input(cx).expect("a focused input");
        input.as_input().expect("a single-line input").clone()
    })
    .unwrap()
}

/// Asks two questions, the first masked, and returns their boxes with a secret left in each.
fn ssh_asked(
    cx: &mut TestAppContext,
    win: AnyWindowHandle,
    left: Left,
) -> (
    Vec<Secret>,
    async_channel::Receiver<Option<Vec<dbento_core::Secret>>>,
) {
    let asks = [("Password: ", false), ("Code: ", true)];
    let r = SshPromptRequest::new("tun", "a@h:22", None, "", "", &asks).unwrap();
    let reply = cx
        .update_window(win, |_, w, cx| ask_ssh_prompt(&r, w, cx))
        .unwrap();
    wait_real(cx, "the SSH question", |cx| {
        present(cx, win, "ssh-prompt-field-1")
    });
    let first = focused(cx, win);
    cx.update_window(win, |_, w, cx| w.press("tab", cx))
        .unwrap();
    let second = focused(cx, win);
    assert_ne!(first, second, "Tab goes to the second box");
    let inputs = vec![first, second];
    for input in &inputs {
        type_secret(cx, win, input, left);
    }
    (inputs, reply)
}

#[gpui_kit::test]
fn an_answered_or_refused_ssh_prompt_keeps_no_secret_to_undo(cx: &mut TestAppContext) {
    let win = plain_window(cx);
    for left in WAYS {
        for how in [End::Ok, End::Cancel, End::Escape] {
            let (inputs, _reply) = ssh_asked(cx, win, left);
            end(cx, win, how, "ssh-prompt-ok", "ssh-prompt-cancel");
            all_gone(cx, &inputs, &format!("{left:?}, {how:?}"));
            wait_real(cx, "the question closes", |cx| {
                !present(cx, win, "ssh-prompt-login")
            });
        }
    }
}

#[gpui_kit::test]
fn a_withdrawn_ssh_prompt_keeps_no_secret_to_undo(cx: &mut TestAppContext) {
    let win = plain_window(cx);
    for left in WAYS {
        let (inputs, reply) = ssh_asked(cx, win, left);
        let above = Ask {
            title: "Other".into(),
            detail: None,
            sql: None,
            language: "sql",
            choices: vec![Choice {
                id: "other-yes",
                label: "Yes".into(),
                danger: false,
            }],
            default: 0,
            cancel: 0,
        };
        let _other = cx
            .update_window(win, |_, w, cx| confirm::ask(above, w, cx))
            .unwrap();
        wait_real(cx, "the dialog above it", |cx| {
            present(cx, win, "other-yes")
        });
        drop(reply);
        wait_real(cx, "the withdrawn line", |cx| {
            present(cx, win, "ssh-prompt-withdrawn")
        });
        all_gone(cx, &inputs, &format!("{left:?}, withdrawn"));
        click_id(cx, win, "other-yes");
        wait_real(cx, "the Close button alone", |cx| {
            !present(cx, win, "other-yes")
        });
        click_id(cx, win, "ssh-prompt-close");
        wait_real(cx, "the question closes", |cx| {
            !present(cx, win, "ssh-prompt-close")
        });
    }
}

#[gpui_kit::test]
fn an_ended_ai_password_prompt_keeps_no_secret_to_undo(cx: &mut TestAppContext) {
    let win = plain_window(cx);
    for left in WAYS {
        for how in [End::Ok, End::Cancel, End::Escape] {
            let _reply = cx
                .update_window(win, |_, w, cx| ask_ai_password("c", "ai", w, cx))
                .unwrap();
            wait_real(cx, "the prompt", |cx| present(cx, win, "ai-password-field"));
            let input = focused(cx, win);
            type_secret(cx, win, &input, left);
            end(cx, win, how, "ai-password-ok", "ai-password-cancel");
            gone(cx, &input, &format!("{left:?}, {how:?}"));
            wait_real(cx, "the prompt closes", |cx| {
                !present(cx, win, "ai-password-field")
            });
        }
    }
}

fn team_input(cx: &mut TestAppContext, s: &TeamStarted, which: TeamField) -> Secret {
    s.shell.read_with(cx, |sh, cx| {
        sh.team_dialog().unwrap().read(cx).input(which).clone()
    })
}
/// Opens the join dialog with the server and user filled and returns the password's box.
fn team_form(cx: &mut TestAppContext, s: &TeamStarted, server: &str) -> Secret {
    team_form_in(cx, s, server, TeamDialogMode::Join)
}
fn sign_in(server: &str) -> TeamDialogMode {
    TeamDialogMode::SignIn {
        server: server.to_owned(),
        username: "ada".to_owned(),
    }
}
fn team_form_in(
    cx: &mut TestAppContext,
    s: &TeamStarted,
    server: &str,
    mode: TeamDialogMode,
) -> Secret {
    cx.update_window(s.win, |_, w, cx| {
        s.shell
            .update(cx, |sh, cx| sh.open_team_dialog(mode, w, cx))
    })
    .unwrap();
    wait_real(cx, "the dialog", |cx| present(cx, s.win, "team-server"));
    for (which, text) in [(TeamField::Server, server), (TeamField::User, "ada")] {
        let input = team_input(cx, s, which);
        cx.update_window(s.win, |_, w, cx| {
            input.update(cx, |i, cx| i.set_value(text.to_owned(), w, cx))
        })
        .unwrap();
    }
    team_input(cx, s, TeamField::Password)
}
fn step(cx: &mut TestAppContext, s: &TeamStarted) -> TeamStep {
    s.shell
        .read_with(cx, |sh, cx| sh.team_dialog().unwrap().read(cx).step())
}

#[gpui_kit::test]
fn back_after_a_team_sign_in_has_no_password_to_undo(cx: &mut TestAppContext) {
    let fx = team_fx_with("write", false);
    let s = start_on(cx, &fx.ws, Some(fx.hooks()));
    let password = team_form(cx, &s, fx.stub.uri());
    type_secret(cx, s.win, &password, Left::Full);
    cx.update_window(s.win, |_, w, cx| {
        w.within("team-password").click("toggle-mask", cx)
    })
    .unwrap();
    click_id(cx, s.win, "team-sign-in");
    wait_real(cx, "the workspace list", |cx| {
        step(cx, &s) == TeamStep::Workspaces
    });
    click_id(cx, s.win, "team-back");
    assert_eq!(step(cx, &s), TeamStep::Credentials);
    assert!(!masked(cx, &password), "the eye is still open");
    history_keeps(cx, s.win, &password, "", "signed in, then Back");
}

// Emptied while the call runs, so the app drops the password from a box that shows none.
#[gpui_kit::test]
fn a_password_emptied_during_a_team_sign_in_is_not_undone(cx: &mut TestAppContext) {
    let fx = team_fx_with("write", false);
    let s = start_on(cx, &fx.ws, Some(fx.hooks()));
    let password = team_form(cx, &s, fx.stub.uri());
    type_secret(cx, s.win, &password, Left::Full);
    cx.update_window(s.win, |_, w, cx| {
        w.click("team-sign-in", cx);
        let dialog = s.shell.read(cx).team_dialog().unwrap().clone();
        assert!(dialog.read(cx).signing_in());
        password.update(cx, |i, cx| i.focus(w, cx));
        w.render_frame(cx);
        (0..3).for_each(|_| w.press("backspace", cx));
        assert_eq!(password.read(cx).value(), "");
    })
    .unwrap();
    wait_real(cx, "the workspace list", |cx| {
        step(cx, &s) == TeamStep::Workspaces
    });
    click_id(cx, s.win, "team-back");
    history_keeps(cx, s.win, &password, "", "signed in, then Back");
}

#[gpui_kit::test]
fn a_closed_team_dialog_keeps_no_password_to_undo(cx: &mut TestAppContext) {
    let fx = team_fx_with("write", false);
    fx.stub.reply("POST", "/api/v1/session", Reply::Status(401));
    let s = start_on(cx, &fx.ws, Some(fx.hooks()));
    for left in WAYS {
        for (refused, mode) in [
            (false, TeamDialogMode::Join),
            (true, TeamDialogMode::Join),
            (false, sign_in(fx.stub.uri())),
            (true, sign_in(fx.stub.uri())),
        ] {
            let says = format!("{left:?}, {mode:?}, refused: {refused}, closed");
            let password = team_form_in(cx, &s, fx.stub.uri(), mode);
            type_secret(cx, s.win, &password, Left::Full);
            if refused {
                click_id(cx, s.win, "team-sign-in");
                wait_real(cx, "the refusal", |cx| present(cx, s.win, "team-error"));
            }
            cx.update_window(s.win, |_, w, cx| {
                password.update(cx, |i, cx| i.focus(w, cx));
                w.render_frame(cx);
                match left {
                    Left::Full => {}
                    Left::Emptied => (0..3).for_each(|_| w.press("backspace", cx)),
                    Left::Undone => w.press(UNDO, cx),
                }
            })
            .unwrap();
            click_id(cx, s.win, "team-cancel");
            gone(cx, &password, &says);
            wait_real(cx, "the dialog closes", |cx| {
                !present(cx, s.win, "team-dialog")
            });
        }
    }
}

#[gpui_kit::test]
fn a_finished_team_sign_in_keeps_no_password_to_undo(cx: &mut TestAppContext) {
    let fx = team_fx_with("write", false);
    let s = start_on(cx, &fx.ws, Some(fx.hooks()));
    let password = team_form_in(cx, &s, fx.stub.uri(), sign_in(fx.stub.uri()));
    type_secret(cx, s.win, &password, Left::Full);
    click_id(cx, s.win, "team-sign-in");
    wait_real(cx, "the dialog closes", |cx| {
        s.shell.read_with(cx, |sh, _| sh.team_dialog().is_none())
    });
    gone(cx, &password, "signed in again");
}
