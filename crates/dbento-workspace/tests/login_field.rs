//! Which plain fields of `dbento.toml` count as holding a login, and what is shown of them.

use dbento_workspace::{ConnectionConfig, FieldKind, Workspace, shown, shown_login};
use std::path::{Path, PathBuf};

// Kind, text, `login` or `clean`, and what the import does with it: read by the import's test too.
const CASES: &str = include_str!("login_cases.tsv");

fn conn(body: &str) -> ConnectionConfig {
    let text = format!("dbento = 1\n[connections.c]\n{body}");
    Workspace::from_text(PathBuf::from("/w"), Path::new("/w/dbento.toml"), &text)
        .unwrap_or_else(|e| panic!("{text}: {e}"))
        .declared("c")
        .unwrap()
        .clone()
}

/// The flagged keys, a `?` after each that is not sure.
fn flagged(body: &str) -> Vec<String> {
    conn(body)
        .login_fields()
        .iter()
        .map(|f| format!("{}{}", f.key(), if f.is_sure() { "" } else { "?" }))
        .collect()
}

fn kind(word: &str) -> FieldKind {
    match word {
        "host" => FieldKind::Host,
        "ssh_host" => FieldKind::SshHost,
        "user" => FieldKind::User,
        "name" => FieldKind::Name,
        "path" => FieldKind::Path,
        "uri" => FieldKind::Uri,
        "key" => FieldKind::Key,
        _ => panic!("unknown kind {word}"),
    }
}

