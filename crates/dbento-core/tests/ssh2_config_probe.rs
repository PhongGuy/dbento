//! ssh2-config 0.10 behaviour the resolver relies on: Include, Match and `%` tokens.
use ssh2_config::{ParseRule, SshConfig};
use std::fs::File;
use std::io::BufReader;
use std::path::Path;

/// A home whose `.ssh/config` is `config`, plus `(relative path under .ssh, text)` files.
fn home(config: &str, files: &[(&str, &str)]) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let ssh = dir.path().join(".ssh");
    std::fs::create_dir_all(ssh.join("conf.d")).unwrap();
    std::fs::write(ssh.join("config"), config).unwrap();
    for (rel, text) in files {
        std::fs::write(ssh.join(rel), text).unwrap();
    }
    dir
}

fn parse(home: &Path) -> SshConfig {
    let mut reader = BufReader::new(File::open(home.join(".ssh/config")).unwrap());
    SshConfig::default()
        .home_dir(home)
        .parse(&mut reader, ParseRule::ALLOW_UNKNOWN_FIELDS)
        .unwrap()
}

const JUMP: &str = "Host jump\n  HostName 10.0.0.5\n  ProxyJump hop\n";

#[test]
fn a_tilde_glob_include_contributes_its_host_blocks() {
    let d = home(
        "Include ~/.ssh/conf.d/*\n\nHost other\n  Port 1\n",
        &[("conf.d/jump", JUMP)],
    );
    let p = parse(d.path()).query("jump");
    assert_eq!(
        p.host_name.as_deref(),
        Some("10.0.0.5"),
        "host name from the included file"
    );
    assert_eq!(
        p.proxy_jump,
        Some(vec!["hop".to_owned()]),
        "proxy jump from the included file"
    );
}

#[test]
fn a_relative_include_resolves_under_dot_ssh() {
    let d = home("Include conf.d/jump\n", &[("conf.d/jump", JUMP)]);
    assert_eq!(
        parse(d.path()).query("jump").host_name.as_deref(),
        Some("10.0.0.5"),
        "a relative Include path is read under ~/.ssh"
    );
}

#[test]
fn a_match_line_becomes_a_host_with_criteria_in_the_main_and_an_included_file() {
    let block = "Host jump\n  HostName x\nMatch host other\n  User y\n";
    for d in [
        home(block, &[]),
        home("Include conf.d/jump\n", &[("conf.d/jump", block)]),
    ] {
        let config = parse(d.path());
        let has_match = config.get_hosts().iter().any(|h| h.criteria.is_some());
        assert!(has_match, "{config:?}");
    }
}

#[test]
fn a_percent_token_is_kept_verbatim() {
    let d = home("Host jump\n  HostName %h.internal\n  User %u\n", &[]);
    let p = parse(d.path()).query("jump");
    assert_eq!(
        p.host_name.as_deref(),
        Some("%h.internal"),
        "HostName token unexpanded"
    );
    assert_eq!(p.user.as_deref(), Some("%u"), "User token unexpanded");
}

