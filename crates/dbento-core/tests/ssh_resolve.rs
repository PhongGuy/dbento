//! `~/.ssh/config` resolution of a connection's `ssh` table, against a temporary home.
use dbento_core::{
    ConnectionConfig, IdentityAgent, ResolvedSsh, SshAuth, SshHome, SshResolveError, Workspace,
    resolve_ssh, ssh_warnings,
};
use std::path::{Path, PathBuf};
use std::time::Duration;

fn ws(ssh: &str) -> Workspace {
    let text = format!(
        "dbento = 1\n[connections.c]\nengine = \"postgres\"\nhost = \"db\"\ndatabase = \"d\"\nuser = \"u\"\n{ssh}"
    );
    Workspace::from_text(PathBuf::from("/w"), Path::new("/w/dbento.toml"), &text).unwrap()
}

fn conn(ssh: &str) -> ConnectionConfig {
    ws(ssh).declared("c").unwrap().clone()
}

/// A home holding `config` as `.ssh/config` (none when empty), extra `(path under .ssh, text)`
/// files, and the named empty key files.
fn home(config: &str, files: &[(&str, &str)], keys: &[&str]) -> (tempfile::TempDir, SshHome) {
    let dir = tempfile::tempdir().unwrap();
    let ssh = dir.path().join(".ssh");
    std::fs::create_dir_all(ssh.join("conf.d")).unwrap();
    if !config.is_empty() {
        std::fs::write(ssh.join("config"), config).unwrap();
    }
    for (rel, text) in files {
        std::fs::write(ssh.join(rel), text).unwrap();
    }
    for k in keys {
        std::fs::write(ssh.join(k), "").unwrap();
    }
    let home = SshHome::new(dir.path(), "tester");
    (dir, home)
}

fn resolve(
    ssh: &str,
    config: &str,
    keys: &[&str],
) -> (tempfile::TempDir, Result<ResolvedSsh, SshResolveError>) {
    let (dir, home) = home(config, &[], keys);
    let resolved = resolve_ssh(&conn(ssh), Path::new("/w"), &home);
    (dir, resolved)
}

fn refused_for(r: Result<ResolvedSsh, SshResolveError>, construct: &str) {
    let e = r.unwrap_err();
    assert!(
        matches!(&e, SshResolveError::Unsupported { construct: c, .. } if *c == construct),
        "{construct}: {e:?}"
    );
    let text = e.to_string();
    assert!(text.contains("is not supported yet"), "{text}");
    assert!(text.contains("dbento.toml"), "{text}");
    assert!(text.contains("`jump`"), "the alias is named: {text}");
    assert!(
        !text.contains("system ssh_config"),
        "the parser never reads the system config: {text}"
    );
}

const JUMP: &str = "[connections.c.ssh]\nhost = \"jump\"\n";

#[test]
fn without_openssh_a_host_block_still_maps_it() {
    let written = "[connections.c.ssh]\nhost = \"ops:hunter2@b\"\n";
    let config = "Host ops:hunter2@b\n  HostName 10.0.0.5\n";
    let (_d, r) = resolve(written, config, &[]);
    assert_eq!(r.unwrap().login(), "tester@10.0.0.5:22");
}

#[test]
fn an_identity_file_with_a_login_is_masked_in_its_warning() {
    let (_d, home) = home("", &[], &[]);
    let w = ws("[connections.c.ssh]\nhost = \"b\"\nidentity_file = \"//ops:hunter2@h/key\"\n");
    let warnings = ssh_warnings(&w, &home);
    assert_eq!(warnings.len(), 1);
    assert!(
        warnings[0].starts_with("connection `c`: ssh identity_file `(withheld)` is an absolute"),
        "{warnings:?}"
    );
}

