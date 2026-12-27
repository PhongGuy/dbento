//! The connection form's SSH section: shown for tunnelled engines once ticked, with its
//! notes, and written to dbento.toml as an `ssh` table under the entry.
use crate::support::{self, click_id, fill, form, label_of, opened, present, wait_real};
use dbento_app::connection_dialog::{Field, JumpHosts, JumpSecret};
use dbento_app::launch::Target;
use dbento_app::ssh::{SshContext, ssh_route};
use dbento_app::ssh_form::{
    SSH_HOST_NOTE, SSH_IDENTITY_WARNING, SSH_MONGO_HOST_NOTE, SSH_PLAINTEXT_NOTE,
};
use dbento_core::{Secret, SecretKey, SecretStore};
use dbento_core::{SshEnv, SshHome, StatePaths, Workspace};
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{AppContext as _, ScrollDelta, TestAppContext, point, px};
use std::path::{Path, PathBuf};
use std::sync::Arc;

const TUN: &str = "\n[connections.tun]\nengine = \"postgres\"\nhost = \"db\"\ndatabase = \"d\"\nuser = \"u\"\n[connections.tun.ssh]\nhost = \"jump\"\nuser = \"ops\"\n";

fn new_pg(cx: &mut TestAppContext, o: &support::Opened) {
    click_id(cx, o.win, "connection-new");
    form(cx, o);
    fill(cx, o, Field::Name, "pg");
    fill(cx, o, Field::Host, "db.internal");
    fill(cx, o, Field::Database, "d");
    fill(cx, o, Field::User, "u");
}

fn segment(cx: &mut TestAppContext, o: &support::Opened, id: &'static str, ix: usize) {
    cx.update_window(o.win, |_, w, cx| w.within(id).click(ix, cx))
        .unwrap();
    cx.run_until_parked();
}

fn toml(o: &support::Opened) -> String {
    std::fs::read_to_string(o.fx.dir.path().join("dbento.toml")).unwrap()
}

#[gpui_kit::test]
fn the_ssh_rows_show_once_ticked_with_the_host_note(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    new_pg(cx, &o);
    assert!(
        present(cx, o.win, "conn-ssh"),
        "the tick shows for Postgres"
    );
    assert!(
        !present(cx, o.win, "conn-ssh-host"),
        "rows wait for the tick"
    );
    click_id(cx, o.win, "conn-ssh");
    for id in [
        "conn-ssh-host",
        "conn-ssh-port",
        "conn-ssh-user",
        "conn-ssh-auth",
        "conn-ssh-identity",
        "conn-ssh-password",
        "conn-ssh-key-passphrase",
        "conn-ssh-keepalive",
        "conn-ssh-note",
    ] {
        assert!(present(cx, o.win, id), "{id}");
    }
    assert_eq!(
        label_of(cx, o.win, "conn-ssh-note").as_deref(),
        Some(SSH_HOST_NOTE)
    );
    segment(cx, &o, "conn-ssh-auth", 1);
    assert!(
        !present(cx, o.win, "conn-ssh-password"),
        "agent asks for no password"
    );
    assert!(
        !present(cx, o.win, "conn-ssh-identity"),
        "nor an identity file"
    );
}

#[gpui_kit::test]
fn sqlite_has_no_ssh_section(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    click_id(cx, o.win, "connection-new");
    form(cx, &o);
    segment(cx, &o, "conn-engine", 1);
    assert!(!present(cx, o.win, "conn-ssh"), "no tick for a file engine");
}

#[gpui_kit::test]
fn tls_off_and_an_absolute_identity_add_their_notes(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    new_pg(cx, &o);
    click_id(cx, o.win, "conn-ssh");
    assert!(!present(cx, o.win, "conn-ssh-plaintext"), "TLS not off yet");
    // The SSH rows push TLS below the fold, so scroll to it as a user would.
    cx.update_window(o.win, |_, w, cx| {
        w.scroll(
            "conn-body",
            ScrollDelta::Pixels(point(px(0.), px(-400.))),
            cx,
        )
    })
    .unwrap();
    cx.run_until_parked();
    segment(cx, &o, "conn-tls", 2);
    assert_eq!(
        label_of(cx, o.win, "conn-ssh-plaintext").as_deref(),
        Some(SSH_PLAINTEXT_NOTE)
    );
    fill(cx, &o, Field::SshIdentity, "/opt/keys/id");
    assert_eq!(
        label_of(cx, o.win, "conn-ssh-identity-warning").as_deref(),
        Some(SSH_IDENTITY_WARNING)
    );
    fill(cx, &o, Field::SshIdentity, "~/.ssh/id_ed25519");
    assert!(
        !present(cx, o.win, "conn-ssh-identity-warning"),
        "a home path is portable"
    );
}

