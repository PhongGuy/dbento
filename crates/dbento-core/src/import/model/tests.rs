//! Report codes of the Beekeeper reasons and warnings.
use super::*;

#[test]
fn the_beekeeper_reasons_and_warnings_have_codes_and_no_detail() {
    for (reason, code) in [
        (SkipReason::CloudWorkspace, "cloud_workspace"),
        (SkipReason::EmptyQuery, "empty_query"),
    ] {
        assert_eq!((reason.code(), reason.detail()), (code, None));
    }
    for (kind, code) in [
        (WarningKind::KeyMissing, "key_missing"),
        (WarningKind::SecretUnreadable, "secret_unreadable"),
    ] {
        assert_eq!((kind.code(), kind.detail()), (code, None));
    }
}

#[test]
fn an_unknown_colour_carries_its_raw_value() {
    let kind = WarningKind::ColorUnknown("x".into());
    assert_eq!((kind.code(), kind.detail()), ("color_unknown", Some("x")));
}

fn my_fields() -> MysqlDraft {
    MysqlDraft {
        host: "db.example".into(),
        port: Some(3306),
        database: None,
        user: "app".into(),
        secret: SecretSetting::Keychain,
        tls: Some(TlsMode::Verify),
        tls_ca: None,
        tls_cert: None,
        tls_key: None,
        ssh: None,
    }
}

#[test]
fn a_mysql_draft_reads_through_the_shared_accessors_and_drops_the_default_port() {
    let d = ConnectionDraft::mysql(my_fields(), true).unwrap();
    assert_eq!(d.engine(), Engine::Mysql);
    assert_eq!(
        (d.host(), d.port(), d.database(), d.user()),
        (Some("db.example"), None, None, Some("app"))
    );
    assert_eq!(
        (d.secret(), d.tls(), d.path(), d.read_only()),
        (
            Some(SecretSetting::Keychain),
            Some(TlsMode::Verify),
            None,
            true
        )
    );
    assert!(d.settings().is_empty());
    let other = MysqlDraft {
        port: Some(3307),
        database: Some("shop".into()),
        ..my_fields()
    };
    let other = ConnectionDraft::mysql(other, false).unwrap();
    assert_eq!((other.port(), other.database()), (Some(3307), Some("shop")));
}

#[test]
fn a_unix_socket_skip_has_its_code_and_no_detail() {
    let r = SkipReason::UnixSocket;
    assert_eq!((r.code(), r.detail()), ("unix_socket", None));
}

#[test]
fn an_ssh_tunnel_skip_keeps_its_code_and_names_the_gap() {
    for (gap, detail) in [
        (SshGap::RemoteForward, "remote_forward"),
        (SshGap::NetworkProfile, "network_profile"),
        (SshGap::ConfigMissing, "config_missing"),
        (SshGap::TooManyJumps, "too_many_jumps"),
        (SshGap::BadHost, "bad_host"),
        (SshGap::Engine, "engine"),
    ] {
        let r = SkipReason::SshTunnel(gap);
        assert_eq!((r.code(), r.detail()), ("ssh_tunnel", Some(detail)));
    }
}

#[test]
fn a_bypassed_host_key_check_warns_without_detail() {
    let k = WarningKind::SshHostKeyVerified;
    assert_eq!((k.code(), k.detail()), ("ssh_host_key_verified", None));
}

use crate::{JumpSpec, SshAuth};

fn pg_fields() -> PgDraft {
    PgDraft {
        host: "db.example".into(),
        port: None,
        database: "orders".into(),
        user: "app".into(),
        secret: SecretSetting::Keychain,
        tls: Some(TlsMode::Verify),
        tls_ca: None,
        tls_cert: None,
        tls_key: None,
        settings: BTreeMap::new(),
        ssh: None,
    }
}

fn tunnel(host: &str) -> SshDraft {
    SshDraft {
        host: host.into(),
        port: Some(2222),
        user: Some("ops".into()),
        auth: Some(SshAuth::Key),
        identity_file: Some("~/.ssh/id_ed25519".into()),
        jump: Some(vec![JumpSpec::parse("hop@bastion.example:22").unwrap()]),
    }
}

#[test]
fn a_tunnel_reads_back_through_the_public_view() {
    let (d, warnings) = ConnectionDraft::mysql(my_fields(), false)
        .unwrap()
        .with_ssh(tunnel("jump.example"))
        .unwrap();
    assert!(warnings.is_empty(), "{warnings:?}");
    let ssh = d.ssh().unwrap();
    assert_eq!(
        (
            ssh.host(),
            ssh.port(),
            ssh.user(),
            ssh.auth(),
            ssh.identity_file()
        ),
        (
            "jump.example",
            Some(2222),
            Some("ops"),
            Some(SshAuth::Key),
            Some("~/.ssh/id_ed25519")
        )
    );
    let hops: Vec<String> = ssh
        .jump()
        .unwrap()
        .iter()
        .map(ToString::to_string)
        .collect();
    assert_eq!(hops, ["hop@bastion.example:22"]);
    assert!(
        ConnectionDraft::mysql(my_fields(), false)
            .unwrap()
            .ssh()
            .is_none()
    );
    assert!(
        ConnectionDraft::postgres(pg_fields(), false)
            .unwrap()
            .with_ssh(tunnel("fe80::1"))
            .is_ok()
    );
}

#[test]
fn sqlite_and_a_postgres_socket_cannot_take_a_tunnel() {
    let lite = ConnectionDraft::sqlite("a.db".into(), false).with_ssh(tunnel("jump.example"));
    assert_eq!(lite.err(), Some(SkipReason::SshTunnel(SshGap::Engine)));
    let socket = PgDraft {
        host: "/var/run/postgresql".into(),
        ..pg_fields()
    };
    let socket = ConnectionDraft::postgres(socket, false)
        .unwrap()
        .with_ssh(tunnel("jump.example"));
    assert_eq!(socket.err(), Some(SkipReason::UnixSocket));
}

#[test]
fn a_bad_host_or_user_or_too_many_hops_skips_and_a_stray_identity_file_is_dropped() {
    let pg = || ConnectionDraft::postgres(pg_fields(), false).unwrap();
    let bad = Some(SkipReason::SshTunnel(SshGap::BadHost));
    for host in [
        "-oProxyCommand=x",
        "jump example",
        "",
        "jump.example;rm",
        "a@b",
    ] {
        assert_eq!(
            pg().with_ssh(SshDraft {
                host: host.into(),
                ..tunnel("x")
            })
            .err(),
            bad,
            "{host:?}"
        );
    }
    for user in ["-x", "a b", "a\nb"] {
        assert_eq!(
            pg().with_ssh(SshDraft {
                user: Some(user.into()),
                ..tunnel("jump.example")
            })
            .err(),
            bad,
            "{user:?}"
        );
    }
    let hops = (0..=crate::MAX_JUMPS)
        .map(|i| JumpSpec::parse(&format!("h{i}.example")).unwrap())
        .collect();
    let long = SshDraft {
        jump: Some(hops),
        ..tunnel("jump.example")
    };
    assert_eq!(
        pg().with_ssh(long).err(),
        Some(SkipReason::SshTunnel(SshGap::TooManyJumps))
    );
    let (d, w) = pg()
        .with_ssh(SshDraft {
            auth: Some(SshAuth::Password),
            ..tunnel("jump.example")
        })
        .unwrap();
    assert_eq!(d.ssh().unwrap().identity_file(), None);
    assert_eq!(
        w,
        [WarningKind::DroppedParameter("ssh.identity_file".into())]
    );
}
