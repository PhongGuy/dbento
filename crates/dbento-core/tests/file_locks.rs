//! A look at a database file this process has open must not cost the session its file locks.
//!
//! Closing any descriptor of a file drops every POSIX lock the process holds on it, and a lock
//! never conflicts inside its own process, so each check is made from a child process.
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

#[cfg(feature = "duckdb")]
use crate::support::Cell;
use crate::support::run;
use dbento_core::{
    FileKind, Limits, Session, SessionOptions, connect, file_session_dir, file_workspace,
    holds_database, probe_writable, sniff,
};

/// What the child does to the file; unset, the child's test returns at once.
const ACT: &str = "DBENTO_TEST_LOCKS_ACT";
const FILE: &str = "DBENTO_TEST_LOCKS_FILE";
/// Marks the child's one answer among the test harness's own lines.
const SAID: &str = "CHILD-SAID ";
const HANG: Duration = Duration::from_secs(60);

/// Every way Dbento looks at a file by its path before opening it.
#[derive(Debug, Clone, Copy)]
enum Look {
    Sniff,
    Holds,
    Probe,
}
use Look::{Holds, Probe, Sniff};

impl Look {
    fn at(self, file: &Path, kind: FileKind) {
        match self {
            Sniff => assert_eq!(sniff(file).unwrap(), kind, "the look reads the file"),
            Holds => assert!(holds_database(file), "the look reads the file"),
            // Refused for a file open read-only here, which is an answer too.
            Probe => drop(probe_writable(file, kind)),
        }
    }
}

struct Db {
    dir: tempfile::TempDir,
    file: PathBuf,
    kind: FileKind,
}

impl Db {
    fn lite(setup: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let file = std::fs::canonicalize(dir.path()).unwrap().join("app.db");
        let c = rusqlite::Connection::open(&file).unwrap();
        c.execute_batch(setup).unwrap();
        Self {
            dir,
            file,
            kind: FileKind::Sqlite,
        }
    }

    #[cfg(feature = "duckdb")]
    fn duck(setup: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let file = std::fs::canonicalize(dir.path())
            .unwrap()
            .join("app.duckdb");
        duck_open(&file).unwrap().execute_batch(setup).unwrap();
        Self {
            dir,
            file,
            kind: FileKind::Duckdb,
        }
    }

    async fn session(&self, read_only: bool) -> Session {
        let state = file_session_dir(&self.dir.path().join("files"), &self.file);
        let ws = file_workspace(&self.file, self.kind, read_only, state).unwrap();
        connect(&ws, &ws.connections()[0], None, SessionOptions::default())
            .await
            .unwrap()
    }

    fn beside(&self, end: &str) -> PathBuf {
        let mut name = self.file.clone().into_os_string();
        name.push(end);
        name.into()
    }

    /// Runs `act` on the file in a process of its own and returns what it said.
    fn child(&self, act: &str) -> String {
        let out = self.dir.path().join("child.out");
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(["file_locks::child_acts_on_the_file"])
            .args(["--exact", "--nocapture", "--test-threads=1"])
            .env(ACT, act)
            .env(FILE, &self.file)
            .stdin(Stdio::null())
            .stdout(std::fs::File::create(&out).unwrap())
            .spawn()
            .unwrap();
        let deadline = Instant::now() + HANG;
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break status;
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                panic!("the child did not end in time");
            }
            std::thread::sleep(Duration::from_millis(10));
        };
        let said = std::fs::read_to_string(&out).unwrap();
        assert!(status.success(), "{act}: {status}: {said}");
        let at = said.find(SAID).expect("the child's answer") + SAID.len();
        said[at..].lines().next().unwrap().to_owned()
    }
}

#[cfg(feature = "duckdb")]
fn duck_open(file: &Path) -> Result<duckdb::Connection, duckdb::Error> {
    let home = file.parent().unwrap().join("duck-home");
    let cfg = duckdb::Config::default()
        .enable_autoload_extension(false)?
        .with("home_directory", home.to_str().unwrap())?
        .access_mode(duckdb::AccessMode::ReadWrite)?;
    duckdb::Connection::open_with_flags(file, cfg)
}