#[gpui_kit::test]
fn saving_writes_the_ssh_table_under_the_entry(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    // Tall enough that the whole SSH section is in view without scrolling.
    cx.simulate_window_resize(
        o.win,
        gpui_kit::size(gpui_kit::px(1440.), gpui_kit::px(1400.)),
    );
    new_pg(cx, &o);
    click_id(cx, o.win, "conn-ssh");
    fill(cx, &o, Field::SshHost, "bastion");
    fill(cx, &o, Field::SshPort, "2222");
    fill(cx, &o, Field::SshUser, "ops");
    segment(cx, &o, "conn-ssh-auth", 2);
    fill(cx, &o, Field::SshIdentity, "~/.ssh/id_ed25519");
    click_id(cx, o.win, "conn-ssh-keepalive");
    click_id(cx, o.win, "conn-save");
    wait_real(cx, "the dialog closes", |cx| {
        !present(cx, o.win, "conn-dialog")
    });
    let text = toml(&o);
    assert!(
        text.contains("[connections.pg.ssh]\nhost = \"bastion\"\nport = 2222\nuser = \"ops\"\nauth = \"key\"\nidentity_file = \"~/.ssh/id_ed25519\"\nkeepalive = false\n"),
        "{text}"
    );
}

#[gpui_kit::test]
fn a_missing_ssh_host_is_refused_under_its_field(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    new_pg(cx, &o);
    click_id(cx, o.win, "conn-ssh");
    click_id(cx, o.win, "conn-save");
    assert_eq!(
        label_of(cx, o.win, "conn-error").as_deref(),
        Some("Enter the SSH host")
    );
    let at = form(cx, &o).read_with(cx, |f, _| f.error_field());
    assert_eq!(at, Some(Field::SshHost), "under the SSH host");
    assert!(!toml(&o).contains("[connections.pg]"), "nothing written");
}

#[gpui_kit::test]
fn an_existing_table_shows_and_unticking_removes_it(cx: &mut TestAppContext) {
    let o = opened(cx, "", TUN, 0);
    support::gear(cx, o.win, "tun");
    let f = form(cx, &o);
    let host = f.read_with(cx, |f, cx| {
        f.input(Field::SshHost).read(cx).value().to_string()
    });
    assert_eq!(host, "jump", "the loaded host");
    click_id(cx, o.win, "conn-ssh");
    click_id(cx, o.win, "conn-save");
    wait_real(cx, "the dialog closes", |cx| {
        !present(cx, o.win, "conn-dialog")
    });
    let text = toml(&o);
    assert!(
        text.contains("[connections.tun]") && !text.contains("[connections.tun.ssh]"),
        "{text}"
    );
}

fn store_and_dir(
    cx: &mut TestAppContext,
    o: &support::Opened,
) -> (Arc<dyn SecretStore>, std::path::PathBuf) {
    o.shell.read_with(cx, |s, _| {
        (
            Arc::clone(&s.services().store),
            s.workspace().unwrap().dir().to_path_buf(),
        )
    })
}

#[gpui_kit::test]
fn a_typed_ssh_password_goes_to_its_pinned_entry_only(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    new_pg(cx, &o);
    click_id(cx, o.win, "conn-ssh");
    fill(cx, &o, Field::SshHost, "bastion");
    fill(cx, &o, Field::SshUser, "ops");
    segment(cx, &o, "conn-ssh-auth", 3);
    fill(cx, &o, Field::SshPassword, "x");
    // The fixture already holds "x" as other connections' values; saving must add none.
    let before = toml(&o).matches("\"x\"").count();
    click_id(cx, o.win, "conn-save");
    let (st, dir) = store_and_dir(cx, &o);
    let k = SecretKey::ssh_password(&dir, "pg", "ops@bastion:22");
    wait_real(cx, "the stored SSH password", |_| {
        st.get(&k).unwrap().is_some()
    });
    assert_eq!(st.get(&k).unwrap().unwrap().expose(), "x");
    let text = toml(&o);
    assert!(
        text.contains(
            "[connections.pg.ssh]\nhost = \"bastion\"\nuser = \"ops\"\nauth = \"password\"\n"
        ),
        "{text}"
    );
    assert_eq!(
        text.matches("\"x\"").count(),
        before,
        "never in the file: {text}"
    );
}

