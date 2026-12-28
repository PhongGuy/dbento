//! One database file without a workspace: the header sniff, the one-connection workspace,
//! the write probe, and the engine behaviour the unlock relies on.
use std::path::{Path, PathBuf};

use crate::support::{run, text};
use dbento_core::file_look::{Header, header};
use dbento_core::{
    ASSOCIATED_EXTENSIONS, ExecuteError, FileKind, FileOpenError, Limits, Session, SessionOptions,
    Workspace, connect, file_session_dir, file_workspace, probe_writable, sniff,
};

fn sqlite_file(path: &Path, setup: &str) {
    rusqlite::Connection::open(path)
        .unwrap()
        .execute_batch(setup)
        .unwrap();
}
#[cfg(feature = "duckdb")]
fn duck_file(path: &Path, setup: &str) {
    let home = path.parent().unwrap().join("duck-home");
    let cfg = duckdb::Config::default()
        .enable_autoload_extension(false)
        .unwrap()
        .with("home_directory", home.to_str().unwrap())
        .unwrap();
    duckdb::Connection::open_with_flags(path, cfg)
        .unwrap()
        .execute_batch(setup)
        .unwrap();
}
fn canonical(p: &Path) -> PathBuf {
    std::fs::canonicalize(p).unwrap()
}
fn vdir(tmp: &Path, file: &Path) -> PathBuf {
    file_session_dir(&tmp.join("files"), file)
}
async fn session(ws: &Workspace) -> Session {
    connect(ws, &ws.connections()[0], None, SessionOptions::default())
        .await
        .unwrap()
}
fn name_of(file: &Path) -> String {
    let c = canonical(file);
    let ws = file_workspace(&c, FileKind::Sqlite, true, vdir(file.parent().unwrap(), &c)).unwrap();
    ws.connections()[0].name().to_owned()
}

#[test]
fn a_sqlite_header_is_sqlite_whatever_the_extension() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("data.bin");
    sqlite_file(&p, "CREATE TABLE t(a)");
    assert_eq!(sniff(&p).unwrap(), FileKind::Sqlite);
}

#[cfg(feature = "duckdb")]
#[test]
fn a_duckdb_file_carries_its_magic_at_offset_eight() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("data.db");
    duck_file(&p, "CREATE TABLE t(a INTEGER)");
    let head = std::fs::read(&p).unwrap();
    assert_eq!(&head[8..12], b"DUCK", "the measured DuckDB magic");
    assert_eq!(sniff(&p).unwrap(), FileKind::Duckdb);
}

#[test]
fn a_sql_file_is_a_script_in_any_case() {
    let d = tempfile::tempdir().unwrap();
    for name in ["a.sql", "B.SQL", "c.Sql"] {
        let p = d.path().join(name);
        std::fs::write(&p, "SELECT 1").unwrap();
        assert_eq!(sniff(&p).unwrap(), FileKind::Script, "{name}");
    }
}

#[test]
fn an_empty_file_is_sqlite_only_for_sqlite_extensions() {
    let d = tempfile::tempdir().unwrap();
    for (name, sqlite) in [
        ("a.sqlite", true),
        ("a.sqlite3", true),
        ("a.db", true),
        ("b.DB", true),
        ("a.txt", false),
        ("noext", false),
    ] {
        let p = d.path().join(name);
        std::fs::write(&p, b"").unwrap();
        match sniff(&p) {
            Ok(FileKind::Sqlite) => assert!(sqlite, "{name} is no SQLite name"),
            Err(FileOpenError::NotADatabase { path }) => {
                assert!(!sqlite, "{name} should be SQLite");
                assert_eq!(path, p);
            }
            other => panic!("{name}: {other:?}"),
        }
    }
}

