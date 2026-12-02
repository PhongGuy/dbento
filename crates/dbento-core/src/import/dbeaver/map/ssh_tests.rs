//! The DBeaver `ssh_tunnel` handler to an ssh table, hops, warnings and gaps.
use super::*;
use crate::import::dbeaver::project::{RawConfig, RawConnection, RawHandler};
use crate::import::model::{SkipReason, SshGap, WarningKind};
use crate::{Secret, SshAuth};
use std::collections::BTreeMap;
use std::path::Path;

static NO_TYPES: BTreeMap<String, String> = BTreeMap::new();

fn ctx() -> MapContext<'static> {
    MapContext {
        root: Path::new("/proj"),
        default_user: None,
        connection_types: &NO_TYPES,
    }
}

fn ssh_handler(props: &[(&str, &str)]) -> RawHandler {
    RawHandler {
        enabled: true,
        properties: props
            .iter()
            .map(|(k, v)| ((*k).into(), (*v).into()))
            .collect(),
        ..Default::default()
    }
}

fn tunnelled(props: &[(&str, &str)]) -> RawConnection {
    let mut config = RawConfig {
        host: Some("10.0.0.5".into()),
        database: Some("app".into()),
        ..Default::default()
    };
    config
        .handlers
        .insert("ssh_tunnel".into(), ssh_handler(props));
    RawConnection {
        id: "c-1".into(),
        provider: "postgresql".into(),
        driver: "postgres-jdbc".into(),
        name: "Tunnelled".into(),
        user: Some("app".into()),
        config,
        ..Default::default()
    }
}

fn mapped(c: &RawConnection) -> Mapped {
    map_connection(c, &ctx()).unwrap_or_else(|r| panic!("{r:?}"))
}
fn gap(c: &RawConnection) -> SkipReason {
    map_connection(c, &ctx()).expect_err("skipped")
}
fn jumps(m: &Mapped) -> Vec<String> {
    m.draft
        .ssh()
        .unwrap()
        .jump()
        .unwrap_or_default()
        .iter()
        .map(ToString::to_string)
        .collect()
}

#[test]
fn a_password_tunnel_maps_host_port_user_and_keeps_the_password_as_an_ssh_secret() {
    let mut c = tunnelled(&[
        ("host", "jump.example"),
        ("port", "2222"),
        ("authType", "PASSWORD"),
    ]);
    c.ssh_user = Some("ops".into());
    c.ssh_password = Some(Secret::new("fake-ssh-pw"));
    let m = mapped(&c);
    let ssh = m.draft.ssh().unwrap();
    assert_eq!(
        (
            ssh.host(),
            ssh.port(),
            ssh.user(),
            ssh.auth(),
            ssh.identity_file(),
            ssh.jump()
        ),
        (
            "jump.example",
            Some(2222),
            Some("ops"),
            Some(SshAuth::Password),
            None,
            None
        )
    );
    let s = m.ssh_secrets.as_ref().unwrap();
    assert_eq!(
        (
            s.password().map(Secret::expose),
            s.key_passphrase().is_none()
        ),
        (Some("fake-ssh-pw"), true)
    );
}

#[test]
fn a_missing_auth_type_is_password_port_zero_is_unset_and_an_old_handler_login_is_read() {
    let mut c = tunnelled(&[("host", "jump.example"), ("port", "0")]);
    let h = c.config.handlers.get_mut("ssh_tunnel").unwrap();
    h.user = Some("legacy".into());
    h.password = Some(Secret::new("fake-ssh-old"));
    let m = mapped(&c);
    let ssh = m.draft.ssh().unwrap();
    assert_eq!(
        (ssh.port(), ssh.user(), ssh.auth()),
        (None, Some("legacy"), Some(SshAuth::Password))
    );
    assert_eq!(
        m.ssh_secrets
            .as_ref()
            .unwrap()
            .password()
            .map(Secret::expose),
        Some("fake-ssh-old")
    );
}

