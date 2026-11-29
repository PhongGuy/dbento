//! Building the jump chain from `~/.ssh/config` with the parser: OpenSSH's -J rules, the
//! hops' own settings, and every refusal before any traffic.
use dbento_core::{
    ConnectionConfig, MAX_JUMPS, ResolvedSsh, SshHome, SshResolveError, Workspace, resolve_ssh,
};
use std::path::{Path, PathBuf};
use std::time::Duration;

fn conn(ssh: &str) -> ConnectionConfig {
    let text = format!(
        "dbento = 1\n[connections.c]\nengine = \"postgres\"\nhost = \"db\"\ndatabase = \"d\"\nuser = \"u\"\n[connections.c.ssh]\n{ssh}"
    );
    Workspace::from_text(PathBuf::from("/w"), Path::new("/w/dbento.toml"), &text)
        .unwrap()
        .declared("c")
        .unwrap()
        .clone()
}

/// `ssh` resolved against a parser-only home holding `config` and the named empty key files.
fn resolve(
    ssh: &str,
    config: &str,
    keys: &[&str],
) -> (tempfile::TempDir, Result<ResolvedSsh, SshResolveError>) {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join(".ssh")).unwrap();
    std::fs::write(dir.path().join(".ssh/config"), config).unwrap();
    for k in keys {
        std::fs::write(dir.path().join(".ssh").join(k), "").unwrap();
    }
    let r = resolve_ssh(
        &conn(ssh),
        Path::new("/w"),
        &SshHome::new(dir.path(), "tester"),
    );
    (dir, r)
}

fn hosts(r: &ResolvedSsh) -> Vec<(String, u16)> {
    r.jumps
        .iter()
        .map(|h| (h.host_name.clone(), h.port))
        .collect()
}

fn jump_error(r: Result<ResolvedSsh, SshResolveError>, needle: &str) {
    match r {
        Err(SshResolveError::Jump { message, .. }) => {
            assert!(message.contains(needle), "{needle}: {message}")
        }
        other => panic!("expected a Jump refusal containing {needle:?}: {other:?}"),
    }
}

#[test]
fn a_config_proxyjump_becomes_one_hop_with_its_own_settings() {
    let config = "Host db\n  HostName 10.0.0.9\n  User app\n  ProxyJump bastion\nHost bastion\n  HostName 10.0.0.1\n  Port 2200\n  User ops\n  IdentityFile ~/.ssh/bastion_key\n  ConnectTimeout 7\n";
    let (d, r) = resolve("host = \"db\"\n", config, &[]);
    let r = r.unwrap();
    assert_eq!(r.login(), "app@10.0.0.9:22", "the target is unchanged");
    let [hop] = r.jumps.as_slice() else {
        panic!("one hop: {:?}", r.jumps)
    };
    assert_eq!(
        (hop.alias.as_str(), hop.login()),
        ("bastion", "ops@10.0.0.1:2200".to_owned()),
        "hop from its Host block"
    );
    assert_eq!(
        hop.identity_files,
        vec![d.path().join(".ssh/bastion_key")],
        "the hop's own IdentityFile"
    );
    assert_eq!(
        hop.connect_timeout,
        Duration::from_secs(7),
        "the hop's own ConnectTimeout"
    );
}

#[test]
fn only_the_first_entry_recurses() {
    let config = "Host db\n  ProxyJump inner,second\nHost inner\n  HostName 10.0.0.2\n  ProxyJump bastion\nHost second\n  HostName 10.0.0.3\n  ProxyJump elsewhere\nHost bastion\n  HostName 10.0.0.1\nHost elsewhere\n  HostName 10.0.0.4\n";
    let (_d, r) = resolve("host = \"db\"\n", config, &[]);
    let want = vec![
        ("10.0.0.1".to_owned(), 22),
        ("10.0.0.2".to_owned(), 22),
        ("10.0.0.3".to_owned(), 22),
    ];
    assert_eq!(
        hosts(&r.unwrap()),
        want,
        "bastion, inner, second; second's own ProxyJump ignored"
    );
}

#[test]
fn an_entrys_user_and_port_win_over_the_hops_config() {
    let config = "Host db\n  ProxyJump root@bastion:2222\nHost bastion\n  HostName 10.0.0.1\n  User ops\n  Port 22\n";
    let (_d, r) = resolve("host = \"db\"\n", config, &[]);
    assert_eq!(
        r.unwrap().jumps[0].login(),
        "root@10.0.0.1:2222",
        "like ssh -J root@bastion:2222"
    );
}

#[test]
fn the_dbento_toml_jump_list_wins_and_its_first_entry_still_recurses() {
    let config = "Host db\n  ProxyJump cfgjump\nHost cfgjump\n  HostName 10.0.0.6\nHost tomljump\n  HostName 10.0.0.7\n  ProxyJump outer\nHost outer\n  HostName 10.0.0.8\n";
    let (_d, r) = resolve("host = \"db\"\njump = [\"tomljump\"]\n", config, &[]);
    let want = vec![("10.0.0.8".to_owned(), 22), ("10.0.0.7".to_owned(), 22)];
    assert_eq!(
        hosts(&r.unwrap()),
        want,
        "toml list replaces the target's ProxyJump"
    );
}

