use std::path::{Path, PathBuf};
use std::time::Duration;

use super::because;
use crate::session::{
    AiAccessError, ConnectError, ConnectReason, HostKeyProblem, TlsSetting, io_cause,
};
use crate::{ConnectionConfig, HostKey, Workspace};

const CANARY: &str = "hunter2";
const KEY: &str =
    "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAICqzCt/eLjiYnme5P1CYozYfgd3otQ6E+HI5N0RPYe4m";

fn conn(body: &str) -> ConnectionConfig {
    let text = format!("dbento = 1\n[connections.pg]\nengine = \"postgres\"\n{body}\n");
    Workspace::from_text(PathBuf::from("/w"), Path::new("/w/dbento.toml"), &text)
        .unwrap_or_else(|e| panic!("{e}"))
        .declared("pg")
        .unwrap()
        .clone()
}

/// A connection whose user has a `:`, which is legal and may be a password.
fn unsure() -> ConnectionConfig {
    conn("host = \"h\"\ndatabase = \"d\"\nuser = \"app:hunter2\"")
}

fn plain() -> ConnectionConfig {
    conn("host = \"h\"\ndatabase = \"d\"\nuser = \"app\"")
}

fn auth(hop: Option<(usize, usize)>, missing: Vec<&'static str>) -> ConnectError {
    ConnectError::SshAuth {
        message: format!("could not sign in as o:{CANARY}@h:22; tried {CANARY}"),
        hop,
        missing,
    }
}

fn mongo(uri: &str) -> ConnectionConfig {
    let text = format!("dbento = 1\n[connections.m]\nengine = \"mongodb\"\nuri = \"{uri}\"\n");
    Workspace::from_text(PathBuf::from("/w"), Path::new("/w/dbento.toml"), &text)
        .unwrap()
        .declared("m")
        .unwrap()
        .clone()
}

/// Every variant, a password in each text a server, a driver or a field may have put there.
fn every_variant() -> Vec<ConnectError> {
    let c = || format!("said {CANARY}");
    let login = || format!("o:{CANARY}@h:22");
    let host = || format!("u:{CANARY}@h");
    let key = HostKey::from_openssh(&host(), 22, KEY)
        .unwrap()
        .with_via(vec![login()])
        .with_proxy_command(Some(format!("nc {CANARY}")));
    let mut all = vec![
        ConnectError::NotFound {
            path: format!("/w/md://u:{CANARY}@h").into(),
        },
        ConnectError::open(c()),
        ConnectError::Refused {
            address: format!("{}:5432", host()),
            message: c(),
        },
        ConnectError::Tls {
            host: host(),
            message: c(),
        },
        // Neither URL has the user and password that a MongoDB `uri` would be searched for.
        ConnectError::Tls {
            host: format!("postgres://{CANARY}@db/shop"),
            message: c(),
        },
        ConnectError::TlsFile {
            host: format!("jdbc:postgresql://db/shop?password={CANARY}"),
            setting: TlsSetting::Cert,
            path: "/w/none.pem".into(),
            reason: c(),
        },
        ConnectError::Tls {
            host: format!("mongodb://u%3A{CANARY}@h/d"),
            message: c(),
        },
        ConnectError::TlsFile {
            host: host(),
            setting: TlsSetting::Ca,
            path: format!("/w/x://u:{CANARY}@h").into(),
            reason: c(),
        },
        ConnectError::InvalidTimeout {
            timeout: Duration::ZERO,
        },
        ConnectError::Unsupported { reason: c() },
        ConnectError::LoginInField { field: "host" },
        ConnectError::SshConnect {
            address: login(),
            message: c(),
            cause: ConnectReason::Other,
        },
        auth(None, Vec::new()),
        ConnectError::SshUnsupported { message: c() },
        ConnectError::SshHostKeyUnknown {
            host: host(),
            port: 22,
            key,
        },
        ConnectError::SshHostKeyChanged {
            host: host(),
            port: 22,
            fingerprint: "SHA256:x".into(),
            file: "/k".into(),
            line: 1,
            problem: HostKeyProblem::Changed,
        },
        ConnectError::SshTunnel { message: c() },
        ConnectError::SshPromptUnavailable {
            login: login(),
            hop: None,
            tried: c(),
        },
        ConnectError::ProxyConnect {
            address: format!("{}:1", host()),
            message: c(),
            cause: ConnectReason::Other,
        },
        ConnectError::ProxyAuth {
            address: format!("{}:1", host()),
        },
        ConnectError::SshPromptCancelled {
            login: login(),
            hop: None,
        },
        ConnectError::SshPromptTimedOut {
            login: login(),
            hop: None,
        },
    ];
    all.extend(
        every_finding()
            .into_iter()
            .map(|error| ConnectError::AiAccess { error }),
    );
    all
}