/// Every keyword in ssh2-config 0.10's table (OpenSSH's readconf keywords) other than those
/// the resolver keeps; dbento blanks these lines, so none may set a field the resolver reads.
const BLANKED: [&str; 115] = [
    "addkeystoagent",
    "addressfamily",
    "afstokenpassing",
    "batchmode",
    "bindaddress",
    "bindinterface",
    "canonicaldomains",
    "canonicalizefallbacklocal",
    "canonicalizehostname",
    "canonicalizemaxdots",
    "canonicalizepermittedcnames",
    "casignaturealgorithms",
    "challengeresponseauthentication",
    "channeltimeout",
    "checkhostip",
    "cipher",
    "ciphers",
    "clearallforwardings",
    "compression",
    "compressionlevel",
    "connectionattempts",
    "controlmaster",
    "controlpath",
    "controlpersist",
    "dsaauthentication",
    "dynamicforward",
    "enableescapecommandline",
    "enablesshkeysign",
    "escapechar",
    "exitonforwardfailure",
    "fallbacktorsh",
    "fingerprinthash",
    "forkafterauthentication",
    "forwardagent",
    "forwardx11",
    "forwardx11timeout",
    "forwardx11trusted",
    "gatewayports",
    "globalknownhostsfile",
    "globalknownhostsfile2",
    "gssapiauthentication",
    "gssapidelegatecredentials",
    "hashknownhosts",
    "hostbasedacceptedalgorithms",
    "hostbasedauthentication",
    "hostbasedkeytypes",
    "hostkeyalgorithms",
    "hostkeyalias",
    "ignoreunknown",
    "ipqos",
    "kbdinteractiveauthentication",
    "kbdinteractivedevices",
    "keepalive",
    "kerberosauthentication",
    "kerberostgtpassing",
    "kexalgorithms",
    "knownhostscommand",
    "localcommand",
    "localforward",
    "loglevel",
    "logverbose",
    "macs",
    "nohostauthenticationforlocalhost",
    "numberofpasswordprompts",
    "obscurekeystroketiming",
    "passwordauthentication",
    "permitlocalcommand",
    "permitremoteopen",
    "pkcs11provider",
    "preferredauthentications",
    "protocol",
    "proxyusefdpass",
    "pubkeyacceptedalgorithms",
    "pubkeyacceptedkeytypes",
    "pubkeyauthentication",
    "refuseconnection",
    "rekeylimit",
    "remotecommand",
    "remoteforward",
    "requesttty",
    "requiredrsasize",
    "revokedhostkeys",
    "rhostsauthentication",
    "rhostsrsaauthentication",
    "rsaauthentication",
    "securitykeyprovider",
    "sendenv",
    "serveralivecountmax",
    "serveraliveinterval",
    "sessiontype",
    "setenv",
    "skeyauthentication",
    "smartcarddevice",
    "stdinnull",
    "streamlocalbindmask",
    "streamlocalbindunlink",
    "stricthostkeychecking",
    "syslogfacility",
    "tag",
    "tcpkeepalive",
    "tisauthentication",
    "tunnel",
    "tunneldevice",
    "updatehostkeys",
    "usekeychain",
    "useprivilegedport",
    "userknownhostsfile",
    "userknownhostsfile2",
    "useroaming",
    "usersh",
    "verifyhostkeydns",
    "versionaddendum",
    "visualhostkey",
    "warnweakcrypto",
    "xauthlocation",
];

#[test]
fn identityfile2_is_the_only_alias_of_a_kept_option() {
    let d = home("Host x\n  IdentityFile2 ~/.ssh/k2\n", &[]);
    assert_eq!(
        parse(d.path()).query("x").identity_file,
        Some(vec![d.path().join(".ssh/k2")])
    );
    // A blanked keyword that a future table maps onto a kept field would fail here.
    let mut parsed = 0;
    for word in BLANKED {
        for value in ["/tmp/v", "22", "yes", "a,b"] {
            let d = home(&format!("Host x\n  {word} {value}\n"), &[]);
            let mut reader = BufReader::new(File::open(d.path().join(".ssh/config")).unwrap());
            let Ok(config) = SshConfig::default()
                .home_dir(d.path())
                .parse(&mut reader, ParseRule::ALLOW_UNKNOWN_FIELDS)
            else {
                continue;
            };
            parsed += 1;
            let p = config.query("x");
            let kept = (
                p.host_name.is_some() || p.user.is_some() || p.port.is_some(),
                p.identity_file.is_some() || p.identity_agent.is_some(),
                p.identities_only.is_some() || p.certificate_file.is_some(),
                p.proxy_command.is_some() || p.proxy_jump.is_some(),
                p.connect_timeout.is_some(),
            );
            assert_eq!(kept, (false, false, false, false, false), "{word} {value}");
        }
    }
    assert!(parsed >= BLANKED.len(), "most keywords parse: {parsed}");
}
