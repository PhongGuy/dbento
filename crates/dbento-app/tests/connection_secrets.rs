use crate::support;

use crate::support::{click_id, fill, form, opened, present, wait_real};
use dbento_app::connection_dialog::{ConnectionForm, Field, JumpHosts, JumpSecret};
use dbento_app::launch::Target;
use dbento_core::{SecretKey, SecretStore};
use gpui_kit::component::input::InputState;
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{AnyWindowHandle, AppContext as _, Entity, TestAppContext};
use std::sync::Arc;

fn store(cx: &mut TestAppContext, o: &support::Opened) -> Arc<dyn SecretStore> {
    o.shell
        .read_with(cx, |s, _| Arc::clone(&s.services().store))
}
/// The password key the app uses for `name`, pinned to the config the file declares now.
fn key(o: &support::Opened, cx: &mut TestAppContext, name: &str) -> SecretKey {
    let dir = o
        .shell
        .read_with(cx, |s, _| s.workspace().unwrap().dir().to_path_buf());
    let pin = support::pin_of(&dir, name);
    SecretKey::password(dir, name, &pin)
}
fn new_pg(cx: &mut TestAppContext, o: &support::Opened, name: &str, password: &str) {
    click_id(cx, o.win, "connection-new");
    form(cx, o);
    fill(cx, o, Field::Name, name);
    fill(cx, o, Field::Host, "127.0.0.1");
    fill(cx, o, Field::Port, "9");
    fill(cx, o, Field::Database, "d");
    fill(cx, o, Field::User, "u");
    fill(cx, o, Field::Password, password);
}

#[gpui_kit::test]
fn a_typed_password_goes_to_the_keychain_only(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    new_pg(cx, &o, "pg", "s3cr3t-Pw-9137");
    click_id(cx, o.win, "conn-save");
    let st = store(cx, &o);
    wait_real(cx, "the stored secret", |cx| {
        st.get(&key(&o, cx, "pg")).unwrap().is_some()
    });
    let k = key(&o, cx, "pg");
    assert_eq!(st.get(&k).unwrap().unwrap().expose(), "s3cr3t-Pw-9137");
    let text = std::fs::read_to_string(o.fx.dir.path().join("dbento.toml")).unwrap();
    assert!(!text.contains("s3cr3t"), "{text}");
    assert!(
        !text.contains("secret ="),
        "keychain is the default and stays unwritten: {text}"
    );
}

#[gpui_kit::test]
fn an_empty_password_on_edit_keeps_the_stored_one(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    let (st, k) = (store(cx, &o), key(&o, cx, "nopg"));
    st.set(&k, &dbento_core::Secret::new("old")).unwrap();
    support::gear(cx, o.win, "nopg");
    form(cx, &o);
    fill(cx, &o, Field::Database, "y");
    click_id(cx, o.win, "conn-save");
    cx.run_until_parked();
    assert_eq!(st.get(&k).unwrap().unwrap().expose(), "old");
}

#[gpui_kit::test]
fn an_environment_source_stores_nothing(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    new_pg(cx, &o, "pg", "typed");
    cx.update_window(o.win, |_, w, cx| w.within("conn-secret").click(1usize, cx))
        .unwrap();
    cx.run_until_parked();
    fill(cx, &o, Field::EnvVar, "DBENTO_SECRET_PG_PW");
    click_id(cx, o.win, "conn-save");
    cx.run_until_parked();
    assert!(store(cx, &o).get(&key(&o, cx, "pg")).unwrap().is_none());
    let text = std::fs::read_to_string(o.fx.dir.path().join("dbento.toml")).unwrap();
    assert!(
        text.contains("secret = { env = \"DBENTO_SECRET_PG_PW\" }"),
        "{text}"
    );
}

#[gpui_kit::test]
fn no_keychain_note_with_a_keychain(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    click_id(cx, o.win, "connection-new");
    form(cx, &o);
    assert!(!present(cx, o.win, "conn-keychain-note"));
}