#[test]
fn without_a_config_file_the_defaults_apply() {
    let (_d, r) = resolve(JUMP, "", &[]);
    let r = r.unwrap();
    assert_eq!(
        (r.alias.as_str(), r.host_name.as_str()),
        ("jump", "jump"),
        "the alias is the host name"
    );
    assert_eq!(
        (r.port, r.user.as_str()),
        (22, "tester"),
        "default port and OS user"
    );
    assert!(r.identity_files.is_empty(), "{:?}", r.identity_files);
    assert_eq!(r.auth, None, "no auth written");
    assert!(r.keepalive, "keepalive defaults on");
    assert_eq!(
        r.connect_timeout,
        Duration::from_secs(15),
        "default connect timeout"
    );
    assert_eq!(r.login(), "tester@jump:22", "login");
}

#[test]
fn an_alias_takes_its_config_block() {
    let config = "Host jump\n  HostName 10.0.0.5\n  Port 2200\n  User ops\n  IdentityFile ~/.ssh/jump_key\n  ConnectTimeout 7\n\nHost other\n  Port 1\n";
    let (d, r) = resolve(JUMP, config, &[]);
    let r = r.unwrap();
    assert_eq!(r.login(), "ops@10.0.0.5:2200", "login from the block");
    assert_eq!(
        r.identity_files,
        vec![d.path().join(".ssh/jump_key")],
        "identity file from the block"
    );
    assert_eq!(
        r.connect_timeout,
        Duration::from_secs(7),
        "ConnectTimeout from the block"
    );
}

#[test]
fn an_included_file_resolves_like_the_main_one() {
    let (_d, home) = home(
        "Include conf.d/*\n",
        &[(
            "conf.d/jump",
            "Host jump\n  HostName 10.0.0.9\n  User inc\n",
        )],
        &[],
    );
    let r = resolve_ssh(&conn(JUMP), Path::new("/w"), &home).unwrap();
    assert_eq!(r.login(), "inc@10.0.0.9:22", "login from the included file");
}

#[test]
fn dbento_toml_fields_win_over_the_config() {
    let config =
        "Host jump\n  HostName 10.0.0.5\n  Port 2200\n  User ops\n  IdentityFile ~/.ssh/jump_key\n";
    let ssh = "[connections.c.ssh]\nhost = \"jump\"\nport = 2222\nuser = \"me\"\nauth = \"key\"\nidentity_file = \"keys/id\"\nkeepalive = false\n";
    let (_d, r) = resolve(ssh, config, &[]);
    let r = r.unwrap();
    assert_eq!(
        r.login(),
        "me@10.0.0.5:2222",
        "dbento.toml port and user win"
    );
    assert_eq!(
        r.identity_files,
        vec![PathBuf::from("/w/keys/id")],
        "a relative identity file is under the workspace"
    );
    assert_eq!(r.auth, Some(SshAuth::Key), "auth as written");
    assert!(!r.keepalive, "keepalive as written");
}

#[test]
fn a_tilde_identity_file_expands_per_home() {
    let (d, r) = resolve(&format!("{JUMP}identity_file = \"~/.ssh/id_x\"\n"), "", &[]);
    assert_eq!(
        r.unwrap().identity_files,
        vec![d.path().join(".ssh/id_x")],
        "~ is the SSH home"
    );
}

#[test]
fn openssh_default_keys_are_used_in_order_when_present() {
    let (d, r) = resolve(JUMP, "", &["id_rsa", "id_ed25519", "unrelated"]);
    let ssh = d.path().join(".ssh");
    assert_eq!(
        r.unwrap().identity_files,
        vec![ssh.join("id_ed25519"), ssh.join("id_rsa")],
        "present default keys in OpenSSH order"
    );
}

#[test]
fn proxy_command_is_refused() {
    refused_for(
        resolve(JUMP, "Host jump\n  ProxyCommand ssh -W %h:%p hop\n", &[]).1,
        "ProxyCommand",
    );
}

#[test]
fn the_parser_refuses_proxycommand_before_a_percent_token_of_the_same_host() {
    for config in [
        "Host jump\n  HostName %h.internal\n  ProxyCommand nc %h %p\n",
        "Host jump\n  IdentityFile ~/.ssh/%r_key\n  ProxyCommand nc %x\n",
    ] {
        refused_for(resolve(JUMP, config, &[]).1, "ProxyCommand");
    }
}