#[test]
fn text_and_random_bytes_are_not_a_database() {
    let d = tempfile::tempdir().unwrap();
    let noise: Vec<u8> = (0..4096u32)
        .map(|i| (i.wrapping_mul(2_654_435_761) >> 13) as u8)
        .collect();
    for (name, bytes) in [
        ("notes.txt", b"just some notes, not a database".to_vec()),
        ("noise.db", noise),
        ("short.sqlite", b"SQLit".to_vec()),
    ] {
        let p = d.path().join(name);
        std::fs::write(&p, bytes).unwrap();
        let e = sniff(&p).unwrap_err();
        assert!(
            matches!(e, FileOpenError::NotADatabase { .. }),
            "{name}: {e:?}"
        );
        assert_eq!(
            e.to_string(),
            format!("{} is not a SQLite or DuckDB database", p.display())
        );
    }
}

#[test]
fn a_missing_file_is_not_found() {
    let d = tempfile::tempdir().unwrap();
    let e = sniff(&d.path().join("gone.db")).unwrap_err();
    assert!(matches!(e, FileOpenError::NotFound { .. }), "{e:?}");
}

#[test]
fn each_file_gets_its_own_session_dir_under_the_root() {
    let root = Path::new("/state/files");
    let a = file_session_dir(root, Path::new("/data/a.db"));
    assert_eq!(
        a,
        root.join("9d7df3c041746a5d3c1d1b3ed2e55064f808a09c977a04306dead37d8d55948f"),
        "sha256 of the path's bytes"
    );
    assert_ne!(
        a,
        file_session_dir(root, Path::new("/data/b.db")),
        "another file, another dir"
    );
}

#[tokio::test]
async fn a_sqlite_file_opens_read_only_through_the_engine() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("app.sqlite");
    sqlite_file(&p, "CREATE TABLE t(a INTEGER); INSERT INTO t VALUES (1)");
    let c = canonical(&p);
    let dir = vdir(d.path(), &c);
    let ws = file_workspace(&c, FileKind::Sqlite, true, dir.clone()).unwrap();
    assert_eq!(ws.dir(), dir.as_path());
    assert!(!dir.exists(), "building the workspace creates nothing");
    let conn = &ws.connections()[0];
    assert_eq!(
        (ws.connections().len(), conn.name(), conn.read_only()),
        (1, "app", true)
    );
    assert_eq!(conn.file_path(), Some(c.as_path()));
    let mut s = session(&ws).await;
    assert!(s.is_read_only(), "the session is read-only");
    let r = run(&mut s, "INSERT INTO t VALUES (2)", Limits::default()).await;
    assert!(r[0].is_err(), "the engine refuses the write");
    let got = run(&mut s, "SELECT count(*) FROM t", Limits::default())
        .await
        .remove(0)
        .unwrap();
    assert_eq!(got.rows, [vec![text("1")]]);
    s.close().await.unwrap();
}

#[tokio::test]
async fn a_writable_file_workspace_writes() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("app.sqlite");
    sqlite_file(&p, "CREATE TABLE t(a INTEGER)");
    let c = canonical(&p);
    probe_writable(&c, FileKind::Sqlite).unwrap();
    let ws = file_workspace(&c, FileKind::Sqlite, false, vdir(d.path(), &c)).unwrap();
    let mut s = session(&ws).await;
    let r = run(&mut s, "INSERT INTO t VALUES (2)", Limits::default()).await;
    assert!(r.iter().all(Result::is_ok), "the write goes through");
    s.close().await.unwrap();
}

#[tokio::test]
async fn quotes_backslashes_and_a_file_uri_name_stay_a_plain_path() {
    let d = tempfile::tempdir().unwrap();
    for (name, conn) in [
        ("it's \"quoted\" \\ back.sqlite", "it-s--quoted----back"),
        ("file:evil.db", "file-evil"),
    ] {
        let p = d.path().join(name);
        sqlite_file(&p, "CREATE TABLE t(a INTEGER); INSERT INTO t VALUES (5)");
        let c = canonical(&p);
        let ws = file_workspace(&c, FileKind::Sqlite, true, vdir(d.path(), &c)).unwrap();
        assert_eq!(ws.connections()[0].name(), conn);
        let mut s = session(&ws).await;
        let got = run(&mut s, "SELECT a FROM t", Limits::default())
            .await
            .remove(0)
            .unwrap();
        assert_eq!(got.rows, [vec![text("5")]], "{name}");
        s.close().await.unwrap();
    }
    assert!(!d.path().join("evil.db").exists(), "no URI was followed");
}