#[gpui_kit::test]
fn the_keychain_note_names_the_environment_fallback(cx: &mut TestAppContext) {
    support::init(cx);
    support::init_tokio(cx);
    let fx = support::fixture("", "");
    let files = tempfile::tempdir().unwrap();
    let mut services = support::services(files.path());
    services.secrets_in_memory = true;
    let (win, shell) =
        support::start(cx, services, Some(Target::Workspace(fx.dir.path().into()))).unwrap();
    present(cx, win, "connection-list");
    click_id(cx, win, "connection-new");
    wait_real(cx, "the dialog", |cx| present(cx, win, "conn-name"));
    // Before a name is typed the note shows where the name goes, not a half-built variable.
    let unnamed = support::label_of(cx, win, "conn-keychain-note").unwrap();
    assert!(
        unnamed.contains("Set DBENTO_SECRET_<NAME> to keep it."),
        "{unnamed}"
    );
    let f = shell.read_with(cx, |s, _| s.connection_form().cloned().unwrap());
    let name = f.read_with(cx, |f, _| f.input(Field::Name).clone());
    cx.update_window(win, |_, w, cx| {
        name.update(cx, |s, cx| s.set_value("my-db".to_owned(), w, cx))
    })
    .unwrap();
    cx.run_until_parked();
    let note = support::label_of(cx, win, "conn-keychain-note").unwrap();
    assert!(
        note.contains("until Dbento quits") && note.contains("DBENTO_SECRET_MY_DB"),
        "{note}"
    );
}

#[gpui_kit::test]
fn test_connection_reports_an_unreachable_host_and_writes_nothing(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    let before = std::fs::read_to_string(o.fx.dir.path().join("dbento.toml")).unwrap();
    new_pg(cx, &o, "pg", "pw");
    click_id(cx, o.win, "conn-test");
    wait_real(cx, "the test result", |cx| {
        support::label_of(cx, o.win, "conn-test-result").is_some_and(|l| l.starts_with("Failed: "))
    });
    assert_eq!(
        std::fs::read_to_string(o.fx.dir.path().join("dbento.toml")).unwrap(),
        before
    );
    assert!(
        present(cx, o.win, "conn-name"),
        "testing keeps the dialog open"
    );
}

#[gpui_kit::test]
fn the_typed_password_is_cleared_when_the_dialog_closes(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    new_pg(cx, &o, "pg", "cancelled-pw");
    let cancelled = form(cx, &o);
    click_id(cx, o.win, "conn-cancel");
    click_id(cx, o.win, "discard-close");
    assert!(cancelled.read_with(cx, |f, cx| f.password(cx)).is_none());

    new_pg(cx, &o, "pg", "saved-pw");
    let saved = form(cx, &o);
    click_id(cx, o.win, "conn-save");
    assert!(saved.read_with(cx, |f, cx| f.password(cx)).is_none());
}

#[gpui_kit::test]
fn test_connection_during_a_rename_finds_the_passphrase_under_the_old_name(
    cx: &mut TestAppContext,
) {
    let s = support::started(
        cx,
        "dbento = 1\n[connections.old]\nengine = \"postgres\"\nhost = \"127.0.0.1\"\nport = 9\n\
         database = \"d\"\nuser = \"u\"\nsecret = \"none\"\ntls = \"verify\"\n\
         tls_cert = \"me.crt\"\ntls_key = \"me.key\"\n",
    );
    // Stub PEMs: the key only has to look encrypted for the passphrase lookup to run.
    let pem = |label: &str| format!("-----BEGIN {label}-----\nAAAA\n-----END {label}-----\n");
    std::fs::write(s.dir.path().join("me.crt"), pem("CERTIFICATE")).unwrap();
    std::fs::write(s.dir.path().join("me.key"), pem("ENCRYPTED PRIVATE KEY")).unwrap();
    let st = s
        .shell
        .read_with(cx, |s, _| Arc::clone(&s.services().store));
    st.set(
        &SecretKey::key_passphrase(s.dir.path(), "old"),
        &dbento_core::Secret::new("stored-under-old"),
    )
    .unwrap();
    support::gear(cx, s.win, "old");
    wait_real(cx, "the dialog", |cx| present(cx, s.win, "conn-name"));
    let f = s
        .shell
        .read_with(cx, |s, _| s.connection_form().cloned().unwrap());
    let name = f.read_with(cx, |f, _| f.input(Field::Name).clone());
    cx.update_window(s.win, |_, w, cx| {
        name.update(cx, |s, cx| s.set_value("new".to_owned(), w, cx))
    })
    .unwrap();
    cx.run_until_parked();
    click_id(cx, s.win, "conn-test");
    wait_real(cx, "the test result", |cx| {
        support::label_of(cx, s.win, "conn-test-result").is_some_and(|l| l.starts_with("Failed: "))
    });
    let failed = support::label_of(cx, s.win, "conn-test-result").unwrap();
    // A found passphrase gets as far as decoding the stub key.
    assert!(!failed.contains("no passphrase was found"), "{failed}");
    assert!(failed.contains("not an encrypted PKCS#8 key"), "{failed}");
}

