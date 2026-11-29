//! The route types: a hop's login, a resolution that starts direct, and a host key that
//! remembers the hops it was reached through.
use dbento_core::{ConnectError, HostKey, SshHome, SshHop, Workspace, resolve_ssh};
use std::path::{Path, PathBuf};
use std::time::Duration;

const KEY: &str =
    "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAILY84+Y52dK/APwNyrey10YmkTK3XSb2Yat+Dg2fiIr5";

#[test]
fn a_hop_names_its_login_and_a_resolution_starts_direct() {
    let hop = SshHop::new(
        "bastion",
        "10.0.0.1",
        2200,
        "ops",
        Vec::new(),
        Duration::from_secs(15),
        true,
    );
    assert_eq!(hop.login(), "ops@10.0.0.1:2200", "user@host_name:port");
    let text = "dbento = 1\n[connections.c]\nengine = \"postgres\"\nhost = \"db\"\ndatabase = \"d\"\nuser = \"u\"\n[connections.c.ssh]\nhost = \"jump\"\n";
    let ws = Workspace::from_text(PathBuf::from("/w"), Path::new("/w/dbento.toml"), text).unwrap();
    let home = tempfile::tempdir().unwrap();
    let r = resolve_ssh(
        ws.declared("c").unwrap(),
        ws.dir(),
        &SshHome::new(home.path(), "tester"),
    )
    .unwrap();
    assert!(
        r.jumps.is_empty(),
        "no jump host unless one is configured: {:?}",
        r.jumps
    );
}

#[test]
fn an_unknown_key_reached_through_a_jump_host_names_its_route() {
    let key = HostKey::from_openssh("inner", 22, KEY).unwrap();
    assert!(key.via().is_empty(), "a key starts with no route");
    let fp = key.fingerprint();
    let direct = ConnectError::SshHostKeyUnknown {
        host: "inner".into(),
        port: 22,
        key: key.clone(),
    };
    assert_eq!(
        direct.to_string(),
        format!("the SSH host key of inner:22 is not trusted yet ({fp})"),
        "unchanged when direct"
    );
    let routed = key.with_via(vec!["ops@bastion:22".into(), "ops@mid:22".into()]);
    assert_eq!(
        routed.via(),
        ["ops@bastion:22", "ops@mid:22"],
        "outermost first"
    );
    let e = ConnectError::SshHostKeyUnknown {
        host: "inner".into(),
        port: 22,
        key: routed,
    };
    assert_eq!(
        e.to_string(),
        format!(
            "the SSH host key of inner:22 (reached through ops@bastion:22, ops@mid:22) is not trusted yet ({fp})"
        ),
        "the route in the message"
    );
}
