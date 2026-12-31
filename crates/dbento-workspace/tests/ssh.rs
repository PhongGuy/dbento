//! The optional `[connections.<name>.ssh]` table: parsing, load-time refusals and binding.
use dbento_workspace::{ConnectionConfig, JumpSpec, OpenError, SshAuth, Workspace};
use std::path::{Path, PathBuf};

fn open(text: &str) -> Result<Workspace, OpenError> {
    let text = format!("dbento = 1\n{text}");
    Workspace::from_text(PathBuf::from("/w"), Path::new("/w/dbento.toml"), &text)
}

fn conn(text: &str) -> ConnectionConfig {
    open(text)
        .unwrap_or_else(|e| panic!("{text}: {e}"))
        .declared("c")
        .unwrap()
        .clone()
}

fn refusal(text: &str) -> String {
    match open(text) {
        Ok(_) => panic!("accepted: {text}"),
        Err(e) => e.to_string(),
    }
}

const PG: &str = "[connections.c]\nengine = \"postgres\"\nhost = \"db.internal\"\ndatabase = \"d\"\nuser = \"u\"\n";
const SSH: &str = "[connections.c.ssh]\nhost = \"bastion\"\n";
const FULL: &str = "[connections.c.ssh]\nhost = \"jump\"\nport = 2222\nuser = \"ops\"\nauth = \"key\"\nidentity_file = \"k\"\n";

#[test]
fn every_ssh_key_is_read() {
    let c = conn(&format!(
        "{PG}[connections.c.ssh]\nhost = \"jump\"\nport = 2222\nuser = \"ops\"\nauth = \"key\"\nidentity_file = \"~/.ssh/id_jump\"\nkeepalive = false\n"
    ));
    let ssh = c.ssh().expect("an ssh table");
    assert_eq!(ssh.host(), "jump");
    assert_eq!(ssh.port(), Some(2222));
    assert_eq!(ssh.user(), Some("ops"));
    assert_eq!(ssh.auth(), Some(SshAuth::Key));
    assert_eq!(ssh.identity_file(), Some("~/.ssh/id_jump"));
    assert!(!ssh.keepalive());
}

#[test]
fn unset_ssh_keys_are_left_to_the_ssh_config() {
    let c = conn(&format!("{PG}{SSH}"));
    let ssh = c.ssh().unwrap();
    assert_eq!(
        (ssh.port(), ssh.user(), ssh.auth(), ssh.identity_file()),
        (None, None, None, None)
    );
    assert!(ssh.keepalive(), "keepalive defaults to on");
    assert!(conn(PG).ssh().is_none());
}

#[test]
fn the_auth_words_parse_and_others_are_refused() {
    for (word, auth) in [
        ("agent", SshAuth::Agent),
        ("key", SshAuth::Key),
        ("password", SshAuth::Password),
    ] {
        let c = conn(&format!("{PG}{SSH}auth = \"{word}\"\n"));
        assert_eq!(c.ssh().unwrap().auth(), Some(auth), "{word}");
        assert_eq!(auth.name(), word);
    }
    let e = refusal(&format!("{PG}{SSH}auth = \"pubkey\"\n"));
    assert!(
        e.contains("auth `pubkey` must be \"agent\", \"key\" or \"password\""),
        "{e}"
    );
}

#[test]
fn the_tunnelled_engines_take_an_ssh_table() {
    for body in [
        PG,
        "[connections.c]\nengine = \"mysql\"\nhost = \"db\"\nuser = \"u\"\n",
        "[connections.c]\nengine = \"mariadb\"\nhost = \"db\"\nuser = \"u\"\n",
        "[connections.c]\nengine = \"mssql\"\nhost = \"db\"\nuser = \"u\"\n",
        "[connections.c]\nengine = \"surrealdb\"\nhost = \"db\"\nnamespace = \"n\"\ndatabase = \"d\"\n",
        "[connections.c]\nengine = \"redis\"\nhost = \"cache.internal\"\n",
        "[connections.c]\nengine = \"redis\"\nhost = \"cache\"\ntls = \"off\"\n",
        "[connections.c]\nengine = \"mongodb\"\nuri = \"mongodb://app@db:27017/shop\"\n",
        "[connections.c]\nengine = \"mongodb\"\nuri = \"mongodb+srv://cluster0.example.net/shop\"\n",
    ] {
        assert!(conn(&format!("{body}{SSH}")).ssh().is_some(), "{body}");
    }
}