#[test]
fn the_connection_name_is_the_slugged_stem() {
    let d = tempfile::tempdir().unwrap();
    for (name, want) in [
        ("my db (copy).sqlite", "my-db--copy-"),
        ("données.db", "donn-es"),
    ] {
        let p = d.path().join(name);
        sqlite_file(&p, "CREATE TABLE t(a)");
        assert_eq!(name_of(&p), want);
    }
}

#[cfg(unix)]
#[test]
fn a_non_utf8_path_is_refused() {
    use std::os::unix::ffi::OsStrExt as _;
    let d = tempfile::tempdir().unwrap();
    let p = d
        .path()
        .join(std::ffi::OsStr::from_bytes(b"bad\xffname.sqlite"));
    sqlite_file(&p, "CREATE TABLE t(a)");
    let e = file_workspace(&p, FileKind::Sqlite, true, vdir(d.path(), &p)).unwrap_err();
    assert!(matches!(e, FileOpenError::NonUtf8Path { .. }), "{e:?}");
}

#[test]
fn a_script_is_no_database_workspace() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("a.sql");
    std::fs::write(&p, "SELECT 1").unwrap();
    let e = file_workspace(&p, FileKind::Script, true, vdir(d.path(), &p)).unwrap_err();
    assert!(matches!(e, FileOpenError::NotADatabase { .. }), "{e:?}");
}

// Measures the Unknown: does a non-root read-write open of a 0444 file report read-only?
#[cfg(unix)]
#[test]
fn a_write_protected_sqlite_file_fails_the_probe() {
    use std::os::unix::fs::PermissionsExt as _;
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("app.sqlite");
    sqlite_file(&p, "CREATE TABLE t(a)");
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o444)).unwrap();
    let rw = rusqlite::Connection::open_with_flags(&p, rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE)
        .unwrap();
    assert!(
        rw.is_readonly(rusqlite::MAIN_DB).unwrap(),
        "SQLite degrades the open to read-only"
    );
    drop(rw);
    let e = probe_writable(&canonical(&p), FileKind::Sqlite).unwrap_err();
    assert!(matches!(e, FileOpenError::WriteProtected { .. }), "{e:?}");
    assert_eq!(
        e.to_string(),
        format!("{} is write-protected", canonical(&p).display())
    );
}

// Measures the Unknown: once every session on the file is closed, a writable open succeeds.
#[cfg(feature = "duckdb")]
#[tokio::test]
async fn a_duckdb_file_unlocks_once_every_session_closed() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("app.duckdb");
    duck_file(&p, "CREATE TABLE t(a INTEGER); INSERT INTO t VALUES (1)");
    let c = canonical(&p);
    let dir = vdir(d.path(), &c);
    let ro = file_workspace(&c, FileKind::Duckdb, true, dir.clone()).unwrap();
    let (mut a, b) = (session(&ro).await, session(&ro).await);
    assert!(run(&mut a, "INSERT INTO t VALUES (2)", Limits::default()).await[0].is_err());
    match probe_writable(&c, FileKind::Duckdb) {
        Err(FileOpenError::Open { message }) => assert!(
            message.contains("already open read-only in this process"),
            "{message}"
        ),
        other => panic!("{other:?}"),
    }
    a.close().await.unwrap();
    b.close().await.unwrap();
    probe_writable(&c, FileKind::Duckdb).unwrap();
    let rw = file_workspace(&c, FileKind::Duckdb, false, dir).unwrap();
    let mut s = session(&rw).await;
    let r = run(
        &mut s,
        "INSERT INTO t VALUES (2); SELECT count(*) FROM t",
        Limits::default(),
    )
    .await;
    assert_eq!(r[1].as_ref().unwrap().rows, [vec![text("2")]]);
    s.close().await.unwrap();
}

