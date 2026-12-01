//! `sshConfigs.xml` read from the project, then the config folders, and mapped to a tunnel.
use super::*;
use crate::SshAuth;
use crate::import::model::{SkipReason, WarningKind};

const CONFIGS: &str = r#"<application><component name="SshConfigs"><configs>
  <sshConfig authType="PASSWORD" host="gate.example" id="pw" port="2222" username="ops" useOpenSSHConfig="true" />
  <sshConfig authType="OPEN_SSH" host="gate.example" id="openssh" port="22" username="ops" />
  <sshConfig host="gate.example" id="key" keyPath="/home/u/.ssh/id_ed25519" username="ops" />
  <sshConfig authType="KEY_PAIR" host="gate.example" id="keypair" keyPath="/k" />
  <sshConfig host="gate.example" id="macro" keyPath="$USER_HOME$/.ssh/id_rsa" />
  <sshConfig authType="SOMETHING_NEW" host="gate.example" id="odd" />
  <sshConfig host="gate.example" id="proxied" connectionConfig="{&quot;proxyParams&quot;:{&quot;proxyHost&quot;:&quot;proxy.example&quot;,&quot;proxyPort&quot;:3128}}" />
  <sshConfig host="gate.example" id="alive" connectionConfig="{&quot;serverAliveInterval&quot;:30,&quot;proxyParams&quot;:{&quot;proxyHost&quot;:&quot;&quot;}}" />
  <sshConfig host="gate.example" id="garbled" connectionConfig="{not json" />
</configs></component></application>"#;

fn ssh_of(id: &str) -> Result<(SshDraft, Vec<WarningKind>), SkipReason> {
    let dir = tempfile::TempDir::new().unwrap();
    let idea = dir.path().join(".idea");
    std::fs::create_dir_all(&idea).unwrap();
    std::fs::write(idea.join("sshConfigs.xml"), CONFIGS).unwrap();
    tunnel(&read_ssh_configs(&idea, &[]).unwrap()[id])
}

fn configs_xml(host: &str, ids: &[&str]) -> String {
    let items: String = ids
        .iter()
        .map(|id| format!(r#"<sshConfig host="{host}" id="{id}" />"#))
        .collect();
    format!(
        r#"<application><component name="SshConfigs"><configs>{items}</configs></component></application>"#
    )
}

#[test]
fn auth_types_map_to_password_openssh_and_key() {
    let (pw, w) = ssh_of("pw").unwrap();
    assert_eq!(
        (
            pw.host.as_str(),
            pw.port,
            pw.user.as_deref(),
            pw.auth,
            pw.identity_file.as_deref(),
            pw.jump.as_ref()
        ),
        (
            "gate.example",
            Some(2222),
            Some("ops"),
            Some(SshAuth::Password),
            None,
            None
        )
    );
    assert!(w.is_empty(), "{w:?}");
    let (open, _) = ssh_of("openssh").unwrap();
    assert_eq!((open.auth, open.identity_file), (None, None));
    for id in ["key", "keypair"] {
        let (k, _) = ssh_of(id).unwrap();
        assert!(
            k.auth == Some(SshAuth::Key) && k.identity_file.is_some(),
            "{id}"
        );
    }
    let (m, w) = ssh_of("macro").unwrap();
    assert_eq!(
        (m.auth, m.identity_file, w),
        (
            Some(SshAuth::Key),
            None,
            vec![WarningKind::DroppedParameter("ssh.keyPath".into())]
        )
    );
    let (odd, w) = ssh_of("odd").unwrap();
    assert_eq!(
        (odd.auth, w),
        (
            None,
            vec![WarningKind::DroppedParameter("ssh.authType".into())]
        )
    );
}

#[test]
fn a_proxy_or_an_unreadable_connection_config_skips_and_other_keys_warn() {
    assert_eq!(ssh_of("proxied").err(), Some(SkipReason::Proxy));
    assert_eq!(ssh_of("garbled").err(), Some(SkipReason::Proxy));
    assert_eq!(
        ssh_of("alive").unwrap().1,
        [WarningKind::DroppedParameter(
            "ssh.serverAliveInterval".into()
        )]
    );
}

#[test]
fn the_project_file_wins_then_folders_in_order_and_missing_files_are_fine() {
    let dir = tempfile::TempDir::new().unwrap();
    let idea = dir.path().join(".idea");
    let (newer, older) = (
        dir.path().join("DataGrip2024.2"),
        dir.path().join("DataGrip2024.1"),
    );
    for (folder, host) in [
        (newer.join("options"), "newer.example"),
        (older.join("options"), "older.example"),
    ] {
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(
            folder.join("sshConfigs.xml"),
            configs_xml(host, &["shared", &format!("only-{host}")]),
        )
        .unwrap();
    }
    std::fs::create_dir_all(&idea).unwrap();
    let dirs = [newer, older];
    assert_eq!(
        read_ssh_configs(&idea, &dirs).unwrap()["shared"].host,
        "newer.example"
    );
    std::fs::write(
        idea.join("sshConfigs.xml"),
        configs_xml("project.example", &["shared"]),
    )
    .unwrap();
    let found = read_ssh_configs(&idea, &dirs).unwrap();
    assert_eq!(found["shared"].host, "project.example");
    assert!(found.contains_key("only-newer.example") && found.contains_key("only-older.example"));
    let empty = tempfile::TempDir::new().unwrap();
    assert!(
        read_ssh_configs(empty.path(), &[empty.path().join("nope")])
            .unwrap()
            .is_empty()
    );
}