#[test]
fn s3_and_file_engines_refuse_an_ssh_table() {
    for (engine, body) in [
        (
            "s3",
            "[connections.c]\nengine = \"s3\"\nregion = \"eu-west-1\"\n",
        ),
        (
            "sqlite",
            "[connections.c]\nengine = \"sqlite\"\npath = \"a.db\"\n",
        ),
        (
            "duckdb",
            "[connections.c]\nengine = \"duckdb\"\npath = \"a.duckdb\"\n",
        ),
    ] {
        let e = refusal(&format!("{body}{SSH}"));
        assert!(
            e.contains(&format!("`ssh` is not valid for {engine}")),
            "{e}"
        );
    }
}

#[test]
fn a_mongodb_socket_cannot_be_tunnelled() {
    let body = "[connections.c]\nengine = \"mongodb\"\nuri = \"mongodb://db:27017,%2Ftmp%2Fm.sock/shop\"\n";
    let e = refusal(&format!("{body}{SSH}"));
    assert!(
        e.contains("a mongodb socket cannot be reached over SSH"),
        "{e}"
    );
    assert!(conn(body).ssh().is_none(), "the socket loads without ssh");
}

#[test]
fn a_postgres_socket_cannot_be_tunnelled() {
    let e = refusal(&format!(
        "[connections.c]\nengine = \"postgres\"\nhost = \"/var/run/postgresql\"\ndatabase = \"d\"\nuser = \"u\"\n{SSH}"
    ));
    assert!(
        e.contains("a postgres socket cannot be reached over SSH"),
        "{e}"
    );
}

#[test]
fn identity_file_goes_only_with_key_auth_or_none() {
    for auth in ["agent", "password"] {
        let e = refusal(&format!(
            "{PG}{SSH}auth = \"{auth}\"\nidentity_file = \"k\"\n"
        ));
        assert!(
            e.contains("`identity_file` needs auth = \"key\" or no auth"),
            "{auth}: {e}"
        );
    }
    for auth in ["auth = \"key\"\n", ""] {
        let c = conn(&format!("{PG}{SSH}{auth}identity_file = \"k\"\n"));
        assert_eq!(c.ssh().unwrap().identity_file(), Some("k"));
    }
}

#[test]
fn an_empty_or_missing_ssh_host_is_refused() {
    for host in ["", "  "] {
        let e = refusal(&format!("{PG}[connections.c.ssh]\nhost = \"{host}\"\n"));
        assert!(e.contains("`ssh.host` must not be empty"), "{e}");
    }
    let e = refusal(&format!("{PG}[connections.c.ssh]\nport = 22\n"));
    assert!(e.contains("host"), "a missing host is named: {e}");
}

#[test]
fn ssh_port_zero_is_refused() {
    let e = refusal(&format!("{PG}{SSH}port = 0\n"));
    assert!(e.contains("`ssh.port` must be between 1 and 65535"), "{e}");
}

#[test]
fn unknown_keys_and_passwords_in_the_ssh_table_are_refused() {
    let e = refusal(&format!("{PG}{SSH}hostname = \"x\"\n"));
    assert!(e.contains("unknown field `hostname`"), "{e}");
    assert!(matches!(
        open(&format!("{PG}{SSH}password = \"hunter2\"\n")),
        Err(OpenError::Password { .. })
    ));
}

#[test]
fn a_derived_child_keeps_its_parents_tunnel() {
    let ws = open(&format!("{PG}databases = [\"app\"]\n{SSH}")).unwrap();
    assert_eq!(
        ws.connection("c/app").unwrap().ssh().unwrap().host(),
        "bastion"
    );
}

#[test]
fn a_connection_without_ssh_binds_as_before() {
    // The SQLite value is copied from `the_sqlite_binding_is_pinned` in tests/session_binding.rs.
    assert_eq!(
        conn("[connections.c]\nengine = \"sqlite\"\npath = \"a.db\"\n").session_binding(),
        r#"{"b":1,"engine":"sqlite","read_only":false,"statement_timeout_ns":null,"secret_source":"none","file_path":["/","w","a.db"],"host":null,"port":null,"database":null,"user":null,"tls":null,"tls_ca":null,"tls_cert":null,"tls_key":null,"settings":{},"read_only_user":null,"uri":null,"namespace":null,"auth_level":null,"region":null,"endpoint":null,"access_key_id":null,"consistent_read":false}"#
    );
    assert_eq!(
        conn(PG).session_binding(),
        r#"{"b":1,"engine":"postgres","read_only":false,"statement_timeout_ns":null,"secret_source":"keychain","file_path":null,"host":"db.internal","port":5432,"database":"d","user":"u","tls":"verify","tls_ca":null,"tls_cert":null,"tls_key":null,"settings":{},"read_only_user":null,"uri":null,"namespace":null,"auth_level":null,"region":null,"endpoint":null,"access_key_id":null,"consistent_read":false}"#
    );
}

