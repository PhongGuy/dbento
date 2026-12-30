//! A login typed into a plain field: refused where it can never connect, and otherwise kept out of
//! every connect error.

use std::path::{Path, PathBuf};

use crate::support::{pg_fixture, run};
use dbento_core::{
    ConnectError, HintAudience, Limits, MemoryEnvTargets, MemoryStore, Secret, Session,
    SessionOptions, SshChainCheck, SshEnv, SshHome, SshSecrets, StatePaths, Workspace, connect,
    probe_host_key, proxy_secret_for, release_secret, resolve_ssh, secret_hint_for,
    ssh_channel_check,
};
use dbento_testkit::{closed_port, mysql_db, pg_db};

const CANARY: &str = "hunter2";

fn workspace(body: &str) -> Workspace {
    let text = format!("dbento = 1\n[connections.c]\n{body}\n");
    Workspace::from_text(PathBuf::from("/w"), Path::new("/w/dbento.toml"), &text)
        .unwrap_or_else(|e| panic!("{body}: {e}"))
}

async fn open(ws: &Workspace, opts: SessionOptions) -> Result<Session, ConnectError> {
    connect(ws, ws.declared("c").unwrap(), None, opts).await
}

fn failed(opened: Result<Session, ConnectError>) -> ConnectError {
    let e = opened.err().expect("nothing to connect to");
    let texts = format!("{e}\n{e:?}");
    assert!(!texts.contains(CANARY), "{texts}");
    e
}

#[test]
fn a_flagged_host_opens_no_socket() {
    // A runtime without its I/O and time drivers panics at the first socket or timer.
    let bare = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let server = "host = \"app:hunter2@127.0.0.1\"\nsecret = \"none\"";
    let proxied = "host = \"127.0.0.1\"\nuser = \"u\"\ndatabase = \"d\"\nproxy = { type = \"http\", host = \"me:hunter2@127.0.0.1\", port = 1 }";
    for (body, refused) in [
        (
            format!("engine = \"postgres\"\n{server}\nuser = \"u\"\ndatabase = \"d\""),
            "host",
        ),
        (
            format!("engine = \"mysql\"\n{server}\nuser = \"u\""),
            "host",
        ),
        (
            format!("engine = \"mssql\"\n{server}\nuser = \"u\"\ntls = \"off\""),
            "host",
        ),
        (format!("engine = \"redis\"\n{server}"), "host"),
        (
            format!(
                "engine = \"surrealdb\"\n{server}\nnamespace = \"n\"\ndatabase = \"d\"\ntls = \"off\""
            ),
            "host",
        ),
        (format!("engine = \"postgres\"\n{proxied}"), "proxy.host"),
    ] {
        let ws = workspace(&body);
        let e = failed(bare.block_on(open(&ws, SessionOptions::default())));
        assert!(
            matches!(e, ConnectError::LoginInField { field } if field == refused),
            "{body}: {e:?}"
        );
    }
}

/// Corrects each refused host and expects the environment's password to go to the corrected one.
#[tokio::test]
async fn a_refused_host_leaves_no_trace_once_corrected() {
    let direct = |host: &str| format!("host = \"{host}\"");
    let proxied = |host: &str| {
        format!(
            "host = \"db\"\nproxy = {{ type = \"http\", host = \"{host}\", port = 1, user = \"p\" }}"
        )
    };
    let tunnelled = |host: &str| format!("host = \"db\"\nssh = {{ host = \"{host}\" }}");
    type Way<'a> = &'a dyn Fn(&str) -> String;
    let ways: [(&str, Way); 3] = [
        ("host", &direct),
        ("proxy.host", &proxied),
        ("ssh.host", &tunnelled),
    ];
    let env = |v: &str| v.starts_with("DBENTO_").then(|| "typed".to_owned());
    for (field, way) in ways {
        let at = |host| {
            workspace(&format!(
                "engine = \"postgres\"\nuser = \"me\"\ndatabase = \"shop\"\n{}",
                way(host)
            ))
        };
        let (store, targets) = (MemoryStore::new(), MemoryEnvTargets::new());
        let secrets = |ws: &Workspace| {
            let conn = ws.declared("c").unwrap();
            release_secret(ws, conn, &store, &env, &targets).map(drop)?;
            proxy_secret_for(ws, conn, &store, &env, &targets).map(drop)
        };
        let flagged = at("me:hunter2@db");
        secrets(&flagged).unwrap();
        if field != "ssh.host" {
            let e = failed(open(&flagged, SessionOptions::default()).await);
            assert!(
                matches!(e, ConnectError::LoginInField { field: f } if f == field),
                "{e:?}"
            );
        }
        let conn = flagged.declared("c").unwrap();
        for audience in [HintAudience::Cli, HintAudience::App, HintAudience::Ai] {
            // A password stored now would be bound to the host that is about to change.
            let hint = secret_hint_for(&flagged, conn, &store, audience);
            assert_eq!(hint, None, "{field}");
        }
        secrets(&at("db2")).unwrap_or_else(|e| panic!("{field}: {e}"));
        assert!(
            secrets(&at("db3")).is_err(),
            "{field}: the corrected host is recorded"
        );
        // Once a real host is known, the refusal still names the field and not the variable.
        if field != "ssh.host" {
            secrets(&flagged).unwrap();
        }
    }
}

