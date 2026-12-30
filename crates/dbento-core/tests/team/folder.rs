#![cfg(unix)]
use crate::holder::Holder;
use crate::potluck::{answer, blocking, fresh_token, me, ws};
use crate::support::{Sandbox, read, saved, write};
use dbento_core::paths::StatePaths;
use dbento_core::{
    AccountRecord, ApiError, FolderSync, FolderSyncError, JoinError, MemoryTokenStore, Resolution,
    ServerUrl, Settle, SyncError, SyncOutcome, TeamAccount, TeamFile,
    TeamResolveError as ResolveError, TokenStore, file_look, repo_lock, team_bring_back, team_join,
    team_resolve, team_sync, unpushed,
};
use serde_json::json;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const TOML: &str = "dbento = 1\n[connections.prod]\nengine = \"postgres\"\nhost = \"db.example\"\ndatabase = \"app\"\nuser = \"app\"\n";

struct Env {
    sb: Sandbox,
    s: MockServer,
    paths: StatePaths,
    tokens: Arc<MemoryTokenStore>,
    bare: PathBuf,
    ws: PathBuf,
    mate: PathBuf,
}

async fn list(s: &MockServer, bare: &Path, role: &str) {
    s.reset().await;
    answer(
        s,
        "GET",
        "/api/v1/workspaces",
        ResponseTemplate::new(200).set_body_json(json!([ws(
            &format!("file://{}", bare.display()),
            "acme",
            "shared",
            role
        )])),
    )
    .await;
}

/// Plan 1's origin re-homed at the Potluck path shape, holding TOML; ada signed in and joined into `ws`.
async fn joined() -> Env {
    let sb = Sandbox::new();
    sb.origin();
    let mate = sb.clone_as("mate");
    sb.teammate(&mate, "dbento.toml", Some(TOML));
    sb.git(
        sb.path(),
        &["clone", "-q", "--bare", "origin.git", "git/acme/shared.git"],
    );
    let bare = sb.path().join("git/acme/shared.git");
    sb.git(
        &mate,
        &[
            "remote",
            "set-url",
            "origin",
            &format!("file://{}", bare.display()),
        ],
    );
    let s = MockServer::start().await;
    list(&s, &bare, "write").await;
    let paths = StatePaths::in_dir(&sb.path().join("state"));
    let server = ServerUrl::parse(&s.uri()).unwrap();
    TeamFile::new(&paths.team)
        .update(|d| d.put_account(AccountRecord::new(&server, "ada", Some("42".into()), false)))
        .unwrap();
    let tokens = Arc::new(MemoryTokenStore::new());
    tokens
        .set(&TeamAccount::new(server.clone(), "ada"), &fresh_token())
        .unwrap();
    let ws = sb.path().join("ws");
    let (t, p, w, o) = (Arc::clone(&tokens), paths.clone(), ws.clone(), sb.options());
    blocking(move || team_join(t.as_ref(), &p, &server, None, "acme/shared", &w, &o))
        .await
        .unwrap();
    Env {
        sb,
        s,
        paths,
        tokens,
        bare,
        ws,
        mate,
    }
}

impl Env {
    async fn sync(&self) -> Result<FolderSync, FolderSyncError> {
        let (t, p, w, o) = (
            Arc::clone(&self.tokens),
            self.paths.clone(),
            self.ws.clone(),
            self.sb.options(),
        );
        blocking(move || team_sync(t.as_ref(), &p, &w, &o)).await
    }
    async fn resolve(&self, rel: &str, c: Resolution) -> Result<Option<FolderSync>, ResolveError> {
        self.settle(rel, Settle::new(c)).await
    }
    async fn settle(&self, rel: &str, how: Settle) -> Result<Option<FolderSync>, ResolveError> {
        let (t, p, w, r, o) = (
            Arc::clone(&self.tokens),
            self.paths.clone(),
            self.ws.clone(),
            rel.to_owned(),
            self.sb.options(),
        );
        blocking(move || team_resolve(t.as_ref(), &p, &w, &r, &how, &o)).await
    }
    async fn join(&self, name: &'static str, dir: PathBuf) -> Result<(), JoinError> {
        let (t, p, s, o) = (
            Arc::clone(&self.tokens),
            self.paths.clone(),
            ServerUrl::parse(&self.s.uri()).unwrap(),
            self.sb.options(),
        );
        blocking(move || team_join(t.as_ref(), &p, &s, None, name, &dir, &o).map(|_| ())).await
    }
    fn origin_show(&self, rel: &str) -> String {
        self.sb.git(
            self.sb.path(),
            &[
                "--git-dir",
                self.bare.to_str().unwrap(),
                "show",
                &format!("main:{rel}"),
            ],
        )
    }
    /// dbento.toml changed on both sides; returns (mine, theirs) after the conflicted sync.
    async fn conflicted(&self) -> (String, String) {
        let (mine, theirs) = (
            TOML.replace("db.example", "mine.example"),
            TOML.replace("db.example", "theirs.example"),
        );
        self.sb.teammate(&self.mate, "dbento.toml", Some(&theirs));
        write(&self.ws, "dbento.toml", &mine);
        let done = self.sync().await.unwrap();
        let SyncOutcome::Conflicted(files) = &done.outcome else {
            panic!("{:?}", done.outcome)
        };
        assert_eq!(
            (files.len(), files[0].path.as_str()),
            (1, "dbento.toml"),
            "one conflict on dbento.toml"
        );
        assert_eq!(
            read(&self.ws, "dbento.toml").unwrap(),
            theirs,
            "the server's side is on disk"
        );
        (mine, theirs)
    }
}

