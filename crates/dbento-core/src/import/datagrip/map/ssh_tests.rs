//! A DataGrip source's `ssh-properties` resolved through `sshConfigs.xml` to an ssh table.
use super::*;
use crate::SshAuth;
use crate::import::datagrip::ssh::RawSshConfig;
use crate::import::datagrip::xml::{RawLocal, RawSource};
use crate::import::model::{SkipReason, SshGap};
use std::collections::HashMap;
use std::path::Path;

fn run(url: &str, driver: &str, local: RawLocal) -> Result<Mapped, SkipReason> {
    let configs = HashMap::from([
        (
            "gate".to_owned(),
            RawSshConfig {
                host: "gate.example".into(),
                port: Some("22".into()),
                username: Some("ops".into()),
                auth_type: Some("PASSWORD".into()),
                ..Default::default()
            },
        ),
        (
            "bad".to_owned(),
            RawSshConfig {
                host: "-oProxyCommand=x".into(),
                ..Default::default()
            },
        ),
    ]);
    let ctx = MapContext {
        root: Path::new("/proj"),
        home: Some(Path::new("/home/u")),
        default_user: None,
        ssh_configs: &configs,
    };
    let src = RawSource {
        uuid: "u".into(),
        name: "Src".into(),
        driver_ref: Some(driver.into()),
        url: Some(url.into()),
        ..Default::default()
    };
    map_source(&src, Some(&local), &ctx)
}

fn tunnel(id: Option<&str>) -> RawLocal {
    RawLocal {
        user_name: Some("app".into()),
        ssh_enabled: true,
        ssh_config_id: id.map(str::to_owned),
        ..Default::default()
    }
}

#[test]
fn an_ssh_config_id_becomes_the_ssh_table() {
    let m = run(
        "jdbc:postgresql://10.0.0.5/app",
        "postgresql",
        tunnel(Some("gate")),
    )
    .unwrap();
    let s = m.draft.ssh().unwrap();
    assert_eq!(
        (s.host(), s.port(), s.user(), s.auth(), s.jump()),
        (
            "gate.example",
            Some(22),
            Some("ops"),
            Some(SshAuth::Password),
            None
        )
    );
    let my = run("jdbc:mysql://10.0.0.5/app", "mysql.8", tunnel(Some("gate"))).unwrap();
    assert_eq!(my.draft.ssh().unwrap().host(), "gate.example");
}

#[test]
fn a_missing_dangling_or_inline_config_a_bad_host_and_sqlite_skip() {
    let gap = |g| Err::<(), _>(SkipReason::SshTunnel(g));
    let pg = |l| run("jdbc:postgresql://10.0.0.5/app", "postgresql", l).map(|_| ());
    assert_eq!(pg(tunnel(None)), gap(SshGap::ConfigMissing));
    assert_eq!(pg(tunnel(Some("gone"))), gap(SshGap::ConfigMissing));
    assert_eq!(
        pg(RawLocal {
            ssh_proxy_host: Some("localhost".into()),
            ..tunnel(None)
        }),
        gap(SshGap::ConfigMissing)
    );
    assert_eq!(pg(tunnel(Some("bad"))), gap(SshGap::BadHost));
    assert_eq!(
        run(
            "jdbc:sqlite:/nonexistent/a.db",
            "sqlite.xerial",
            tunnel(Some("gate"))
        )
        .map(|_| ()),
        gap(SshGap::Engine)
    );
    let off = RawLocal {
        ssh_enabled: false,
        ..tunnel(Some("gone"))
    };
    assert!(
        run("jdbc:postgresql://10.0.0.5/app", "postgresql", off)
            .unwrap()
            .draft
            .ssh()
            .is_none()
    );
}