fn every_finding() -> Vec<AiAccessError> {
    use AiAccessError as A;
    let c = || format!("x{CANARY}");
    vec![
        A::MissingColumn { column: c() },
        A::NotATable {
            column: c(),
            object: c(),
        },
        A::Superuser {
            column: c(),
            role: c(),
            remedy: c(),
        },
        A::ServerFiles {
            column: c(),
            role: c(),
            server_role: c(),
            remedy: c(),
        },
        A::CreateRole {
            column: c(),
            role: c(),
            remedy: c(),
        },
        A::ColumnPrivilege {
            column: c(),
            role: c(),
            table: c(),
            remedy: c(),
        },
        A::View {
            column: c(),
            role: c(),
            view: c(),
            remedy: c(),
        },
        A::Routine {
            column: c(),
            role: c(),
            routine: c(),
            remedy: c(),
        },
        A::ExtendedStats {
            column: c(),
            table: c(),
            remedy: c(),
        },
        A::GeneratedColumn {
            column: c(),
            generated: c(),
            remedy: c(),
        },
        A::UnseenColumn {
            column: c(),
            remedy: c(),
        },
        A::ServerPrivilege {
            column: c(),
            role: c(),
            privilege: c(),
            remedy: c(),
        },
        A::HandlerRead {
            column: c(),
            role: c(),
            table: c(),
            remedy: c(),
        },
        A::Histogram {
            column: c(),
            table: c(),
            remedy: c(),
        },
        A::DatabasePrivilege {
            column: c(),
            role: c(),
            privilege: c(),
            remedy: c(),
        },
        A::DatabaseSetting {
            column: c(),
            database: c(),
            setting: c(),
            remedy: c(),
        },
        A::CopiedColumn {
            column: c(),
            copy: c(),
            remedy: c(),
        },
        A::CheckFailed { message: c() },
    ]
}

#[test]
fn no_variant_keeps_its_message() {
    // A ProxyCommand can repeat the SSH user alone, so that one is flagged here too.
    let conn = conn(
        "host = \"h\"\ndatabase = \"d\"\nuser = \"app:hunter2\"\nssh = { host = \"b\", user = \"o:hunter2\" }",
    );
    for e in every_variant() {
        let kind = std::mem::discriminant(&e);
        let shown = e.withheld(&conn);
        assert_eq!(std::mem::discriminant(&shown), kind, "{shown}");
        let texts = format!("{shown}\n{shown:?}");
        assert!(!texts.contains(CANARY), "{texts}");
        // A session opened inside another passes the gate twice.
        let twice = shown.clone().withheld(&conn);
        assert_eq!(format!("{twice:?}"), format!("{shown:?}"));
    }
}

#[test]
fn an_unflagged_error_reads_as_before() {
    let conn = plain();
    for e in every_variant() {
        let before = format!("{e}\n{e:?}");
        let after = e.withheld(&conn);
        assert_eq!(format!("{after}\n{after:?}"), before);
    }
}