#[tokio::test]
async fn join_clones_writes_gitignore_and_records_the_binding() {
    let e = joined().await;
    assert_eq!(read(&e.ws, "dbento.toml").unwrap(), TOML, "cloned");
    assert!(
        read(&e.ws, ".gitignore").unwrap().contains("*.sqlite"),
        "join .gitignore written"
    );
    let (_, b) = TeamFile::new(&e.paths.team)
        .load()
        .unwrap()
        .binding_for(&e.ws)
        .unwrap();
    assert_eq!(
        (
            b.team.as_str(),
            b.workspace.as_str(),
            b.branch.as_str(),
            b.role.as_str()
        ),
        ("acme", "shared", "main", "write"),
        "binding names the workspace"
    );
    assert_eq!(
        b.public_url,
        format!("file://{}", e.sb.path().display()),
        "public url"
    );
    assert!(
        !read(&e.ws, ".git/config").unwrap().contains("plk_"),
        "no token in .git/config"
    );
}

#[tokio::test]
async fn join_refuses_a_non_empty_folder_and_an_unknown_workspace() {
    let e = joined().await;
    let busy = e.sb.path().join("busy");
    write(&busy, "notes.txt", "keep");
    let err = e.join("acme/shared", busy.clone()).await.unwrap_err();
    assert!(matches!(err, JoinError::NotEmpty(_)), "{err:?}");
    let err = e
        .join("acme/nope", e.sb.path().join("fresh"))
        .await
        .unwrap_err();
    assert!(matches!(err, JoinError::NoSuchWorkspace(_)), "{err:?}");
    assert!(
        !busy.join(".git").exists() && !e.sb.path().join("fresh").exists(),
        "neither folder was touched"
    );
    assert_eq!(
        TeamFile::new(&e.paths.team)
            .load()
            .unwrap()
            .bindings()
            .len(),
        1,
        "no binding added"
    );
}

#[tokio::test]
async fn join_takes_over_a_folder_already_cloned_and_refuses_a_bound_one() {
    let e = joined().await;
    let url = format!("file://{}", e.bare.display());
    e.sb.git(e.sb.path(), &["clone", "-q", "-b", "main", &url, "half"]);
    let half = e.sb.path().join("half");
    e.join("acme/shared", half.clone()).await.unwrap();
    assert!(
        read(&half, ".gitignore").unwrap().contains("*.sqlite"),
        "the unfinished setup was done"
    );
    assert_eq!(
        TeamFile::new(&e.paths.team)
            .load()
            .unwrap()
            .bindings()
            .len(),
        2,
        "the folder is bound"
    );
    let err = e.join("acme/shared", e.ws.clone()).await.unwrap_err();
    assert!(matches!(err, JoinError::AlreadyBound(_)), "{err:?}");
}

const THEIRS: &str = "# the team's own\r\nqueries/private/\n*.db";

impl Env {
    /// A clone of the team's workspace that nobody syncs, as after leaving the team.
    fn half(&self) -> PathBuf {
        let url = format!("file://{}", self.bare.display());
        let args = ["clone", "-q", "-b", "main", &url, "half"];
        self.sb.git(self.sb.path(), &args);
        self.sb.path().join("half")
    }
}

#[tokio::test]
async fn joining_again_without_the_team_s_gitignore_asks_about_it() {
    let mut e = joined().await;
    e.sb.teammate(&e.mate, ".gitignore", Some(THEIRS));
    let half = e.half();
    std::fs::remove_file(half.join(".gitignore")).unwrap();
    write(&half, "queries/private/own.sql", "my own\n");
    e.join("acme/shared", half.clone()).await.unwrap();
    assert_eq!(read(&half, ".gitignore"), None, "rules nobody chose");
    e.ws = half.clone();
    let asked = e.sync().await.unwrap_err();
    let FolderSyncError::Sync(SyncError::Unconfirmed { deletes, .. }) = &asked else {
        panic!("{asked:?}");
    };
    assert_eq!(deletes.paths(), [".gitignore"]);
    assert_eq!(deletes.follows(), ["queries/private/own.sql"]);
    let (paths, opts) = (e.paths.clone(), e.sb.options());
    let back = blocking(move || team_bring_back(&paths, &half, &opts)).await;
    assert_eq!(back.unwrap().paths, [".gitignore"]);
    let there = std::fs::read(e.ws.join(".gitignore")).unwrap();
    assert_eq!(there, THEIRS.as_bytes());
    e.sync().await.unwrap();
    assert_eq!(e.origin_show(".gitignore"), THEIRS);
}

#[tokio::test]
async fn joining_again_behind_a_team_that_has_a_gitignore_by_now_gets_that() {
    let mut e = joined().await;
    let half = e.half();
    e.sb.teammate(&e.mate, ".gitignore", Some(THEIRS));
    e.sb.git(&half, &["fetch", "-q"]);
    e.join("acme/shared", half.clone()).await.unwrap();
    assert_eq!(read(&half, ".gitignore"), None);
    e.ws = half;
    e.sync().await.unwrap();
    let there = std::fs::read(e.ws.join(".gitignore")).unwrap();
    assert_eq!(there, THEIRS.as_bytes());
    assert_eq!(e.origin_show(".gitignore"), THEIRS);
}