/// A tunnelled connection with two jump hosts, so its form shows every kind of secret.
pub const TUNNELLED: &str = "\n[connections.tun]\nengine = \"postgres\"\nhost = \"db\"\ndatabase = \"d\"\nuser = \"u\"\n[connections.tun.ssh]\nhost = \"jump\"\nuser = \"ops\"\njump = [\"ops@bastion\", \"dev@inner:2222\"]\n";

type Secrets = Vec<Entity<InputState>>;

/// Opens Edit on `tun`, types into every masked input and returns them all.
fn all_typed(
    cx: &mut TestAppContext,
    win: AnyWindowHandle,
    shell: &Entity<dbento_app::shell::Shell>,
) -> (Entity<ConnectionForm>, Secrets) {
    support::gear(cx, win, "tun");
    wait_real(cx, "the jump hosts", |cx| {
        present(cx, win, "conn-jump-hosts")
    });
    let f = shell.read_with(cx, |s, _| s.connection_form().cloned().unwrap());
    let inputs = f.read_with(cx, |f, _| {
        let own = [
            Field::Password,
            Field::KeyPassphrase,
            Field::SshPassword,
            Field::SshKeyPassphrase,
            Field::ProxyPassword,
        ]
        .map(|field| f.input(field).clone());
        let hops = [1, 2].into_iter().flat_map(|n| {
            [JumpSecret::Password, JumpSecret::KeyPassphrase]
                .map(|which| f.jump_input(n, which).unwrap())
        });
        own.into_iter().chain(hops).collect::<Secrets>()
    });
    assert_eq!(inputs.len(), 9, "five of the form and two for each hop");
    for (ix, input) in inputs.iter().enumerate() {
        // The proxy's row is not drawn while its tick is off, so no key reaches that one.
        if ix == 4 {
            cx.update_window(win, |_, w, cx| {
                input.update(cx, |s, cx| s.set_value("Q9z", w, cx))
            })
            .unwrap();
        } else {
            type_into(cx, win, input);
        }
    }
    assert_eq!(texts(cx, &inputs), vec!["Q9z"; 9], "typed into each");
    (f, inputs)
}

/// Types as a keyboard does, so the input's own undo knows the text.
fn type_into(cx: &mut TestAppContext, win: AnyWindowHandle, input: &Entity<InputState>) {
    cx.update_window(win, |_, w, cx| {
        input.update(cx, |s, cx| s.focus(w, cx));
        w.render_frame(cx);
        w.input("Q9z", cx);
    })
    .unwrap();
    cx.run_until_parked();
}

fn texts(cx: &mut TestAppContext, inputs: &Secrets) -> Vec<String> {
    let text = |i: &Entity<InputState>| i.read_with(cx, |s, _| s.value().to_string());
    inputs.iter().map(text).collect()
}

fn assert_empty(cx: &mut TestAppContext, inputs: &Secrets, when: &str) {
    assert_eq!(texts(cx, inputs), vec![""; inputs.len()], "{when}");
}

#[gpui_kit::test]
fn cancel_save_and_delete_forget_every_secret(cx: &mut TestAppContext) {
    let o = opened(cx, "", TUNNELLED, 0);
    let (_, inputs) = all_typed(cx, o.win, &o.shell);
    click_id(cx, o.win, "conn-cancel");
    click_id(cx, o.win, "discard-close");
    assert_empty(cx, &inputs, "after Cancel");

    let (_, inputs) = all_typed(cx, o.win, &o.shell);
    click_id(cx, o.win, "conn-save");
    wait_real(cx, "the dialog closes", |cx| {
        !present(cx, o.win, "conn-dialog")
    });
    assert_empty(cx, &inputs, "after Save");

    let (_, inputs) = all_typed(cx, o.win, &o.shell);
    click_id(cx, o.win, "conn-delete");
    click_id(cx, o.win, "delete-ok");
    wait_real(cx, "the dialog closes", |cx| {
        !present(cx, o.win, "conn-dialog")
    });
    assert_empty(cx, &inputs, "after Delete");
}