#[test]
fn key_and_agent_tunnels_map_and_drop_what_only_changes_sign_in() {
    let mut k = tunnelled(&[
        ("host", "jump.example"),
        ("authType", "PUBLIC_KEY"),
        ("keyPath", "/home/u/.ssh/id_ed25519"),
    ]);
    k.ssh_password = Some(Secret::new("fake-ssh-pass"));
    let m = mapped(&k);
    let ssh = m.draft.ssh().unwrap();
    assert_eq!(
        (ssh.auth(), ssh.identity_file()),
        (Some(SshAuth::Key), Some("/home/u/.ssh/id_ed25519"))
    );
    let s = m.ssh_secrets.as_ref().unwrap();
    assert_eq!(
        (
            s.password().is_none(),
            s.key_passphrase().map(Secret::expose)
        ),
        (true, Some("fake-ssh-pass"))
    );
    let inline = mapped(&tunnelled(&[
        ("host", "jump.example"),
        ("authType", "PUBLIC_KEY"),
    ]));
    let ssh = inline.draft.ssh().unwrap();
    assert_eq!(
        (ssh.auth(), ssh.identity_file()),
        (Some(SshAuth::Key), None)
    );
    assert!(
        inline
            .warnings
            .contains(&WarningKind::DroppedParameter("ssh.keyValue".into())),
        "{:?}",
        inline.warnings
    );
    let agent = mapped(&tunnelled(&[
        ("host", "jump.example"),
        ("authType", "AGENT"),
        ("agentAuthSockPath", "/tmp/a.sock"),
        ("aliveInterval", "30"),
        ("bypassHostVerification", "true"),
    ]));
    assert_eq!(agent.draft.ssh().unwrap().auth(), Some(SshAuth::Agent));
    for w in [
        WarningKind::DroppedParameter("ssh.agentAuthSockPath".into()),
        WarningKind::DroppedParameter("ssh.aliveInterval".into()),
        WarningKind::SshHostKeyVerified,
    ] {
        assert!(agent.warnings.contains(&w), "{w:?} in {:?}", agent.warnings);
    }
}

#[test]
fn jump_servers_load_outermost_first_up_to_count_and_stop_at_the_first_disabled() {
    let mut c = tunnelled(&[
        ("host", "jump.example"),
        ("jumpServer.count", "2"),
        ("jumpServer0.enabled", "true"),
        ("jumpServer0.host", "outer.example"),
        ("jumpServer0.port", "2200"),
        ("jumpServer0.name", "edge"),
        ("jumpServer0.authType", "PASSWORD"),
        ("jumpServer1.enabled", "true"),
        ("jumpServer1.host", "inner.example"),
        ("jumpServer1.authType", "PUBLIC_KEY"),
        ("jumpServer1.keyPath", "/k"),
        ("jumpServer2.enabled", "true"),
        ("jumpServer2.host", "stale.example"),
    ]);
    c.jump_passwords.insert(0, Secret::new("fake-ssh-hop-pw"));
    c.jump_passwords.insert(1, Secret::new("fake-ssh-hop-pass"));
    let m = mapped(&c);
    assert_eq!(jumps(&m), ["edge@outer.example:2200", "inner.example"]);
    assert!(
        m.warnings.contains(&WarningKind::DroppedParameter(
            "ssh.jumpServer1.keyPath".into()
        )),
        "{:?}",
        m.warnings
    );
    let hops: Vec<(String, Option<&str>, Option<&str>, bool)> = m
        .ssh_secrets
        .as_ref()
        .unwrap()
        .jumps()
        .iter()
        .map(|(h, j)| {
            (
                h.to_string(),
                j.password().map(Secret::expose),
                j.key_passphrase().map(Secret::expose),
                j.uses_password(),
            )
        })
        .collect();
    assert_eq!(
        hops,
        [
            (
                "edge@outer.example:2200".to_owned(),
                Some("fake-ssh-hop-pw"),
                None,
                true
            ),
            (
                "inner.example".to_owned(),
                None,
                Some("fake-ssh-hop-pass"),
                false
            )
        ]
    );
    let no_count = tunnelled(&[
        ("host", "jump.example"),
        ("jumpServer0.enabled", "true"),
        ("jumpServer0.host", "a.example"),
        ("jumpServer1.enabled", "false"),
        ("jumpServer1.host", "b.example"),
        ("jumpServer2.enabled", "true"),
        ("jumpServer2.host", "c.example"),
    ]);
    assert_eq!(jumps(&mapped(&no_count)), ["a.example"]);
    assert_eq!(
        mapped(&tunnelled(&[("host", "jump.example")]))
            .draft
            .ssh()
            .unwrap()
            .jump(),
        None
    );
}