#[test]
fn a_flagged_host_behind_ssh_or_a_proxy_hints_at_no_password() {
    for way in [
        "ssh = { host = \"b\" }",
        "proxy = { type = \"http\", host = \"p\", port = 1 }",
    ] {
        let ws = workspace(&format!(
            "engine = \"postgres\"\nhost = \"me:hunter2@db\"\nuser = \"me\"\ndatabase = \"shop\"\n{way}"
        ));
        let conn = ws.declared("c").unwrap();
        let hint = secret_hint_for(&ws, conn, &MemoryStore::new(), HintAudience::Cli);
        assert_eq!(hint, None, "{way}");
    }
}

#[tokio::test]
async fn a_flagged_host_behind_ssh_is_not_refused() {
    let (home, state) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let mut opts = SessionOptions::default();
    opts.ssh_env = Some(SshEnv::new(
        SshHome::new(home.path(), "tester"),
        StatePaths::in_dir(state.path()).ssh_known_hosts,
    ));
    let port = closed_port();
    let flagged =
        "engine = \"postgres\"\nhost = \"app:hunter2@db\"\nuser = \"u\"\ndatabase = \"d\"";
    let tunnelled = workspace(&format!(
        "{flagged}\nssh = {{ host = \"127.0.0.1\", port = {port}, user = \"u\" }}"
    ));
    let e = failed(open(&tunnelled, opts).await);
    assert_eq!(
        e.to_string(),
        format!(
            "cannot reach the SSH server 127.0.0.1:{port}: nothing accepts connections there. The error message is withheld, because `host` looks like it holds a login. Correct that field to see it."
        )
    );
    let proxied = workspace(&format!(
        "{flagged}\nproxy = {{ type = \"http\", host = \"127.0.0.1\", port = {port} }}"
    ));
    let e = failed(open(&proxied, SessionOptions::default()).await);
    assert_eq!(
        e.to_string(),
        format!(
            "cannot reach the database through the proxy 127.0.0.1:{port}: nothing accepts connections at the proxy. The error message is withheld, because `host` looks like it holds a login. Correct that field to see it."
        )
    );
}

#[cfg(unix)]
#[tokio::test]
async fn a_socket_folder_with_a_login_in_it_is_not_refused() {
    let ws = workspace(
        "engine = \"postgres\"\nhost = \"//app:hunter2@db\"\nuser = \"u\"\ndatabase = \"d\"",
    );
    let e = failed(open(&ws, SessionOptions::default()).await);
    assert!(!matches!(e, ConnectError::LoginInField { .. }), "{e:?}");
}

#[cfg(unix)]
#[tokio::test]
async fn a_file_named_like_a_url_still_opens() {
    let dir = tempfile::tempdir().unwrap();
    let name = "md://app:hunter2@h";
    let text = format!("dbento = 1\n[connections.c]\nengine = \"sqlite\"\npath = \"{name}\"\n");
    std::fs::write(dir.path().join("dbento.toml"), text).unwrap();
    let ws = Workspace::open(dir.path()).unwrap();
    let missing = failed(open(&ws, SessionOptions::default()).await);
    assert_eq!(
        missing.to_string(),
        "database file (withheld) does not exist"
    );
    std::fs::create_dir(dir.path().join("md:")).unwrap();
    std::fs::write(dir.path().join("md:/app:hunter2@h"), "").unwrap();
    open(&ws, SessionOptions::default())
        .await
        .expect("such a file can exist");
}