#[test]
fn proxy_set_to_none_is_off() {
    for config in [
        "Host jump\n  ProxyJump none\n",
        "Host jump\n  ProxyCommand none\n",
    ] {
        let (_d, r) = resolve(JUMP, config, &[]);
        assert!(r.is_ok(), "{config}: {r:?}");
    }
}

#[test]
fn a_match_anywhere_in_the_config_refuses() {
    for config in [
        "Host jump\n  HostName x\nMatch host other\n  User y\n",
        "Match all\n  User y\nHost other\n  Port 1\n",
    ] {
        refused_for(resolve(JUMP, config, &[]).1, "Match");
    }
}

#[test]
fn a_match_in_an_included_file_refuses() {
    let (_d, home) = home(
        "Include conf.d/*\n",
        &[(
            "conf.d/other",
            "Host other\n  Port 1\nMatch host other\n  User y\n",
        )],
        &[],
    );
    refused_for(resolve_ssh(&conn(JUMP), Path::new("/w"), &home), "Match");
}

#[test]
fn a_percent_token_in_a_used_field_refuses() {
    for config in [
        "Host jump\n  HostName %h.internal\n",
        "Host jump\n  User %u\n",
        "Host jump\n  IdentityFile ~/.ssh/%r_key\n",
    ] {
        refused_for(resolve(JUMP, config, &[]).1, "a % token");
    }
}

#[test]
fn a_percent_token_dbento_toml_overrides_is_not_used() {
    let ssh = "[connections.c.ssh]\nhost = \"jump\"\nuser = \"me\"\n";
    let (_d, r) = resolve(ssh, "Host jump\n  User %u\n", &[]);
    assert_eq!(r.unwrap().user, "me", "the overridden token is never read");
}

#[test]
fn unknown_and_unsupported_options_are_ignored() {
    let config = "Host jump\n  SomeFutureOption yes\n  UserKnownHostsFile /dev/null\n  StrictHostKeyChecking no\n";
    let (_d, r) = resolve(JUMP, config, &[]);
    assert!(r.is_ok(), "{r:?}");
}

