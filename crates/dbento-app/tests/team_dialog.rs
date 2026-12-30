//! The sign-in and join dialog: credentials, the workspace list, the clone into a folder and
//! the switch to it; a wrong password and a remote plain-http server each stop it.
use dbento_app::explorer::part_id;
use dbento_app::team_dialog::{TeamDialogEvent, TeamDialogMode, TeamField, TeamStep};
use dbento_core::{SyncState, TeamFile, TokenStore as _};
use dbento_testkit::potluck::Reply;
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{
    AppContext as _, Focusable as _, InputEvent as _, Keystroke, Modifiers, MouseButton,
    MouseDownEvent, MouseUpEvent, TestAppContext,
};

use crate::support::team::{TeamFx, TeamStarted, start_on, team_fx_with, wait_view};
use crate::support::{click_id, label_of, present, wait_real};

fn open(cx: &mut TestAppContext, s: &TeamStarted) {
    let shell = s.shell.clone();
    cx.update_window(s.win, |_, w, cx| {
        shell.update(cx, |sh, cx| {
            sh.open_team_dialog(TeamDialogMode::Join, w, cx)
        })
    })
    .unwrap();
    wait_real(cx, "the dialog", |cx| present(cx, s.win, "team-server"));
}
fn fill(cx: &mut TestAppContext, s: &TeamStarted, field: TeamField, text: &str) {
    let dialog = s
        .shell
        .read_with(cx, |sh, _| sh.team_dialog().cloned())
        .unwrap();
    let input = dialog.read_with(cx, |d, _| d.input(field).clone());
    cx.update_window(s.win, |_, w, cx| {
        input.update(cx, |i, cx| i.set_value(text.to_owned(), w, cx))
    })
    .unwrap();
    cx.run_until_parked();
}
fn signed_in_list(cx: &mut TestAppContext, fx: &TeamFx, s: &TeamStarted) {
    open(cx, s);
    fill(cx, s, TeamField::Server, fx.stub.uri());
    fill(cx, s, TeamField::User, "ada");
    fill(cx, s, TeamField::Password, "pw");
    click_id(cx, s.win, "team-sign-in");
    wait_real(cx, "the workspace list", |cx| {
        present(cx, s.win, part_id("team-workspace", "acme/shared"))
    });
}

#[gpui_kit::test]
fn sign_in_lists_the_workspaces_and_join_clones_and_opens_the_folder(cx: &mut TestAppContext) {
    let fx = team_fx_with("write", false);
    let s = start_on(cx, &fx.ws, Some(fx.hooks()));
    signed_in_list(cx, &fx, &s);
    assert_eq!(fx.stub.hits("POST", "/api/v1/session"), 1);
    assert!(fx.tokens.get(&fx.account()).unwrap().is_some());
    let target = fx.root.join("joined");
    click_id(cx, s.win, part_id("team-workspace", "acme/shared"));
    fill(cx, &s, TeamField::Folder, target.to_str().unwrap());
    click_id(cx, s.win, "team-join");
    let real = || std::fs::canonicalize(&target).ok();
    wait_real(cx, "the switch", |cx| {
        let open = s
            .shell
            .read_with(cx, |sh, _| sh.workspace().map(|w| w.dir().to_path_buf()));
        open.is_some() && open == real()
    });
    assert!(s.shell.read_with(cx, |sh, _| sh.team_dialog().is_none()));
    wait_view(cx, &s, "synced", |v| v.state == SyncState::Synced);
    assert_eq!(
        std::fs::read_to_string(target.join("queries/a.sql")).unwrap(),
        "select 1;\n"
    );
    let data = TeamFile::new(&fx.paths.team).load().unwrap();
    assert!(data.binding_for(&target).is_some());
}

#[gpui_kit::test]
fn a_wrong_password_says_so_and_keeps_the_first_step(cx: &mut TestAppContext) {
    let fx = team_fx_with("write", false);
    fx.stub.reply("POST", "/api/v1/session", Reply::Status(401));
    let s = start_on(cx, &fx.ws, Some(fx.hooks()));
    open(cx, &s);
    fill(cx, &s, TeamField::Server, fx.stub.uri());
    fill(cx, &s, TeamField::User, "ada");
    fill(cx, &s, TeamField::Password, "nope");
    click_id(cx, s.win, "team-sign-in");
    wait_real(cx, "the error", |cx| present(cx, s.win, "team-error"));
    assert_eq!(
        label_of(cx, s.win, "team-error").as_deref(),
        Some("The server did not accept that user name and password.")
    );
    let dialog = s
        .shell
        .read_with(cx, |sh, _| sh.team_dialog().cloned())
        .unwrap();
    assert_eq!(dialog.read_with(cx, |d, _| d.step()), TeamStep::Credentials);
    assert!(fx.tokens.get(&fx.account()).unwrap().is_none());
}

