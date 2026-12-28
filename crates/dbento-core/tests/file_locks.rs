//! A look at a database file this process has open must not cost the session its file locks.
//!
//! Closing any descriptor of a file drops every POSIX lock the process holds on it, and a lock
//! never conflicts inside its own process, so each check is made from a child process.
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

#[cfg(feature = "duckdb")]
use crate::support::Cell;
use crate::support::{csv_file, csv_request, run, sqlite_fixture};
use dbento_core::data_import::{
    CsvOptions, FileFormat, ImportError, ImportProgress, PreviewError, ReadError, json_layout,
    preview_file,
};
use dbento_core::file_look::header;
use dbento_core::import::datagrip::{DataGripOptions, read_datagrip};
use dbento_core::import::dbeaver::{DBeaverOptions, read_dbeaver};
use dbento_core::import::{Action, OnConflict, plan};
use dbento_core::snippet::{SnippetFileError, WorkspaceSnippets};
use dbento_core::{
    Engine, FileKind, LandError, Limits, QueryFileError, RelationRef, Session, SessionOptions,
    connect, file_session_dir, file_workspace, probe_writable, read_text_file, refuse_database,
    sniff,
};

/// What the child does to the file; unset, the child's test returns at once.
const ACT: &str = "DBENTO_TEST_LOCKS_ACT";
const FILE: &str = "DBENTO_TEST_LOCKS_FILE";
/// Marks the child's one answer among the test harness's own lines.
const SAID: &str = "CHILD-SAID ";
const HANG: Duration = Duration::from_secs(60);

/// Every way Dbento reads a file at a path someone chose.
#[derive(Debug, Clone, Copy)]
enum Look {
    Sniff,
    /// Its first bytes, as before a save replaces it.
    Head,
    Probe,
    /// The guess at a JSON file's layout.
    Layout,
    /// The import dialog's preview.
    Preview,
    /// A script or saved query.
    Script,
    /// The three below need the folders [`Db::script`] makes.
    DataGrip,
    DBeaver,
    Plan,
    /// A load of the workspace's snippet files, which needs the folder of [`Db::script`].
    Snippets,
}
use Look::{DBeaver, DataGrip, Head, Layout, Plan, Preview, Probe, Script, Sniff, Snippets};

/// The looks that take any file, whatever its folder.
const READS: [Look; 5] = [Sniff, Head, Layout, Preview, Script];

impl Look {
    fn at(self, file: &Path, kind: FileKind) {
        match self {
            Sniff => assert_eq!(sniff(file).unwrap(), kind, "the look reads the file"),
            Head => assert!(header(file).unwrap().is_some(), "the look reads the file"),
            // Refused for a file open read-only here, which is an answer too.
            Probe => drop(probe_writable(file, kind)),
            // Its answer hides a failed read, and a DuckDB file may start with any byte.
            Layout => drop(json_layout(file)),
            Preview => {
                let read = preview_file(file, &FileFormat::Csv(CsvOptions::default()), 5);
                let failed = matches!(read, Err(PreviewError::File(ReadError::Io(_))));
                assert!(!failed, "the look reads the file: {read:?}");
            }
            Script => {
                let read = read_text_file(file);
                let failed = matches!(read, Ok(None) | Err(QueryFileError::Io { .. }));
                assert!(!failed, "the look reads the file: {read:?}");
            }
            DataGrip => {
                let set = read_datagrip(root_of(file), &DataGripOptions::new()).unwrap();
                assert_eq!(set.queries().len(), 1, "the look reads the file");
            }
            DBeaver => {
                let read = read_dbeaver(root_of(file), &DBeaverOptions::new()).unwrap();
                assert_eq!(read.set().queries().len(), 1, "the look reads the file");
            }
            Plan => {
                let root = root_of(file);
                let set = read_datagrip(&root.join("from"), &DataGripOptions::new()).unwrap();
                let plan = plan(root, &set, OnConflict::Skip).unwrap();
                let [.., Action::CreateQuery { path, .. }] = plan.actions() else {
                    panic!("{:?}", plan.actions());
                };
                assert!(path.ends_with("app-2.sql"), "the look reads the file");
            }
            Snippets => {
                let loaded = WorkspaceSnippets::load(root_of(file));
                let [problem] = loaded.problems() else {
                    panic!("{:?}", loaded.problems());
                };
                let read = matches!(
                    problem.error(),
                    SnippetFileError::NotUtf8 | SnippetFileError::Hidden { .. }
                );
                assert!(read, "the look reads the file: {problem}");
            }
        }
    }
}