#[gpui_kit::test]
fn renaming_in_the_form_carries_both_ssh_entries(cx: &mut TestAppContext) {
    let o = opened(cx, "", TUN, 0);
    let (st, dir) = store_and_dir(cx, &o);
    let (pw, pp) = (
        |d: &std::path::Path, n: &str| SecretKey::ssh_password(d, n, "ops@jump:22"),
        |d: &std::path::Path, n: &str| SecretKey::ssh_key_passphrase(d, n),
    );
    st.set(&pw(&dir, "tun"), &Secret::new("x")).unwrap();
    st.set(&pp(&dir, "tun"), &Secret::new("x")).unwrap();
    support::gear(cx, o.win, "tun");
    form(cx, &o);
    fill(cx, &o, Field::Name, "tun2");
    click_id(cx, o.win, "conn-save");
    wait_real(cx, "the moved entries", |_| {
        st.get(&pw(&dir, "tun2")).unwrap().is_some() && st.get(&pp(&dir, "tun2")).unwrap().is_some()
    });
    assert!(
        st.get(&pw(&dir, "tun")).unwrap().is_none(),
        "old password entry gone"
    );
    assert!(
        st.get(&pp(&dir, "tun")).unwrap().is_none(),
        "old passphrase entry gone"
    );
}

#[gpui_kit::test]
fn a_mongodb_form_shows_where_its_hosts_resolve(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    click_id(cx, o.win, "connection-new");
    form(cx, &o);
    segment(cx, &o, "conn-engine", 6);
    assert!(present(cx, o.win, "conn-ssh"), "the tick shows for MongoDB");
    click_id(cx, o.win, "conn-ssh");
    assert_eq!(
        label_of(cx, o.win, "conn-ssh-note").as_deref(),
        Some(SSH_MONGO_HOST_NOTE)
    );
    assert!(
        !present(cx, o.win, "conn-ssh-plaintext"),
        "TLS lives in the uri"
    );
}

/// `tun` with two jump hosts written in the ssh table.
const TUNJ: &str = "\n[connections.tun]\nengine = \"postgres\"\nhost = \"db\"\ndatabase = \"d\"\nuser = \"u\"\n[connections.tun.ssh]\nhost = \"jump\"\nuser = \"ops\"\njump = [\"ops@bastion\", \"dev@inner:2222\"]\n";

#[gpui_kit::test]
fn renaming_in_the_form_carries_the_hop_entries(cx: &mut TestAppContext) {
    let o = opened(cx, "", TUNJ, 0);
    let (st, dir) = store_and_dir(cx, &o);
    let bastion = |n: &str| SecretKey::ssh_jump_password(&dir, n, "ops@bastion:22");
    let inner = |n: &str| SecretKey::ssh_jump_key_passphrase(&dir, n, "dev@inner:2222");
    st.set(&bastion("tun"), &Secret::new("x")).unwrap();
    st.set(&inner("tun"), &Secret::new("x")).unwrap();
    support::gear(cx, o.win, "tun");
    form(cx, &o);
    fill(cx, &o, Field::Name, "tun2");
    click_id(cx, o.win, "conn-save");
    wait_real(cx, "the moved hop entries", |_| {
        st.get(&bastion("tun2")).unwrap().is_some() && st.get(&inner("tun2")).unwrap().is_some()
    });
    assert!(
        st.get(&bastion("tun")).unwrap().is_none(),
        "old hop password entry gone"
    );
    assert!(
        st.get(&inner("tun")).unwrap().is_none(),
        "old hop passphrase entry gone"
    );
}

/// `tun` whose only jump host shares the SSH server's endpoint, which resolution refuses.
const TUN_BAD_JUMP: &str = "\n[connections.tun]\nengine = \"postgres\"\nhost = \"db\"\ndatabase = \"d\"\nuser = \"u\"\n[connections.tun.ssh]\nhost = \"jump\"\nuser = \"ops\"\njump = [\"ops@jump\"]\n";