#[tokio::test]
async fn a_70_byte_user_cut_by_postgres_does_not_leak() {
    let db = pg_db().await;
    // The server cuts a name at 63 bytes, so its message would not hold the text as written.
    let user = format!("app:{}", CANARY.repeat(10));
    let user = &user[..70];
    let ws = workspace(&format!(
        "engine = \"postgres\"\nhost = \"{}\"\nport = {}\nuser = \"{user}\"\ndatabase = \"{}\"\ntls = \"off\"",
        db.host(),
        db.port(),
        db.database()
    ));
    let opened = connect(
        &ws,
        ws.declared("c").unwrap(),
        Some(Secret::new("wrong")),
        SessionOptions::default(),
    );
    assert_eq!(
        failed(opened.await).to_string(),
        "cannot open the database: the server refused the login. The error message is withheld, because `user` may hold a password."
    );
}

#[tokio::test]
async fn a_refused_login_is_named_for_a_flagged_user() {
    let (pg, my) = tokio::join!(pg_db(), mysql_db());
    // The user exists, as MySQL asks an unknown one for a sign-in method the driver may not have.
    let user = my.login("app:hunter2").await;
    let servers = [
        ("postgres", pg.host(), pg.port(), pg.database()),
        ("mysql", my.host(), my.port(), my.database()),
    ];
    for (engine, host, port, database) in servers {
        let ws = workspace(&format!(
            "engine = \"{engine}\"\nhost = \"{host}\"\nport = {port}\nuser = \"{user}\"\ndatabase = \"{database}\"\ntls = \"off\""
        ));
        let conn = ws.declared("c").unwrap();
        let wrong = Some(Secret::new("wrong"));
        let e = failed(connect(&ws, conn, wrong, SessionOptions::default()).await);
        assert_eq!(
            e.to_string(),
            "cannot open the database: the server refused the login. The error message is withheld, because `user` may hold a password.",
            "{engine}"
        );
    }
}

#[tokio::test]
async fn a_legal_colon_user_connects() {
    let fx = pg_fixture("").await;
    let user = fx.db.role("a:b", "LOGIN").await;
    let ws = workspace(&format!(
        "engine = \"postgres\"\nhost = \"{}\"\nport = {}\nuser = \"{user}\"\ndatabase = \"{}\"\ntls = \"off\"",
        fx.db.host(),
        fx.db.port(),
        fx.db.database()
    ));
    let secret = Some(Secret::new(fx.db.password()));
    let conn = ws.declared("c").unwrap();
    let mut s = connect(&ws, conn, secret, SessionOptions::default())
        .await
        .expect("a `:` is legal in a user");
    let r = run(&mut s, "SELECT current_user", Limits::default()).await;
    assert_eq!(
        r[0].as_ref().unwrap().rows[0][0],
        crate::support::text(&user)
    );
}

#[tokio::test]
async fn a_url_as_host_does_not_leak_from_a_tls_error() {
    for host in [
        "postgres://hunter2@db/shop",
        "jdbc:postgresql://db/shop?user=u&password=hunter2",
    ] {
        // The TLS file fails before the proxy is dialled.
        let ws = workspace(&format!(
            "engine = \"postgres\"\nhost = \"{host}\"\nuser = \"u\"\ndatabase = \"d\"\ntls_cert = \"none.pem\"\ntls_key = \"none.key\"\nproxy = {{ type = \"http\", host = \"127.0.0.1\", port = 1 }}"
        ));
        let e = failed(open(&ws, SessionOptions::default()).await);
        assert!(matches!(e, ConnectError::TlsFile { .. }), "{e:?}");
    }
}

