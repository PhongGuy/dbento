//! The ssh table of an imported draft: written, re-read by the workspace and matched.
use super::tests::{conn_actions, pg_fields, set_of, ws_with};
use super::*;
use crate::import::model::{ConnectionDraft, ImportedConnection, SshDraft};
use crate::{JumpSpec, SshAuth, Workspace};

fn tunnelled(name: &str, ssh: SshDraft) -> ImportedConnection {
    let (draft, _) = ConnectionDraft::postgres(pg_fields("localhost"), false)
        .unwrap()
        .with_ssh(ssh)
        .unwrap();
    ImportedConnection::new(
        format!("id-{name}"),
        name.to_owned(),
        name.to_owned(),
        draft,
    )
}

fn ssh(host: &str) -> SshDraft {
    SshDraft {
        host: host.into(),
        port: Some(2222),
        user: Some("ops".into()),
        auth: Some(SshAuth::Password),
        identity_file: None,
        jump: Some(vec![
            JumpSpec::parse("hop@bastion.example:2200").unwrap(),
            JumpSpec::parse("[fe80::1]:22").unwrap(),
        ]),
    }
}

fn import(ws: &std::path::Path, c: ImportedConnection) -> String {
    plan(ws, &set_of(vec![c]), OnConflict::Skip)
        .unwrap()
        .apply()
        .unwrap();
    std::fs::read_to_string(ws.join("dbento.toml")).unwrap()
}

#[test]
fn the_ssh_table_is_written_and_reads_back_as_the_same_tunnel() {
    let ws = ws_with(None);
    let text = import(ws.path(), tunnelled("app", ssh("gate.example")));
    assert!(
        text.contains("[connections.app.ssh]") && !text.contains("keepalive"),
        "{text}"
    );
    let opened = Workspace::open(ws.path()).unwrap();
    let got = opened.declared("app").unwrap().ssh().unwrap();
    assert_eq!(
        (
            got.host(),
            got.port(),
            got.user(),
            got.auth(),
            got.identity_file(),
            got.keepalive()
        ),
        (
            "gate.example",
            Some(2222),
            Some("ops"),
            Some(SshAuth::Password),
            None,
            true
        )
    );
    let jumps: Vec<String> = got
        .jump()
        .unwrap()
        .iter()
        .map(ToString::to_string)
        .collect();
    assert_eq!(jumps, ["hop@bastion.example:2200", "[fe80::1]:22"]);
}

#[test]
fn no_source_hops_writes_no_jump_key() {
    let ws = ws_with(None);
    let text = import(
        ws.path(),
        tunnelled(
            "app",
            SshDraft {
                jump: None,
                ..ssh("gate.example")
            },
        ),
    );
    assert!(!text.contains("jump"), "{text}");
    let opened = Workspace::open(ws.path()).unwrap();
    assert_eq!(opened.declared("app").unwrap().ssh().unwrap().jump(), None);
}

#[test]
fn a_tunnelled_localhost_never_matches_a_direct_one() {
    let ws = ws_with(Some(
        "dbento = 1\n[connections.app]\nengine = \"postgres\"\nhost = \"localhost\"\ndatabase = \"orders\"\nuser = \"app\"\n",
    ));
    let p = plan(
        ws.path(),
        &set_of(vec![tunnelled("app", ssh("gate.example"))]),
        OnConflict::Rename,
    )
    .unwrap();
    assert_eq!(conn_actions(&p), [("app-2".to_owned(), "add")]);
}

#[test]
fn the_same_tunnel_matches_and_a_different_one_does_not() {
    let ws = ws_with(None);
    import(ws.path(), tunnelled("app", ssh("gate.example")));
    let again = plan(
        ws.path(),
        &set_of(vec![tunnelled("app", ssh("GATE.example"))]),
        OnConflict::Rename,
    )
    .unwrap();
    assert_eq!(conn_actions(&again), [("app".to_owned(), "unchanged")]);
    for other in [
        SshDraft {
            port: Some(22),
            ..ssh("gate.example")
        },
        SshDraft {
            user: Some("root".into()),
            ..ssh("gate.example")
        },
        SshDraft {
            jump: None,
            ..ssh("gate.example")
        },
        ssh("other.example"),
    ] {
        let p = plan(
            ws.path(),
            &set_of(vec![tunnelled("app", other.clone())]),
            OnConflict::Rename,
        )
        .unwrap();
        assert_eq!(conn_actions(&p), [("app-2".to_owned(), "add")], "{other:?}");
    }
}