#[tokio::test]
async fn joining_again_before_the_team_s_first_gitignore_is_fetched_replaces_it_nowhere() {
    let mut e = joined().await;
    let half = e.half();
    e.sb.teammate(&e.mate, ".gitignore", Some(THEIRS));
    e.join("acme/shared", half.clone()).await.unwrap();
    e.ws = half;
    let done = e.sync().await.unwrap();
    let SyncOutcome::Conflicted(files) = &done.outcome else {
        panic!("replaced without a word: {:?}", done.outcome)
    };
    let files: Vec<&str> = files.iter().map(|file| file.path.as_str()).collect();
    assert_eq!(files, [".gitignore"]);
    e.sync().await.unwrap();
    assert_eq!(e.origin_show(".gitignore"), THEIRS);
    let there = std::fs::read(e.ws.join(".gitignore")).unwrap();
    assert_eq!(there, THEIRS.as_bytes());
}

#[tokio::test]
async fn joining_again_leaves_a_gitignore_that_is_a_link() {
    let e = joined().await;
    let half = e.half();
    std::os::unix::fs::symlink("/nowhere", half.join(".gitignore")).unwrap();
    e.join("acme/shared", half.clone()).await.unwrap();
    assert!(half.join(".gitignore").is_symlink());
    assert_eq!(e.sb.git(&half, &["log", "origin/main.."]), "");
}

#[tokio::test]
async fn a_reader_who_joins_again_without_the_gitignore_gets_no_commit() {
    let e = joined().await;
    e.sb.teammate(&e.mate, ".gitignore", Some(THEIRS));
    list(&e.s, &e.bare, "read").await;
    let half = e.half();
    std::fs::remove_file(half.join(".gitignore")).unwrap();
    e.join("acme/shared", half.clone()).await.unwrap();
    assert_eq!(read(&half, ".gitignore"), None);
    assert!(
        read(&half, ".git/info/exclude")
            .unwrap()
            .contains("*.sqlite")
    );
    assert_eq!(e.sb.git(&half, &["log", "origin/main.."]), "");
}

#[tokio::test]
async fn join_takes_over_a_clone_whose_queries_are_gone_without_deleting_them() {
    let e = joined().await;
    for rel in ["queries/b.sql", "queries/c.sql"] {
        e.sb.teammate(&e.mate, rel, Some("select 2;\n"));
    }
    let url = format!("file://{}", e.bare.display());
    e.sb.git(e.sb.path(), &["clone", "-q", "-b", "main", &url, "half"]);
    let half = e.sb.path().join("half");
    let head = e.sb.rev(&half, "HEAD");
    std::fs::remove_dir_all(half.join("queries")).unwrap();
    // An earlier join that stopped had not written this yet.
    let _ = std::fs::remove_file(half.join(".gitignore"));
    e.join("acme/shared", half.clone()).await.unwrap();
    assert_eq!(e.sb.rev(&half, "HEAD"), head, "nothing was committed");
    assert_eq!(e.sb.git(&half, &["diff", "--cached", "--name-only"]), "");
}

#[tokio::test]
async fn join_refuses_a_clone_of_another_repository_or_another_branch() {
    let e = joined().await;
    let foreign = e.sb.clone_as("foreign");
    let url = format!("file://{}", e.bare.display());
    e.sb.git(e.sb.path(), &["clone", "-q", "-b", "main", &url, "aside"]);
    let aside = e.sb.path().join("aside");
    e.sb.git(&aside, &["checkout", "-q", "-b", "other"]);
    for dir in [foreign, aside] {
        let err = e.join("acme/shared", dir.clone()).await.unwrap_err();
        assert!(matches!(err, JoinError::NotEmpty(_)), "{err:?}");
        assert!(
            read(&dir, ".gitignore").is_none(),
            "{} was set up anyway",
            dir.display()
        );
    }
    assert_eq!(
        TeamFile::new(&e.paths.team)
            .load()
            .unwrap()
            .bindings()
            .len(),
        1,
        "no binding added"
    );
}

#[tokio::test]
async fn join_refuses_a_cleartext_git_address_to_a_remote_host() {
    let e = joined().await;
    e.s.reset().await;
    answer(
        &e.s,
        "GET",
        "/api/v1/workspaces",
        ResponseTemplate::new(200).set_body_json(json!([ws(
            "http://team.example/git/acme/shared.git",
            "acme",
            "shared",
            "write"
        )])),
    )
    .await;
    let dir = e.sb.path().join("plain");
    let err = e.join("acme/shared", dir.clone()).await.unwrap_err();
    assert!(
        matches!(err, JoinError::Api(ApiError::InsecureHttp)),
        "{err:?}"
    );
    assert!(!dir.exists(), "nothing was cloned");
    assert_eq!(
        TeamFile::new(&e.paths.team)
            .load()
            .unwrap()
            .bindings()
            .len(),
        1,
        "no binding added"
    );
}