/// Another program at the file: `lite:` or `duck:`, then the SQL. A statement that answers
/// says its first value.
#[test]
fn child_acts_on_the_file() {
    let Some(act) = std::env::var_os(ACT) else {
        return;
    };
    let act = act.into_string().unwrap();
    let file = PathBuf::from(std::env::var_os(FILE).unwrap());
    let said = match act.split_once(':').unwrap() {
        ("lite", sql) => lite_act(&file, sql).map_err(|e| e.to_string()),
        #[cfg(feature = "duckdb")]
        ("duck", sql) => duck_open(&file)
            .and_then(|c| c.execute_batch(sql))
            .map(|()| "ok".to_owned())
            .map_err(|e| e.to_string()),
        #[cfg(feature = "duckdb")]
        ("duck?", sql) => duck_open(&file)
            .and_then(|c| c.query_row(sql, [], |r| r.get::<_, String>(0)))
            .map_err(|e| e.to_string()),
        // Reading the head in the test's own process would drop the locks under test.
        ("head", _) => Ok(format!("{:?}", &std::fs::read(&file).unwrap()[..16])),
        ("cap", _) => Ok(cap_act()),
        other => panic!("{other:?}"),
    };
    let said = said.unwrap_or_else(|e| format!("refused: {}", e.replace('\n', " ")));
    println!("\n{SAID}{said}");
}

/// Runs `sql`; its last statement's first value, or "ok" when it has none.
fn lite_act(file: &Path, sql: &str) -> Result<String, rusqlite::Error> {
    use rusqlite::fallible_iterator::FallibleIterator as _;
    let c = rusqlite::Connection::open(file)?;
    c.busy_timeout(Duration::ZERO)?;
    let mut said = "ok".to_owned();
    let mut batch = rusqlite::Batch::new(&c, sql);
    while let Some(mut stmt) = batch.next()? {
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            said = match row.get_ref(0)? {
                rusqlite::types::ValueRef::Integer(i) => i.to_string(),
                rusqlite::types::ValueRef::Text(t) => String::from_utf8_lossy(t).into_owned(),
                other @ (rusqlite::types::ValueRef::Null
                | rusqlite::types::ValueRef::Real(_)
                | rusqlite::types::ValueRef::Blob(_)) => format!("{other:?}"),
            };
        }
    }
    Ok(said)
}