/// The project folder [`Db::script`] put `file` in.
fn root_of(file: &Path) -> &Path {
    file.parent().unwrap().parent().unwrap()
}

const DATAGRIP: &str = r#"<project version="4"><component name="DataSourceManagerImpl"><data-source source="LOCAL" name="lite" uuid="bbbbbbbb-0000-4000-8000-000000000001"><driver-ref>sqlite.xerial</driver-ref><jdbc-url>jdbc:sqlite:$PROJECT_DIR$/lite.db</jdbc-url></data-source></component></project>"#;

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

    /// A database named `app.sql` in `folder` of a DataGrip and DBeaver project, which is a
    /// workspace too; `from` is a DataGrip project whose query goes to the same name.
    fn script(folder: &str) -> Self {
        let mut db = Self::lite(LITE);
        let root = db.file.parent().unwrap().to_owned();
        for (rel, text) in [
            (".idea/dataSources.xml", DATAGRIP),
            (".dbeaver/data-sources.json", r#"{"connections": {}}"#),
            ("from/.idea/dataSources.xml", DATAGRIP),
            ("from/queries/app.sql", "select 1;\n"),
        ] {
            let path = root.join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }
        std::fs::create_dir(root.join(folder)).unwrap();
        let file = root.join(folder).join("app.sql");
        std::fs::rename(&db.file, &file).unwrap();
        db.file = file;
        db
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
        ("snippets", _) => Ok(snippets_cap_act()),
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
    let [datagrip, dbeaver] = ["queries", "Scripts"].map(Db::script);
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let s = rt.block_on(db.session(false));
    for n in 0..64 {
        let checked = refuse_database(&plain);
        assert!(checked.is_ok(), "below the cap, after {n}: {checked:?}");
        Sniff.at(&at(n), db.kind);
    }
    let refused = sniff(&db.file).unwrap_err();
    let shown = format!("cannot read {}: {FULL}", db.file.display());
    assert_eq!(refused.to_string(), shown, "the whole advice is shown");
    let refused = refuse_database(&plain).unwrap_err();
    assert!(
        matches!(refused, LandError::Unchecked { .. }),
        "a save must not replace it unseen: {refused:?}"
    );
    assert!(refused.to_string().ends_with(FULL), "{refused}");
    let refused = preview_file(&plain, &FileFormat::Csv(CsvOptions::default()), 5).unwrap_err();
    let shown = format!("the file could not be read: {FULL}");
    assert_eq!(refused.to_string(), shown, "an import says it too");
    let refused = read_text_file(&plain).unwrap_err().to_string();
    assert!(refused.ends_with(FULL), "a script says it too: {refused}");
    let refused = read_datagrip(root_of(&datagrip.file), &DataGripOptions::new()).unwrap_err();
    let refused = refused.to_string();
    assert!(
        refused.ends_with(FULL),
        "a DataGrip query says it too: {refused}"
    );
    let refused = read_dbeaver(root_of(&dbeaver.file), &DBeaverOptions::new()).unwrap_err();
    let refused = refused.to_string();
    assert!(
        refused.ends_with(FULL),
        "a DBeaver script says it too: {refused}"
    );
    for look in [Sniff, Head] {
        look.at(&at(3), db.kind);
    }
    rt.block_on(s.close()).unwrap();
    let deadline = Instant::now() + HANG;
    while refuse_database(&plain).is_err() {
        assert!(
            Instant::now() < deadline,
            "the last session drains the table"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    Sniff.at(&db.file, db.kind);
    "ok".to_owned()
}

/// Loads the most snippet files there may be, each of which could be a database, then loads
/// again with one descriptor left. In a process of its own, as [`cap_act`].
fn snippets_cap_act() -> String {
    let (db, other) = (Db::lite(LITE), Db::lite(LITE));
    let folder = |root: &Path| {
        let folder = root.join("snippets");
        std::fs::create_dir(&folder).unwrap();
        folder
    };
    let full = folder(db.dir.path());
    for n in 0..48 {
        std::fs::write(full.join(format!("s{n:02}.sql")), "S").unwrap();
    }
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let s = rt.block_on(db.session(false));
    let loaded = WorkspaceSnippets::load(db.dir.path());
    assert!(loaded.problems().is_empty(), "{:?}", loaded.problems());
    // 48 are kept. Fifteen databases later one place is left.
    for n in 0..15 {
        let at = other.dir.path().join(format!("{n}.db"));
        std::fs::copy(&other.file, &at).unwrap();
        Sniff.at(&at, other.kind);
    }
    let last = tempfile::tempdir().unwrap();
    let few = folder(last.path());
    for name in ["aa.sql", "bb.sql", "cc.sql"] {
        std::fs::write(few.join(name), "S").unwrap();
    }
    let loaded = WorkspaceSnippets::load(last.path());
    let [problem] = loaded.problems() else {
        panic!("{:?}", loaded.problems());
    };
    assert_eq!(problem.error(), &SnippetFileError::TooManyFiles, "it stops");
    assert_eq!(problem.file(), None, "and it is the folder's problem");
    let line = problem.to_string();
    assert!(
        line.starts_with("snippets/ was not fully loaded: too many"),
        "{line}"
    );
    let offered = |word| loaded.set().offers(Engine::Sqlite, word, true).len();
    assert_eq!(
        (offered("aa"), offered("bb"), offered("selw")),
        (1, 0, 1),
        "what was read stays"
    );
    rt.block_on(s.close()).unwrap();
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
    let open = let_through(|| Db::lite(LITE), false, held, LITE_INSERT, &READS).await;
    assert_eq!(open, NONE);
}

/// Projects and workspaces are read by the `.sql` name alone.
#[tokio::test]
async fn an_import_of_a_project_keeps_the_lock_of_a_database_named_sql() {
    let held = "BEGIN IMMEDIATE; INSERT INTO t VALUES (2)";
    for (folder, looks) in [
        ("queries", [DataGrip, Plan]),
        ("Scripts", [DBeaver, Script]),
    ] {
        let fresh = || Db::script(folder);
        let open = let_through(fresh, false, held, LITE_INSERT, &looks).await;
        assert_eq!(open, NONE);
    }
}

#[tokio::test]
async fn an_import_from_a_database_in_use_keeps_its_lock() {
    let db = Db::lite(LITE);
    let mut s = db.session(false).await;
    all_ok(&mut s, "BEGIN IMMEDIATE; INSERT INTO t VALUES (2)").await;
    let fx = sqlite_fixture("CREATE TABLE t(a TEXT)", "");
    let table = RelationRef::new("main", "t");
    let req = csv_request(db.file.clone(), table, &[(0, "a")]);
    let ran = fx.import(req, &ImportProgress::new()).await;
    let failed = matches!(ran, Err(ImportError::File(ReadError::Io(_))));
    assert!(!failed, "the run reads the file: {ran:?}");
    let after = db.child(LITE_INSERT);
    assert!(after.starts_with("refused"), "{after}");
}

#[tokio::test]
async fn a_look_through_a_hard_link_keeps_the_lock() {
    let db = Db::lite(LITE);
    let link = db.dir.path().join("link.db");
    std::fs::hard_link(&db.file, &link).unwrap();
    let mut s = db.session(false).await;
    all_ok(&mut s, "BEGIN IMMEDIATE; INSERT INTO t VALUES (2)").await;
    for look in READS {
        look.at(&link, db.kind);
        let after = db.child(LITE_INSERT);
        assert!(after.starts_with("refused"), "{look:?}: {after}");
    }
}

#[tokio::test]
async fn a_look_keeps_the_lock_on_an_attached_sqlite_database() {
    let held = "BEGIN IMMEDIATE; INSERT INTO other.t VALUES (2)";
    attached(|| Db::lite(LITE), held, LITE_INSERT).await;
}

/// Each look at a file that a session on another one has attached leaves `act` refused.
async fn attached(fresh: impl Fn() -> Db, held: &str, act: &str) {
    let (db, other) = (fresh(), fresh());
    let mut s = db.session(false).await;
    let attach = format!("ATTACH '{}' AS other; {held}", other.file.display());
    all_ok(&mut s, &attach).await;
    let before = other.child(act);
    assert!(before.starts_with("refused"), "control: {before}");
    for look in READS {
        look.at(&other.file, other.kind);
        let after = other.child(act);
        assert!(after.starts_with("refused"), "{look:?}: {after}");
    }
}

/// Looks run on threads of their own while sessions on the same file come and go. Whenever a
/// session holds its lock, another program is refused.
fn looks_beside_sessions(db: Db, held: &str, act: &str) {
    let stop = AtomicBool::new(false);
    let db = &db;
    let looks = || {
        while !stop.load(Ordering::Relaxed) {
            for look in READS {
                look.at(&db.file, db.kind);
            }
        }
    };
    let rounds = || {
        // Ends the looks even when a round fails, or the scope would wait for them forever.
        let _stop = StopLooks(&stop);
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        for round in 0..12 {
            rt.block_on(async {
                let mut s = db.session(false).await;
                all_ok(&mut s, held).await;
                let mut second = db.session(false).await;
                all_ok(&mut second, "SELECT * FROM t").await;
                second.close().await.unwrap();
                let said = db.child(act);
                assert!(said.starts_with("refused"), "round {round}: {said}");
                s.close().await.unwrap();
            });
        }
    };
    std::thread::scope(|scope| {
        for _ in 0..3 {
            scope.spawn(looks);
        }
        scope.spawn(rounds);
    });
}

struct StopLooks<'a>(&'a AtomicBool);

impl Drop for StopLooks<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

#[test]
fn looks_that_race_sqlite_sessions_never_let_another_writer_in() {
    let held = "BEGIN IMMEDIATE; INSERT INTO t VALUES (2)";
    looks_beside_sessions(Db::lite(LITE), held, LITE_INSERT);
}

#[tokio::test]
async fn an_import_reads_a_fifo() {
    let dir = tempfile::tempdir().unwrap();
    let pipe = fifo(dir.path(), "rows.csv");
    let feed = || {
        let pipe = pipe.clone();
        std::thread::spawn(move || csv_file(pipe.parent().unwrap(), "rows.csv", "id,n\n1,1\n2,2\n"))
    };
    feed();
    let (tx, rx) = std::sync::mpsc::channel();
    let at = pipe.clone();
    std::thread::spawn(move || {
        tx.send(preview_file(
            &at,
            &FileFormat::Csv(CsvOptions::default()),
            5,
        ))
    });
    let preview = rx.recv_timeout(HANG).expect("the preview ends").unwrap();
    assert_eq!(preview.rows.len(), 2);
    feed();
    let fx = sqlite_fixture("CREATE TABLE t(id INTEGER, n INTEGER)", "");
    let table = RelationRef::new("main", "t");
    let req = csv_request(pipe.clone(), table, &[(0, "id"), (1, "n")]);
    let progress = ImportProgress::new();
    let ran = tokio::time::timeout(HANG, fx.import(req, &progress)).await;
    let applied = ran.expect("the import ends").unwrap();
    assert_eq!(applied.affected(), 2);
    applied.commit().await.unwrap();
}

fn fifo(dir: &Path, name: &str) -> PathBuf {
    let pipe = dir.join(name);
    let made = Command::new("mkfifo").arg(&pipe).status().unwrap();
    assert!(made.success(), "mkfifo");
    pipe
}

#[tokio::test]
async fn a_look_keeps_an_idle_wal_session_on_its_wal() {
    let held = "SELECT * FROM t";
    let looks = [Sniff, Head];
    let open = let_through(|| Db::lite(LITE_WAL), false, held, LITE_LEAVE_WAL, &looks).await;
    assert_eq!(open, NONE);
}

#[tokio::test]
async fn a_look_keeps_a_wal_transaction_on_its_wal() {
    let held = "BEGIN IMMEDIATE; INSERT INTO t VALUES (2)";
    let looks = [Sniff, Head];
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
    for look in [Sniff, Head] {
        let db = Db::lite("");
        assert_eq!(std::fs::metadata(&db.file).unwrap().len(), 0, "control");
        let mut s = db.session(false).await;
        let insert = lite_rows("us");
        let held = format!("PRAGMA cache_size = 5; BEGIN; {WIDE} {insert}");
        all_ok(&mut s, &held).await;
        assert_eq!(db.child("head:"), format!("{:?}", [0; 16]), "control");
        let before = db.child("lite:CREATE TABLE theirs(a)");
        assert!(before.starts_with("refused"), "control: {before}");
        if let Head = look {
            assert_eq!(header(&db.file).unwrap(), None, "no header");
        } else {
            assert!(sniff(&db.file).is_err(), "no header");
        }
        let after = db.child("lite:CREATE TABLE theirs(a)");
        assert!(after.starts_with("refused"), "{look:?}: {after}");
    }
}

/// A WAL session's write lock is on the -shm file, not on the database.
#[tokio::test]
async fn a_look_at_the_shm_file_keeps_the_write_lock_of_a_wal_transaction() {
    for look in [Sniff, Head] {
        let db = Db::lite(LITE_WAL);
        let mut s = db.session(false).await;
        all_ok(&mut s, "BEGIN IMMEDIATE; INSERT INTO t VALUES (2)").await;
        let before = db.child(LITE_INSERT);
        assert!(before.starts_with("refused"), "control: {before}");
        let shm = db.beside("-shm");
        if let Head = look {
            assert_eq!(header(&shm).unwrap(), None, "no database");
        } else {
            assert!(sniff(&shm).is_err(), "no database");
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
    let pipe = fifo(dir.path(), "pipe.db");
    let (tx, rx) = std::sync::mpsc::channel();
    let (looked, folder) = (pipe.clone(), dir.path().to_owned());
    std::thread::spawn(move || {
        for path in [looked, folder] {
            let said = sniff(&path).unwrap_err().to_string();
            tx.send((said, header(&path).is_ok())).unwrap();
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

/// The kernel's own list of the locks this process holds on `file`. Reading it is not atomic: a
/// lock can show twice while others come and go, so repeats count once and two reads must agree.
#[cfg(target_os = "linux")]
fn locks_on(file: &Path) -> std::collections::BTreeSet<String> {
    let mut last = locks_read(file);
    loop {
        let next = locks_read(file);
        if next == last {
            return next;
        }
        last = next;
    }
}

#[cfg(target_os = "linux")]
fn locks_read(file: &Path) -> std::collections::BTreeSet<String> {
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
    for look in [Probe].into_iter().chain(READS) {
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
    use super::{
        Db, NONE, Probe, READS, Sniff, attached, first, let_through, looks_beside_sessions, owed,
    };
    use crate::support::{run, text};
    use dbento_core::Limits;

    const DUCK: &str = "CREATE TABLE t(a INTEGER); INSERT INTO t VALUES (1)";
    const DUCK_INSERT: &str = "duck:INSERT INTO t VALUES (99)";

    #[tokio::test]
    async fn a_look_keeps_the_lock_of_a_writable_duckdb_session() {
        let open = let_through(|| Db::duck(DUCK), false, "SELECT 1", DUCK_INSERT, &READS).await;
        assert_eq!(open, NONE);
    }

    #[tokio::test]
    async fn a_look_keeps_the_lock_of_a_read_only_duckdb_session() {
        let open = let_through(|| Db::duck(DUCK), true, "SELECT 1", DUCK_INSERT, &READS).await;
        assert_eq!(open, NONE);
    }

    #[tokio::test]
    async fn a_look_keeps_the_lock_on_an_attached_duckdb_database() {
        attached(|| Db::duck(DUCK), "SELECT * FROM other.t", DUCK_INSERT).await;
    }

    #[test]
    fn looks_that_race_duckdb_sessions_never_let_another_writer_in() {
        looks_beside_sessions(Db::duck(DUCK), "SELECT * FROM t", DUCK_INSERT);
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

#[test]
fn snippets_never_fill_the_table_of_kept_files() {
    assert_eq!(Db::lite(LITE).child("snippets:"), "ok");
}

#[tokio::test]
async fn a_load_of_snippets_keeps_the_lock_of_a_database_named_as_one() {
    let held = "BEGIN IMMEDIATE; INSERT INTO t VALUES (2)";
    let fresh = || Db::script("snippets");
    let open = let_through(fresh, false, held, LITE_INSERT, &[Snippets]).await;
    assert_eq!(open, NONE);
}

#[cfg(feature = "duckdb")]
mod aliases;

mod replace;
