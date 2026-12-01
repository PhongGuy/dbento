//! The Beekeeper SSH columns to an ssh table, the bastion hop and the dropped settings.
use super::*;
use crate::SshAuth;
use crate::import::model::{SkipReason, SshGap};
use std::path::Path;

fn ctx() -> MapContext<'static> {
    MapContext {
        root: Path::new("/data"),
        default_user: None,
    }
}

fn tunnelled(mode: &str) -> RawConnection {
    RawConnection {
        id: 9,
        name: "Tunnelled".into(),
        connection_type: Some("postgresql".into()),
        host: Some("10.0.0.5".into()),
        username: Some("app".into()),
        default_database: Some("app".into()),
        ssh_enabled: true,
        ssh_host: Some("gate.example".into()),
        ssh_username: Some("ops".into()),
        ssh_mode: Some(mode.into()),
        ..Default::default()
    }
}

fn mapped(c: &RawConnection) -> Mapped {
    map_connection(c, &ctx()).unwrap_or_else(|r| panic!("{r:?}"))
}

fn ssh_warnings(m: &Mapped) -> Vec<&str> {
    m.warnings
        .iter()
        .filter_map(|w| w.detail())
        .filter(|d| d.starts_with("ssh."))
        .collect()
}

#[test]
fn each_ssh_mode_maps_to_its_auth_and_a_keyfile_becomes_the_identity_file() {
    for (mode, auth) in [
        ("agent", SshAuth::Agent),
        ("userpass", SshAuth::Password),
        ("keyfile", SshAuth::Key),
    ] {
        let m = mapped(&tunnelled(mode));
        let s = m.draft.ssh().unwrap();
        assert_eq!(
            (s.host(), s.port(), s.user(), s.auth(), s.jump()),
            ("gate.example", None, Some("ops"), Some(auth), None),
            "{mode}"
        );
    }
    let m = mapped(&RawConnection {
        ssh_port: Some(2222),
        ssh_keyfile: Some("/home/u/.ssh/id_ed25519".into()),
        ..tunnelled("keyfile")
    });
    let s = m.draft.ssh().unwrap();
    assert_eq!(
        (s.port(), s.identity_file()),
        (Some(2222), Some("/home/u/.ssh/id_ed25519"))
    );
    let stale = mapped(&RawConnection {
        ssh_keyfile: Some("/k".into()),
        ..tunnelled("userpass")
    });
    assert_eq!(stale.draft.ssh().unwrap().identity_file(), None);
    assert!(ssh_warnings(&stale).is_empty(), "{:?}", stale.warnings);
    let odd = mapped(&tunnelled("telepathy"));
    assert_eq!(
        (odd.draft.ssh().unwrap().auth(), ssh_warnings(&odd)),
        (None, vec!["ssh.sshMode"])
    );
}

#[test]
fn a_bastion_becomes_the_one_jump_and_its_key_and_an_odd_keepalive_are_dropped() {
    let m = mapped(&RawConnection {
        bastion_host: Some("bastion.example".into()),
        bastion_port: Some(2200),
        bastion_username: Some("edge".into()),
        bastion_mode: Some("keyfile".into()),
        bastion_keyfile: Some("/b".into()),
        ssh_keepalive_interval: Some(30),
        ..tunnelled("agent")
    });
    let hops: Vec<String> = m
        .draft
        .ssh()
        .unwrap()
        .jump()
        .unwrap()
        .iter()
        .map(ToString::to_string)
        .collect();
    assert_eq!(hops, ["edge@bastion.example:2200"]);
    assert_eq!(
        ssh_warnings(&m),
        ["ssh.sshBastionKeyfile", "ssh.sshKeepaliveInterval"]
    );
    let old = mapped(&RawConnection {
        bastion_host: Some("bastion.example".into()),
        ssh_keepalive_interval: Some(60),
        ..tunnelled("agent")
    });
    assert_eq!(
        old.draft.ssh().unwrap().jump().unwrap()[0].to_string(),
        "bastion.example"
    );
    assert!(ssh_warnings(&old).is_empty(), "{:?}", old.warnings);
}

#[test]
fn ssh_gaps_skip_and_sockets_keep_their_skip() {
    let skip = |c: RawConnection| map_connection(&c, &ctx()).err();
    let bad = Some(SkipReason::SshTunnel(SshGap::BadHost));
    assert_eq!(
        skip(RawConnection {
            ssh_host: Some("-oProxyCommand=x".into()),
            ..tunnelled("agent")
        }),
        bad
    );
    assert_eq!(
        skip(RawConnection {
            ssh_host: None,
            ..tunnelled("agent")
        }),
        bad
    );
    assert_eq!(
        skip(RawConnection {
            ssh_port: Some(70000),
            ..tunnelled("agent")
        }),
        bad
    );
    assert_eq!(
        skip(RawConnection {
            bastion_host: Some("bad host".into()),
            ..tunnelled("agent")
        }),
        bad
    );
    let lite = RawConnection {
        connection_type: Some("sqlite".into()),
        default_database: Some("/nonexistent/a.db".into()),
        ..tunnelled("agent")
    };
    assert_eq!(skip(lite), Some(SkipReason::SshTunnel(SshGap::Engine)));
    let my_socket = RawConnection {
        connection_type: Some("mysql".into()),
        socket_path_enabled: true,
        ..tunnelled("agent")
    };
    assert_eq!(skip(my_socket), Some(SkipReason::UnixSocket));
    assert_eq!(
        skip(RawConnection {
            socket_path_enabled: true,
            ..tunnelled("agent")
        }),
        Some(SkipReason::UnixSocket)
    );
}