#[test]
fn the_ssh_table_is_appended_to_the_binding() {
    let without = conn(PG).session_binding();
    let with = conn(&format!(
        "{PG}[connections.c.ssh]\nhost = \"jump\"\nport = 2222\nuser = \"ops\"\nauth = \"key\"\nidentity_file = \"~/.ssh/id_jump\"\nkeepalive = false\n"
    ))
    .session_binding();
    let head = without.strip_suffix('}').unwrap();
    assert_eq!(
        with,
        format!(
            "{head},\"ssh\":{{\"host\":\"jump\",\"port\":2222,\"user\":\"ops\",\"auth\":\"key\",\"identity_file\":\"~/.ssh/id_jump\",\"keepalive\":false}}}}"
        )
    );
}

#[test]
fn every_ssh_key_changes_the_session_and_is_listed_as_ssh() {
    let base = conn(&format!("{PG}{FULL}"));
    let cases = [
        ("host", FULL.replace("\"jump\"", "\"jump2\""), false),
        ("port", FULL.replace("2222", "2223"), false),
        ("user", FULL.replace("\"ops\"", "\"dev\""), true),
        ("auth", FULL.replace("auth = \"key\"\n", ""), true),
        ("identity_file", FULL.replace("\"k\"", "\"k2\""), true),
        ("keepalive", format!("{FULL}keepalive = false\n"), true),
    ];
    for (label, table, login) in cases {
        let other = conn(&format!("{PG}{table}"));
        assert!(!base.same_session(&other), "{label}");
        assert_ne!(base.session_binding(), other.session_binding(), "{label}");
        assert_eq!(base.differing_keys(&other), vec!["ssh"], "{label}");
        assert_eq!(base.same_login(&other), login, "{label}");
    }
}

#[test]
fn adding_or_removing_the_tunnel_is_another_login() {
    let (plain, tunnelled) = (conn(PG), conn(&format!("{PG}{SSH}")));
    assert!(!plain.same_session(&tunnelled));
    assert!(!plain.same_login(&tunnelled));
    assert!(!tunnelled.same_login(&plain));
    assert_eq!(plain.differing_keys(&tunnelled), vec!["ssh"]);
    assert!(tunnelled.same_session(&conn(&format!("{PG}{SSH}"))));
}

#[test]
fn jump_entries_follow_the_openssh_grammar() {
    for (text, user, host, port) in [
        ("bastion", None, "bastion", None),
        ("ops@bastion:2200", Some("ops"), "bastion", Some(2200)),
        (
            "first.last@corp@bastion:2200",
            Some("first.last@corp"),
            "bastion",
            Some(2200),
        ),
        ("ssh://u@b2:23", Some("u"), "b2", Some(23)),
        ("ssh://b2", None, "b2", None),
        ("u@[fe80::1]:22", Some("u"), "fe80::1", Some(22)),
        ("[::1]", None, "::1", None),
        ("10.0.0.5:65535", None, "10.0.0.5", Some(65535)),
        ("b_1-x.example", None, "b_1-x.example", None),
    ] {
        let j = JumpSpec::parse(text).unwrap_or_else(|e| panic!("{text}: {e}"));
        assert_eq!((j.user(), j.host(), j.port()), (user, host, port), "{text}");
    }
}

#[test]
fn bad_jump_entries_are_refused() {
    for text in [
        "",
        "::1",
        "fe80::1",
        "a:b:c",
        "ssh://u%40x@h",
        "ssh://h%2d",
        "-oProxyCommand=x",
        "@h",
        "u@",
        "-u@h",
        "u x@h",
        "u@-h",
        "h:0",
        "h:65536",
        "h:x",
        "h:",
        "[::1",
        "[::1]x",
        "[]",
        "[g::1]",
        "[fe80::1%eth0]",
        "h/p",
        "h;x",
        "a,b",
        "a,b@h",
        "ssh://a,b@h",
    ] {
        assert!(JumpSpec::parse(text).is_err(), "`{text}` must be refused");
    }
}

