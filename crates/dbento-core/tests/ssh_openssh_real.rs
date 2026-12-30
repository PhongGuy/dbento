//! `ssh -G` through the system OpenSSH client on a temporary `-F` config: Match exec, `%`
//! tokens, a refused key, and how its failures read once connecting.
use dbento_core::{
    ConnectError, ConnectionConfig, IdentityAgent, SshEnv, SshHome, SshResolveError, SshSecrets,
    StatePaths, Workspace, probe_host_key, resolve_ssh,
};
use std::path::{Path, PathBuf};

/// The system `ssh` from absolute PATH entries; when absent, CI fails and elsewhere a notice prints.
pub(crate) fn system_ssh() -> Option<PathBuf> {
    let name = if cfg!(windows) { "ssh.exe" } else { "ssh" };
    let found = std::env::var_os("PATH").and_then(|path| {
        std::env::split_paths(&path)
            .filter(|d| d.is_absolute())
            .map(|d| d.join(name))
            .find(|p| p.is_file())
    });
    if found.is_none() {
        assert!(
            std::env::var_os("CI").is_none(),
            "CI must have an OpenSSH client on PATH"
        );
        eprintln!("notice: no ssh on PATH, skipping the real ssh -G test");
    }
    found
}

fn ws(ssh: &str) -> Workspace {
    let text = format!(
        "dbento = 1\n[connections.c]\nengine = \"postgres\"\nhost = \"db\"\ndatabase = \"d\"\nuser = \"u\"\n[connections.c.ssh]\n{ssh}"
    );
    Workspace::from_text(PathBuf::from("/w"), Path::new("/w/dbento.toml"), &text).unwrap()
}

fn conn(ssh: &str) -> ConnectionConfig {
    ws(ssh).declared("c").unwrap().clone()
}

/// A tempdir home whose `cfg` holds `config`, read by the system ssh; `None` without ssh.
fn fixture(config: &str) -> Option<(tempfile::TempDir, SshHome, PathBuf)> {
    let ssh = system_ssh()?;
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join(".ssh")).unwrap();
    std::fs::write(dir.path().join("cfg"), config).unwrap();
    let home =
        SshHome::new(dir.path(), "tester").with_openssh(ssh.clone(), Some(dir.path().join("cfg")));
    Some((dir, home, ssh))
}

/// ssh's own `identityfile` lines for `alias`, so a failure records the form this platform prints.
fn raw_identityfile(ssh: &Path, cfg: &Path, alias: &str) -> String {
    let out = std::process::Command::new(ssh)
        .arg("-G")
        .arg("-F")
        .arg(cfg)
        .args(["--", alias])
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter(|l| l.starts_with("identityfile "))
        .collect::<Vec<_>>()
        .join(" | ")
}

#[test]
fn match_exec_and_percent_tokens_resolve_through_the_real_ssh() {
    let exec = if cfg!(windows) { "" } else { " exec true" };
    let config = format!(
        "Match host jump{exec}\n  HostName 127.0.0.1\n  Port 2201\n  User matched\nHost tok\n  HostName %h.example.test\n  User ops\n  IdentityFile ~/.ssh/%r_key\n"
    );
    let Some((dir, home, ssh)) = fixture(&config) else {
        return;
    };
    let jump = resolve_ssh(&conn("host = \"jump\"\n"), Path::new("/w"), &home)
        .unwrap_or_else(|e| panic!("ssh -G with -F and -F none must work here: {e}"));
    assert_eq!(
        jump.login(),
        "matched@127.0.0.1:2201",
        "the Match block applies"
    );
    let flagged = resolve_ssh(
        &conn("host = \"jump\"\nuser = \"me\"\nport = 2222\n"),
        Path::new("/w"),
        &home,
    )
    .unwrap();
    assert_eq!(
        flagged.login(),
        "me@127.0.0.1:2222",
        "dbento.toml user and port win"
    );
    let tok = resolve_ssh(&conn("host = \"tok\"\n"), Path::new("/w"), &home).unwrap();
    assert_eq!(tok.host_name, "tok.example.test", "%h in HostName expands");
    assert_eq!(
        tok.identity_files,
        vec![dir.path().join(".ssh/ops_key")],
        "~ and %r expand against the SSH home; ssh printed: {}",
        raw_identityfile(&ssh, &dir.path().join("cfg"), "tok")
    );
}