#[test]
fn each_withheld_text_reads_as_planned() {
    const W: &str = "The error message is withheld, because `user` may hold a password.";
    let conn = unsure();
    let c = || CANARY.to_owned();
    let cases = [
        (
            ConnectError::open(c()),
            "cannot open the database: could not connect. W",
        ),
        (
            ConnectError::Refused {
                address: "h:5432".into(),
                message: c(),
            },
            "cannot open the database: nothing accepts connections there. W",
        ),
        (
            ConnectError::Tls {
                host: "h".into(),
                message: c(),
            },
            "TLS with h failed: could not connect. W",
        ),
        (
            ConnectError::TlsFile {
                host: "h".into(),
                setting: TlsSetting::Ca,
                path: "/w/ca.pem".into(),
                reason: c(),
            },
            "TLS with h failed: tls_ca file /w/ca.pem: the file could not be used. W",
        ),
        (
            ConnectError::SshConnect {
                address: "b:22".into(),
                message: c(),
                cause: ConnectReason::Other,
            },
            "cannot reach the SSH server b:22: could not connect. W",
        ),
        (
            ConnectError::SshConnect {
                address: "o:hunter2@b:22".into(),
                message: c(),
                cause: ConnectReason::Other,
            },
            "cannot reach the SSH server (withheld):22: could not connect. W",
        ),
        (
            ConnectError::ProxyConnect {
                address: "[::1]:1".into(),
                message: c(),
                cause: ConnectReason::Other,
            },
            "cannot reach the database through the proxy [::1]:1: could not connect. W",
        ),
        (
            ConnectError::SshTunnel { message: c() },
            "the SSH server would not open the way to the database. W",
        ),
        (
            ConnectError::Unsupported { reason: c() },
            "unsupported: the connection needs something Dbento can't do. W",
        ),
        (
            ConnectError::SshUnsupported { message: c() },
            "SSH: the connection needs something Dbento can't do. W",
        ),
        (
            ConnectError::AiAccess {
                error: AiAccessError::View {
                    column: c(),
                    role: c(),
                    view: c(),
                    remedy: c(),
                },
            },
            "a hidden column is readable through a view. W",
        ),
    ];
    for (e, expected) in cases {
        let shown = e.withheld(&conn);
        assert_eq!(shown.to_string(), expected.replace('W', W));
        if let ConnectError::AiAccess { error } = &shown {
            assert_eq!(error.remedy(), None);
        }
    }
    // MongoDB puts its whole `uri` where the others put a host.
    let tls = ConnectError::Tls {
        host: "mongodb://u%3Ahunter2@h/d".into(),
        message: c(),
    };
    assert_eq!(
        tls.withheld(&mongo("mongodb://u%3Ahunter2@h/d"))
            .to_string(),
        "TLS with mongodb://(withheld)@h/d failed: could not connect. The error message is withheld, because `uri` may hold a password."
    );
    let sure = conn_with_database();
    assert_eq!(
        ConnectError::open(c()).withheld(&sure).to_string(),
        "cannot open the database: could not connect. The error message is withheld, because `database` looks like it holds a login. Correct that field to see it."
    );
    assert_eq!(
        ConnectError::LoginInField { field: "host" }.to_string(),
        "not connected: `host` looks like it holds a login. Keep only the address there; a password belongs in the keychain, never in dbento.toml."
    );
}

fn conn_with_database() -> ConnectionConfig {
    conn("host = \"h\"\ndatabase = \"u:hunter2@h\"\nuser = \"app\"")
}

#[test]
fn a_withheld_sign_in_names_the_jump_host_and_the_secret() {
    let conn = unsure();
    let hop = auth(Some((1, 2)), vec!["--ssh-password"]).withheld(&conn);
    assert_eq!(
        hop.to_string(),
        "SSH login failed: on jump host 1 of 2, the error message is withheld, because `user` may hold a password. To store the SSH password, run `dbento secret set --ssh-password --jump 1 pg`"
    );
    let server = auth(None, vec!["--ssh-password", "--ssh-key-passphrase"]).withheld(&conn);
    assert_eq!(
        server.to_string(),
        "SSH login failed: the error message is withheld, because `user` may hold a password. To store the SSH password, run `dbento secret set pg --ssh-password`. To store the SSH key passphrase, run `dbento secret set pg --ssh-key-passphrase`"
    );
}

#[test]
fn a_folder_withholds_no_error() {
    let conn = conn("host = \"h\"\ndatabase = \"d\"\nuser = \"app\"\nfolder = \"Clients: a@b\"");
    assert_eq!(conn.login_fields().len(), 1);
    for e in every_variant() {
        let before = format!("{e:?}");
        assert_eq!(format!("{:?}", e.withheld(&conn)), before);
    }
}

#[test]
fn a_reason_is_as_sure_as_its_field() {
    let all = conn(
        "host = \"u:hunter2@h\"\ndatabase = \"u:hunter2@h\"\nuser = \"a:b\"\nai = { user = \"a:b\" }\nssh = { host = \"u:hunter2@h\", user = \"a:b\", jump = [\"a:b@j\"], identity_file = \"x://u:hunter2@h\" }",
    );
    let fields = all.login_fields();
    assert!(fields.len() == 8, "{fields:?}");
    for field in fields {
        let sure = because(field.key()).contains("looks like it holds a login");
        assert_eq!(sure, field.is_sure(), "{field:?}");
        let fix = because(field.key()).ends_with("Correct that field to see it.");
        assert_eq!(fix, field.is_sure(), "{field:?}");
    }
    let [field] = mongo("mongodb://a%3Ab@h/d").login_fields()[..] else {
        panic!("one field");
    };
    assert!(!field.is_sure() && because(field.key()).contains("may hold a password"));
}