#[test]
fn every_case_is_judged_as_the_table_says() {
    let mut wrong = Vec::new();
    for line in CASES.lines().skip(1) {
        let columns: Vec<&str> = line.split('\t').collect();
        let [word, text, verdict, _, _] = columns[..] else {
            panic!("five columns: {line}");
        };
        let seen = if shown(kind(word), text) == text {
            "clean"
        } else {
            "login"
        };
        if seen != verdict {
            wrong.push(format!("{word} {text}: {seen}, not {verdict}"));
        }
        if seen == "login" {
            let shown = shown(kind(word), text);
            assert!(!shown.contains("hunter2"), "{line}: {shown}");
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

const PG: &str = "engine = \"postgres\"\n";

#[test]
fn each_field_is_told_by_its_key() {
    let server = "host = \"db\"\ndatabase = \"d\"\nuser = \"ada\"\n";
    assert!(flagged(&format!("{PG}{server}")).is_empty());
    let cases = [
        (
            format!("{PG}host = \"app:hunter2@db\"\ndatabase = \"u:hunter2@h\"\nuser = \"a:hunter2\"\nsettings = {{ application_name = \"password=hunter2\", work_mem = \"u:hunter2@h\" }}\nfolder = \"u:hunter2@h\"\n"),
            vec!["host", "user?", "database", "settings", "folder?"],
        ),
        (
            format!("{PG}{server}proxy = {{ type = \"socks5\", host = \"u:hunter2@p\", port = 1 }}\n"),
            vec!["proxy.host"],
        ),
        (
            format!("{PG}{server}ssh = {{ host = \"u:hunter2@b\", user = \"u:hunter2\", identity_file = \"//u:hunter2@h\", jump = [\"u:hunter2@j\", \"v:hunter2@k\"] }}\nai = {{ user = \"ai:hunter2\" }}\n"),
            vec!["ssh.host", "ai.user?", "ssh.user?", "ssh.jump?", "ssh.identity_file"],
        ),
        (
            "engine = \"mssql\"\nhost = \"db\"\nuser = \"sa\"\nread_only_user = \"r:hunter2\"\n".to_owned(),
            vec!["read_only_user?"],
        ),
        (
            "engine = \"surrealdb\"\nhost = \"db\"\nnamespace = \"u:hunter2@h\"\ndatabase = \"d\"\n".to_owned(),
            vec!["namespace"],
        ),
        (
            "engine = \"s3\"\nregion = \"u:hunter2@h\"\nprofile = \"u:hunter2@h\"\n".to_owned(),
            vec!["profile", "region"],
        ),
        (
            "engine = \"s3\"\naccess_key_id = \"AKIAEXAMPLE:hunter2\"\n".to_owned(),
            vec!["access_key_id"],
        ),
        (
            "engine = \"sqlite\"\npath = \"postgres://u:hunter2@h/d\"\n".to_owned(),
            vec!["path"],
        ),
        (
            "engine = \"mongodb\"\nuri = \"mongodb://app%3Ahunter2@h/d\"\n".to_owned(),
            vec!["uri?"],
        ),
    ];
    for (body, keys) in cases {
        assert_eq!(flagged(&body), keys, "{body}");
    }
}

#[test]
fn only_the_user_in_a_mongo_uri_is_masked() {
    assert_eq!(
        shown(
            FieldKind::Uri,
            "mongodb://app%3Ahunter2@h1:27017,h2/shop?tls=true"
        ),
        "mongodb://(withheld)@h1:27017,h2/shop?tls=true"
    );
    assert_eq!(
        shown(FieldKind::Uri, "mongodb+srv://app%3ahunter2%40h/shop"),
        "mongodb+srv://(withheld)/shop"
    );
}

#[test]
fn a_shown_login_masks_only_its_flagged_part() {
    for (login, expected) in [
        ("me@bastion:22", "me@bastion:22"),
        ("me@fe80::1%40:22", "me@fe80::1%40:22"),
        ("me:hunter2@bastion:22", "(withheld)@bastion:22"),
        ("me%3Ahunter2@bastion:22", "(withheld)@bastion:22"),
        ("me@you:hunter2@bastion:22", "(withheld)@bastion:22"),
        ("me@you%3Ahunter2%40bastion:22", "me@(withheld):22"),
    ] {
        assert_eq!(shown_login(login), expected);
    }
}

#[test]
fn a_shown_proxy_login_masks_only_its_flagged_part() {
    for (host, user, expected) in [
        ("proxy", "me@corp", "http://me@corp@proxy:1"),
        ("::1", "me", "http://me@[::1]:1"),
        ("proxy", "me%3Ahunter2", "http://(withheld)@proxy:1"),
        ("u:hunter2@proxy", "me@corp", "http://me@corp@(withheld):1"),
        ("hunter2@proxy", "me", "http://me@(withheld):1"),
        ("password=hunter2", "me", "http://me@(withheld):1"),
    ] {
        let c = conn(&format!(
            "{PG}host = \"h\"\ndatabase = \"d\"\nuser = \"u\"\nproxy = {{ type = \"http\", host = \"{host}\", port = 1, user = \"{user}\" }}\n"
        ));
        assert_eq!(c.proxy().unwrap().shown_login().as_deref(), Some(expected));
    }
}

#[test]
fn a_user_flagged_only_by_an_encoded_colon_says_so() {
    let ssh = |jump: &str| {
        format!(
            "{PG}host = \"h\"\ndatabase = \"d\"\nuser = \"u\"\nssh = {{ host = \"b\", user = \"me\", jump = [{jump}] }}\n"
        )
    };
    for (body, encoded) in [
        (
            format!("{PG}host = \"h\"\ndatabase = \"d\"\nuser = \"me%3Apw\"\n"),
            true,
        ),
        (
            format!("{PG}host = \"h\"\ndatabase = \"d\"\nuser = \"me:p%3Aw\"\n"),
            false,
        ),
        (ssh("\"a@i:22\", \"me%3apw@j:22\""), true),
        (ssh("\"me%3Apw@j:22\", \"me:pw@k:22\""), false),
        (
            "engine = \"mongodb\"\nuri = \"mongodb://me%3Apw@h:27017/d\"\n".to_owned(),
            true,
        ),
        (
            format!("{PG}host = \"u:pw@h\"\ndatabase = \"d\"\nuser = \"u\"\n"),
            false,
        ),
    ] {
        let fields = conn(&body).login_fields();
        let seen: Vec<bool> = fields.iter().map(|f| f.is_encoded()).collect();
        assert_eq!(seen, [encoded], "{body}");
    }
}

#[test]
fn a_login_field_never_holds_its_value() {
    let c = conn(&format!(
        "{PG}host = \"app:hunter2@db\"\ndatabase = \"d\"\nuser = \"a:hunter2\"\n"
    ));
    let debug = format!("{:?}", c.login_fields());
    assert!(
        debug.contains("host") && !debug.contains("hunter2"),
        "{debug}"
    );
}

#[test]
fn pins_and_bindings_keep_real_values() {
    let c = conn(&format!(
        "{PG}host = \"app:hunter2@db\"\ndatabase = \"d\"\nuser = \"a:hunter2\"\nproxy = {{ type = \"http\", host = \"u:hunter2@p\", port = 1, user = \"me\" }}\n"
    ));
    assert!(c.session_binding().contains("app:hunter2@db"));
    assert!(c.secret_pin().as_str().contains("a:hunter2"));
    assert_eq!(
        c.proxy().unwrap().login().as_deref(),
        Some("http://me@[u:hunter2@p]:1")
    );
}