#[gpui_kit::test]
fn a_window_that_closes_at_once_forgets_every_secret(cx: &mut TestAppContext) {
    let s = support::started(cx, &format!("dbento = 1\n{TUNNELLED}"));
    let (_, inputs) = all_typed(cx, s.win, &s.shell);
    let closes = cx
        .update_window(s.win, |_, w, cx| {
            s.shell.update(cx, |sh, cx| sh.request_close(w, cx))
        })
        .unwrap();
    assert!(!closes, "it asks first");
    cx.run_until_parked();
    assert_eq!(texts(cx, &inputs), vec!["Q9z"; 9], "until the answer");
    click_id(cx, s.win, "discard-close");
    assert!(
        cx.update(|cx| cx.windows().is_empty()),
        "nothing is left to wait for"
    );
    assert_empty(cx, &inputs, "after the close");
}

#[gpui_kit::test]
fn a_window_that_waits_for_a_session_takes_the_dialog_away(cx: &mut TestAppContext) {
    let o = opened(cx, "", TUNNELLED, 0);
    let (_, inputs) = all_typed(cx, o.win, &o.shell);
    // One update throughout, so the session cannot end and take the window away in between.
    let after = cx
        .update_window(o.win, |_, w, cx| {
            w.render_frame(cx);
            assert!(w.try_find("conn-dialog").is_some(), "open before the close");
            o.shell.update(cx, |sh, cx| sh.close_unasked(w, cx));
            w.render_frame(cx);
            assert!(w.try_find("conn-dialog").is_none(), "gone while it waits");
            // Nothing typed now may land in a form that nobody clears any more.
            inputs
                .iter()
                .map(|input| {
                    input.update(cx, |s, cx| s.focus(w, cx));
                    w.input("Q9z", cx);
                    input.read(cx).value().to_string()
                })
                .collect::<Vec<_>>()
        })
        .unwrap();
    let waits = cx.update_window(o.win, |_, _, _| ()).is_ok();
    assert!(waits, "the window waits for its session");
    assert_eq!(after, vec![""; inputs.len()]);
}

#[gpui_kit::test]
fn a_question_over_the_dialog_goes_with_it(cx: &mut TestAppContext) {
    let o = opened(cx, "", TUNNELLED, 0);
    let (_, inputs) = all_typed(cx, o.win, &o.shell);
    click_id(cx, o.win, "conn-delete");
    assert!(present(cx, o.win, "delete-ok"), "Delete tun?");
    cx.update_window(o.win, |_, w, cx| {
        o.shell.update(cx, |sh, cx| sh.close_unasked(w, cx));
        w.render_frame(cx);
        assert!(w.try_find("delete-ok").is_none(), "the question is gone");
        assert!(w.try_find("conn-dialog").is_none(), "and so is the form");
    })
    .unwrap();
    let waits = cx.update_window(o.win, |_, _, _| ()).is_ok();
    assert!(waits, "the window waits for its session");
    assert_empty(cx, &inputs, "after the close");
}

#[gpui_kit::test]
fn a_typed_jump_secret_alone_is_a_change_to_discard(cx: &mut TestAppContext) {
    let o = opened(cx, "", TUNNELLED, 0);
    support::gear(cx, o.win, "tun");
    wait_real(cx, "the jump hosts", |cx| {
        present(cx, o.win, "conn-jump-hosts")
    });
    let f = form(cx, &o);
    assert!(!f.read_with(cx, |f, cx| f.unsaved(cx)), "nothing typed yet");
    let hop = f.read_with(cx, |f, _| f.jump_input(2, JumpSecret::Password).unwrap());
    type_into(cx, o.win, &hop);
    assert_eq!(texts(cx, &vec![hop.clone()]), ["Q9z"], "typed");
    click_id(cx, o.win, "conn-cancel");
    assert!(present(cx, o.win, "discard-close"), "Discard changes?");
    assert_eq!(texts(cx, &vec![hop]), ["Q9z"], "and nothing is lost yet");
}

#[gpui_kit::test]
fn replaced_jump_hosts_leave_no_secret_behind(cx: &mut TestAppContext) {
    let o = opened(cx, "", TUNNELLED, 0);
    let (f, inputs) = all_typed(cx, o.win, &o.shell);
    cx.update_window(o.win, |_, w, cx| {
        f.update(cx, |f, cx| f.set_jump_hosts(JumpHosts::Loading, w, cx))
    })
    .unwrap();
    assert_empty(cx, &inputs[5..].to_vec(), "after new jump hosts");
    assert_eq!(texts(cx, &inputs[..5].to_vec()), ["Q9z"; 5]);
}