#[tokio::test]
async fn sync_pushes_local_work_and_reports_a_teammate_rename() {
    let e = joined().await;
    e.sb.git(&e.mate, &["pull", "-q", "--rebase"]);
    e.sb.teammate(
        &e.mate,
        "dbento.toml",
        Some(&TOML.replace("[connections.prod]", "[connections.main]")),
    );
    write(&e.ws, "queries/b.sql", "select 2;\n");
    let done = e.sync().await.unwrap();
    assert!(
        matches!(done.outcome, SyncOutcome::Synced),
        "{:?}",
        done.outcome
    );
    assert_eq!(
        done.renames
            .iter()
            .map(|r| (r.from.as_str(), r.to.as_str()))
            .collect::<Vec<_>>(),
        [("prod", "main")],
        "the rename is reported"
    );
    assert_eq!(e.origin_show("queries/b.sql"), "select 2;\n", "pushed");
    assert!(
        TeamFile::new(&e.paths.team)
            .load()
            .unwrap()
            .binding_for(&e.ws)
            .unwrap()
            .1
            .last_synced
            .is_some(),
        "last_synced recorded"
    );
}

#[tokio::test]
async fn a_demoted_member_syncs_read_only() {
    let e = joined().await;
    list(&e.s, &e.bare, "read").await;
    let done = e.sync().await.unwrap();
    assert!(
        matches!(done.outcome, SyncOutcome::ReadOnly),
        "{:?}",
        done.outcome
    );
    assert_eq!(done.binding.role, "read", "the new role is returned");
}

#[tokio::test]
async fn sync_needs_a_binding_and_a_token() {
    let e = joined().await;
    let (t, p, other, o) = (
        Arc::clone(&e.tokens),
        e.paths.clone(),
        e.sb.path().to_path_buf(),
        e.sb.options(),
    );
    assert!(
        matches!(
            blocking(move || team_sync(t.as_ref(), &p, &other, &o))
                .await
                .unwrap_err(),
            FolderSyncError::NotBound
        ),
        "an unbound folder"
    );
    e.tokens
        .delete(&TeamAccount::new(
            ServerUrl::parse(&e.s.uri()).unwrap(),
            "ada",
        ))
        .unwrap();
    assert!(
        matches!(
            e.sync().await.unwrap_err(),
            FolderSyncError::SignedOut { .. }
        ),
        "no token"
    );
}

#[tokio::test]
async fn a_git_401_confirmed_by_me_is_signed_out() {
    let e = joined().await;
    e.sb.git(
        &e.ws,
        &[
            "remote",
            "set-url",
            "origin",
            &format!("{}/git/acme/shared.git", e.s.uri()),
        ],
    );
    answer(
        &e.s,
        "GET",
        "/git/acme/shared.git/info/refs",
        ResponseTemplate::new(401).insert_header("www-authenticate", "Basic realm=\"potluck\""),
    )
    .await;
    answer(&e.s, "GET", "/api/v1/me", ResponseTemplate::new(401)).await;
    assert!(
        matches!(
            e.sync().await.unwrap_err(),
            FolderSyncError::SignedOut { .. }
        ),
        "signed out"
    );
}

#[tokio::test]
async fn keep_mine_writes_my_copy_back_and_pushes_it() {
    let e = joined().await;
    let (mine, _) = e.conflicted().await;
    let done = e
        .resolve("dbento.toml", Resolution::KeepMine)
        .await
        .unwrap()
        .unwrap();
    assert!(
        matches!(done.outcome, SyncOutcome::Synced),
        "{:?}",
        done.outcome
    );
    assert_eq!(
        e.origin_show("dbento.toml"),
        mine,
        "mine reached the server"
    );
}

const FULL: &str = "too many database files are in use; close all file connections, then try again";
const DATABASE: &[u8] = b"SQLite format 3\0 and the rest";
/// Set in the process that fills the table of kept files, which other tests would share.
const AT_THE_CAP: &str = "DBENTO_TEST_TEAM_AT_THE_CAP";

/// Keeping mine on dbento.toml fails with `why`, writes nothing and keeps the saved copy.
async fn refused_keep_mine(e: &Env, why: &str) {
    let before = std::fs::read(e.ws.join("dbento.toml")).unwrap();
    let refused = e.resolve("dbento.toml", Resolution::KeepMine).await;
    assert_eq!(refused.unwrap_err().to_string(), why, "the reason shown");
    let after = std::fs::read(e.ws.join("dbento.toml")).unwrap();
    assert_eq!(after, before, "nothing written");
    assert_eq!(
        saved(&e.sb, &e.ws, "dbento.toml").len(),
        1,
        "the copy stays"
    );
}

#[tokio::test]
async fn keep_mine_never_writes_over_a_database() {
    let e = joined().await;
    e.conflicted().await;
    std::fs::write(e.ws.join("dbento.toml"), DATABASE).unwrap();
    refused_keep_mine(&e, "dbento.toml is a database file").await;
}

/// How keeping mine has something of mine to keep.
#[derive(Debug, Clone, Copy)]
enum Mine {
    Copy,
    Delete,
}