#[test]
fn a_flagged_proxy_host_is_refused_on_every_way_to_an_ssh_server() {
    let (home, state) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let env = SshEnv::new(
        SshHome::new(home.path(), "tester"),
        StatePaths::in_dir(state.path()).ssh_known_hosts,
    );
    let ws = workspace(
        "engine = \"postgres\"\nhost = \"db\"\nuser = \"u\"\ndatabase = \"d\"\nssh = { host = \"127.0.0.1\", port = 1, user = \"u\" }\nproxy = { type = \"http\", host = \"me:hunter2@127.0.0.1\", port = 1 }",
    );
    let conn = ws.declared("c").unwrap();
    let secrets = SshSecrets::default();
    let resolved = resolve_ssh(conn, ws.dir(), env.home()).unwrap();
    // This runtime has no I/O and no timers, so a lookup or a dial panics.
    let bare = || {
        tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
    };
    let probed = bare().block_on(probe_host_key(&ws, conn, &env, &secrets));
    let checked = bare().block_on(ssh_channel_check(&ws, conn, &env, &secrets, "db", 1));
    let opened = bare().block_on(SshChainCheck::open(conn, &resolved, &env, &secrets));
    for e in [probed.err(), checked.err(), opened.err()] {
        assert!(
            matches!(
                e,
                Some(ConnectError::LoginInField {
                    field: "proxy.host"
                })
            ),
            "{e:?}"
        );
    }
}

#[tokio::test]
async fn unreadable_ssh_settings_are_named() {
    let (home, state) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    std::fs::create_dir(home.path().join(".ssh")).unwrap();
    std::fs::write(home.path().join(".ssh/config"), "Host b\n  Port hunter2\n").unwrap();
    let mut opts = SessionOptions::default();
    opts.ssh_env = Some(SshEnv::new(
        SshHome::new(home.path(), "tester"),
        StatePaths::in_dir(state.path()).ssh_known_hosts,
    ));
    let ws = workspace(
        "engine = \"postgres\"\nhost = \"db\"\nuser = \"app:hunter2\"\ndatabase = \"d\"\nssh = { host = \"b\" }",
    );
    assert_eq!(
        failed(open(&ws, opts).await).to_string(),
        "cannot reach the SSH server b: the SSH settings could not be read. The error message is withheld, because `user` may hold a password."
    );
}

/// How a connect to `port` with a flagged user fails.
async fn flagged_at(engine: &str, port: u16) -> String {
    let ws = workspace(&format!(
        "engine = \"{engine}\"\nhost = \"127.0.0.1\"\nport = {port}\nuser = \"app:hunter2\"\ndatabase = \"0\"\ntls = \"off\""
    ));
    let conn = ws.declared("c").unwrap();
    let secret = Some(Secret::new("pw"));
    failed(connect(&ws, conn, secret, SessionOptions::default()).await).to_string()
}

#[tokio::test]
async fn a_timeout_and_a_closed_port_are_named() {
    const W: &str = "The error message is withheld, because `user` may hold a password.";
    // It takes the connection into its backlog and never says a word.
    let silent = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = silent.local_addr().unwrap().port();
    let engines = ["postgres", "mysql", "redis"];
    let (pg, my, redis) = tokio::join!(
        flagged_at(engines[0], port),
        flagged_at(engines[1], port),
        flagged_at(engines[2], port)
    );
    for (engine, late) in engines.into_iter().zip([pg, my, redis]) {
        assert_eq!(
            late,
            format!("cannot open the database: the server did not answer within 10 s. {W}"),
            "{engine}"
        );
        assert_eq!(
            flagged_at(engine, closed_port()).await,
            format!("cannot open the database: nothing accepts connections there. {W}"),
            "{engine}"
        );
    }
}

#[cfg(feature = "mongodb")]
#[tokio::test]
async fn a_mongodb_login_is_refused_only_by_the_server() {
    use dbento_core::{HintAudience, MemoryStore, secret_hint_for};
    const W: &str = "The error message is withheld, because `uri` may hold a password.";
    let db = dbento_testkit::mongo_db().await;
    let uri = db.uri(dbento_testkit::MgUser::Anonymous);
    let uri = uri.replacen("mongodb://", "mongodb://app%3Ahunter2@", 1);
    let ws = workspace(&format!("engine = \"mongodb\"\nuri = \"{uri}\""));
    let conn = ws.declared("c").unwrap();
    let at = |secret| connect(&ws, conn, secret, SessionOptions::default());
    // Without a password the driver gives up by itself, and no login is sent.
    assert_eq!(
        failed(at(None).await).to_string(),
        format!("cannot open the database: could not connect. {W}")
    );
    assert_eq!(
        secret_hint_for(&ws, conn, &MemoryStore::new(), HintAudience::App).as_deref(),
        Some(
            "no password is saved for 'c': edit the connection to enter it, or set DBENTO_SECRET_C"
        )
    );
    assert_eq!(
        failed(at(Some(Secret::new("wrong"))).await).to_string(),
        format!("cannot open the database: the server refused the login. {W}")
    );
}