#[test]
fn a_broken_config_names_the_file() {
    let (d, r) = resolve(JUMP, "Host jump\n  Port notaport\n", &[]);
    match r {
        Err(SshResolveError::Config { path, line, .. }) => {
            assert_eq!(path, d.path().join(".ssh/config"), "the file is named");
            assert_eq!(line, Some(2), "the line is named");
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn a_connection_without_ssh_has_nothing_to_resolve() {
    let (_d, home) = home("", &[], &[]);
    assert!(
        matches!(
            resolve_ssh(&conn(""), Path::new("/w"), &home),
            Err(SshResolveError::NoSsh)
        ),
        "no ssh table"
    );
}

#[test]
fn only_an_absolute_identity_file_outside_the_home_warns() {
    let (d, home) = home("", &[], &[]);
    let inside = d.path().join(".ssh/id_x");
    for (file, warns) in [
        ("~/.ssh/id_x".to_owned(), false),
        ("keys/id".to_owned(), false),
        (inside.display().to_string(), false),
        ("/opt/keys/id".to_owned(), true),
    ] {
        let w = ws(&format!("{JUMP}identity_file = \"{file}\"\n"));
        let warnings = ssh_warnings(&w, &home);
        assert_eq!(warnings.len(), usize::from(warns), "{file}: {warnings:?}");
        if warns {
            assert!(warnings[0].contains("connection `c`"), "{warnings:?}");
            assert!(warnings[0].contains("/opt/keys/id"), "{warnings:?}");
        }
    }
}

#[test]
fn the_parser_reads_identity_agent_identities_only_and_certificate_file() {
    let config = "Host jump\n  IdentityAgent ~/agent.sock\n  IdentitiesOnly yes\n  CertificateFile ~/.ssh/jump-cert.pub\n";
    let (d, r) = resolve(JUMP, config, &[]);
    let r = r.unwrap();
    assert_eq!(
        r.identity_agent,
        IdentityAgent::Socket(d.path().join("agent.sock"))
    );
    assert!(r.identities_only);
    assert_eq!(
        r.certificate_files,
        vec![d.path().join(".ssh/jump-cert.pub")]
    );
    let (_d, plain) = resolve(JUMP, "Host jump\n  HostName 10.0.0.1\n", &[]);
    let plain = plain.unwrap();
    assert_eq!(
        (
            plain.identity_agent,
            plain.identities_only,
            plain.certificate_files
        ),
        (IdentityAgent::Default, false, Vec::new())
    );
}

#[test]
fn the_parser_reads_every_identity_agent_form() {
    for (value, want) in [
        ("none", IdentityAgent::Off),
        ("NONE", IdentityAgent::Off),
        ("SSH_AUTH_SOCK", IdentityAgent::Default),
        ("$SSH_AUTH_SOCK", IdentityAgent::Default),
        ("$MYSOCK", IdentityAgent::Var("MYSOCK".to_owned())),
        (
            "/run/a.sock",
            IdentityAgent::Socket(PathBuf::from("/run/a.sock")),
        ),
        (
            r"\\.\pipe\pageant.me",
            IdentityAgent::Socket(PathBuf::from(r"\\.\pipe\pageant.me")),
        ),
        // ssh2-config unescapes a fully quoted value: `\\` becomes `\`, so this is not a pipe.
        (
            r#""\\.\pipe\pageant.me""#,
            IdentityAgent::Socket(PathBuf::from(r"\.\pipe\pageant.me")),
        ),
    ] {
        let (_d, r) = resolve(JUMP, &format!("Host jump\n  IdentityAgent {value}\n"), &[]);
        assert_eq!(r.unwrap().identity_agent, want, "{value}");
    }
    let (d, r) = resolve(JUMP, "Host jump\n  IdentityAgent rel/a.sock\n", &[]);
    assert_eq!(
        r.unwrap().identity_agent,
        IdentityAgent::Socket(d.path().join("rel/a.sock"))
    );
}

#[test]
fn the_parser_refuses_tokens_in_identity_agent_and_certificate_file() {
    for line in [
        "IdentityAgent /run/%h.sock",
        "CertificateFile ~/.ssh/%h-cert.pub",
    ] {
        refused_for(
            resolve(JUMP, &format!("Host jump\n  {line}\n"), &[]).1,
            "a % token",
        );
    }
    for value in ["${XDG_RUNTIME_DIR}/a.sock", "$bad-name"] {
        refused_for(
            resolve(JUMP, &format!("Host jump\n  IdentityAgent {value}\n"), &[]).1,
            "an IdentityAgent token",
        );
    }
}

#[test]
fn the_parser_refuses_an_identities_only_that_is_neither_yes_nor_no() {
    for (word, want) in [
        ("yes", true),
        ("true", true),
        ("YES", true),
        ("no", false),
        ("false", false),
        ("No", false),
    ] {
        let (_d, r) = resolve(JUMP, &format!("Host jump\n  IdentitiesOnly {word}\n"), &[]);
        assert_eq!(
            r.unwrap().identities_only,
            want,
            "OpenSSH's flag word {word}"
        );
    }
    // An unreadable flag is a broken config, never a silent `no`.
    let (d, r) = resolve(JUMP, "Host jump\n  IdentitiesOnly maybe\n", &[]);
    match r {
        Err(SshResolveError::Config { path, message, .. }) => {
            assert_eq!(path, d.path().join(".ssh/config"), "the file is named");
            assert!(message.contains("yes"), "the accepted words: {message}");
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn a_proxy_command_on_a_parser_hop_refuses_for_that_hop() {
    let config = "Host jump\n  ProxyJump bastion\nHost bastion\n  ProxyCommand nc %h %p\n";
    match resolve(JUMP, config, &[]).1 {
        Err(SshResolveError::Unsupported {
            alias, construct, ..
        }) => assert_eq!((alias.as_str(), construct), ("bastion", "ProxyCommand")),
        other => panic!("{other:?}"),
    }
    let config = "Host jump\n  ProxyJump bastion\nHost bastion\n  ProxyCommand none\n";
    let (_d, r) = resolve(JUMP, config, &[]);
    assert_eq!(
        r.unwrap().jumps.len(),
        1,
        "`none` switches the hop's proxy off"
    );
}

#[test]
fn a_match_refuses_whatever_its_criterion() {
    for line in [
        "Match exec \"true\"",
        "Match bogus x",
        "Match host",
        "Match all extra",
        "Match localnetwork notanetwork",
        "Match !host other user y",
    ] {
        let config = format!("Host jump\n  HostName x\n{line}\n  User y\n");
        refused_for(resolve(JUMP, &config, &[]).1, "Match");
        let (_d, home) = home("Include conf.d/*\n", &[("conf.d/other", &config)], &[]);
        refused_for(resolve_ssh(&conn(JUMP), Path::new("/w"), &home), "Match");
    }
}

#[test]
fn a_parser_hop_reads_its_own_block() {
    let config = "Host jump\n  ProxyJump bastion\n  IdentityAgent /run/target.sock\nHost bastion\n  HostName 10.0.0.9\n  IdentityAgent none\n  IdentitiesOnly yes\n  CertificateFile /c/hop-cert.pub\n";
    let (_d, r) = resolve(JUMP, config, &[]);
    let r = r.unwrap();
    assert_eq!(
        r.identity_agent,
        IdentityAgent::Socket(PathBuf::from("/run/target.sock"))
    );
    assert!(!r.identities_only);
    let hop = &r.jumps[0];
    assert_eq!(hop.identity_agent, IdentityAgent::Off);
    assert!(hop.identities_only);
    assert_eq!(
        hop.certificate_files,
        vec![PathBuf::from("/c/hop-cert.pub")]
    );
}

#[test]
fn the_parser_offers_every_certificate_file_in_order() {
    let config =
        "Host jump\n  CertificateFile ~/.ssh/a-cert.pub\n  CertificateFile /c/b-cert.pub\n";
    let (d, r) = resolve(JUMP, config, &[]);
    assert_eq!(
        r.unwrap().certificate_files,
        vec![
            d.path().join(".ssh/a-cert.pub"),
            PathBuf::from("/c/b-cert.pub")
        ]
    );
    let config =
        "Host jump\n  CertificateFile /c/b-cert.pub\n  CertificateFile ~/.ssh/%h-cert.pub\n";
    refused_for(resolve(JUMP, config, &[]).1, "a % token");
}

/// The file, line and keyword of a Config error, else a panic naming what came back.
fn broken_at(r: Result<ResolvedSsh, SshResolveError>) -> (PathBuf, Option<usize>, Option<String>) {
    match r {
        Err(e @ SshResolveError::Config { .. }) => {
            let shown = e.to_string();
            let SshResolveError::Config {
                path,
                line,
                keyword,
                ..
            } = e
            else {
                unreachable!()
            };
            if let Some(line) = line {
                let at = format!("{}:{line}", path.display());
                assert!(shown.contains(&at), "the error names {at}: {shown}");
            }
            (path, line, keyword)
        }
        other => panic!("expected a Config error: {other:?}"),
    }
}

#[test]
fn a_bad_value_on_an_option_dbento_never_reads_is_ignored() {
    for bad in [
        "ForwardX11Timeout banana",
        "ServerAliveInterval x",
        "ForwardX11Timeout=banana",
        "\tConnectionAttempts = lots",
    ] {
        let config = format!("{bad}\nHost jump\n  HostName 10.0.0.5\n  {bad}\n  Port 2200\n");
        let (_d, r) = resolve(JUMP, &config, &[]);
        assert_eq!(r.unwrap().login(), "tester@10.0.0.5:2200", "{bad}");
    }
}

#[test]
fn a_bad_value_dbento_reads_names_its_line_and_keyword() {
    let (d, r) = resolve(JUMP, "Host jump\n  HostName x\n\n  Port banana\n", &[]);
    assert_eq!(
        broken_at(r),
        (
            d.path().join(".ssh/config"),
            Some(4),
            Some("Port".to_owned())
        )
    );
}

#[test]
fn a_bad_value_in_an_included_file_names_that_file_and_line() {
    let (d, home) = home(
        "Host other\n  Port 1\nInclude conf.d/*\n",
        &[(
            "conf.d/jump",
            "Host jump\n  HostName x\n  ServerAliveInterval x\n",
        )],
        &[],
    );
    let r = resolve_ssh(&conn(JUMP), Path::new("/w"), &home);
    assert_eq!(
        broken_at(r),
        (
            d.path().join(".ssh/conf.d/jump"),
            Some(3),
            Some("ServerAliveInterval".to_owned())
        )
    );
}

#[test]
fn an_include_cycle_names_the_include_line() {
    let (d, r) = resolve(JUMP, "Host jump\n  HostName x\nInclude config\n", &[]);
    assert_eq!(
        broken_at(r),
        (
            d.path().join(".ssh/config"),
            Some(3),
            Some("Include".to_owned())
        )
    );
}

#[test]
fn a_match_the_parser_would_misread_still_refuses() {
    for line in ["Match", "Match # note", "\x0cMatch host x", "match all"] {
        let config = format!("Host jump\n  HostName x\n{line}\n  User y\n");
        refused_for(resolve(JUMP, &config, &[]).1, "Match");
        let (_d, home) = home("Include conf.d/*\n", &[("conf.d/other", &config)], &[]);
        refused_for(resolve_ssh(&conn(JUMP), Path::new("/w"), &home), "Match");
    }
    let (_d, home) = home(
        "Match host x\n  User y\nInclude conf.d/*\n",
        &[("conf.d/broken", "Host jump\n  Port banana\n")],
        &[],
    );
    refused_for(resolve_ssh(&conn(JUMP), Path::new("/w"), &home), "Match");
}

#[test]
fn every_option_dbento_reads_survives_any_case_and_the_equals_form() {
    let config = "host jump\n  hostname=10.0.0.5\n  PORT 2200\n  user = ops\n  identityfile ~/.ssh/k\n  IDENTITYFILE2 ~/.ssh/k2\n  connecttimeout 7\n  identityagent none\n  identitiesonly yes\n  certificatefile /c/x.pub\n  proxyjump bastion\nHOST bastion\n  HOSTNAME 10.0.0.9\n  proxycommand=none\ninclude conf.d/*\n";
    let (d, home) = home(
        config,
        &[("conf.d/late", "Host bastion\n  User hopper\n")],
        &[],
    );
    let r = resolve_ssh(&conn(JUMP), Path::new("/w"), &home).unwrap();
    assert_eq!(r.login(), "ops@10.0.0.5:2200");
    assert_eq!(
        r.identity_files,
        vec![d.path().join(".ssh/k"), d.path().join(".ssh/k2")],
        "IdentityFile2 is an IdentityFile"
    );
    assert_eq!(r.connect_timeout, Duration::from_secs(7));
    assert_eq!(r.identity_agent, IdentityAgent::Off);
    assert!(r.identities_only);
    assert_eq!(r.certificate_files, vec![PathBuf::from("/c/x.pub")]);
    assert_eq!(r.jumps[0].login(), "hopper@10.0.0.9:22");
    refused_for(
        resolve(JUMP, "host jump\n  proxycommand nc %h %p\n", &[]).1,
        "ProxyCommand",
    );
}

#[test]
fn a_match_behind_a_quoted_include_path_with_a_space_refuses() {
    let (d, home) = home("Include \"dir with space/*\"\n", &[], &[]);
    let dir = d.path().join(".ssh/dir with space");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("hosts"),
        "Host jump\n  HostName x\n\x0cMatch host x\n  User y\n",
    )
    .unwrap();
    refused_for(resolve_ssh(&conn(JUMP), Path::new("/w"), &home), "Match");
}