impl Env {
    /// Saves `mine` for `rel` as a conflict that put what is there now would.
    fn keep(&self, rel: &str, mine: Mine) {
        let there = self.ws.join(rel);
        let put = if there.is_file() && !there.is_symlink() {
            let hash = ["hash-object", "--no-filters", "--", rel];
            self.sb.git(&self.ws, &hash)
        } else {
            "-\n".to_owned()
        };
        let (kind, text, at) = match mine {
            Mine::Copy => ("both_changed", "mine", "mine"),
            Mine::Delete => ("deleted_locally", "", "deleted"),
        };
        let entry = self.ws.join(".git/dbento-conflicts/1");
        write(&entry, &format!("{at}/{rel}"), text);
        write(
            &entry,
            "about",
            &format!("{kind}\n{put}{}\n", hex::encode(rel)),
        );
    }

    /// Whether anything is saved for `rel`.
    fn keeps_a_copy(&self, rel: &str) -> bool {
        !saved(&self.sb, &self.ws, rel).is_empty()
    }

    /// Keeping `mine` on `rel` fails with `why` and what was saved stays.
    async fn refuses(&self, rel: &str, mine: Mine, why: &str) {
        self.keep(rel, mine);
        let e = self.resolve(rel, Resolution::KeepMine).await.unwrap_err();
        assert_eq!(e.to_string(), why, "{mine:?}");
        assert!(self.keeps_a_copy(rel), "{mine:?}: what was saved stays");
        self.resolve(rel, Resolution::TakeTheirs).await.unwrap();
    }

    /// Keeps `mine` on `rel`; the sync that follows may say anything about other files.
    async fn keeps(&self, rel: &str, mine: Mine) {
        self.keep(rel, mine);
        let mut how = Settle::new(Resolution::KeepMine);
        if self.ws.join(rel).is_symlink() {
            let got = self.settle(rel, how.clone()).await;
            let Err(ResolveError::Changed { code, .. }) = got else {
                panic!("a link the team never had: {got:?}")
            };
            how = how.replace(code);
        }
        match self.settle(rel, how).await {
            Ok(_) | Err(ResolveError::Sync(_)) => {}
            Err(e) => panic!("{rel} {mine:?}: {e}"),
        }
        assert!(no_temps(&self.ws), "a temp file was left");
    }
}

fn no_temps(dir: &Path) -> bool {
    std::fs::read_dir(dir).unwrap().all(|e| {
        let name = e.unwrap().file_name();
        !name.to_string_lossy().starts_with(".dbento-export-")
    })
}

fn rows(file: &Path) -> i64 {
    let c = rusqlite::Connection::open(file).unwrap();
    c.query_row("SELECT count(*) FROM t", [], |r| r.get(0))
        .unwrap()
}

#[tokio::test]
async fn keep_mine_never_takes_a_database_another_program_holds() {
    let e = joined().await;
    let file = e.ws.join("app.db");
    rusqlite::Connection::open(&file)
        .unwrap()
        .execute_batch("CREATE TABLE t(a); INSERT INTO t VALUES (1)")
        .unwrap();
    let holder = Holder::idle(&file);
    for mine in [Mine::Copy, Mine::Delete] {
        e.refuses("app.db", mine, "app.db is a database file").await;
        let why = "app.db-wal belongs to the database app.db";
        std::fs::write(e.ws.join("app.db-wal"), "").unwrap();
        e.refuses("app.db-wal", mine, why).await;
        std::fs::remove_file(e.ws.join("app.db-wal")).unwrap();
    }
    std::fs::write(e.ws.join("new.db"), "").unwrap();
    for mine in [Mine::Copy, Mine::Delete] {
        let why = "new.db is empty and may be a new database";
        e.refuses("new.db", mine, why).await;
    }
    holder.commit();
    assert_eq!(rows(&file), 2);
}

#[tokio::test]
async fn a_refused_keep_mine_leaves_this_process_s_lock_on_the_database() {
    let e = joined().await;
    // A session holds this while it is open; the plain connection below cannot.
    let _hold = file_look::EngineHold::new();
    let file = e.ws.join("app.db");
    let c = rusqlite::Connection::open(&file).unwrap();
    c.execute_batch("CREATE TABLE t(a); BEGIN IMMEDIATE; INSERT INTO t VALUES (1)")
        .unwrap();
    for mine in [Mine::Copy, Mine::Delete] {
        e.refuses("app.db", mine, "app.db is a database file").await;
        assert_eq!(Holder::insert(&file), "database is locked", "{mine:?}");
    }
    c.execute_batch("COMMIT").unwrap();
    drop(c);
    assert_eq!(rows(&file), 1);
}

#[tokio::test]
async fn keep_my_delete_removes_an_ordinary_file_and_one_that_is_gone_already() {
    let e = joined().await;
    std::fs::write(e.ws.join("notes.txt"), "old").unwrap();
    for _ in 0..2 {
        e.keeps("notes.txt", Mine::Delete).await;
        assert!(!e.ws.join("notes.txt").exists());
        assert!(!e.keeps_a_copy("notes.txt"));
    }
}

#[cfg(unix)]
mod unix {
    use super::*;
    use std::os::unix::fs::{PermissionsExt as _, symlink};

    fn chmod(path: &Path, mode: u32) {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    }