fn jump_value(cx: &mut TestAppContext, o: &support::Opened, n: usize, which: JumpSecret) -> String {
    let input = form(cx, o).read_with(cx, |f, _| f.jump_input(n, which).unwrap());
    input.read_with(cx, |s, _| s.value().to_string())
}

fn type_hop(cx: &mut TestAppContext, o: &support::Opened, n: usize, which: JumpSecret, text: &str) {
    let input = form(cx, o).read_with(cx, |f, _| f.jump_input(n, which).unwrap());
    cx.update_window(o.win, |_, w, cx| {
        input.update(cx, |s, cx| s.set_value(text.to_owned(), w, cx))
    })
    .unwrap();
    cx.run_until_parked();
}

#[gpui_kit::test]
fn edit_connection_lists_each_jump_host_with_empty_fields(cx: &mut TestAppContext) {
    let o = opened(cx, "", TUNJ, 0);
    let (st, dir) = store_and_dir(cx, &o);
    st.set(
        &SecretKey::ssh_jump_password(&dir, "tun", "ops@bastion:22"),
        &Secret::new("x"),
    )
    .unwrap();
    support::gear(cx, o.win, "tun");
    form(cx, &o);
    wait_real(cx, "the jump hosts", |cx| {
        present(cx, o.win, "conn-jump-hosts")
    });
    assert_eq!(
        label_of(cx, o.win, "conn-jump-1-login").as_deref(),
        Some("ops@bastion:22"),
        "hop 1 by login"
    );
    assert_eq!(
        label_of(cx, o.win, "conn-jump-2-login").as_deref(),
        Some("dev@inner:2222"),
        "hop 2 by login"
    );
    for id in [
        "conn-jump-1-password",
        "conn-jump-1-key-passphrase",
        "conn-jump-2-password",
        "conn-jump-2-key-passphrase",
    ] {
        assert!(present(cx, o.win, id), "{id}");
    }
    assert_eq!(
        jump_value(cx, &o, 1, JumpSecret::Password),
        "",
        "never prefilled, even with an entry stored"
    );
    assert!(!present(cx, o.win, "conn-jump-3-login"), "two hops only");
}

#[gpui_kit::test]
fn typed_hop_values_pair_with_the_shown_login_and_vanish_with_ssh_off(cx: &mut TestAppContext) {
    let o = opened(cx, "", TUNJ, 0);
    support::gear(cx, o.win, "tun");
    form(cx, &o);
    wait_real(cx, "the jump hosts", |cx| {
        present(cx, o.win, "conn-jump-hosts")
    });
    type_hop(cx, &o, 2, JumpSecret::KeyPassphrase, "hk2");
    let typed = form(cx, &o).read_with(cx, |f, cx| f.typed_jump_secrets(cx));
    let shown: Vec<(String, bool, Option<String>)> = typed
        .iter()
        .map(|(l, p, k)| {
            (
                l.clone(),
                p.is_some(),
                k.as_ref().map(|s| s.expose().to_owned()),
            )
        })
        .collect();
    assert_eq!(
        shown,
        vec![
            ("ops@bastion:22".to_owned(), false, None),
            ("dev@inner:2222".to_owned(), false, Some("hk2".to_owned())),
        ],
        "each hop with its shown login, empty as None"
    );
    click_id(cx, o.win, "conn-ssh");
    assert!(
        !present(cx, o.win, "conn-jump-hosts"),
        "the section follows the tick"
    );
    let off = form(cx, &o).read_with(cx, |f, cx| f.typed_jump_secrets(cx));
    assert!(off.is_empty(), "nothing typed counts with SSH off");
}

#[gpui_kit::test]
fn a_direct_tunnel_or_a_new_connection_has_no_jump_section(cx: &mut TestAppContext) {
    let o = opened(cx, "", TUN, 0);
    support::gear(cx, o.win, "tun");
    let f = form(cx, &o);
    wait_real(cx, "the resolution", |cx| {
        f.read_with(cx, |f, _| *f.jump_hosts() != JumpHosts::Loading)
    });
    assert!(
        !present(cx, o.win, "conn-jump-hosts"),
        "no hops, no section"
    );
    click_id(cx, o.win, "conn-cancel");
    wait_real(cx, "the dialog closes", |cx| {
        !present(cx, o.win, "conn-dialog")
    });
    new_pg(cx, &o);
    click_id(cx, o.win, "conn-ssh");
    assert!(
        !present(cx, o.win, "conn-jump-hosts"),
        "a new connection has no saved route"
    );
}