/// Each error that carries a cause, with `cause` in it and a password in its text.
fn with_cause(cause: ConnectReason) -> [ConnectError; 3] {
    let message = || format!("said {CANARY}");
    [
        ConnectError::Open {
            message: message(),
            cause,
        },
        ConnectError::SshConnect {
            address: "b:22".into(),
            message: message(),
            cause,
        },
        ConnectError::ProxyConnect {
            address: "p:1".into(),
            message: message(),
            cause,
        },
    ]
}

#[test]
fn an_error_without_a_cause_is_other() {
    assert_eq!(ConnectReason::default(), ConnectReason::Other);
    let e = ConnectError::open("words");
    assert!(
        matches!(&e, ConnectError::Open { message, cause: ConnectReason::Other } if message == "words"),
        "{e:?}"
    );
}

/// Each cause with what an error says for it, and what one about a proxy says.
fn every_cause() -> [(ConnectReason, &'static str, &'static str); 9] {
    const UNKNOWN: &str = "could not connect.";
    let after = Duration::from_secs(10);
    [
        (ConnectReason::Other, UNKNOWN, UNKNOWN),
        (
            ConnectReason::TimedOut { after },
            "the server did not answer within 10 s.",
            "the proxy did not answer within 10 s.",
        ),
        (
            ConnectReason::HostNotFound,
            "the host name could not be looked up.",
            "the proxy's host name could not be looked up.",
        ),
        (
            ConnectReason::NothingListens,
            "nothing accepts connections there.",
            "nothing accepts connections at the proxy.",
        ),
        (
            ConnectReason::LoginRefused,
            "the server refused the login.",
            UNKNOWN,
        ),
        (
            ConnectReason::NoDatabase,
            "the database does not exist.",
            UNKNOWN,
        ),
        (
            ConnectReason::DatabaseNotOpened,
            "the server could not open the database: it may not exist, be offline, or be closed to this login.",
            UNKNOWN,
        ),
        (
            ConnectReason::TooManyConnections,
            "too many connections are open.",
            UNKNOWN,
        ),
        (
            ConnectReason::SshSettings,
            "the SSH settings could not be read.",
            UNKNOWN,
        ),
    ]
}

#[test]
fn each_cause_has_its_sentence() {
    const W: &str = "The error message is withheld, because `user` may hold a password.";
    for (cause, sentence, of_proxy) in every_cause() {
        let shown = with_cause(cause).map(|e| e.withheld(&unsure()).to_string());
        assert_eq!(
            shown,
            [
                format!("cannot open the database: {sentence} {W}"),
                format!("cannot reach the SSH server b:22: {sentence} {W}"),
                format!("cannot reach the database through the proxy p:1: {of_proxy} {W}"),
            ]
        );
    }
}

#[test]
fn an_unflagged_error_never_shows_its_cause() {
    let other = with_cause(ConnectReason::Other);
    for (e, other) in with_cause(ConnectReason::LoginRefused)
        .into_iter()
        .zip(other)
    {
        assert_eq!(e.withheld(&plain()).to_string(), other.to_string());
    }
}

#[tokio::test]
async fn a_lookup_of_an_invalid_name_is_host_not_found() {
    let e = tokio::net::TcpStream::connect(("dbento.invalid", 1))
        .await
        .expect_err("the name is reserved");
    assert_eq!(io_cause(&e), ConnectReason::HostNotFound, "{e:?}");
}

#[cfg(windows)]
#[test]
fn the_windows_lookup_codes_are_host_not_found() {
    for code in 11001..=11004 {
        let e = std::io::Error::from_raw_os_error(code);
        assert_eq!(io_cause(&e), ConnectReason::HostNotFound, "{code}");
    }
    let e = std::io::Error::from_raw_os_error(11005);
    assert_eq!(io_cause(&e), ConnectReason::Other);
}

#[test]
fn a_custom_io_error_is_other() {
    let e = std::io::Error::other("failed to lookup address information: connection refused");
    assert_eq!(io_cause(&e), ConnectReason::Other);
    let e = std::io::Error::from_raw_os_error(i32::MAX);
    assert_eq!(io_cause(&e), ConnectReason::Other, "an unknown OS code");
}
