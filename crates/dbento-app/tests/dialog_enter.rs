//! Enter in a dialog where no control takes it: nothing in one that holds typed text or running
//! work, and closing in one with nothing to lose.
use std::cell::RefCell;
use std::collections::BTreeSet;
use std::rc::Rc;
use std::sync::Arc;

use crate::crash_notice::{RUN, left, report, seed, window};
use crate::import_dialog::{dialog as import_dialog, opened as importing, table};
use crate::shell_link::linkable;
use crate::support::team::{TeamStarted, start_on, team_fx_with};
use crate::support::{
    Opened, click_id, fill, form, gear, label_of, launched, opened, opened_with, present, started,
    wait_real,
};
use crate::update_banner::with_notes;
use dbento_app::confirm::{enter_closes, frame};
use dbento_app::connection_dialog::Field;
use dbento_app::explorer::part_id;
use dbento_app::palette::Mode;
use dbento_app::shell_link::{ShellLinkAction, run as run_shell_link};
use dbento_app::target_pick::{TargetAsk, pick_target};
use dbento_app::team_dialog::{TeamDialogMode, TeamField, TeamStep};
use dbento_core::{EnvTargets, MemoryEnvTargets, TargetDigest, secret_env_var};
use gpui_kit::base::actions::Confirm;
use gpui_kit::component::WindowExt as _;
use gpui_kit::component::dialog::Dialog;
use gpui_kit::component::input::{InputState, Textarea, TextareaState};
use gpui_kit::test::{TestInput, TestWindowExt as _};
use gpui_kit::{
    AnyWindowHandle, App, AppContext as _, Bounds, ElementId, ElementInputHandler, Entity,
    FocusHandle, Focusable as _, InteractiveElement as _, Keystroke, ParentElement as _,
    TestAppContext, TestSupportExt as _, Window, div, px,
};

/// Neither key may end a dialog that holds work.
const ENTERS: [&str; 2] = ["enter", "ctrl-enter"];

fn press(cx: &mut TestAppContext, win: AnyWindowHandle, key: &str) {
    cx.update_window(win, |_, w, cx| w.press(key, cx)).unwrap();
    cx.run_until_parked();
}
fn type_text(cx: &mut TestAppContext, win: AnyWindowHandle, text: &str) {
    cx.update_window(win, |_, w, cx| w.input(text, cx)).unwrap();
    cx.run_until_parked();
}
fn focused(cx: &mut TestAppContext, win: AnyWindowHandle, id: impl Into<ElementId>) -> bool {
    let id = id.into();
    cx.update_window(win, |_, w, cx| {
        w.render_frame(cx);
        w.try_find(id).is_some_and(|e| e.focused() == Some(true))
    })
    .unwrap()
}
fn tab_to(cx: &mut TestAppContext, win: AnyWindowHandle, id: &'static str) {
    for _ in 0..80 {
        if focused(cx, win, id) {
            return;
        }
        press(cx, win, "tab");
    }
    panic!("Tab never reached {id}");
}
fn value(cx: &mut TestAppContext, input: &Entity<InputState>) -> String {
    input.read_with(cx, |i, _| i.value().to_string())
}
fn toml(o: &Opened) -> String {
    std::fs::read_to_string(o.fx.dir.path().join("dbento.toml")).unwrap()
}