#[test]
fn host_key_alias_is_refused_by_the_real_ssh_path() {
    let Some((dir, home, _)) = fixture("Host hka\n  HostKeyAlias other\n") else {
        return;
    };
    let e = resolve_ssh(&conn("host = \"hka\"\n"), Path::new("/w"), &home).unwrap_err();
    assert!(
        matches!(&e, SshResolveError::Unsupported { construct, file, .. } if *construct == "HostKeyAlias" && *file == dir.path().join("cfg")),
        "{e:?}"
    );
}

#[tokio::test]
async fn ssh_g_failures_read_as_ssh_connect_errors() {
    let Some(ssh) = system_ssh() else { return };
    let dir = tempfile::tempdir().unwrap();
    let home = SshHome::new(dir.path(), "tester")
        .with_openssh(ssh, Some(dir.path().join("missing-config")));
    let env = SshEnv::new(home, StatePaths::in_dir(dir.path()).ssh_known_hosts);
    for (alias, why) in [
        ("jump", "ssh exits 255 on a missing -F file"),
        ("ops@b", "a bad alias"),
    ] {
        let w = ws(&format!("host = \"{alias}\"\n"));
        match probe_host_key(&w, w.declared("c").unwrap(), &env, &SshSecrets::default()).await {
            Err(ConnectError::SshConnect {
                address, message, ..
            }) => {
                assert_eq!(address, alias, "{why}: the ssh host is the address");
                assert!(message.contains(alias), "{why}: {message}");
            }
            other => panic!("{why}: {other:?}"),
        }
    }
}

#[test]
fn proxyjump_resolves_through_the_real_ssh() {
    let config = "Host db\n  HostName 10.9.9.9\n  User app\n  ProxyJump ops@inner:2222\nHost inner\n  HostName 10.9.9.8\n  ProxyJump bastion\nHost bastion\n  HostName 10.9.9.7\n  Port 2200\n";
    let Some((_dir, home, _)) = fixture(config) else {
        return;
    };
    let r = resolve_ssh(&conn("host = \"db\"\n"), Path::new("/w"), &home).unwrap();
    // ssh prints the OS user for a hop without User, so only the entry's user is asserted.
    let ends: Vec<(&str, u16)> = r
        .jumps
        .iter()
        .map(|h| (h.host_name.as_str(), h.port))
        .collect();
    assert_eq!(
        ends,
        [("10.9.9.7", 2200), ("10.9.9.8", 2222)],
        "bastion then inner"
    );
    assert_eq!(r.jumps[1].user, "ops", "the entry's user");
}

#[test]
fn proxyjump_none_overrides_a_match_block_on_a_later_hop() {
    let exec = if cfg!(windows) { "" } else { " exec true" };
    let config = format!(
        "Match host second{exec}\n  ProxyJump nested\nHost db\n  ProxyJump first,second\nHost second\n  HostName 10.9.9.2\n"
    );
    let Some((_dir, home, _)) = fixture(&config) else {
        return;
    };
    let r = resolve_ssh(&conn("host = \"db\"\n"), Path::new("/w"), &home).unwrap();
    let names: Vec<&str> = r.jumps.iter().map(|h| h.host_name.as_str()).collect();
    assert_eq!(
        names,
        ["first", "10.9.9.2"],
        "second's Match-set ProxyJump is ignored, as under ssh -J"
    );
}

#[cfg(unix)]
#[test]
fn a_proxycommand_resolves_through_the_real_ssh_expanded() {
    let config =
        "Host pxy\n  HostName 10.9.9.9\n  User app\n  Port 2222\n  ProxyCommand nc %h %p %r %n\n";
    let Some((_dir, home, _)) = fixture(config) else {
        return;
    };
    let r = resolve_ssh(&conn("host = \"pxy\"\n"), Path::new("/w"), &home).unwrap();
    assert_eq!(r.proxy_command.as_deref(), Some("nc 10.9.9.9 2222 app pxy"));
}