// Measures the Unknown: a read-only (Locked) open of a file with a pending WAL.
#[cfg(feature = "duckdb")]
#[tokio::test]
async fn a_duckdb_file_with_a_pending_wal_opens_read_only() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("app.duckdb");
    duck_file(
        &p,
        "PRAGMA disable_checkpoint_on_shutdown; SET checkpoint_threshold = '1GB'; \
         CREATE TABLE t(a INTEGER); INSERT INTO t VALUES (7)",
    );
    assert!(
        d.path().join("app.duckdb.wal").exists(),
        "the setup leaves a pending WAL"
    );
    let c = canonical(&p);
    let ws = file_workspace(&c, FileKind::Duckdb, true, vdir(d.path(), &c)).unwrap();
    let mut s = session(&ws).await;
    let got = run(&mut s, "SELECT a FROM t", Limits::default())
        .await
        .remove(0)
        .unwrap();
    assert_eq!(got.rows, [vec![text("7")]]);
    s.close().await.unwrap();
}

#[test]
fn a_database_header_is_found_whatever_the_name() {
    let d = tempfile::tempdir().unwrap();
    let lite = d.path().join("looks.sql");
    sqlite_file(&lite, "CREATE TABLE t(a)");
    assert_eq!(header(&lite).unwrap(), Some(Header::Sqlite));
    let duck = d.path().join("duck.sql");
    let mut bytes = vec![0u8; 8];
    bytes.extend_from_slice(b"DUCK");
    bytes.resize(64, 0);
    std::fs::write(&duck, bytes).unwrap();
    assert_eq!(header(&duck).unwrap(), Some(Header::Duckdb));
    let text = d.path().join("q.sql");
    std::fs::write(&text, "SELECT 1").unwrap();
    assert_eq!(header(&text).unwrap(), None);
    std::fs::write(d.path().join("empty.db"), b"").unwrap();
    let empty = header(&d.path().join("empty.db")).unwrap();
    assert_eq!(empty, None, "an empty file holds nothing");
    assert!(header(&d.path().join("gone.db")).is_err());
}

const SCHEMA_WRITE: &str =
    "PRAGMA writable_schema = ON; UPDATE sqlite_schema SET sql = sql WHERE name = 't'";

fn untrusted() -> SessionOptions {
    #[allow(clippy::field_reassign_with_default)] // non_exhaustive: no struct-update literal
    let o = {
        let mut o = SessionOptions::default();
        o.untrusted_file = true;
        o
    };
    o
}

#[test]
fn the_associated_extensions_are_six_and_only_duckdb_needs_duckdb() {
    let got: Vec<(&str, bool)> = ASSOCIATED_EXTENSIONS
        .iter()
        .map(|e| (e.extension, e.needs_duckdb))
        .collect();
    assert_eq!(
        got,
        [
            ("sqlite", false),
            ("sqlite3", false),
            ("db", false),
            ("db3", false),
            ("duckdb", true),
            ("sql", false)
        ]
    );
}

#[tokio::test]
async fn an_untrusted_file_session_distrusts_the_schema_locked_and_unlocked() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("app.sqlite");
    sqlite_file(&p, "CREATE TABLE t(a INTEGER)");
    let c = canonical(&p);
    for read_only in [true, false] {
        let ws = file_workspace(&c, FileKind::Sqlite, read_only, vdir(d.path(), &c)).unwrap();
        let mut s = connect(&ws, &ws.connections()[0], None, untrusted())
            .await
            .unwrap();
        let got = run(&mut s, "PRAGMA trusted_schema", Limits::default())
            .await
            .remove(0)
            .unwrap();
        assert_eq!(got.rows, [vec![text("0")]], "read_only = {read_only}");
        s.close().await.unwrap();
    }
}