#[test]
fn an_empty_jump_list_or_proxyjump_none_is_direct() {
    let (_d, r) = resolve(
        "host = \"db\"\njump = []\n",
        "Host db\n  ProxyJump bastion\n",
        &[],
    );
    assert!(r.unwrap().jumps.is_empty(), "jump = [] connects directly");
    let (_d, r) = resolve("host = \"db\"\n", "Host db\n  ProxyJump none\n", &[]);
    assert!(
        r.unwrap().jumps.is_empty(),
        "ProxyJump none connects directly"
    );
}

#[test]
fn hops_take_their_own_keys_and_the_connections_keepalive() {
    let ssh = "host = \"db\"\nauth = \"key\"\nidentity_file = \"keys/db_key\"\nkeepalive = false\n";
    let (d, r) = resolve(ssh, "Host db\n  ProxyJump bastion\n", &["id_ed25519"]);
    let r = r.unwrap();
    assert_eq!(
        r.identity_files,
        vec![PathBuf::from("/w/keys/db_key")],
        "the target keeps its toml key"
    );
    assert_eq!(
        r.jumps[0].identity_files,
        vec![d.path().join(".ssh/id_ed25519")],
        "the hop uses the default keys"
    );
    assert!(!r.jumps[0].keepalive, "the hop inherits keepalive = false");
}

#[test]
fn a_loop_refuses() {
    let (_d, r) = resolve(
        "host = \"a\"\n",
        "Host a\n  ProxyJump b\nHost b\n  ProxyJump a\n",
        &[],
    );
    jump_error(r, "loop");
}

#[test]
fn more_than_max_jumps_refuses_and_exactly_max_is_accepted() {
    assert_eq!(MAX_JUMPS, 8, "the documented limit");
    let list = |n: usize| {
        (1..=n)
            .map(|i| format!("j{i}"))
            .collect::<Vec<_>>()
            .join(",")
    };
    let (_d, r) = resolve(
        "host = \"db\"\n",
        &format!("Host db\n  ProxyJump {}\n", list(8)),
        &[],
    );
    assert_eq!(r.unwrap().jumps.len(), 8, "eight hops are fine");
    let (_d, r) = resolve(
        "host = \"db\"\n",
        &format!("Host db\n  ProxyJump {}\n", list(9)),
        &[],
    );
    jump_error(r, "more than 8 jump hosts");
}

#[test]
fn the_limit_counts_hops_across_nested_and_wide_routes() {
    // db -> a1,w1..wN; a1 -> a2,x1; a2 -> y1,y2: the route is y1,y2,a2,x1,a1,w1..wN.
    let config = |wide: usize| {
        let w = (1..=wide).map(|i| format!(",w{i}")).collect::<String>();
        format!(
            "Host db\n  ProxyJump a1{w}\nHost a1\n  ProxyJump a2,x1\nHost a2\n  ProxyJump y1,y2\n"
        )
    };
    let (_d, r) = resolve("host = \"db\"\n", &config(3), &[]);
    let names: Vec<String> = r.unwrap().jumps.iter().map(|h| h.alias.clone()).collect();
    assert_eq!(
        names,
        ["y1", "y2", "a2", "x1", "a1", "w1", "w2", "w3"],
        "eight hops through nested and wide routes are fine"
    );
    let (_d, r) = resolve("host = \"db\"\n", &config(4), &[]);
    jump_error(r, "more than 8 jump hosts");
}

#[test]
fn a_deep_route_with_a_wide_innermost_list_refuses() {
    // Seven nested hops, the innermost jumping through eight more: fifteen in all.
    let deep: String = (1..=7)
        .map(|i| match i {
            7 => "Host a7\n  ProxyJump b1,b2,b3,b4,b5,b6,b7,b8\n".to_owned(),
            _ => format!("Host a{i}\n  ProxyJump a{}\n", i + 1),
        })
        .collect();
    let (_d, r) = resolve(
        "host = \"db\"\n",
        &format!("Host db\n  ProxyJump a1\n{deep}"),
        &[],
    );
    jump_error(r, "more than 8 jump hosts");
}

#[test]
fn a_duplicate_endpoint_refuses() {
    let (_d, r) = resolve(
        "host = \"db\"\n",
        "Host db\n  HostName 10.0.0.9\n  ProxyJump x\nHost x\n  HostName 10.0.0.9\n",
        &[],
    );
    jump_error(r, "10.0.0.9:22");
    let (_d, r) = resolve(
        "host = \"db\"\n",
        "Host db\n  ProxyJump x,y\nHost x\n  HostName 10.0.0.1\nHost y\n  HostName 10.0.0.1\n",
        &[],
    );
    jump_error(r, "10.0.0.1:22");
}

#[test]
fn proxycommand_or_a_token_on_a_hop_refuses_naming_the_hop() {
    for (config, construct) in [
        (
            "Host db\n  ProxyJump bastion\nHost bastion\n  ProxyCommand nc %h %p\n",
            "ProxyCommand",
        ),
        (
            "Host db\n  ProxyJump bastion\nHost bastion\n  HostName %h.example\n",
            "a % token",
        ),
    ] {
        let (_d, r) = resolve("host = \"db\"\n", config, &[]);
        assert!(
            matches!(&r, Err(SshResolveError::Unsupported { alias, construct: c, .. }) if alias == "bastion" && *c == construct),
            "{construct}: {r:?}"
        );
    }
}

#[test]
fn an_unparseable_proxyjump_entry_refuses() {
    let (_d, r) = resolve("host = \"db\"\n", "Host db\n  ProxyJump ::1\n", &[]);
    jump_error(r, "`::1`");
}