#[test]
fn a_jump_entry_prints_in_one_canonical_form() {
    for (text, shown) in [
        ("ssh://u@b2:23", "u@b2:23"),
        ("bastion", "bastion"),
        ("u@[fe80::1]:22", "u@[fe80::1]:22"),
        ("[::1]", "[::1]"),
        ("first.last@corp@b", "first.last@corp@b"),
    ] {
        assert_eq!(JumpSpec::parse(text).unwrap().to_string(), shown, "{text}");
    }
}

#[test]
fn the_jump_list_is_read_in_order() {
    let c = conn(&format!(
        "{PG}{SSH}jump = [\"bastion\", \"ops@inner:2222\"]\n"
    ));
    let jumps = c.ssh().unwrap().jump().expect("a jump list");
    let shown: Vec<_> = jumps
        .iter()
        .map(|j| (j.user(), j.host(), j.port()))
        .collect();
    assert_eq!(
        shown,
        vec![(None, "bastion", None), (Some("ops"), "inner", Some(2222))],
        "outermost first"
    );
}

#[test]
fn an_absent_jump_defers_to_the_ssh_config_and_an_empty_one_is_direct() {
    assert!(
        conn(&format!("{PG}{SSH}")).ssh().unwrap().jump().is_none(),
        "absent"
    );
    let direct = conn(&format!("{PG}{SSH}jump = []\n"));
    assert_eq!(
        direct.ssh().unwrap().jump().map(<[JumpSpec]>::len),
        Some(0),
        "written and empty"
    );
}

#[test]
fn a_bad_jump_entry_is_refused_at_load_naming_its_place() {
    for entry in ["::1", "-oProxyCommand=x", "h:0"] {
        let e = refusal(&format!("{PG}{SSH}jump = [\"ok\", \"{entry}\"]\n"));
        assert!(e.contains("connection `c`"), "names the connection: {e}");
        assert!(
            e.contains("`ssh.jump` entry 2 ") && !e.contains(entry),
            "names the entry by its place: {e}"
        );
    }
    assert!(
        open(&format!("{PG}{SSH}jump = \"bastion\"\n")).is_err(),
        "a string is not a list"
    );
}

#[test]
fn the_jump_list_joins_the_binding_only_when_written() {
    let base = conn(&format!("{PG}{FULL}")).session_binding();
    let head = base
        .strip_suffix("}}")
        .expect("the ssh table closes the binding");
    for (jump, wire) in [
        ("[]", "[]"),
        ("[\"ssh://ops@b:2200\", \"b2\"]", "[\"ops@b:2200\",\"b2\"]"),
    ] {
        let with = conn(&format!("{PG}{FULL}jump = {jump}\n")).session_binding();
        assert_eq!(with, format!("{head},\"jump\":{wire}}}}}"), "{jump}");
    }
}

#[test]
fn a_changed_route_is_another_session_but_the_same_login() {
    let variants = [
        "",
        "jump = []\n",
        "jump = [\"b\"]\n",
        "jump = [\"b2\"]\n",
        "jump = [\"b\", \"b2\"]\n",
    ];
    let conns: Vec<_> = variants
        .iter()
        .map(|v| conn(&format!("{PG}{FULL}{v}")))
        .collect();
    for (i, a) in conns.iter().enumerate() {
        for (j, b) in conns.iter().enumerate().filter(|(j, _)| *j != i) {
            let pair = format!("{:?} vs {:?}", variants[i], variants[j]);
            assert!(!a.same_session(b), "{pair}");
            assert_ne!(a.session_binding(), b.session_binding(), "{pair}");
            assert_eq!(a.differing_keys(b), vec!["ssh"], "{pair}");
            assert!(
                a.same_login(b),
                "the route never carries the target's secret: {pair}"
            );
        }
    }
}

#[test]
fn dynamodb_takes_an_ssh_table_and_keeps_the_http_rule() {
    let base = "[connections.c]\nengine = \"dynamodb\"\nregion = \"eu-west-1\"\n";
    for endpoint in [
        "",
        "endpoint = \"https://vpce-1-abc.dynamodb.eu-west-1.vpce.amazonaws.com\"\n",
        "endpoint = \"http://127.0.0.1:8000\"\n",
        "endpoint = \"http://localhost:8000\"\n",
    ] {
        assert!(
            conn(&format!("{base}{endpoint}{SSH}")).ssh().is_some(),
            "{endpoint}"
        );
    }
    let e = refusal(&format!(
        "{base}endpoint = \"http://dynamodb.internal:8000\"\n{SSH}"
    ));
    assert!(
        e.contains("`endpoint` uses http on a host that is not this machine"),
        "{e}"
    );
}