#[tokio::test]
async fn an_untrusted_file_session_refuses_schema_writes() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("app.sqlite");
    sqlite_file(&p, "CREATE TABLE t(a INTEGER)");
    let c = canonical(&p);
    let ws = file_workspace(&c, FileKind::Sqlite, false, vdir(d.path(), &c)).unwrap();
    let mut s = connect(&ws, &ws.connections()[0], None, untrusted())
        .await
        .unwrap();
    let r = run(&mut s, SCHEMA_WRITE, Limits::default()).await;
    assert_eq!(
        r.len(),
        2,
        "the pragma runs and the update stops the script"
    );
    let Err(e) = &r[1] else {
        panic!("defensive mode lets the schema be written");
    };
    assert!(e.to_string().contains("may not be modified"), "{e}");
    s.close().await.unwrap();
}

#[tokio::test]
async fn a_workspace_connection_keeps_sqlites_defaults() {
    let fx = crate::support::sqlite_fixture("CREATE TABLE t(a INTEGER)", "");
    let mut s = fx.session(SessionOptions::default()).await;
    let got = run(&mut s, "PRAGMA trusted_schema", Limits::default())
        .await
        .remove(0)
        .unwrap();
    assert_eq!(got.rows, [vec![text("1")]]);
    let r = run(&mut s, SCHEMA_WRITE, Limits::default()).await;
    let errors: Vec<String> = r
        .iter()
        .filter_map(|x| x.as_ref().err())
        .map(ToString::to_string)
        .collect();
    assert!(errors.is_empty(), "{errors:?}");
    s.close().await.unwrap();
}

/// A file from elsewhere stays distrusted: a script that comes with it may not lift that.
#[tokio::test]
async fn an_untrusted_file_session_keeps_trusted_schema_off() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("app.sqlite");
    sqlite_file(&p, "CREATE TABLE t(a INTEGER)");
    let c = canonical(&p);
    let ws = file_workspace(&c, FileKind::Sqlite, false, vdir(d.path(), &c)).unwrap();
    let mut s = connect(&ws, &ws.connections()[0], None, untrusted())
        .await
        .unwrap();
    let off = "PRAGMA trusted_schema";
    for sql in [
        "PRAGMA trusted_schema = ON",
        "PRAGMA trusted_schema = 1",
        "PRAGMA trusted_schema = 2",
        "PRAGMA trusted_schema = 0x1",
        "PRAGMA trusted_schema = +1",
        "PRAGMA trusted_schema = 'on'",
        "PRAGMA trusted_schema(yes)",
        "PRAGMA trusted_schema = true",
        "pragma main.\"Trusted_Schema\" = ON",
        "\u{feff}PRAGMA/**/trusted_schema = full",
        "EXPLAIN PRAGMA trusted_schema = ON",
        "SELECT 1; PRAGMA trusted_schema = ON",
    ] {
        let last = run(&mut s, sql, Limits::default()).await.pop().unwrap();
        let after = run(&mut s, off, Limits::default()).await.remove(0).unwrap();
        assert_eq!(after.rows, [vec![text("0")]], "{sql:?}");
        assert!(
            matches!(&last, Err(ExecuteError::Unsupported { reason })
                if reason.contains("views and triggers")),
            "{sql:?}: {:?}",
            last.err()
        );
    }
    for sql in ["0", "OFF", "false", "'No'"].map(|v| format!("PRAGMA trusted_schema = {v}")) {
        let last = run(&mut s, &sql, Limits::default()).await.pop().unwrap();
        assert!(last.is_ok(), "{sql}: {:?}", last.err());
    }
    s.close().await.unwrap();
}

/// The user's own connection to a file they trust keeps SQLite's setting in their hands.
#[tokio::test]
async fn a_workspace_connection_may_set_trusted_schema() {
    let fx = crate::support::sqlite_fixture("CREATE TABLE t(a INTEGER)", "");
    let mut s = fx.session(SessionOptions::default()).await;
    for (value, want) in [("OFF", "0"), ("ON", "1")] {
        let sql = format!("PRAGMA trusted_schema = {value}; PRAGMA trusted_schema");
        let last = run(&mut s, &sql, Limits::default()).await.pop().unwrap();
        assert_eq!(last.unwrap().rows, [vec![text(want)]], "{value}");
    }
}