    fn mode(path: &Path) -> u32 {
        std::fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    #[tokio::test]
    async fn keep_mine_takes_a_link_s_place_and_leaves_its_target_alone() {
        let e = joined().await;
        let outside = e.sb.path().join("outside.db");
        std::fs::write(&outside, DATABASE).unwrap();
        for target in [outside.clone(), e.sb.path().join("missing")] {
            for mine in [Mine::Copy, Mine::Delete] {
                let link = e.ws.join("link.txt");
                symlink(&target, &link).unwrap();
                e.keeps("link.txt", mine).await;
                assert!(!link.is_symlink(), "{mine:?}");
                match mine {
                    Mine::Copy => {
                        assert_eq!(std::fs::read(&link).unwrap(), b"mine");
                        std::fs::remove_file(&link).unwrap();
                    }
                    Mine::Delete => assert!(!link.exists()),
                }
            }
        }
        assert_eq!(std::fs::read(&outside).unwrap(), DATABASE);
        assert!(!e.sb.path().join("missing").exists());
    }

    #[tokio::test]
    async fn keep_mine_never_goes_through_a_linked_folder() {
        let e = joined().await;
        let outside = e.sb.path().join("outside");
        std::fs::create_dir(&outside).unwrap();
        std::fs::write(outside.join("a.txt"), "theirs").unwrap();
        std::fs::create_dir(e.ws.join("real")).unwrap();
        symlink(&outside, e.ws.join("real/linked")).unwrap();
        let why =
            "real/linked is a link to another folder; put a real folder there, then try again";
        for mine in [Mine::Copy, Mine::Delete] {
            e.refuses("real/linked/a.txt", mine, why).await;
            e.refuses("real/linked/new/b.txt", mine, why).await;
        }
        assert_eq!(std::fs::read(outside.join("a.txt")).unwrap(), b"theirs");
        assert_eq!(std::fs::read_dir(&outside).unwrap().count(), 1);
    }

    #[tokio::test]
    async fn keep_mine_gives_a_new_file_the_umask_s_mode_and_keeps_an_old_one_s() {
        let e = joined().await;
        std::fs::write(e.ws.join("plain.txt"), "").unwrap();
        let file = e.ws.join("sub/new.txt");
        for old in [None, Some(0o640), Some(0o600)] {
            if let Some(old) = old {
                chmod(&file, old);
            }
            e.keeps("sub/new.txt", Mine::Copy).await;
            assert_eq!(std::fs::read(&file).unwrap(), b"mine");
            let want = old.unwrap_or(mode(&e.ws.join("plain.txt")));
            assert_eq!(mode(&file), want, "{old:?}");
        }
    }

    #[tokio::test]
    async fn keep_mine_names_a_folder_that_takes_no_file() {
        let e = joined().await;
        let shut = e.ws.join("shut");
        std::fs::create_dir(&shut).unwrap();
        std::fs::write(shut.join("a.txt"), "old").unwrap();
        e.keep("shut/a.txt", Mine::Copy);
        chmod(&shut, 0o555);
        let probe = std::fs::write(shut.join("probe"), "");
        let got = e.resolve("shut/a.txt", Resolution::KeepMine).await;
        chmod(&shut, 0o755);
        assert!(probe.is_err(), "run this as a user, not root");
        assert_eq!(
            got.unwrap_err().to_string(),
            "no file can be created in the folder of shut/a.txt: permission denied; make it \
             writable, then try again"
        );
        assert_eq!(std::fs::read(shut.join("a.txt")).unwrap(), b"old");
        assert_eq!(std::fs::read_dir(&shut).unwrap().count(), 1);
        assert!(e.keeps_a_copy("shut/a.txt"));
    }

    // A file size limit stops the write halfway, as a full disk does. It holds for a whole
    // process, so the child gets the long file it copies from here.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_disk_that_fills_halfway_keeps_the_old_file_and_the_saved_copy() {
        const LONG: &str = "DBENTO_TEST_FULL_DISK_KEEP_MINE";
        const NAME: &str =
            "folder::unix::a_disk_that_fills_halfway_keeps_the_old_file_and_the_saved_copy";
        let Some(long) = std::env::var_os(LONG) else {
            let dir = tempfile::tempdir().unwrap();
            let long = dir.path().join("long");
            std::fs::write(&long, "x".repeat(1024 * 1024)).unwrap();
            let out = std::process::Command::new("sh")
                .arg("-c")
                .arg("trap '' XFSZ; ulimit -f 512 && exec \"$0\" --exact \"$1\"")
                .arg(std::env::current_exe().unwrap())
                .arg(NAME)
                .env(LONG, &long)
                .output()
                .unwrap();
            let said = String::from_utf8_lossy(&out.stdout);
            assert!(out.status.success() && said.contains("1 passed"), "{said}");
            return;
        };
        let e = joined().await;
        let file = e.ws.join("a.txt");
        std::fs::write(&file, "old").unwrap();
        chmod(&file, 0o640);
        e.keep("a.txt", Mine::Copy);
        let copy = crate::support::open_conflicts(&e.sb, &e.ws)
            .remove(0)
            .copy
            .unwrap();
        std::fs::remove_file(&copy).unwrap();
        std::fs::hard_link(long, &copy).unwrap();
        let got = e.resolve("a.txt", Resolution::KeepMine).await.unwrap_err();
        let got = got.to_string();
        assert!(got.starts_with("cannot write a.txt: "), "{got}");
        assert_eq!(std::fs::read(&file).unwrap(), b"old");
        assert_eq!(mode(&file), 0o640);
        assert!(copy.is_file(), "the copy stays");
        assert!(no_temps(&e.ws), "a temp file was left");
    }
}