#[gpui_kit::test]
fn a_closing_window_forgets_the_team_password_and_the_dialog(cx: &mut TestAppContext) {
    let fx = team_fx_with("write", false);
    let s = start_on(cx, &fx.ws, Some(fx.hooks()));
    open(cx, &s);
    fill(cx, &s, TeamField::Password, "Q9z-team");
    let dialog = s
        .shell
        .read_with(cx, |sh, _| sh.team_dialog().cloned())
        .unwrap();
    let input = dialog.read_with(cx, |d, _| d.input(TeamField::Password).clone());
    cx.update_window(s.win, |_, w, cx| {
        assert_eq!(input.read(cx).value(), "Q9z-team");
        s.shell.update(cx, |sh, cx| sh.close_unasked(w, cx));
        assert_eq!(input.read(cx).value(), "", "the password is emptied");
        assert!(s.shell.read(cx).team_dialog().is_none());
        w.render_frame(cx);
        assert!(
            w.try_find("team-server").is_none(),
            "nothing left to type into"
        );
    })
    .unwrap();
}

#[gpui_kit::test]
fn remote_plain_http_holds_sign_in_until_ticked(cx: &mut TestAppContext) {
    let fx = team_fx_with("write", false);
    let s = start_on(cx, &fx.ws, Some(fx.hooks()));
    open(cx, &s);
    fill(cx, &s, TeamField::Server, "http://team.example");
    fill(cx, &s, TeamField::User, "ada");
    fill(cx, &s, TeamField::Password, "pw");
    assert!(present(cx, s.win, "team-insecure"));
    let dialog = s
        .shell
        .read_with(cx, |sh, _| sh.team_dialog().cloned())
        .unwrap();
    assert!(!dialog.read_with(cx, |d, cx| d.can_sign_in(cx)));
    // A held button starts nothing: no sign-in in flight and no error.
    click_id(cx, s.win, "team-sign-in");
    assert!(!dialog.read_with(cx, |d, _| d.signing_in()));
    assert!(!present(cx, s.win, "team-error"));
    // Ticked, it may go; it is not clicked again, so nothing leaves the machine.
    click_id(cx, s.win, "team-insecure");
    assert!(dialog.read_with(cx, |d, cx| d.can_sign_in(cx)));
    fill(cx, &s, TeamField::Server, fx.stub.uri());
    assert!(!present(cx, s.win, "team-insecure"));
}

#[gpui_kit::test]
fn the_plain_http_tick_holds_only_for_the_server_it_was_given_for(cx: &mut TestAppContext) {
    let fx = team_fx_with("write", false);
    let s = start_on(cx, &fx.ws, Some(fx.hooks()));
    open(cx, &s);
    fill(cx, &s, TeamField::Server, "http://team.example");
    fill(cx, &s, TeamField::User, "ada");
    fill(cx, &s, TeamField::Password, "pw");
    click_id(cx, s.win, "team-insecure");
    let dialog = s
        .shell
        .read_with(cx, |sh, _| sh.team_dialog().cloned())
        .unwrap();
    assert!(dialog.read_with(cx, |d, cx| d.can_sign_in(cx)));
    // Consent for one host never carries to another; nothing is clicked, so nothing is sent.
    fill(cx, &s, TeamField::Server, "http://other.example");
    assert!(!dialog.read_with(cx, |d, cx| d.can_sign_in(cx)));
    let checked = cx
        .update_window(s.win, |_, w, cx| {
            w.render_frame(cx);
            w.try_find("team-insecure").and_then(|e| e.checked())
        })
        .unwrap();
    assert_eq!(checked, Some(false), "the tick reads unchecked");
}

#[gpui_kit::test]
fn a_join_in_flight_holds_the_dialog_open_and_still_switches(cx: &mut TestAppContext) {
    let fx = team_fx_with("write", false);
    let s = start_on(cx, &fx.ws, Some(fx.hooks()));
    signed_in_list(cx, &fx, &s);
    let target = fx.root.join("joined");
    click_id(cx, s.win, part_id("team-workspace", "acme/shared"));
    fill(cx, &s, TeamField::Folder, target.to_str().unwrap());
    let dialog = s
        .shell
        .read_with(cx, |sh, _| sh.team_dialog().cloned())
        .unwrap();
    // One update with no parking in it, so the join's answer cannot land before the checks.
    let held = cx
        .update_window(s.win, |_, w, cx| {
            w.click("team-join", cx);
            let busy = dialog.read(cx).signing_in();
            w.render_frame(cx);
            let cancel_disabled = w.try_find("team-cancel").and_then(|e| e.disabled());
            w.click("team-cancel", cx);
            dialog.update(cx, |_, cx| cx.emit(TeamDialogEvent::Close));
            (busy, cancel_disabled)
        })
        .unwrap();
    assert_eq!(held, (true, Some(true)), "busy with Cancel disabled");
    assert!(
        s.shell.read_with(cx, |sh, _| sh.team_dialog().is_some()),
        "neither Cancel nor a close event drops a dialog mid-join"
    );
    let real = || std::fs::canonicalize(&target).ok();
    wait_real(cx, "the switch", |cx| {
        let open = s
            .shell
            .read_with(cx, |sh, _| sh.workspace().map(|w| w.dir().to_path_buf()));
        open.is_some() && open == real()
    });
    assert!(s.shell.read_with(cx, |sh, _| sh.team_dialog().is_none()));
}