#[test]
fn forwards_proxies_unknown_profiles_bad_hosts_and_long_routes_skip_with_their_gap() {
    for (k, v) in [("remoteHost", "10.9.9.9"), ("remotePort", "6543")] {
        assert_eq!(
            gap(&tunnelled(&[("host", "jump.example"), (k, v)])),
            SkipReason::SshTunnel(SshGap::RemoteForward),
            "{k}"
        );
    }
    let mut proxied = tunnelled(&[("host", "jump.example")]);
    proxied
        .config
        .handlers
        .insert("socks_proxy".into(), ssh_handler(&[]));
    assert_eq!(gap(&proxied), SkipReason::Proxy);
    let mut profiled = tunnelled(&[]);
    profiled.config.config_profile = Some("corp".into());
    assert_eq!(
        gap(&profiled),
        SkipReason::SshTunnel(SshGap::NetworkProfile)
    );
    profiled.config.profile_ssh = Some(ssh_handler(&[
        ("host", "corp-gate.example"),
        ("authType", "AGENT"),
    ]));
    assert_eq!(
        mapped(&profiled).draft.ssh().unwrap().host(),
        "corp-gate.example"
    );
    let bad: [&[(&str, &str)]; 5] = [
        &[("host", "-oProxyCommand=x")],
        &[("host", "jump example")],
        &[("host", "")],
        &[],
        &[("host", "jump.example"), ("port", "70000")],
    ];
    for props in bad {
        assert_eq!(
            gap(&tunnelled(props)),
            SkipReason::SshTunnel(SshGap::BadHost),
            "{props:?}"
        );
    }
    let mut long = vec![
        ("host".to_owned(), "jump.example".to_owned()),
        ("jumpServer.count".to_owned(), "9".to_owned()),
    ];
    for i in 0..9 {
        long.push((format!("jumpServer{i}.enabled"), "true".into()));
        long.push((format!("jumpServer{i}.host"), format!("h{i}.example")));
    }
    let pairs: Vec<(&str, &str)> = long.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
    assert_eq!(
        gap(&tunnelled(&pairs)),
        SkipReason::SshTunnel(SshGap::TooManyJumps)
    );
}

#[test]
fn a_mysql_tunnel_imports_and_a_sqlite_one_skips_as_engine() {
    let mut my = tunnelled(&[("host", "jump.example")]);
    (my.provider, my.driver) = ("mysql".into(), "mysql8".into());
    assert_eq!(mapped(&my).draft.ssh().unwrap().host(), "jump.example");
    let mut lite = tunnelled(&[("host", "jump.example")]);
    (lite.provider, lite.driver) = ("sqlite".into(), "sqlite_jdbc".into());
    lite.config.database = Some("data/app.db".into());
    assert_eq!(gap(&lite), SkipReason::SshTunnel(SshGap::Engine));
}

#[test]
fn an_unknown_auth_type_is_password_as_dbeaver_reads_it_for_the_host_and_each_hop() {
    let mut c = tunnelled(&[
        ("host", "jump.example"),
        ("authType", "KERBEROS"),
        ("jumpServer0.enabled", "true"),
        ("jumpServer0.host", "outer.example"),
        ("jumpServer0.authType", "KERBEROS"),
    ]);
    c.ssh_password = Some(Secret::new("fake-ssh-pw"));
    c.jump_passwords.insert(0, Secret::new("fake-ssh-hop-pw"));
    let m = mapped(&c);
    assert_eq!(m.draft.ssh().unwrap().auth(), Some(SshAuth::Password));
    let s = m.ssh_secrets.as_ref().unwrap();
    assert_eq!(s.password().map(Secret::expose), Some("fake-ssh-pw"));
    let (_, hop) = &s.jumps()[0];
    assert_eq!(
        (hop.password().map(Secret::expose), hop.uses_password()),
        (Some("fake-ssh-hop-pw"), true)
    );
}

#[test]
fn a_disabled_profile_tunnel_skips_as_network_profile() {
    let mut profiled = tunnelled(&[]);
    profiled.config.config_profile = Some("corp".into());
    let mut off = ssh_handler(&[("host", "corp-gate.example")]);
    off.enabled = false;
    profiled.config.profile_ssh = Some(off);
    assert_eq!(
        gap(&profiled),
        SkipReason::SshTunnel(SshGap::NetworkProfile)
    );
}

#[test]
fn an_enabled_profile_tunnel_applies_without_a_handler_of_the_connections_own() {
    let mut c = tunnelled(&[]);
    c.config.handlers.clear();
    c.config.config_profile = Some("corp".into());
    c.config.profile_ssh = Some(ssh_handler(&[("host", "corp-gate.example")]));
    assert_eq!(mapped(&c).draft.ssh().unwrap().host(), "corp-gate.example");
}