#[tokio::test]
async fn a_new_query_and_a_snippet_kept_as_mine_reach_the_team() {
    let e = joined().await;
    for rel in ["queries/q.sql", "snippets/rec.sql"] {
        let (mine, theirs) = ("select 'mine';\n", "select 'theirs';\n");
        e.sb.git(&e.mate, &["pull", "-q", "--rebase"]);
        e.sb.teammate(&e.mate, rel, Some(theirs));
        write(&e.ws, rel, mine);
        let done = e.sync().await.unwrap();
        let SyncOutcome::Conflicted(files) = &done.outcome else {
            panic!("{rel}: {:?}", done.outcome)
        };
        assert_eq!(files[0].path, rel);
        assert_eq!(read(&e.ws, rel).as_deref(), Some(theirs), "{rel}");
        let kept = e.resolve(rel, Resolution::KeepMine).await.unwrap().unwrap();
        assert!(
            matches!(kept.outcome, SyncOutcome::Synced),
            "{rel}: {:?}",
            kept.outcome
        );
        assert_eq!(e.origin_show(rel), mine, "{rel} is pushed");
    }
    let bare = e.bare.to_str().unwrap();
    let args = ["--git-dir", bare, "ls-tree", "-r", "--name-only", "main"];
    let pushed = e.sb.git(e.sb.path(), &args);
    assert!(!pushed.contains(".dbento-export-"), "{pushed}");
}

#[cfg(unix)]
#[tokio::test]
async fn my_text_kept_over_a_link_the_team_pushed_is_a_file_again() {
    let e = joined().await;
    let rel = "queries/q.sql";
    e.sb.git(&e.mate, &["pull", "-q", "--rebase"]);
    std::os::unix::fs::symlink("/nowhere", e.mate.join(rel)).unwrap();
    e.sb.git(&e.mate, &["add", "-A"]);
    e.sb.git(&e.mate, &["commit", "-qm", "link"]);
    e.sb.git(&e.mate, &["push", "-q", "origin", "main"]);
    write(&e.ws, rel, "select 'mine';\n");
    let done = e.sync().await.unwrap();
    assert!(
        matches!(done.outcome, SyncOutcome::Conflicted(_)),
        "{:?}",
        done.outcome
    );
    e.resolve(rel, Resolution::KeepMine).await.unwrap().unwrap();
    assert_eq!(e.origin_show(rel), "select 'mine';\n");
    let bare = e.bare.to_str().unwrap();
    let args = ["--git-dir", bare, "ls-tree", "main", rel];
    let entry = e.sb.git(e.sb.path(), &args);
    assert!(entry.starts_with("100644 "), "{entry}");
}

#[tokio::test]
async fn keeping_mine_twice_at_once_writes_it_once_and_whole() {
    let e = joined().await;
    std::fs::write(e.ws.join("a.txt"), "old").unwrap();
    e.keep("a.txt", Mine::Copy);
    let (a, b) = tokio::join!(
        e.resolve("a.txt", Resolution::KeepMine),
        e.resolve("a.txt", Resolution::KeepMine)
    );
    // The repo lock lets one write; the other finds nothing saved, or the lock still held.
    let wrote = |r: &Result<_, _>| matches!(r, Ok(_) | Err(ResolveError::Sync(_)));
    let ended = [&a, &b];
    assert_eq!(ended.iter().filter(|r| wrote(r)).count(), 1, "{ended:?}");
    assert_eq!(std::fs::read(e.ws.join("a.txt")).unwrap(), b"mine");
    assert!(no_temps(&e.ws), "a temp file was left");
}

#[test]
fn keep_mine_says_what_to_do_when_too_many_databases_are_in_use() {
    let child = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["folder::child_keeps_mine_at_the_cap", "--exact"])
        .env(AT_THE_CAP, "1")
        .output()
        .unwrap();
    // A child that matches no test still exits with success.
    let said = String::from_utf8_lossy(&child.stdout);
    assert!(said.contains("1 passed"), "{child:?}");
}

#[tokio::test]
async fn child_keeps_mine_at_the_cap() {
    if std::env::var_os(AT_THE_CAP).is_none() {
        return;
    }
    let e = joined().await;
    e.conflicted().await;
    let _hold = file_look::EngineHold::new();
    for n in 0..64 {
        let file = e.sb.path().join(format!("{n}.db"));
        std::fs::write(&file, DATABASE).unwrap();
        let found = file_look::header(&file).unwrap();
        assert!(found.is_some(), "{n} is looked at and kept");
    }
    let why = format!("dbento.toml cannot be checked: {FULL}");
    refused_keep_mine(&e, &why).await;
}

#[tokio::test]
async fn take_theirs_drops_the_saved_copy_once_and_bad_paths_are_refused() {
    let e = joined().await;
    let (_, theirs) = e.conflicted().await;
    assert!(
        e.resolve("dbento.toml", Resolution::TakeTheirs)
            .await
            .unwrap()
            .is_none(),
        "take theirs does not sync"
    );
    assert!(
        matches!(
            e.resolve("dbento.toml", Resolution::TakeTheirs)
                .await
                .unwrap_err(),
            ResolveError::NoSavedCopy(_)
        ),
        "the copy is gone"
    );
    assert_eq!(read(&e.ws, "dbento.toml").unwrap(), theirs, "theirs stays");
    for bad in ["../x", "/etc/passwd", ""] {
        assert!(
            matches!(
                e.resolve(bad, Resolution::KeepMine).await.unwrap_err(),
                ResolveError::BadPath(_)
            ),
            "{bad}"
        );
    }
}

