//! `dbento query` through an HTTP CONNECT proxy, its password from the environment, and the
//! `--proxy-password` flag's refusals. The keychain is off throughout.
use crate::common::{dbento, write_tree};
use dbento_testkit::{ConnectProxy, SECRET_VAR};

const PW: &str = "cli-proxy-Pw";

fn toml(db: &dbento_testkit::PgDb, proxy_port: u16) -> String {
    format!(
        "dbento = 1\n{}",
        db.connection_toml(
            "pg",
            &format!(
                "[connections.pg.proxy]\ntype = \"http\"\nhost = \"127.0.0.1\"\nport = {proxy_port}\nuser = \"alice\"\n"
            )
        )
    )
}

fn query(dir: &std::path::Path, db_password: &str, proxy_pw: Option<&str>) -> std::process::Output {
    let mut cmd = dbento();
    cmd.current_dir(dir)
        .env("DBENTO_TEST_NO_KEYCHAIN", "1")
        .env(SECRET_VAR, db_password)
        .env_remove("DBENTO_PROXY_PASSWORD_PG");
    if let Some(pw) = proxy_pw {
        cmd.env("DBENTO_PROXY_PASSWORD_PG", pw);
    }
    cmd.args(["query", "pg", "SELECT 41 + 1", "--format", "json"])
        .output()
        .unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_query_goes_through_the_proxy_with_the_password_from_the_env() {
    let db = dbento_testkit::pg_db().await;
    let proxy = ConnectProxy::start(Some(("alice", PW)), &[]).await;
    let ws = write_tree(&[("dbento.toml", toml(&db, proxy.port()).as_str())]);
    let out = tokio::task::spawn_blocking({
        let dir = ws.path().to_owned();
        let pw = db.password().to_owned();
        move || query(&dir, &pw, Some(PW))
    })
    .await
    .unwrap();
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(String::from_utf8_lossy(&out.stdout).contains("42"));
    let want = format!("{}:{}", db.host(), db.port());
    let t = proxy.targets();
    assert!(!t.is_empty() && t.iter().all(|t| *t == want), "{t:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_missing_proxy_password_says_how_to_set_one_and_never_echoes_it() {
    let db = dbento_testkit::pg_db().await;
    let proxy = ConnectProxy::start(Some(("alice", PW)), &[]).await;
    let ws = write_tree(&[("dbento.toml", toml(&db, proxy.port()).as_str())]);
    let out = tokio::task::spawn_blocking({
        let dir = ws.path().to_owned();
        let pw = db.password().to_owned();
        move || query(&dir, &pw, None)
    })
    .await
    .unwrap();
    assert_ne!(out.status.code(), Some(0));
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains(&format!(
            "the proxy 127.0.0.1:{} refused the login",
            proxy.port()
        )),
        "{err}"
    );
    assert!(
        err.contains("dbento secret set pg --proxy-password")
            && err.contains("DBENTO_PROXY_PASSWORD_PG"),
        "{err}"
    );
    assert!(!err.contains(PW));
}

#[test]
fn proxy_password_takes_no_other_slot_and_no_value() {
    let ws = write_tree(&[(
        "dbento.toml",
        "dbento = 1\n[connections.pg]\nengine = \"postgres\"\nhost = \"h\"\ndatabase = \"d\"\nuser = \"u\"\n[connections.pg.proxy]\ntype = \"http\"\nhost = \"p\"\nport = 1\nuser = \"alice\"\n",
    )]);
    for args in [
        &["secret", "set", "pg", "--proxy-password", "--tls-key"][..],
        &["secret", "set", "pg", "--proxy-password", "--jump", "1"][..],
        &["secret", "set", "pg", "--proxy-password", "hunter2"][..],
    ] {
        let out = dbento()
            .current_dir(ws.path())
            .env("DBENTO_TEST_NO_KEYCHAIN", "1")
            .args(args)
            .write_stdin("")
            .output()
            .unwrap();
        assert_ne!(out.status.code(), Some(0), "{args:?}");
        assert!(
            !String::from_utf8_lossy(&out.stderr).contains("hunter2"),
            "{args:?}"
        );
    }
}