// Focuses `field` as typing into it would.
fn focus(cx: &mut TestAppContext, s: &TeamStarted, field: TeamField) {
    let dialog = s
        .shell
        .read_with(cx, |sh, _| sh.team_dialog().cloned())
        .unwrap();
    let input = dialog.read_with(cx, |d, _| d.input(field).clone());
    cx.update_window(s.win, |_, w, cx| {
        input.read(cx).focus_handle(cx).focus(w, cx)
    })
    .unwrap();
    cx.run_until_parked();
}

// With `field` focused, clicks `button` and presses Escape in one update with no parking, so
// the call is still in flight; true when the dialog is still drawn afterwards. The click is
// raw events and the frame after it a plain draw, as in the app: the kit's click and press
// force a full refresh, which would redraw the dialog's frame and hide a stale one.
fn escape_while(
    cx: &mut TestAppContext,
    s: &TeamStarted,
    field: TeamField,
    button: &'static str,
) -> bool {
    focus(cx, s, field);
    cx.update_window(s.win, |_, w, cx| {
        w.render_frame(cx);
        let at = w.find(button).bounds().center();
        let down = MouseDownEvent {
            button: MouseButton::Left,
            position: at,
            modifiers: Modifiers::default(),
            click_count: 1,
            first_mouse: false,
        };
        w.dispatch_event(down.to_platform_input(), cx);
        let up = MouseUpEvent {
            button: MouseButton::Left,
            position: at,
            modifiers: Modifiers::default(),
            click_count: 1,
        };
        w.dispatch_event(up.to_platform_input(), cx);
        w.draw(cx).clear(cx);
        w.dispatch_keystroke(Keystroke::parse("escape").unwrap(), cx);
        w.render_frame(cx);
        w.try_find("team-dialog").is_some()
    })
    .unwrap()
}

#[gpui_kit::test]
fn escape_during_a_sign_in_keeps_the_dialog_and_its_answer(cx: &mut TestAppContext) {
    let fx = team_fx_with("write", false);
    let s = start_on(cx, &fx.ws, Some(fx.hooks()));
    open(cx, &s);
    fill(cx, &s, TeamField::Server, fx.stub.uri());
    fill(cx, &s, TeamField::User, "ada");
    fill(cx, &s, TeamField::Password, "pw");
    assert!(
        escape_while(cx, &s, TeamField::Password, "team-sign-in"),
        "Escape waits for the sign-in"
    );
    wait_real(cx, "the workspace list", |cx| {
        present(cx, s.win, part_id("team-workspace", "acme/shared"))
    });
    // Once the answer is in, Escape closes the dialog again.
    focus(cx, &s, TeamField::Folder);
    cx.update_window(s.win, |_, w, cx| {
        w.render_frame(cx);
        w.press("escape", cx);
    })
    .unwrap();
    cx.run_until_parked();
    assert!(
        !present(cx, s.win, "team-dialog"),
        "Escape closes an idle dialog"
    );
}

#[gpui_kit::test]
fn escape_during_a_join_keeps_the_dialog_and_still_switches(cx: &mut TestAppContext) {
    let fx = team_fx_with("write", false);
    let s = start_on(cx, &fx.ws, Some(fx.hooks()));
    signed_in_list(cx, &fx, &s);
    let target = fx.root.join("joined");
    click_id(cx, s.win, part_id("team-workspace", "acme/shared"));
    fill(cx, &s, TeamField::Folder, target.to_str().unwrap());
    assert!(
        escape_while(cx, &s, TeamField::Folder, "team-join"),
        "Escape waits for the join"
    );
    let real = || std::fs::canonicalize(&target).ok();
    wait_real(cx, "the switch", |cx| {
        let open = s
            .shell
            .read_with(cx, |sh, _| sh.workspace().map(|w| w.dir().to_path_buf()));
        open.is_some() && open == real()
    });
    // The join's answer closes the dialog as it switches.
    assert!(s.shell.read_with(cx, |sh, _| sh.team_dialog().is_none()));
}