#[gpui_kit::test]
fn an_unresolvable_route_shows_one_dim_line_and_no_fields(cx: &mut TestAppContext) {
    let o = opened(cx, "", TUN_BAD_JUMP, 0);
    support::gear(cx, o.win, "tun");
    form(cx, &o);
    wait_real(cx, "the error line", |cx| {
        present(cx, o.win, "conn-jump-error")
    });
    let line = label_of(cx, o.win, "conn-jump-error").unwrap();
    assert!(
        line.starts_with("The SSH route cannot be shown: "),
        "{line}"
    );
    assert!(!present(cx, o.win, "conn-jump-1-password"), "no fields");
    assert!(!present(cx, o.win, "conn-jump-hosts"), "no section");
}

/// `tun` through `bastion`, whose user comes from the test home's ssh config.
const TUN_BASTION: &str = "\n[connections.tun]\nengine = \"postgres\"\nhost = \"db\"\ndatabase = \"d\"\nuser = \"u\"\n[connections.tun.ssh]\nhost = \"jump\"\nuser = \"ops\"\njump = [\"bastion\"]\n";

#[gpui_kit::test]
fn saving_stores_each_typed_hop_secret_under_its_login(cx: &mut TestAppContext) {
    let o = opened(cx, "", TUNJ, 0);
    let (st, dir) = store_and_dir(cx, &o);
    support::gear(cx, o.win, "tun");
    form(cx, &o);
    wait_real(cx, "the jump hosts", |cx| {
        present(cx, o.win, "conn-jump-hosts")
    });
    type_hop(cx, &o, 1, JumpSecret::Password, "hp1");
    type_hop(cx, &o, 2, JumpSecret::KeyPassphrase, "hk2");
    click_id(cx, o.win, "conn-save");
    let p1 = SecretKey::ssh_jump_password(&dir, "tun", "ops@bastion:22");
    let k2 = SecretKey::ssh_jump_key_passphrase(&dir, "tun", "dev@inner:2222");
    wait_real(cx, "the stored hop secrets", |_| {
        st.get(&p1).unwrap().is_some() && st.get(&k2).unwrap().is_some()
    });
    assert_eq!(
        st.get(&p1).unwrap().unwrap().expose(),
        "hp1",
        "hop 1's password"
    );
    assert_eq!(
        st.get(&k2).unwrap().unwrap().expose(),
        "hk2",
        "hop 2's passphrase"
    );
    assert!(
        st.get(&SecretKey::ssh_password(&dir, "tun", "ops@jump:22"))
            .unwrap()
            .is_none(),
        "the target's password slot is untouched"
    );
    let text = toml(&o);
    assert!(
        !text.contains("hp1") && !text.contains("hk2"),
        "never in the file: {text}"
    );
}

#[gpui_kit::test]
fn a_hop_login_that_changed_under_the_dialog_stores_nothing_and_says_so(cx: &mut TestAppContext) {
    let o = opened(cx, "", TUN_BASTION, 0);
    let (st, dir) = store_and_dir(cx, &o);
    support::gear(cx, o.win, "tun");
    form(cx, &o);
    wait_real(cx, "the jump hosts", |cx| {
        present(cx, o.win, "conn-jump-hosts")
    });
    assert_eq!(
        label_of(cx, o.win, "conn-jump-1-login").as_deref(),
        Some("tester@bastion:22"),
        "the home's user, before the config names one"
    );
    // The app's SSH home is `<files>/ssh-home`; a config edit now resolves the hop as `dev`.
    let ssh_dir = o.files.path().join("ssh-home/.ssh");
    std::fs::create_dir_all(&ssh_dir).unwrap();
    std::fs::write(ssh_dir.join("config"), "Host bastion\n  User dev\n").unwrap();
    type_hop(cx, &o, 1, JumpSecret::Password, "hp1");
    click_id(cx, o.win, "conn-save");
    wait_real(cx, "the notice", |cx| present(cx, o.win, "save-error-ok"));
    let detail = label_of(cx, o.win, "confirm-detail").unwrap();
    assert!(
        detail.contains("jump host 1 is now dev@bastion:22"),
        "{detail}"
    );
    assert!(!detail.contains("hp1"), "never the secret: {detail}");
    for login in ["tester@bastion:22", "dev@bastion:22"] {
        assert!(
            st.get(&SecretKey::ssh_jump_password(&dir, "tun", login))
                .unwrap()
                .is_none(),
            "nothing stored under {login}"
        );
    }
}