// Keeps the focus a dialog takes as it opens, read before the first frame moves it to a control.
// Opening is deferred a few times over, and all of that runs before the frame.
fn catch_focus(slot: Rc<RefCell<Option<FocusHandle>>>, left: u8, w: &mut Window, cx: &mut App) {
    w.defer(cx, move |w, cx| {
        if w.has_active_dialog(cx) {
            *slot.borrow_mut() = w.focused(cx);
        } else if left > 0 {
            catch_focus(slot, left - 1, w, cx);
        }
    });
}
/// Asks for a dialog with `ask` and returns the dialog's own focus.
fn asked(
    cx: &mut TestAppContext,
    win: AnyWindowHandle,
    ask: impl FnOnce(&mut Window, &mut App),
) -> FocusHandle {
    let slot = Rc::default();
    cx.update_window(win, |_, w, cx| {
        ask(w, cx);
        catch_focus(Rc::clone(&slot), 8, w, cx);
    })
    .unwrap();
    cx.run_until_parked();
    slot.take().expect("a dialog opened")
}
/// Presses Enter in the settled dialog `id` while the dialog itself, `own`, holds the focus and
/// none of its `buttons` does.
fn enter_on(
    cx: &mut TestAppContext,
    win: AnyWindowHandle,
    id: &'static str,
    own: &FocusHandle,
    buttons: &[&'static str],
) {
    for _ in 0..3 {
        assert!(present(cx, win, id), "{id} is open");
        cx.run_until_parked();
    }
    cx.update_window(win, |_, w, cx| own.focus(w, cx)).unwrap();
    cx.run_until_parked();
    for button in buttons {
        assert!(present(cx, win, *button), "{button}");
        assert!(!focused(cx, win, *button), "{button} would take Enter");
    }
    press(cx, win, "enter");
}

/// Types over `field` of the open connection form, as a user does.
fn retype(cx: &mut TestAppContext, o: &Opened, field: Field, text: &str) -> Entity<InputState> {
    let input = form(cx, o).read_with(cx, |f, _| f.input(field).clone());
    cx.update_window(o.win, |_, w, cx| input.update(cx, |i, cx| i.focus(w, cx)))
        .unwrap();
    cx.run_until_parked();
    press(cx, o.win, "ctrl-a");
    type_text(cx, o.win, text);
    assert_eq!(value(cx, &input), text, "typed into {field:?}");
    input
}
fn assert_form_kept(cx: &mut TestAppContext, o: &Opened, before: &str) {
    assert!(present(cx, o.win, "conn-name"), "the form stays open");
    assert!(!present(cx, o.win, "confirm-dialog"), "nothing is asked");
    assert_eq!(toml(o), before, "nothing is saved");
}

/// The form's text fields in one chain: a new variant fails to compile until it joins, and then
/// has to be reached below.
fn next_field(f: Field) -> Option<Field> {
    use Field::*;
    Some(match f {
        Name => Path,
        Path => Host,
        Host => Port,
        Port => Uri,
        Uri => Url,
        Url => Namespace,
        Namespace => Database,
        Database => User,
        User => Password,
        Password => EnvVar,
        EnvVar => TlsCa,
        TlsCa => TlsCert,
        TlsCert => TlsKey,
        TlsKey => KeyPassphrase,
        KeyPassphrase => ReadOnlyUser,
        ReadOnlyUser => AuthLevel,
        AuthLevel => Region,
        Region => Endpoint,
        Endpoint => Profile,
        Profile => AccessKeyId,
        AccessKeyId => Buckets,
        Buckets => Timeout,
        Timeout => Folder,
        Folder => SshHost,
        SshHost => SshPort,
        SshPort => SshUser,
        SshUser => SshIdentity,
        SshIdentity => SshPassword,
        SshPassword => SshKeyPassphrase,
        SshKeyPassphrase => ProxyHost,
        ProxyHost => ProxyPort,
        ProxyPort => ProxyUser,
        ProxyUser => ProxyPassword,
        ProxyPassword => return None,
    })
}

/// Clicks choice `ix` of the radio row `id` where the form shows one.
fn choose(cx: &mut TestAppContext, o: &Opened, id: &'static str, ix: usize) {
    if present(cx, o.win, id) {
        cx.update_window(o.win, |_, w, cx| w.within(id).click(ix, cx))
            .unwrap();
        cx.run_until_parked();
    }
}

type Part = (usize, fn(&mut TestAppContext, &Opened));
/// Every engine's form, then the choices that show fields of their own on Postgres's.
fn parts() -> Vec<Part> {
    let plain: fn(&mut TestAppContext, &Opened) = |_, _| {};
    let mut parts: Vec<Part> = (0..ENGINES).map(|e| (e, plain)).collect();
    parts.push((0, |cx, o| {
        choose(cx, o, "conn-tls", 1);
        click_id(cx, o.win, "conn-ssh");
    }));
    parts.push((0, |cx, o| {
        choose(cx, o, "conn-secret", 1);
        click_id(cx, o.win, "conn-proxy");
    }));
    parts
}
const ENGINES: usize = 11;

// `field` with "1" typed into it, or None where the last frame does not show it. The kit names an
// input's element after its state, so a hidden field costs no frame of its own.
fn typed_in(cx: &mut TestAppContext, o: &Opened, field: Field) -> Option<Entity<InputState>> {
    cx.update_window(o.win, |_, w, cx| {
        let form = o.shell.read(cx).connection_form()?.clone();
        let input = form.read(cx).input(field).clone();
        w.try_find(ElementId::from(("input", input.entity_id())))?;
        let was = input.read(cx).value();
        input.update(cx, |i, cx| i.focus(w, cx));
        w.render_frame(cx);
        w.dispatch_keystroke(Keystroke::parse("1").ok()?, cx);
        (input.read(cx).value() != was).then_some(input)
    })
    .unwrap()
}

#[gpui_kit::test]
fn no_enter_key_in_any_connection_field_closes_or_saves_the_form(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    // Tall enough that no choice clicked below is scrolled out of the form.
    cx.simulate_window_resize(o.win, gpui_kit::size(px(1440.), px(2400.)));
    let before = toml(&o);
    let mut wrong = BTreeSet::new();
    let mut missed: Vec<Field> =
        std::iter::successors(Some(Field::Name), |f| next_field(*f)).collect();
    for (part, (engine, show)) in parts().into_iter().enumerate() {
        let ready = |cx: &mut TestAppContext| {
            click_id(cx, o.win, "connection-new");
            form(cx, &o);
            choose(cx, &o, "conn-engine", engine);
            show(cx, &o);
            assert!(present(cx, o.win, "conn-name"));
        };
        ready(cx);
        for f in std::iter::successors(Some(Field::Name), |f| next_field(*f)) {
            let Some(mut input) = typed_in(cx, &o, f) else {
                continue;
            };
            missed.retain(|m| *m != f);
            for key in ENTERS {
                let typed = value(cx, &input);
                press(cx, o.win, key);
                // Read from the frame the key drew.
                let (open, asks) = cx
                    .update_window(o.win, |_, w, _| {
                        let shown = |id: &'static str| w.try_find(id).is_some();
                        (shown("conn-name"), shown("confirm-dialog"))
                    })
                    .unwrap();
                if !open || asks || value(cx, &input) != typed {
                    wrong.insert(format!("{key} in {f:?}, form {part}"));
                }
                // Only a key that closed the form needs a fresh one for the next.
                if !open {
                    ready(cx);
                    input = typed_in(cx, &o, f).expect("the field shows again");
                }
            }
        }
        click_id(cx, o.win, "conn-cancel");
        if present(cx, o.win, "discard-close") {
            click_id(cx, o.win, "discard-close");
        }
        assert!(!present(cx, o.win, "conn-name"));
    }
    assert_eq!(wrong, BTreeSet::new());
    assert_eq!(missed, [], "fields no form showed");
    assert_eq!(toml(&o), before, "nothing is saved");
}

#[gpui_kit::test]
fn enter_on_the_connection_dialog_itself_keeps_the_form(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    let before = toml(&o);
    gear(cx, o.win, "nopg");
    fill(cx, &o, Field::Host, "db.example");
    let f = form(cx, &o);
    let own = cx.update_window(o.win, |_, w, cx| f.focus_handle(cx).is_focused(w));
    assert!(own.unwrap(), "no field has the focus");
    for key in ENTERS {
        press(cx, o.win, key);
        assert_form_kept(cx, &o, &before);
    }
    let host = f.read_with(cx, |f, _| f.input(Field::Host).clone());
    assert_eq!(value(cx, &host), "db.example");
}

#[gpui_kit::test]
fn enter_on_the_connection_forms_buttons_still_presses_them(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    let before = toml(&o);
    gear(cx, o.win, "nopg");
    retype(cx, &o, Field::Host, "localhost");
    tab_to(cx, o.win, "conn-cancel");
    press(cx, o.win, "enter");
    assert!(present(cx, o.win, "discard-keep"), "Cancel asks");
    assert_eq!(toml(&o), before);
    click_id(cx, o.win, "discard-keep");
    tab_to(cx, o.win, "conn-save");
    press(cx, o.win, "enter");
    assert!(!present(cx, o.win, "conn-name"), "a saved form closes");
    assert!(toml(&o).contains("host = \"localhost\""));
}

#[gpui_kit::test]
fn enter_while_composing_in_host_keeps_the_form(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    let before = toml(&o);
    gear(cx, o.win, "nopg");
    cx.update_window(o.win, |_, w, _| w.activate_window())
        .unwrap();
    let host = retype(cx, &o, Field::Host, "db");
    cx.update_window(o.win, |_, w, cx| {
        let handler = ElementInputHandler::new(Bounds::default(), host.clone());
        TestInput::new(handler, w).compose_text(Some(2..2), "にほ", None, cx);
    })
    .unwrap();
    cx.run_until_parked();
    assert!(host.read_with(cx, |h, _| h.is_composing()), "composing");
    press(cx, o.win, "enter");
    assert_form_kept(cx, &o, &before);
    assert_eq!(value(cx, &host), "dbにほ");
}

fn team_input(cx: &mut TestAppContext, s: &TeamStarted, field: TeamField) -> Entity<InputState> {
    s.shell.read_with(cx, |sh, cx| {
        sh.team_dialog().unwrap().read(cx).input(field).clone()
    })
}
/// Opens the team dialog and types `fields` into it, leaving the focus in the last.
fn team_typed(cx: &mut TestAppContext, s: &TeamStarted, fields: &[(TeamField, &str)]) {
    cx.update_window(s.win, |_, w, cx| {
        s.shell.update(cx, |sh, cx| {
            sh.open_team_dialog(TeamDialogMode::Join, w, cx)
        })
    })
    .unwrap();
    wait_real(cx, "the dialog", |cx| present(cx, s.win, "team-server"));
    for (field, text) in fields {
        let input = team_input(cx, s, *field);
        cx.update_window(s.win, |_, w, cx| input.update(cx, |i, cx| i.focus(w, cx)))
            .unwrap();
        cx.run_until_parked();
        type_text(cx, s.win, text);
    }
}

// The fields of a step; a new one fails to compile until a step has it.
fn team_fields(step: TeamStep) -> Vec<TeamField> {
    [
        TeamField::Server,
        TeamField::User,
        TeamField::Password,
        TeamField::Folder,
    ]
    .into_iter()
    .filter(|f| match f {
        TeamField::Server | TeamField::User | TeamField::Password => step == TeamStep::Credentials,
        TeamField::Folder => step != TeamStep::Credentials,
    })
    .collect()
}
fn no_enter_key_ends_the_team_step(cx: &mut TestAppContext, s: &TeamStarted) {
    let dialog = (s.shell).read_with(cx, |sh, _| sh.team_dialog().cloned().unwrap());
    let step = dialog.read_with(cx, |d, _| d.step());
    for field in team_fields(step) {
        let input = team_input(cx, s, field);
        cx.update_window(s.win, |_, w, cx| input.update(cx, |i, cx| i.focus(w, cx)))
            .unwrap();
        type_text(cx, s.win, "1");
        let typed = value(cx, &input);
        assert!(typed.contains('1'), "{typed}");
        for key in ENTERS {
            press(cx, s.win, key);
            assert!(present(cx, s.win, "team-dialog"), "{key} in {typed}");
            assert_eq!(value(cx, &input), typed, "{key} keeps the text");
            assert!(!dialog.read_with(cx, |d, _| d.signing_in()), "{key}");
            assert!(!present(cx, s.win, "confirm-dialog"), "{key}");
        }
    }
}

#[gpui_kit::test]
fn no_enter_key_in_any_team_field_closes_or_submits(cx: &mut TestAppContext) {
    let fx = team_fx_with("write", false);
    let s = start_on(cx, &fx.ws, Some(fx.hooks()));
    team_typed(cx, &s, &[]);
    no_enter_key_ends_the_team_step(cx, &s);
    for (field, text) in [
        (TeamField::Server, fx.stub.uri()),
        (TeamField::User, "ada"),
        (TeamField::Password, "pw"),
    ] {
        let input = team_input(cx, &s, field);
        cx.update_window(s.win, |_, w, cx| {
            input.update(cx, |i, cx| i.set_value(text.to_owned(), w, cx))
        })
        .unwrap();
    }
    cx.run_until_parked();
    click_id(cx, s.win, "team-sign-in");
    wait_real(cx, "the workspace list", |cx| {
        present(cx, s.win, part_id("team-workspace", "acme/shared"))
    });
    click_id(cx, s.win, part_id("team-workspace", "acme/shared"));
    no_enter_key_ends_the_team_step(cx, &s);
}

#[gpui_kit::test]
fn enter_during_a_team_sign_in_keeps_the_dialog_and_its_answer(cx: &mut TestAppContext) {
    let fx = team_fx_with("write", false);
    let s = start_on(cx, &fx.ws, Some(fx.hooks()));
    let uri = fx.stub.uri().to_owned();
    team_typed(
        cx,
        &s,
        &[
            (TeamField::Server, &uri),
            (TeamField::User, "ada"),
            (TeamField::Password, "pw"),
        ],
    );
    let password = team_input(cx, &s, TeamField::Password);
    let dialog = s
        .shell
        .read_with(cx, |sh, _| sh.team_dialog().cloned())
        .unwrap();
    // One update with no parking in it, so the answer cannot land before the key.
    let kept = cx.update_window(s.win, |_, w, cx| {
        w.click("team-sign-in", cx);
        password.update(cx, |i, cx| i.focus(w, cx));
        for key in ENTERS {
            w.press(key, cx);
        }
        assert!(dialog.read(cx).signing_in(), "still in flight");
        w.try_find("team-dialog").is_some()
    });
    assert!(kept.unwrap(), "Enter keeps a dialog mid-call");
    wait_real(cx, "the workspace list", |cx| {
        present(cx, s.win, part_id("team-workspace", "acme/shared"))
    });
}

#[gpui_kit::test]
fn enter_on_an_idle_import_keeps_its_dialog(cx: &mut TestAppContext) {
    let o = importing(cx, "");
    import_dialog(cx, &o, "id,name\n1,a\n");
    for key in ENTERS {
        press(cx, o.win, key);
        assert!(present(cx, o.win, "import-dialog"), "{key}");
    }
    assert!(o.shell.read_with(cx, |s, cx| s.import_form(cx).is_some()));
    assert_eq!(table(&o), "", "and starts nothing");
}

#[gpui_kit::test]
fn enter_during_an_import_lets_it_end(cx: &mut TestAppContext) {
    let o = importing(cx, "");
    import_dialog(cx, &o, "id,name\n1,a\n");
    wait_real(cx, "the mapping", |cx| {
        label_of(cx, o.win, ("import-map", 1usize)).as_deref() == Some("name")
    });
    // One update with no parking in it, so the import cannot end before the key.
    let running = cx.update_window(o.win, |_, w, cx| {
        w.click("import-run", cx);
        for key in ENTERS {
            w.press(key, cx);
        }
        w.try_find("import-progress").is_some()
    });
    assert!(running.unwrap(), "the import goes on");
    wait_real(cx, "the commit prompt", |cx| {
        present(cx, o.win, "apply-commit")
    });
    click_id(cx, o.win, "apply-commit");
    wait_real(cx, "the row", |_| table(&o) == "1:a");
}

/// Opens a dialog holding nothing but `bare`, dressed by `dress`.
fn bare(cx: &mut TestAppContext, win: AnyWindowHandle, dress: fn(Dialog, &App) -> Dialog) {
    cx.update_window(win, |_, w, cx| {
        w.open_dialog(cx, move |d, _, cx| {
            dress(d, cx).child(div().id("bare").test_support().child("text"))
        });
    })
    .unwrap();
    cx.run_until_parked();
    assert!(present(cx, win, "bare"), "the dialog opened");
}

#[gpui_kit::test]
fn a_bare_frame_stays_on_enter(cx: &mut TestAppContext) {
    let o = launched(cx, "", "");
    bare(cx, o.win, |d, cx| frame(d, px(300.), None, cx));
    for key in ENTERS {
        press(cx, o.win, key);
        assert!(present(cx, o.win, "bare"), "{key}");
    }
    press(cx, o.win, "escape");
    assert!(!present(cx, o.win, "bare"), "Escape still closes it");
}

#[gpui_kit::test]
fn a_frame_that_lets_enter_close_closes(cx: &mut TestAppContext) {
    let o = launched(cx, "", "");
    bare(cx, o.win, |d, cx| {
        enter_closes(frame(d, px(300.), None, cx))
    });
    press(cx, o.win, "enter");
    assert!(!present(cx, o.win, "bare"));
}

// No dialog of the app has a field of many lines, so this one is made here.
#[gpui_kit::test]
fn enter_in_a_field_of_many_lines_adds_a_line(cx: &mut TestAppContext) {
    let o = launched(cx, "", "");
    let text = cx
        .update_window(o.win, |_, w, cx| {
            let text = cx.new(|cx| TextareaState::new(w, cx));
            let shown = text.clone();
            w.open_dialog(cx, move |d, _, cx| {
                let body = div().id("bare").test_support().child(Textarea::new(&shown));
                frame(d, px(300.), None, cx).child(body)
            });
            text
        })
        .unwrap();
    cx.run_until_parked();
    cx.update_window(o.win, |_, w, cx| text.update(cx, |t, cx| t.focus(w, cx)))
        .unwrap();
    type_text(cx, o.win, "a");
    press(cx, o.win, "enter");
    type_text(cx, o.win, "b");
    assert!(present(cx, o.win, "bare"));
    assert_eq!(text.read_with(cx, |t, _| t.value().to_string()), "a\nb");
}

#[gpui_kit::test]
fn enter_in_an_import_dropdown_picks_its_entry(cx: &mut TestAppContext) {
    let o = importing(cx, "");
    import_dialog(cx, &o, "id,name\n1,a\n");
    let map = |cx: &mut TestAppContext| label_of(cx, o.win, ("import-map", 1usize));
    wait_real(cx, "the mapping", |cx| map(cx).as_deref() == Some("name"));
    click_id(cx, o.win, ("import-map", 1usize));
    assert!(present(cx, o.win, ("import-map-pick", 0usize)));
    press(cx, o.win, "down");
    press(cx, o.win, "enter");
    assert!(!present(cx, o.win, ("import-map-pick", 0usize)));
    assert_eq!(map(cx).as_deref(), Some("skip"));
    assert!(present(cx, o.win, "import-dialog"));
}

// The list is picked from by click only, so Enter leaves it and the typed text alone.
#[gpui_kit::test]
fn enter_over_the_folder_suggestions_keeps_the_form(cx: &mut TestAppContext) {
    let o = opened(cx, "", "folder = \"team/core\"", 0);
    let before = toml(&o);
    gear(cx, o.win, "nopg");
    let folder = retype(cx, &o, Field::Folder, "te");
    let listed = o.shell.read_with(cx, |s, cx| {
        s.connection_form().unwrap().read(cx).suggestions().len()
    });
    assert_eq!(listed, 2);
    press(cx, o.win, "enter");
    assert_form_kept(cx, &o, &before);
    assert_eq!(value(cx, &folder), "te");
}

const ONE: &str = "dbento = 1\n[connections.lite]\nengine = \"sqlite\"\npath = \"app.db\"\n";

#[gpui_kit::test]
fn enter_closes_the_connection_picker_with_nothing_picked(cx: &mut TestAppContext) {
    let s = started(cx, ONE);
    let own = asked(cx, s.win, |w, cx| w.press("ctrl-t", cx));
    enter_on(cx, s.win, "pick-connection-dialog", &own, &["pick-cancel"]);
    assert!(!present(cx, s.win, "pick-connection-dialog"));
    assert_eq!(s.shell.read_with(cx, |sh, _| sh.tabs().len()), 0);
}

#[gpui_kit::test]
fn enter_closes_the_target_picker_with_nothing_picked(cx: &mut TestAppContext) {
    let o = launched(cx, "", "");
    let picked = Rc::new(RefCell::new(None));
    let slot = Rc::clone(&picked);
    let own = asked(cx, o.win, move |w, cx| {
        let ask = TargetAsk {
            title: "Open".into(),
            preview: None,
            groups: Vec::new(),
            choose: "Choose".into(),
        };
        *slot.borrow_mut() = Some(pick_target(ask, w, cx));
    });
    let buttons = ["target-choose", "target-cancel"];
    enter_on(cx, o.win, "target-dialog", &own, &buttons);
    assert!(!present(cx, o.win, "target-dialog"));
    assert!(
        picked.take().unwrap().try_recv().is_err(),
        "nothing is sent"
    );
}

#[gpui_kit::test]
fn enter_closes_whats_new(cx: &mut TestAppContext) {
    let o = with_notes(cx);
    let own = asked(cx, o.win, |w, cx| w.click("update-whats-new", cx));
    let buttons = ["update-notes-releases", "update-notes-close"];
    enter_on(cx, o.win, "update-notes-dialog", &own, &buttons);
    assert!(!present(cx, o.win, "update-notes-dialog"));
}

#[gpui_kit::test]
fn enter_closes_the_crash_report_and_keeps_it(cx: &mut TestAppContext) {
    let files = tempfile::tempdir().unwrap();
    seed(files.path(), RUN, &report(3));
    let win = window(cx, files.path());
    let own = asked(cx, win, |w, cx| w.click("crash-report", cx));
    let buttons = [
        "crash-dialog-copy",
        "crash-dialog-cancel",
        "crash-dialog-open",
    ];
    enter_on(cx, win, "crash-dialog", &own, &buttons);
    assert!(!present(cx, win, "crash-dialog"));
    assert_eq!(cx.opened_url(), None);
    assert_eq!(left(files.path()), 2, "the report and its lock");
}

// Its Close has the first focus and its Copy claims Enter, so the kit's fallback action is sent
// as it is for an Enter that neither takes.
#[gpui_kit::test]
fn an_enter_no_button_takes_closes_the_shell_command_dialog(cx: &mut TestAppContext) {
    let l = linkable(cx);
    let win = l.s.win;
    cx.update_window(win, |_, w, cx| {
        run_shell_link(ShellLinkAction::Install, w, cx)
    })
    .unwrap();
    wait_real(cx, "the dialog", |cx| present(cx, win, "shell-link-dialog"));
    cx.run_until_parked();
    assert!(focused(cx, win, "shell-link-close"));
    cx.update_window(win, |_, w, cx| {
        w.dispatch_action(Box::new(Confirm { secondary: false }), cx)
    })
    .unwrap();
    cx.run_until_parked();
    assert!(!present(cx, win, "shell-link-dialog"));
}

// The palette's list answers every Enter typed into it, so only the dialog itself is left.
#[gpui_kit::test]
fn enter_on_the_palettes_dialog_closes_it(cx: &mut TestAppContext) {
    let o = launched(cx, "", "");
    let shell = o.shell.clone();
    let own = asked(cx, o.win, |w, cx| {
        shell.update(cx, |s, cx| s.open_palette(Mode::All, w, cx))
    });
    enter_on(cx, o.win, "palette", &own, &[]);
    assert!(!present(cx, o.win, "palette"));
}

// A new target takes a click: Enter cancels, on the Cancel button that has the first focus and
// on the dialog itself.
#[gpui_kit::test]
fn enter_never_sends_a_secret_to_a_new_target(cx: &mut TestAppContext) {
    let variable = secret_env_var("nopg");
    let targets = Arc::new(MemoryEnvTargets::new());
    targets
        .add(&variable, &TargetDigest::of("elsewhere"))
        .unwrap();
    let (named, seen) = (variable.clone(), Arc::clone(&targets));
    let o = opened_with(cx, "", "", 1, move |s| {
        s.env = Arc::new(move |v| (v == named).then(|| "env-secret".to_owned()));
        s.ssh.env_targets = seen;
    });
    o.run(cx, "SELECT 1");
    let allowed = || targets.trusted(&variable).unwrap().len();
    for on_cancel in [true, false] {
        wait_real(cx, "the refusal", |cx| {
            present(cx, o.win, "connect-error-retarget")
        });
        let own = asked(cx, o.win, |w, cx| w.click("connect-error-retarget", cx));
        if on_cancel {
            assert!(present(cx, o.win, "env-retarget-dialog"));
            cx.run_until_parked();
            assert!(focused(cx, o.win, "env-retarget-cancel"));
            press(cx, o.win, "enter");
        } else {
            let buttons = ["env-retarget-cancel", "env-retarget-confirm"];
            enter_on(cx, o.win, "env-retarget-dialog", &own, &buttons);
        }
        assert!(!present(cx, o.win, "env-retarget-dialog"));
        assert_eq!(allowed(), 1, "no new target, Cancel focused: {on_cancel}");
        assert!(present(cx, o.win, "connect-error-retarget"), "no retry");
    }
    click_id(cx, o.win, "connect-error-retarget");
    click_id(cx, o.win, "env-retarget-confirm");
    wait_real(cx, "the allowed target", |_| allowed() == 2);
}
