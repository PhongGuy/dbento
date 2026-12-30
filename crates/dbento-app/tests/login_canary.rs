//! The texts the app builds around a connection hold no password that sits in a plain field, and
//! opening such a workspace leaves `dbento.toml` alone.
use crate::support::{self, init, services};
use dbento_app::launch::Target;
use dbento_app::query_tab::connection_chip_text;
use dbento_app::rename_secret::rename_keys;
use dbento_core::{ConnectError, SshHome, Workspace, secret_renames};
use dbento_testkit::{CANARY, canary_fields, canary_toml, closed_port};
use gpui_kit::TestAppContext;
use std::path::{Path, PathBuf};

fn workspace(toml: &str) -> Workspace {
    Workspace::from_text(PathBuf::from("/w"), Path::new("/w/dbento.toml"), toml).unwrap()
}

#[test]
fn no_field_leaks_its_canary() {
    let port = closed_port();
    let ws = workspace(&canary_toml(port));
    for field in canary_fields(port) {
        let chip = connection_chip_text(ws.declared(field.name).unwrap());
        assert!(chip.starts_with(field.name), "{chip}");
        assert!(!chip.contains(CANARY), "{chip}");
    }
}

#[test]
fn a_rename_that_changes_a_flagged_ssh_login_names_no_password() {
    let table = |name: &str, user: &str| {
        workspace(&format!(
            "dbento = 1\n[connections.{name}]\nengine = \"postgres\"\nhost = \"h\"\nuser = \"u\"\ndatabase = \"d\"\nssh = {{ host = \"jump\", user = \"{user}\" }}\n"
        ))
    };
    let home = tempfile::tempdir().unwrap();
    let home = SshHome::new(home.path(), "tester");
    let (old, new) = (table("a", &format!("u:{CANARY}")), table("b", "dev"));
    let renamed = secret_renames(&old, &new).remove(0);
    let (_, why) = rename_keys(&old, &new, &renamed, Some(&home))
        .ssh_password_stays
        .unwrap();
    assert_eq!(
        why,
        "the SSH login changed from (withheld)@jump:22 to dev@jump:22"
    );
}

#[test]
fn the_connect_failure_hint_repeats_no_login() {
    let e = ConnectError::LoginInField { field: "host" };
    let hint = dbento_app::link::fix_hint(dbento_app::link::ConnectCause::Connect(&e));
    assert!(!format!("{e} {hint:?}").contains(CANARY));
}

#[gpui_kit::test]
fn dbento_toml_keeps_its_bytes(cx: &mut TestAppContext) {
    init(cx);
    let dir = tempfile::tempdir().unwrap();
    let state = tempfile::tempdir().unwrap();
    let toml = canary_toml(closed_port());
    let file = dir.path().join("dbento.toml");
    std::fs::write(&file, &toml).unwrap();
    let (_win, shell) = support::start(
        cx,
        services(state.path()),
        Some(Target::Workspace(dir.path().to_path_buf())),
    )
    .unwrap();
    cx.run_until_parked();
    shell.read_with(cx, |s, _| {
        assert!(s.workspace().is_some(), "the workspace opened");
    });
    assert_eq!(std::fs::read(&file).unwrap(), toml.as_bytes());
}