const TUNP: &str = "\n[connections.tun]\nengine = \"postgres\"\nhost = \"db\"\ndatabase = \"d\"\nuser = \"u\"\n[connections.tun.ssh]\nhost = \"pxy\"\n";
const PROXY_CONFIG: &str = "Host pxy\n  HostName 10.0.0.5\n  User ops\n  ProxyCommand aws ssm start-session --target %h --port %p\n";

/// The system `ssh`; CI must have one, elsewhere its absence skips the test.
fn system_ssh() -> Option<PathBuf> {
    let found = std::env::var_os("PATH").and_then(|path| {
        std::env::split_paths(&path)
            .filter(|d| d.is_absolute())
            .map(|d| d.join("ssh"))
            .find(|p| p.is_file())
    });
    assert!(
        found.is_some() || std::env::var_os("CI").is_none(),
        "CI must have ssh"
    );
    found
}

/// A home under `dir` resolved by the system ssh reading only `dir/cfg`.
fn proxy_home(ssh: PathBuf, dir: &Path) -> SshHome {
    std::fs::create_dir_all(dir.join("ssh-home/.ssh")).unwrap();
    std::fs::write(dir.join("cfg"), PROXY_CONFIG).unwrap();
    SshHome::new(dir.join("ssh-home"), "tester").with_openssh(ssh, Some(dir.join("cfg")))
}

#[test]
fn the_route_carries_the_proxy_command_resolved_by_ssh() {
    let Some(ssh) = system_ssh() else { return };
    let dir = tempfile::tempdir().unwrap();
    let home = proxy_home(ssh, dir.path());
    let text = format!("dbento = 1\n{TUNP}");
    let ws = Workspace::from_text(
        dir.path().to_path_buf(),
        &dir.path().join("dbento.toml"),
        &text,
    )
    .unwrap();
    let r = ssh_route(&ws, "tun", Some(&home)).unwrap();
    assert!(r.hops.is_empty(), "{r:?}");
    assert_eq!(
        r.proxy_command.as_deref(),
        Some("aws ssm start-session --target 10.0.0.5 --port 22")
    );
}

#[gpui_kit::test]
fn edit_connection_shows_the_proxy_command_read_only(cx: &mut TestAppContext) {
    let Some(ssh) = system_ssh() else { return };
    support::init(cx);
    support::init_tokio(cx);
    let (fx, files) = (support::fixture("", TUNP), tempfile::tempdir().unwrap());
    let home = proxy_home(ssh, files.path());
    let state = StatePaths::in_dir(files.path());
    let mut svc = support::services(files.path());
    svc.ssh = SshContext::new(
        Some(SshEnv::new(home, state.ssh_known_hosts.clone())),
        Some(state),
    );
    let (win, _shell) =
        support::start(cx, svc, Some(Target::Workspace(fx.dir.path().into()))).unwrap();
    present(cx, win, "connection-list");
    support::gear(cx, win, "tun");
    wait_real(cx, "the proxy row", |cx| {
        present(cx, win, "conn-proxy-command")
    });
    assert_eq!(
        label_of(cx, win, "conn-proxy-command").as_deref(),
        Some("aws ssm start-session --target 10.0.0.5 --port 22")
    );
    // The row is one truncated line, so hovering it shows the whole command. It sits below
    // the fold, so scroll to it as a user would.
    assert!(!present(cx, win, "conn-proxy-command-tip"), "no tip yet");
    cx.update_window(win, |_, w, cx| {
        w.scroll(
            "conn-body",
            ScrollDelta::Pixels(point(px(0.), px(-400.))),
            cx,
        )
    })
    .unwrap();
    cx.run_until_parked();
    support::hover(cx, win, "conn-proxy-command");
    cx.executor()
        .advance_clock(std::time::Duration::from_secs(2));
    cx.run_until_parked();
    assert_eq!(
        label_of(cx, win, "conn-proxy-command-tip").as_deref(),
        Some("aws ssm start-session --target 10.0.0.5 --port 22"),
        "the tip holds the full command"
    );
    assert!(
        !present(cx, win, "conn-jump-hosts"),
        "no jump section without hops"
    );
}