#[tokio::test]
async fn keep_mine_waits_for_the_repo_lock_and_writes_nothing_while_busy() {
    let e = joined().await;
    let (_, theirs) = e.conflicted().await;
    let held = repo_lock(&e.ws, &e.sb.options()).unwrap();
    let (t, p, w, o) = (
        Arc::clone(&e.tokens),
        e.paths.clone(),
        e.ws.clone(),
        e.sb.options().lock_wait(Duration::from_millis(200)),
    );
    let got = blocking(move || {
        let mine = Settle::new(Resolution::KeepMine);
        team_resolve(t.as_ref(), &p, &w, "dbento.toml", &mine, &o)
    })
    .await;
    assert!(matches!(got, Err(ResolveError::Busy)), "{got:?}");
    assert_eq!(
        read(&e.ws, "dbento.toml").unwrap(),
        theirs,
        "nothing written under another sync's lock"
    );
    assert!(e.keeps_a_copy("dbento.toml"), "the saved copy stays");
    drop(held);
    let done = e
        .resolve("dbento.toml", Resolution::KeepMine)
        .await
        .unwrap()
        .unwrap();
    assert!(
        matches!(done.outcome, SyncOutcome::Synced),
        "{:?}",
        done.outcome
    );
}

#[tokio::test]
async fn a_push_answered_403_refreshes_the_role_and_holds_the_save_read_only() {
    let e = joined().await;
    e.s.reset().await;
    let listed = |role: &str| {
        ResponseTemplate::new(200).set_body_json(json!([ws(
            &format!("file://{}", e.bare.display()),
            "acme",
            "shared",
            role
        )]))
    };
    Mock::given(method("GET"))
        .and(path("/api/v1/workspaces"))
        .respond_with(listed("write"))
        .up_to_n_times(1)
        .mount(&e.s)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v1/workspaces"))
        .respond_with(listed("read"))
        .mount(&e.s)
        .await;
    answer(&e.s, "GET", "/api/v1/me", me("ada")).await;
    answer(
        &e.s,
        "GET",
        "/git/acme/shared.git/info/refs",
        ResponseTemplate::new(403),
    )
    .await;
    e.sb.git(
        &e.ws,
        &[
            "remote",
            "set-url",
            "--push",
            "origin",
            &format!("{}/git/acme/shared.git", e.s.uri()),
        ],
    );
    write(&e.ws, "queries/b.sql", "select 2;\n");
    let done = e.sync().await.unwrap();
    assert_eq!(
        done.outcome,
        SyncOutcome::ReadOnly,
        "nothing new on the server, so nothing blocks"
    );
    assert_eq!(done.binding.role, "read", "the demotion is recorded");
    assert_eq!(
        unpushed(&done.binding.to_binding(&done.dir), &e.sb.options()).unwrap(),
        1,
        "the save stays local"
    );
    let tree = e.sb.git(
        e.sb.path(),
        &[
            "--git-dir",
            e.bare.to_str().unwrap(),
            "ls-tree",
            "-r",
            "--name-only",
            "main",
        ],
    );
    assert!(!tree.contains("queries/b.sql"), "{tree}");
}

#[tokio::test]
async fn a_failed_sync_is_recorded_until_one_ends_well() {
    let e = joined().await;
    let failed = || {
        let data = TeamFile::new(&e.paths.team).load().unwrap();
        data.binding_for(&e.ws).unwrap().1.failed
    };
    let hook = e.bare.join("hooks/pre-receive");
    e.sb.script(&hook, "cat >/dev/null\necho 'potluck-reject secret_value refs/heads/main dbento.toml password' >&2\nexit 1");
    write(&e.ws, "queries/b.sql", "select 2;\n");
    let done = e.sync().await.unwrap();
    assert!(matches!(done.outcome, SyncOutcome::Refused(_)));
    let refused = failed().expect("recorded").text;
    assert!(refused.contains("dbento.toml"), "{refused}");
    assert_eq!(done.binding.failed.map(|f| f.text), Some(refused.clone()));

    // Nothing that only puts a sync off takes it back or replaces it.
    let held = repo_lock(&e.ws, &e.sb.options()).unwrap();
    let (t, p, w) = (Arc::clone(&e.tokens), e.paths.clone(), e.ws.clone());
    let short = e.sb.options().lock_wait(Duration::from_millis(100));
    let busy = blocking(move || team_sync(t.as_ref(), &p, &w, &short)).await;
    assert!(busy.is_err(), "{busy:?}");
    assert_eq!(failed().expect("kept").text, refused);
    drop(held);

    std::fs::remove_file(&hook).unwrap();
    let away = e.sb.path().join("away.git");
    std::fs::rename(&e.bare, &away).unwrap();
    let why = e.sync().await.unwrap_err().to_string();
    assert_eq!(failed().expect("replaced").text, why);
    std::fs::rename(&away, &e.bare).unwrap();

    // A sync that meets a conflict has done all it can.
    e.sb.git(&e.mate, &["pull", "-q", "--rebase"]);
    e.conflicted().await;
    assert_eq!(failed(), None);
}