/// Looks at more databases than can be kept, in a process of its own: other tests' looks and
/// sessions would fill and drain the same table.
fn cap_act() -> String {
    let db = Db::lite(LITE);
    let at = |n: usize| db.dir.path().join(format!("{n}.db"));
    for n in 0..64 {
        std::fs::copy(&db.file, at(n)).unwrap();
    }
    let plain = db.dir.path().join("notes.txt");
    std::fs::write(&plain, "just notes").unwrap();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let s = rt.block_on(db.session(false));
    for n in 0..64 {
        assert!(!holds_database(&plain), "below the cap, after {n}");
        Sniff.at(&at(n), db.kind);
    }
    let refused = sniff(&db.file).unwrap_err();
    let shown = format!("cannot read {}: {FULL}", db.file.display());
    assert_eq!(refused.to_string(), shown, "the whole advice is shown");
    assert!(holds_database(&plain), "a save must not replace it unseen");
    for look in [Sniff, Holds] {
        look.at(&at(3), db.kind);
    }
    rt.block_on(s.close()).unwrap();
    let deadline = Instant::now() + HANG;
    while holds_database(&plain) {
        assert!(
            Instant::now() < deadline,
            "the last session drains the table"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    Sniff.at(&db.file, db.kind);
    "ok".to_owned()
}

async fn all_ok(s: &mut Session, sql: &str) {
    for r in run(s, sql, Limits::default()).await {
        r.unwrap_or_else(|e| panic!("{sql:?}: {e}"));
    }
}

#[cfg(feature = "duckdb")]
async fn first(s: &mut Session, sql: &str) -> Cell {
    let ran = run(s, sql, Limits::default()).await.pop().unwrap().unwrap();
    ran.rows.into_iter().next().unwrap().remove(0)
}

/// For each look, on a file and session of its own: `act` is refused before it, and the looks
/// after which the same act was let through are returned.
async fn let_through(
    fresh: impl Fn() -> Db,
    read_only: bool,
    held: &str,
    act: &str,
    looks: &[Look],
) -> Vec<String> {
    let mut open = Vec::new();
    for look in looks {
        let db = fresh();
        let mut s = db.session(read_only).await;
        all_ok(&mut s, held).await;
        let before = db.child(act);
        assert!(before.starts_with("refused"), "control: {before}");
        look.at(&db.file, db.kind);
        let after = db.child(act);
        println!("{look:?}: before {before:?}, after {after:?}");
        if !after.starts_with("refused") {
            open.push(format!("{look:?}: {after}"));
        }
    }
    open
}

const NONE: [String; 0] = [];
const FULL: &str = "too many database files are in use; close all file connections, then try again";
const LITE: &str = "CREATE TABLE t(a INTEGER); INSERT INTO t VALUES (1);";
const LITE_WAL: &str =
    "PRAGMA journal_mode = WAL; CREATE TABLE t(a INTEGER); INSERT INTO t VALUES (1);";
const LITE_INSERT: &str = "lite:INSERT INTO t VALUES (99)";
const LITE_LEAVE_WAL: &str = "lite:PRAGMA journal_mode = DELETE";

#[tokio::test]
async fn a_look_keeps_the_write_lock_of_a_sqlite_transaction() {
    let held = "BEGIN IMMEDIATE; INSERT INTO t VALUES (2)";
    let open = let_through(|| Db::lite(LITE), false, held, LITE_INSERT, &[Sniff, Holds]).await;
    assert_eq!(open, NONE);
}

#[tokio::test]
async fn a_look_keeps_an_idle_wal_session_on_its_wal() {
    let held = "SELECT * FROM t";
    let looks = [Sniff, Holds];
    let open = let_through(|| Db::lite(LITE_WAL), false, held, LITE_LEAVE_WAL, &looks).await;
    assert_eq!(open, NONE);
}

#[tokio::test]
async fn a_look_keeps_a_wal_transaction_on_its_wal() {
    let held = "BEGIN IMMEDIATE; INSERT INTO t VALUES (2)";
    let looks = [Sniff, Holds];
    let open = let_through(|| Db::lite(LITE_WAL), false, held, LITE_LEAVE_WAL, &looks).await;
    assert_eq!(open, NONE);
}

/// The probe opens through SQLite itself, which knows of the session's locks.
#[tokio::test]
async fn a_write_probe_keeps_the_locks_of_a_sqlite_session() {
    let held = "BEGIN IMMEDIATE; INSERT INTO t VALUES (2)";
    let open = let_through(|| Db::lite(LITE), false, held, LITE_INSERT, &[Probe]).await;
    assert_eq!(open, NONE);
    let open = let_through(|| Db::lite(LITE_WAL), false, held, LITE_LEAVE_WAL, &[Probe]).await;
    assert_eq!(open, NONE);
}

/// SQLite spills pages of a new database before its first one, so the file starts with zeros.
#[tokio::test]
async fn a_look_keeps_the_lock_on_a_new_database_that_has_no_header_yet() {
    for look in [Sniff, Holds] {
        let db = Db::lite("");
        assert_eq!(std::fs::metadata(&db.file).unwrap().len(), 0, "control");
        let mut s = db.session(false).await;
        let insert = lite_rows("us");
        let held = format!("PRAGMA cache_size = 5; BEGIN; {WIDE} {insert}");
        all_ok(&mut s, &held).await;
        assert_eq!(db.child("head:"), format!("{:?}", [0; 16]), "control");
        let before = db.child("lite:CREATE TABLE theirs(a)");
        assert!(before.starts_with("refused"), "control: {before}");
        match look {
            Holds => assert!(!holds_database(&db.file), "no header"),
            Sniff | Probe => assert!(sniff(&db.file).is_err(), "no header"),
        }
        let after = db.child("lite:CREATE TABLE theirs(a)");
        assert!(after.starts_with("refused"), "{look:?}: {after}");
    }
}

/// A WAL session's write lock is on the -shm file, not on the database.
#[tokio::test]
async fn a_look_at_the_shm_file_keeps_the_write_lock_of_a_wal_transaction() {
    for look in [Sniff, Holds] {
        let db = Db::lite(LITE_WAL);
        let mut s = db.session(false).await;
        all_ok(&mut s, "BEGIN IMMEDIATE; INSERT INTO t VALUES (2)").await;
        let before = db.child(LITE_INSERT);
        assert!(before.starts_with("refused"), "control: {before}");
        let shm = db.beside("-shm");
        match look {
            Holds => assert!(!holds_database(&shm), "no database"),
            Sniff | Probe => assert!(sniff(&shm).is_err(), "no database"),
        }
        let after = db.child(LITE_INSERT);
        assert!(after.starts_with("refused"), "{look:?}: {after}");
    }
}

#[test]
fn past_the_cap_a_look_is_refused_and_a_save_is_too() {
    assert_eq!(Db::lite(LITE).child("cap:"), "ok");
}

#[test]
fn a_look_at_a_fifo_or_a_directory_fails_at_once() {
    let dir = tempfile::tempdir().unwrap();
    let pipe = dir.path().join("pipe.db");
    let made = Command::new("mkfifo").arg(&pipe).status().unwrap();
    assert!(made.success(), "mkfifo");
    let (tx, rx) = std::sync::mpsc::channel();
    let (looked, folder) = (pipe.clone(), dir.path().to_owned());
    std::thread::spawn(move || {
        for path in [looked, folder] {
            let said = sniff(&path).unwrap_err().to_string();
            tx.send((said, holds_database(&path))).unwrap();
        }
    });
    let next = || rx.recv_timeout(HANG).expect("a look that blocks");
    let says = |path: &Path, why: &str| format!("cannot read {}: {why}", path.display());
    assert_eq!(next(), (says(&pipe, "not a regular file"), false));
    let why = "Is a directory (os error 21)";
    assert_eq!(next(), (says(dir.path(), why), false));
}

/// Another program that only reads leaves the WAL file alone while a session is on it.
#[tokio::test]
async fn a_reader_beside_a_looked_at_wal_session_leaves_the_wal_and_its_rows() {
    let db = Db::lite(LITE_WAL);
    let mut s = db.session(false).await;
    all_ok(&mut s, "INSERT INTO t VALUES (2)").await;
    assert_eq!(db.child("lite:SELECT count(*) FROM t"), "2");
    assert!(db.beside("-wal").exists(), "control: the WAL stays");
    Sniff.at(&db.file, db.kind);
    assert_eq!(db.child("lite:SELECT count(*) FROM t"), "2");
    let wal = db.beside("-wal").exists();
    all_ok(&mut s, "INSERT INTO t VALUES (3)").await;
    let seen = db.child("lite:SELECT count(*) FROM t");
    assert_eq!((wal, seen.as_str()), (true, "3"), "(WAL kept, rows seen)");
    s.close().await.unwrap();
}

/// The kernel's own list of the locks this process holds on `file`.
#[cfg(target_os = "linux")]
fn locks_on(file: &Path) -> Vec<String> {
    use std::os::unix::fs::MetadataExt as _;
    let inode = format!(":{}", std::fs::metadata(file).unwrap().ino());
    let me = std::process::id().to_string();
    // Fields: number, kind, mode, access, pid, device:inode, start, end.
    std::fs::read_to_string("/proc/locks")
        .unwrap()
        .lines()
        .map(|l| l.split_whitespace().collect::<Vec<_>>())
        .filter(|f| f.get(4) == Some(&me.as_str()) && f.get(5).is_some_and(|i| i.ends_with(&inode)))
        .map(|f| [f[3], f[6], f[7]].join(" "))
        .collect()
}

/// A recent SQLite notices a WAL session without its lock on the database file, an older one
/// in another program does not, so the lock itself is checked.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_look_keeps_the_database_file_lock_of_a_wal_session() {
    for look in [Probe, Sniff, Holds] {
        let db = Db::lite(LITE_WAL);
        let mut s = db.session(false).await;
        all_ok(&mut s, "SELECT * FROM t").await;
        let before = locks_on(&db.file);
        assert!(!before.is_empty(), "control: the session holds a lock");
        look.at(&db.file, db.kind);
        assert_eq!(locks_on(&db.file), before, "{look:?}");
    }
}

const WIDE: &str = "CREATE TABLE t(who TEXT, n INTEGER, pad TEXT); CREATE INDEX i ON t(pad, n);";

fn lite_rows(who: &str) -> String {
    format!(
        "INSERT INTO t WITH RECURSIVE r(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM r \
         WHERE x < 500) SELECT '{who}', x, printf('{who}%0200d', x) FROM r"
    )
}

/// The file's health and each writer's row count, as a later program finds them.
fn lite_state(db: &Db) -> [String; 3] {
    [
        db.child("lite:PRAGMA integrity_check(1)"),
        db.child("lite:SELECT count(*) FROM t NOT INDEXED WHERE who = 'us'"),
        db.child("lite:SELECT count(*) FROM t NOT INDEXED WHERE who = 'them'"),
    ]
}

/// The rows a writer is owed: all of them once its write was acknowledged, else none.
fn owed(said: &str) -> String {
    if said == "ok" { "500" } else { "0" }.to_owned()
}

#[tokio::test]
async fn two_sqlite_writers_after_a_look_lose_nothing() {
    let db = Db::lite(WIDE);
    let mut s = db.session(false).await;
    all_ok(&mut s, &format!("BEGIN IMMEDIATE; {}", lite_rows("us"))).await;
    Sniff.at(&db.file, db.kind);
    let them = db.child(&format!("lite:{}", lite_rows("them")));
    let commit = run(&mut s, "COMMIT", Limits::default()).await.remove(0);
    let us = commit.map_or_else(|e| e.to_string(), |_| "ok".to_owned());
    let _ = s.close().await;
    let state = lite_state(&db);
    println!("them {them:?}, us {us:?}, state {state:?}");
    assert_eq!(state, ["ok".to_owned(), owed(&us), owed(&them)]);
}

#[tokio::test]
async fn two_wal_writers_after_a_look_lose_nothing() {
    let db = Db::lite(&format!("PRAGMA journal_mode = WAL; {WIDE}"));
    let mut s = db.session(false).await;
    all_ok(&mut s, "SELECT count(*) FROM t").await;
    Sniff.at(&db.file, db.kind);
    // A reader comes and goes first, then both sides write in turn.
    db.child("lite:SELECT count(*) FROM t");
    let ours = run(&mut s, &lite_rows("us"), Limits::default())
        .await
        .remove(0);
    let us = ours.map_or_else(|e| e.to_string(), |_| "ok".to_owned());
    let them = db.child(&format!("lite:{}", lite_rows("them")));
    let _ = s.close().await;
    let state = lite_state(&db);
    println!("them {them:?}, us {us:?}, state {state:?}");
    assert_eq!(state, ["ok".to_owned(), owed(&us), owed(&them)]);
}

#[cfg(feature = "duckdb")]
mod duck {
    use super::{Db, Holds, NONE, Probe, Sniff, first, let_through, owed};
    use crate::support::{run, text};
    use dbento_core::Limits;

    const DUCK: &str = "CREATE TABLE t(a INTEGER); INSERT INTO t VALUES (1)";
    const DUCK_INSERT: &str = "duck:INSERT INTO t VALUES (99)";

    #[tokio::test]
    async fn a_look_keeps_the_lock_of_a_writable_duckdb_session() {
        let looks = [Sniff, Holds];
        let open = let_through(|| Db::duck(DUCK), false, "SELECT 1", DUCK_INSERT, &looks).await;
        assert_eq!(open, NONE);
    }

    #[tokio::test]
    async fn a_look_keeps_the_lock_of_a_read_only_duckdb_session() {
        let looks = [Sniff, Holds];
        let open = let_through(|| Db::duck(DUCK), true, "SELECT 1", DUCK_INSERT, &looks).await;
        assert_eq!(open, NONE);
    }

    /// The probe goes through the registry, which never opens a file it already has.
    #[tokio::test]
    async fn a_write_probe_keeps_the_lock_of_a_duckdb_session() {
        for read_only in [false, true] {
            let held = "SELECT 1";
            let open = let_through(|| Db::duck(DUCK), read_only, held, DUCK_INSERT, &[Probe]).await;
            assert_eq!(open, NONE, "read_only = {read_only}");
        }
    }

    fn rows(who: &str) -> String {
        format!("INSERT INTO t SELECT '{who}', range, repeat('{who}', 50) FROM range(500)")
    }

    #[tokio::test]
    async fn two_duckdb_writers_after_a_look_lose_nothing() {
        let db = Db::duck("CREATE TABLE t(who TEXT, n INTEGER, pad TEXT)");
        let mut s = db.session(false).await;
        assert_eq!(first(&mut s, "SELECT count(*) FROM t").await, text("0"));
        Sniff.at(&db.file, db.kind);
        let them = db.child(&format!("duck:{}", rows("them")));
        let ours = run(&mut s, &rows("us"), Limits::default()).await.remove(0);
        let us = ours.map_or_else(|e| e.to_string(), |_| "ok".to_owned());
        let closed = s.close().await;
        let count = |who: &str| {
            db.child(&format!(
                "duck?:SELECT count(pad)::VARCHAR FROM t WHERE who = '{who}'"
            ))
        };
        let state = [count("us"), count("them")];
        println!("them {them:?}, us {us:?}, close {closed:?}, state {state:?}");
        assert_eq!(state, [owed(&us), owed(&them)]);
    }
}