#[cfg(unix)]
#[test]
fn a_proxycommand_on_a_later_hop_refuses_through_the_real_ssh() {
    let config = "Host db\n  HostName 10.9.9.9\n  ProxyJump b1,b2\nHost b1\n  HostName 10.9.9.7\nHost b2\n  HostName 10.9.9.8\n  ProxyCommand nc %h %p\n";
    let Some((_dir, home, _)) = fixture(config) else {
        return;
    };
    let e = resolve_ssh(&conn("host = \"db\"\n"), Path::new("/w"), &home).unwrap_err();
    assert!(
        matches!(&e, SshResolveError::Unsupported { alias, construct, .. } if alias == "b2" && *construct == "ProxyCommand behind a jump host"),
        "{e:?}"
    );
}

#[cfg(windows)]
#[test]
fn a_proxycommand_is_refused_on_windows() {
    let Some((_dir, home, _)) = fixture("Host pxy\n  ProxyCommand nc %h %p\n") else {
        return;
    };
    let e = resolve_ssh(&conn("host = \"pxy\"\n"), Path::new("/w"), &home).unwrap_err();
    assert!(
        matches!(&e, SshResolveError::Unsupported { construct, .. } if *construct == "ProxyCommand"),
        "{e:?}"
    );
}

#[cfg(windows)]
#[test]
fn a_proxycommand_with_a_percent_token_is_refused_as_proxycommand_on_windows() {
    let config = "Host pxy\n  IdentityFile ~/.ssh/k%C\n  ProxyCommand nc %h %x\n";
    let Some((_dir, home, _)) = fixture(config) else {
        return;
    };
    let e = resolve_ssh(&conn("host = \"pxy\"\n"), Path::new("/w"), &home).unwrap_err();
    assert!(
        matches!(&e, SshResolveError::Unsupported { construct, .. } if *construct == "ProxyCommand"),
        "{e:?}"
    );
}

/// ssh's own lines for `keys` on `alias`, so a failure records the form this platform prints.
fn raw_lines(ssh: &Path, cfg: &Path, alias: &str, keys: &[&str]) -> String {
    let out = std::process::Command::new(ssh)
        .arg("-G")
        .arg("-F")
        .arg(cfg)
        .args(["--", alias])
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter(|l| keys.iter().any(|k| l.starts_with(&format!("{k} "))))
        .collect::<Vec<_>>()
        .join(" | ")
}

#[test]
fn identity_keys_resolve_through_the_real_ssh() {
    let config = "Host a\n  IdentityAgent none\n  IdentitiesOnly yes\n  CertificateFile ~/.ssh/c-%h-cert.pub\n  CertificateFile two-cert.pub\nHost b\n  IdentityAgent $DBENTO_TEST_SOCK\nHost c\n  IdentityAgent /tmp/dbento-agent-%h.sock\nHost d\n  HostName 10.9.9.9\n";
    let Some((dir, home, ssh)) = fixture(config) else {
        return;
    };
    let cfg = dir.path().join("cfg");
    let keys = ["identityagent", "identitiesonly", "certificatefile"];
    let get = |alias: &str| {
        let seen = raw_lines(&ssh, &cfg, alias, &keys);
        let r = resolve_ssh(
            &conn(&format!("host = \"{alias}\"\n")),
            Path::new("/w"),
            &home,
        )
        .unwrap_or_else(|e| panic!("{alias}: {e}; ssh printed: {seen}"));
        (r, seen)
    };
    let (a, seen) = get("a");
    assert_eq!(
        (&a.identity_agent, a.identities_only),
        (&IdentityAgent::Off, true),
        "ssh printed: {seen}"
    );
    assert_eq!(
        a.certificate_files,
        vec![
            dir.path().join(".ssh/c-a-cert.pub"),
            dir.path().join("two-cert.pub")
        ],
        "ssh printed: {seen}"
    );
    let (b, seen) = get("b");
    assert_eq!(
        b.identity_agent,
        IdentityAgent::Var("DBENTO_TEST_SOCK".to_owned()),
        "ssh printed: {seen}"
    );
    let (c, seen) = get("c");
    assert_eq!(
        c.identity_agent,
        IdentityAgent::Socket(PathBuf::from("/tmp/dbento-agent-c.sock")),
        "ssh printed: {seen}"
    );
    let (d, seen) = get("d");
    assert_eq!(
        (d.identity_agent, d.identities_only, d.certificate_files),
        (IdentityAgent::Default, false, Vec::new()),
        "ssh printed: {seen}"
    );
}
