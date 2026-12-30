#![cfg(unix)]
use crate::potluck::{fresh_token, user, ws};
use crate::stub::{Reply, Stub};
use crate::support::{Sandbox, open_conflicts, read, real_git, write};
use dbento_core::paths::StatePaths;
use dbento_core::{
    AccountRecord, Binding, BindingRecord, MemoryTokenStore, Resolution, ServerUrl, Settle,
    SyncConfig, SyncState, SyncStatus, TeamAccount, TeamDeletes, TeamFile, TeamSync, TokenStore,
    public_url_of, repo_lock,
};
use serde_json::json;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[derive(Clone, Default)]
pub struct Seen(Arc<Mutex<Vec<SyncStatus>>>);
impl Seen {
    fn hook(&self) -> impl Fn(SyncStatus) + Send + 'static {
        let seen = self.clone();
        move |s| seen.0.lock().unwrap().push(s)
    }
    pub fn mark(&self) -> usize {
        self.0.lock().unwrap().len()
    }
    /// Every status after `from`.
    pub fn since(&self, from: usize) -> Vec<SyncStatus> {
        self.0.lock().unwrap()[from..].to_vec()
    }
    pub fn last(&self) -> SyncStatus {
        self.0.lock().unwrap().last().unwrap().clone()
    }
    /// The first status after `from` that `pred` accepts, waiting up to 15 s.
    pub fn wait(&self, from: usize, pred: impl Fn(&SyncStatus) -> bool) -> SyncStatus {
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            if let Some(s) = self.0.lock().unwrap()[from..].iter().find(|s| pred(s)) {
                return s.clone();
            }
            assert!(
                Instant::now() < deadline,
                "no such status; saw {:?}",
                self.0.lock().unwrap()
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

pub fn eventually(mut f: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + Duration::from_secs(15);
    while Instant::now() < deadline {
        if f() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    false
}

pub const EVENTS: &str = "/api/v1/workspaces/acme/shared/events";
pub fn me_json() -> String {
    json!({"user": user("ada"), "identity": {"name": "ada", "email": "x@x"}, "workspaces": []})
        .to_string()
}

pub struct Live {
    pub sb: Sandbox,
    pub stub: Stub,
    pub paths: StatePaths,
    pub tokens: Arc<MemoryTokenStore>,
    pub bare: PathBuf,
    pub url: String,
    pub ws: PathBuf,
    pub mate: PathBuf,
    pub seen: Seen,
}

/// Origin at the Potluck path shape, `ws` cloned and bound for ada with `role`, and the stub
/// serving the workspace list, `me` and an open event stream.
pub fn live(role: &str) -> Live {
    let sb = Sandbox::new();
    sb.origin();
    let mate = sb.clone_as("mate");
    sb.git(
        sb.path(),
        &["clone", "-q", "--bare", "origin.git", "git/acme/shared.git"],
    );
    let bare = sb.path().join("git/acme/shared.git");
    let url = format!("file://{}", bare.display());
    sb.git(&mate, &["remote", "set-url", "origin", &url]);
    sb.git(sb.path(), &["clone", "-q", "-b", "main", &url, "ws"]);
    let (ws_dir, stub) = (sb.path().join("ws"), Stub::start());
    let paths = StatePaths::in_dir(&sb.path().join("state"));
    let server = ServerUrl::parse(stub.uri()).unwrap();
    let record = BindingRecord::new(
        server.as_str(),
        &public_url_of(&url).unwrap(),
        "ada",
        "acme",
        "shared",
        "main",
        role,
    );
    TeamFile::new(&paths.team)
        .update(|d| {
            d.put_account(AccountRecord::new(&server, "ada", Some("42".into()), false));
            d.put_binding(&ws_dir, record)
        })
        .unwrap()
        .unwrap();
    let tokens = Arc::new(MemoryTokenStore::new());
    tokens
        .set(&TeamAccount::new(server, "ada"), &fresh_token())
        .unwrap();
    let l = Live {
        sb,
        stub,
        paths,
        tokens,
        bare,
        url,
        ws: ws_dir,
        mate,
        seen: Seen::default(),
    };
    l.stub.reply(
        "GET",
        "/api/v1/workspaces",
        Reply::Json(200, l.listed(role)),
    );
    l.stub
        .reply("GET", "/api/v1/me", Reply::Json(200, me_json()));
    l.stub.reply("GET", EVENTS, Reply::Stream);
    l
}

impl Live {
    pub fn listed(&self, role: &str) -> String {
        json!([ws(&self.url, "acme", "shared", role)]).to_string()
    }
    pub fn binding(&self) -> Binding {
        TeamFile::new(&self.paths.team)
            .load()
            .unwrap()
            .binding_for(&self.ws)
            .unwrap()
            .1
            .to_binding(&self.ws)
    }
    pub fn config(&self) -> SyncConfig {
        SyncConfig::new()
            .debounce(Duration::from_millis(50))
            .backoff(Duration::from_millis(20), Duration::from_millis(100))
            .token_timeout(Duration::from_secs(2))
            .git(self.sb.options())
    }
    pub fn start(&self, config: SyncConfig) -> TeamSync {
        let tokens: Arc<dyn TokenStore> = Arc::<MemoryTokenStore>::clone(&self.tokens);
        TeamSync::start_with(
            self.binding(),
            tokens,
            &self.paths,
            config,
            self.seen.hook(),
        )
        .unwrap()
    }
    /// Waits until the reader's opening role check has been answered, so a listing changed
    /// afterwards is first read by the check that follows a failed push.
    pub fn role_checked(&self) {
        assert!(
            eventually(|| self.stub.hits("GET", "/api/v1/workspaces") >= 1),
            "the opening role check ran"
        );
    }
    pub fn origin_show(&self, rel: &str) -> Option<String> {
        let out = std::process::Command::new("git")
            .envs(self.sb.env())
            .arg("--git-dir")
            .arg(&self.bare)
            .args(["show", &format!("main:{rel}")])
            .output()
            .unwrap();
        out.status
            .success()
            .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
    }
}

#[test]
fn the_handle_can_be_shared_across_threads() {
    fn shared<T: Send + Sync>() {}
    shared::<TeamSync>();
}

#[test]
fn start_syncs_and_a_change_is_pushed_after_the_debounce() {
    let l = live("write");
    let sync = l.start(l.config());
    assert!(
        l.seen
            .wait(0, |s| s.state == SyncState::Synced)
            .last_synced
            .is_some()
    );
    let from = l.seen.mark();
    write(&l.ws, "queries/b.sql", "select 2;\n");
    sync.changed();
    l.seen.wait(from, |s| s.state == SyncState::Pushing);
    let done = |s: &SyncStatus| s.state == SyncState::Synced && !s.waiting;
    assert_eq!(l.seen.wait(from, done).unpushed, 0);
    assert_eq!(
        l.origin_show("queries/b.sql").as_deref(),
        Some("select 2;\n")
    );
}

#[test]
fn flush_skips_a_long_debounce_and_drop_flushes_what_is_pending() {
    let l = live("write");
    let sync = l.start(l.config().debounce(Duration::from_secs(600)));
    l.seen.wait(0, |s| s.state == SyncState::Synced);
    write(&l.ws, "queries/b.sql", "select 2;\n");
    sync.flush();
    assert!(
        eventually(|| l.origin_show("queries/b.sql").is_some()),
        "flush pushed at once"
    );
    write(&l.ws, "queries/c.sql", "select 3;\n");
    sync.changed();
    drop(sync);
    assert_eq!(
        l.origin_show("queries/c.sql").as_deref(),
        Some("select 3;\n"),
        "dropping flushed"
    );
}

impl Live {
    fn conflicted(&self, sync: &TeamSync) {
        let from = self.seen.mark();
        self.sb
            .teammate(&self.mate, "dbento.toml", Some("name = \"theirs\"\n"));
        write(&self.ws, "dbento.toml", "name = \"mine\"\n");
        sync.flush();
        let got = self.seen.wait(from, |s| {
            !s.conflicts.is_empty() && s.state == SyncState::Synced
        });
        assert_eq!(
            got.conflicts
                .iter()
                .map(|f| f.path.as_str())
                .collect::<Vec<_>>(),
            ["dbento.toml"],
            "one conflict"
        );
        assert_eq!(
            read(&self.ws, "dbento.toml").as_deref(),
            Some("name = \"theirs\"\n"),
            "theirs is on disk"
        );
    }
}

#[test]
fn drop_gives_up_after_its_bound_when_git_hangs() {
    let l = live("write");
    let body = "case \" $* \" in *\" fetch \"*) exec sleep 20;; esac\nexec \"$REAL_GIT\" \"$@\"";
    let git =
        l.sb.options()
            .env("PATH", l.sb.fake_git("slow-bin", body))
            .env("REAL_GIT", real_git());
    let sync = l.start(l.config().git(git).drop_bound(Duration::from_millis(300)));
    l.seen.wait(0, |s| s.state == SyncState::Pulling);
    let started = Instant::now();
    drop(sync);
    let took = started.elapsed();
    assert!(
        took >= Duration::from_millis(300) && took < Duration::from_millis(1500),
        "{took:?}"
    );
}

#[test]
fn a_held_repo_lock_reports_busy_until_a_retry_and_no_git_is_git_missing() {
    let l = live("write");
    let held = repo_lock(&l.ws, &l.sb.options()).unwrap();
    let sync = l.start(
        l.config()
            .git(l.sb.options().lock_wait(Duration::from_millis(200))),
    );
    l.seen.wait(0, |s| s.state == SyncState::Busy);
    drop(held);
    let from = l.seen.mark();
    sync.retry();
    l.seen.wait(from, |s| s.state == SyncState::Synced);
    drop(sync);
    let empty = l.sb.path().join("no-git");
    std::fs::create_dir(&empty).unwrap();
    let from = l.seen.mark();
    let _sync = l.start(l.config().git(l.sb.options().env("PATH", &empty)));
    l.seen.wait(from, |s| s.state == SyncState::GitMissing);
}
#[test]
fn keep_mine_puts_my_side_back_and_pushes_it() {
    let l = live("write");
    let sync = l.start(l.config());
    l.seen.wait(0, |s| s.state == SyncState::Synced);
    l.conflicted(&sync);
    sync.settle("dbento.toml", Settle::new(Resolution::KeepMine));
    assert!(eventually(
        || l.origin_show("dbento.toml").as_deref() == Some("name = \"mine\"\n")
    ));
}

#[test]
fn take_theirs_drops_my_copy_and_settles() {
    let l = live("write");
    let sync = l.start(l.config());
    l.seen.wait(0, |s| s.state == SyncState::Synced);
    l.conflicted(&sync);
    let from = l.seen.mark();
    sync.settle("dbento.toml", Settle::new(Resolution::TakeTheirs));
    l.seen.wait(from, |s| s.conflicts.is_empty());
    assert!(open_conflicts(&l.sb, &l.ws).is_empty());
    assert_eq!(
        l.origin_show("dbento.toml").as_deref(),
        Some("name = \"theirs\"\n")
    );
}

#[test]
fn a_conflict_outlives_a_restart() {
    let l = live("write");
    let sync = l.start(l.config());
    l.seen.wait(0, |s| s.state == SyncState::Synced);
    l.conflicted(&sync);
    drop(sync);
    let from = l.seen.mark();
    let _again = l.start(l.config());
    l.seen.wait(from, |s| {
        s.state == SyncState::Synced && s.conflicts.len() == 1
    });
}

#[test]
fn a_refusal_holds_until_the_next_change_and_the_fix_drops_the_secret() {
    let l = live("write");
    let hook = l.bare.join("hooks/pre-receive");
    l.sb.script(&hook, "cat >/dev/null\necho 'potluck-reject secret_value refs/heads/main dbento.toml password' >&2\nexit 1");
    let sync = l.start(l.config());
    let from = l.seen.mark();
    write(&l.ws, "dbento.toml", "password = \"hunter2\"\n");
    sync.flush();
    let got = l
        .seen
        .wait(from, |s| matches!(s.state, SyncState::Refused(_)));
    let SyncState::Refused(r) = got.state else {
        unreachable!()
    };
    assert_eq!(r.findings[0].rule, "password");
    let secret = l.sb.rev(&l.ws, "HEAD:dbento.toml");
    std::fs::remove_file(&hook).unwrap();
    let from = l.seen.mark();
    write(&l.ws, "dbento.toml", "name = \"fixed\"\n");
    sync.changed();
    l.seen.wait(from, |s| s.state == SyncState::Synced);
    assert_eq!(
        l.origin_show("dbento.toml").as_deref(),
        Some("name = \"fixed\"\n")
    );
    let objects = l.sb.git(
        l.sb.path(),
        &[
            "--git-dir",
            l.bare.to_str().unwrap(),
            "rev-list",
            "--objects",
            "--all",
        ],
    );
    assert!(
        !objects.contains(&secret),
        "the refused blob reached the server"
    );
}

impl Seen {
    pub fn count(&self, from: usize, pred: impl Fn(&SyncStatus) -> bool) -> usize {
        self.0.lock().unwrap()[from..]
            .iter()
            .filter(|s| pred(s))
            .count()
    }
}

impl Live {
    /// Pushes go to the stub's smart-HTTP address, which answers `reply`; fetches stay on file://.
    pub fn push_to_stub(&self, reply: Reply) {
        self.stub
            .reply("GET", "/git/acme/shared.git/info/refs", reply);
        self.sb.git(
            &self.ws,
            &[
                "remote",
                "set-url",
                "--push",
                "origin",
                &format!("{}/git/acme/shared.git", self.stub.uri()),
            ],
        );
    }
}

fn ref_frame(branch: &str, sha: &str) -> String {
    format!("event: ref\ndata: {{\"ref\":\"refs/heads/{branch}\",\"sha\":\"{sha}\"}}\n\n")
}

#[test]
fn a_ref_notice_pulls_the_teammates_change_and_another_branch_does_not() {
    let l = live("write");
    let _sync = l.start(
        l.config()
            .poll_every(Duration::from_secs(600))
            .silence(Duration::from_secs(600)),
    );
    l.seen.wait(0, |s| s.state == SyncState::Synced);
    assert!(
        eventually(|| l.stub.hits("GET", EVENTS) >= 1),
        "the reader connected"
    );
    assert!(
        l.stub
            .head("GET", EVENTS)
            .unwrap()
            .contains("authorization: bearer plk_"),
        "the reader sent the token"
    );
    let from = l.seen.mark();
    l.stub.send(&ref_frame("dev", &"1".repeat(40)));
    l.sb.teammate(&l.mate, "dbento.toml", Some("name = \"theirs\"\n"));
    l.stub.send(&ref_frame("main", &l.sb.rev(&l.bare, "main")));
    assert!(
        eventually(|| read(&l.ws, "dbento.toml").as_deref() == Some("name = \"theirs\"\n")),
        "the main notice pulled"
    );
    // Frames arrive in order, so the main pull ran after the dev frame was handled.
    assert_eq!(
        l.seen.count(from, |s| s.state == SyncState::Pulling),
        1,
        "only the main notice pulled"
    );
}

#[test]
fn a_closed_stream_reconnects_and_a_401_on_reconnect_signs_out_for_good() {
    let l = live("write");
    let _sync = l.start(l.config());
    assert!(
        eventually(|| l.stub.hits("GET", EVENTS) >= 1),
        "the reader connected"
    );
    l.stub.close_streams();
    assert!(
        eventually(|| l.stub.hits("GET", EVENTS) >= 2),
        "reconnected after a close"
    );
    let from = l.seen.mark();
    l.stub.reply("GET", EVENTS, Reply::Status(401));
    l.stub.close_streams();
    l.seen.wait(from, |s| s.state == SyncState::SignedOut);
    let hits = l.stub.hits("GET", EVENTS);
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(l.stub.hits("GET", EVENTS), hits, "the reader ended");
}

#[test]
fn a_silent_stream_falls_back_to_polling() {
    let l = live("write");
    let _sync = l.start(
        l.config()
            .poll_every(Duration::from_millis(150))
            .silence(Duration::from_millis(300)),
    );
    assert!(
        eventually(|| l.stub.hits("GET", EVENTS) >= 1),
        "the reader connected"
    );
    l.sb.teammate(&l.mate, "dbento.toml", Some("name = \"theirs\"\n"));
    assert!(
        eventually(|| read(&l.ws, "dbento.toml").as_deref() == Some("name = \"theirs\"\n")),
        "a poll pulled"
    );
    assert_eq!(
        l.stub.hits("GET", EVENTS),
        1,
        "the silent stream stayed open"
    );
}

#[test]
fn a_git_401_confirmed_by_me_signs_out_and_saves_stay_local_until_retry() {
    let l = live("write");
    let sync = l.start(l.config());
    l.seen.wait(0, |s| s.state == SyncState::Synced);
    l.push_to_stub(Reply::Status(401));
    l.stub.reply("GET", "/api/v1/me", Reply::Status(401));
    let from = l.seen.mark();
    write(&l.ws, "queries/b.sql", "select 2;\n");
    sync.flush();
    l.seen.wait(from, |s| s.state == SyncState::SignedOut);
    let from = l.seen.mark();
    write(&l.ws, "queries/c.sql", "select 3;\n");
    sync.flush();
    l.seen
        .wait(from, |s| s.state == SyncState::SignedOut && s.unpushed == 2);
    assert_eq!(
        l.sb.git(&l.ws, &["status", "--porcelain"]),
        "",
        "the save was committed locally"
    );
    assert_eq!(
        l.origin_show("queries/c.sql"),
        None,
        "nothing pushed while signed out"
    );
    l.stub
        .reply("GET", "/api/v1/me", Reply::Json(200, me_json()));
    l.sb.git(&l.ws, &["remote", "set-url", "--push", "origin", &l.url]);
    let from = l.seen.mark();
    sync.retry();
    l.seen.wait(from, |s| s.state == SyncState::Synced);
    assert_eq!(
        l.origin_show("queries/c.sql").as_deref(),
        Some("select 3;\n"),
        "the retry pushed the saves"
    );
}

#[test]
fn signed_out_a_conflict_from_git_is_told_and_saved_only_once_settled() {
    for start in ["revert --no-edit HEAD~1", "stash pop"] {
        let l = live("write");
        for text in ["two\n", "three\n"] {
            l.sb.teammate(&l.mate, "queries/a.sql", Some(text));
        }
        l.sb.git(&l.ws, &["fetch", "-q"]);
        l.sb.git(&l.ws, &["reset", "-q", "--hard", "origin/main~1"]);
        write(&l.ws, "queries/a.sql", "mine\n");
        l.sb.git(&l.ws, &["stash", "-q"]);
        l.sb.git(&l.ws, &["reset", "-q", "--hard", "origin/main"]);
        let sync = l.start(l.config());
        l.seen.wait(0, |s| s.state == SyncState::Synced);
        l.push_to_stub(Reply::Status(401));
        l.stub.reply("GET", "/api/v1/me", Reply::Status(401));
        let from = l.seen.mark();
        write(&l.ws, "queries/b.sql", "select 2;\n");
        sync.flush();
        l.seen.wait(from, |s| s.state == SyncState::SignedOut);

        // The save above is one commit more to go back over.
        let start = start.replace("HEAD~1", "HEAD~2");
        let alias = format!("alias.stops=!git {start} || true");
        l.sb.git(&l.ws, &["-c", &alias, "stops"]);
        let head = l.sb.rev(&l.ws, "HEAD");
        let from = l.seen.mark();
        sync.flush();
        l.seen.wait(
            from,
            |s| matches!(&s.state, SyncState::Failed(why) if why.starts_with("queries/a.sql still has a conflict")),
        );
        assert_eq!(l.sb.rev(&l.ws, "HEAD"), head, "{start}: nothing was saved");
        assert_ne!(l.sb.git(&l.ws, &["ls-files", "-u"]), "", "{start}");

        write(&l.ws, "queries/a.sql", "settled\n");
        l.sb.git(&l.ws, &["add", "queries/a.sql"]);
        if start.starts_with("revert") {
            let finish = ["-c", "core.editor=true", "revert", "--continue"];
            l.sb.git(&l.ws, &finish);
        }
        let from = l.seen.mark();
        sync.flush();
        l.seen
            .wait(from, |s| s.state == SyncState::SignedOut && s.unpushed == 2);
        let saved = l.sb.git(&l.ws, &["show", "HEAD:queries/a.sql"]);
        assert_eq!(saved, "settled\n", "{start}");
    }
}

#[test]
fn a_push_403_after_a_demotion_lands_read_only_with_the_save_kept() {
    let l = live("write");
    let sync = l.start(l.config());
    l.seen.wait(0, |s| s.state == SyncState::Synced);
    l.role_checked();
    l.push_to_stub(Reply::Status(403));
    l.stub.reply(
        "GET",
        "/api/v1/workspaces",
        Reply::Json(200, l.listed("read")),
    );
    let from = l.seen.mark();
    write(&l.ws, "queries/b.sql", "select 2;\n");
    sync.flush();
    assert_eq!(
        l.seen
            .wait(from, |s| s.state == SyncState::ReadOnly)
            .unpushed,
        1,
        "the save is kept as a local commit"
    );
    assert_eq!(
        l.origin_show("queries/b.sql"),
        None,
        "nothing reached the server"
    );
}

#[test]
fn an_unreadable_conflict_store_fails_instead_of_showing_synced() {
    let l = live("write");
    let sync = l.start(l.config());
    l.seen.wait(0, |s| s.state == SyncState::Synced);
    // A file where the store's folder belongs makes every listing fail.
    let _ = std::fs::remove_dir_all(&l.paths.team_conflicts);
    std::fs::write(&l.paths.team_conflicts, "").unwrap();
    let from = l.seen.mark();
    write(&l.ws, "queries/b.sql", "select 2;\n");
    sync.flush();
    l.seen
        .wait(from, |s| matches!(s.state, SyncState::Failed(_)));
    // The same goes for the folder of today.
    let from = l.seen.mark();
    std::fs::remove_file(&l.paths.team_conflicts).unwrap();
    sync.flush();
    l.seen.wait(from, |s| s.state == SyncState::Synced);
    write(&l.ws, ".git/dbento-conflicts", "");
    let from = l.seen.mark();
    sync.flush();
    l.seen
        .wait(from, |s| matches!(s.state, SyncState::Failed(_)));
}

#[test]
fn a_read_folder_whose_fetch_fails_reports_failed_not_read_only() {
    let l = live("read");
    let body = "case \" $* \" in *\" fetch \"*) echo 'fatal: the server broke' >&2; exit 1;; esac\nexec \"$REAL_GIT\" \"$@\"";
    let git =
        l.sb.options()
            .env("PATH", l.sb.fake_git("broken-bin", body))
            .env("REAL_GIT", real_git());
    let _sync = l.start(l.config().git(git));
    let got = l.seen.wait(0, |s| {
        matches!(s.state, SyncState::Failed(_) | SyncState::ReadOnly)
    });
    assert!(
        matches!(got.state, SyncState::Failed(_)),
        "the fetch error is shown: {got:?}"
    );
}

/// Watches the folder for `sync` as the app and `--watch` do, until the result is dropped.
#[cfg(feature = "watch")]
pub fn watched(ws: &std::path::Path, sync: &Arc<TeamSync>) -> dbento_core::WorkspaceWatcher {
    let target = Arc::downgrade(sync);
    dbento_core::WorkspaceWatcher::start(ws, move |event| {
        if let (dbento_core::WatchEvent::Changed, Some(sync)) = (event, target.upgrade()) {
            sync.changed();
        }
    })
    .unwrap()
}

/// The same by looking, in a build without the watcher.
#[cfg(not(feature = "watch"))]
pub fn watched(ws: &std::path::Path, sync: &Arc<TeamSync>) -> std::sync::mpsc::Sender<()> {
    let (stop, stopped) = std::sync::mpsc::channel();
    let (query, target) = (ws.join("queries/q.sql"), Arc::downgrade(sync));
    std::thread::spawn(move || {
        let look = || std::fs::metadata(&query).and_then(|m| m.modified()).ok();
        let mut last = look();
        while stopped.try_recv() == Err(std::sync::mpsc::TryRecvError::Empty) {
            std::thread::sleep(Duration::from_millis(100));
            let now = look();
            if now != last {
                last = now;
                if let Some(sync) = target.upgrade() {
                    sync.changed();
                }
            }
        }
    });
    stop
}

#[test]
fn a_file_put_back_stays_told_while_the_sync_goes_on_by_itself() {
    for conflict in [false, true] {
        let l = live("write");
        l.sb.teammate(&l.mate, "queries/q.sql", Some("one;\ntwo;\n"));
        l.sb.git(&l.ws, &["pull", "-q"]);
        write(&l.mate, "queries/q.sql", "zero;\none;\ntwo;\n");
        let theirs = if conflict { "theirs\n" } else { "select 1;\n" };
        l.sb.teammate(&l.mate, "queries/a.sql", Some(theirs));
        write(&l.ws, "queries/a.sql", "MINE\n");
        let body = "case \" $* \" in *' --no-overwrite-ignore '*) [ -e ../cut ] || \
                    { : > ../cut; printf 'one;\\n' > queries/q.sql; };; esac\n\
                    exec \"$real\" \"$@\"";
        // No teammate and no poll starts another cycle, only what the undo wrote.
        let config = l.config().git(l.sb.wrapped(body));
        let sync = Arc::new(l.start(config));
        let watching = watched(&l.ws, &sync);
        let told = |s: &SyncStatus| {
            let why = s.failed.as_ref().map(|f| f.text.as_str());
            why.is_some_and(|why| why.starts_with("The last sync was"))
        };
        l.seen.wait(0, told);
        assert!(
            eventually(|| read(&l.ws, "queries/q.sql").is_some_and(|q| q.starts_with("zero"))),
            "the sync goes on"
        );
        std::thread::sleep(Duration::from_secs(1));
        let last = l.seen.last();
        assert!(told(&last), "conflict {conflict}: {last:?}");
        let next = l.seen.mark();
        sync.retry();
        let after = l
            .seen
            .wait(next, |s| s.state == SyncState::Synced && s.failed.is_none());
        assert_eq!(!after.conflicts.is_empty(), conflict, "{after:?}");
        drop(watching);
    }
}

#[cfg(feature = "watch")]
#[test]
fn a_lost_gitignore_is_asked_about_by_itself() {
    let l = live("write");
    l.sb.teammate(&l.mate, ".gitignore", Some("queries/private/\n"));
    l.sb.git(&l.ws, &["pull", "-q"]);
    write(&l.ws, "queries/private/own.sql", "my own\n");
    // No poll runs within the test, so only the folder watcher can tell.
    let config = l.config().poll_every(Duration::from_secs(600));
    let sync = Arc::new(l.start(config.silence(Duration::from_secs(600))));
    l.seen.wait(0, |s| s.state == SyncState::Synced);
    let watching = watched(&l.ws, &sync);
    let from = l.seen.mark();
    std::fs::remove_file(l.ws.join(".gitignore")).unwrap();
    let SyncState::Unconfirmed(asked) = l.seen.wait(from, unconfirmed).state else {
        unreachable!()
    };
    assert_eq!(asked.follows(), ["queries/private/own.sql"]);
    let from = l.seen.mark();
    write(&l.ws, ".gitignore", "queries/private/\n");
    l.seen.wait(from, |s| s.state == SyncState::Synced);
    assert_eq!(l.origin_show("queries/private/own.sql"), None);
    drop(watching);
}

pub fn unconfirmed(s: &SyncStatus) -> bool {
    matches!(s.state, SyncState::Unconfirmed(_))
}

/// A synced folder of two queries, both gone since, and the question about them.
pub fn asked(l: &Live, sync: &TeamSync) -> TeamDeletes {
    l.seen.wait(0, |s| s.state == SyncState::Synced);
    l.sb.teammate(&l.mate, "queries/b.sql", Some("select 2;\n"));
    sync.flush();
    assert!(
        eventually(|| l.ws.join("queries/b.sql").exists()),
        "the files are back"
    );
    l.seen
        .wait(l.seen.mark() - 1, |s| s.state == SyncState::Synced);
    std::fs::remove_dir_all(l.ws.join("queries")).unwrap();
    question(l, l.seen.mark(), sync)
}

/// The question the next cycle ends with.
fn question(l: &Live, from: usize, sync: &TeamSync) -> TeamDeletes {
    sync.changed();
    let SyncState::Unconfirmed(asked) = l.seen.wait(from, unconfirmed).state else {
        unreachable!()
    };
    assert_eq!(
        asked.paths(),
        ["queries/a.sql", "queries/b.sql"],
        "asked again"
    );
    asked
}

#[test]
fn a_question_is_answered_with_a_delete_for_everyone() {
    let l = live("write");
    let sync = l.start(l.config());
    let asked = asked(&l, &sync);
    let from = l.seen.mark();
    sync.delete_for_everyone(asked);
    l.seen.wait(from, |s| s.state == SyncState::Synced);
    assert_eq!(l.origin_show("queries/a.sql"), None);
    assert_eq!(l.origin_show("queries/b.sql"), None);
    assert!(l.origin_show("dbento.toml").is_some());
}

#[test]
fn a_question_is_answered_by_bringing_the_files_back_once_nothing_is_in_the_way() {
    let l = live("write");
    let sync = l.start(l.config());
    asked(&l, &sync);
    let from = l.seen.mark();
    write(&l.ws, "queries/a.sql/own.db3", "mine\n");
    sync.bring_back();
    let told = l
        .seen
        .wait(from, |s| matches!(s.state, SyncState::BackBlocked { .. }));
    let paths = vec!["queries/a.sql".to_owned()];
    assert_eq!(told.state, SyncState::BackBlocked { paths });
    std::fs::remove_dir_all(l.ws.join("queries")).unwrap();
    question(&l, l.seen.mark(), &sync);
    let from = l.seen.mark();
    sync.bring_back();
    l.seen.wait(from, |s| s.state == SyncState::Synced);
    assert_eq!(read(&l.ws, "queries/b.sql").as_deref(), Some("select 2;\n"));
    assert!(l.origin_show("queries/a.sql").is_some());
}

#[test]
fn files_that_stay_here_after_all_are_named_until_the_user_goes_on() {
    let own = "queries/private/own.sql";
    let l = live("write");
    write(&l.ws, ".gitignore", "queries/private/\n");
    l.sb.git(&l.ws, &["add", ".gitignore"]);
    l.sb.git(&l.ws, &["commit", "-qm", "rules"]);
    l.sb.git(&l.ws, &["push", "-q", "origin", "main"]);
    std::fs::remove_file(l.ws.join(".gitignore")).unwrap();
    write(&l.ws, own, "my own\n");
    l.sb.git(&l.ws, &["add", "-A"]);
    l.sb.git(&l.ws, &["commit", "-qm", "by hand"]);
    let sync = l.start(l.config());
    l.seen.wait(0, unconfirmed);
    let from = l.seen.mark();
    sync.bring_back();
    let done = l.seen.wait(from, |s| s.state == SyncState::Synced);
    assert_eq!(
        done.failed.expect("nothing was told").text,
        "queries/private/own.sql was saved for the team but not sent. It stays on this machine, as \
         .gitignore is back."
    );
    let early = l
        .seen
        .count(from, |s| s.state != SyncState::Synced && s.failed.is_some());
    assert_eq!(early, 0, "it would read as a failed sync");
    // The watcher tells of the files that came back.
    let from = l.seen.mark();
    sync.changed();
    l.seen
        .wait(from, |s| s.state == SyncState::Synced && s.failed.is_some());
    let from = l.seen.mark();
    sync.retry();
    l.seen
        .wait(from, |s| s.state == SyncState::Synced && s.failed.is_none());
    assert_eq!(l.origin_show(own), None);
}

#[test]
fn an_open_question_stays_in_view_and_goes_once_the_files_are_back() {
    let l = live("write");
    let sync = l.start(l.config().poll_every(Duration::from_millis(200)));
    asked(&l, &sync);
    let from = l.seen.mark();
    // Several cycles and polls run meanwhile, and none of them may show anything else.
    for _ in 0..5 {
        sync.retry();
        std::thread::sleep(Duration::from_millis(200));
    }
    assert_eq!(l.seen.count(from, |s| !unconfirmed(s)), 0, "it was lost");
    l.sb.git(&l.ws, &["checkout", "-q", "HEAD", "--", "queries"]);
    sync.changed();
    l.seen.wait(from, |s| s.state == SyncState::Synced);
    assert!(l.origin_show("queries/a.sql").is_some());
}

#[test]
fn dropping_the_handle_never_answers_an_open_question() {
    let l = live("write");
    let sync = l.start(l.config());
    asked(&l, &sync);
    let head = l.sb.rev(&l.ws, "HEAD");
    drop(sync);
    assert_eq!(l.sb.rev(&l.ws, "HEAD"), head);
    assert!(l.origin_show("queries/a.sql").is_some());
}

#[test]
fn a_yes_is_gone_after_a_cycle_that_did_not_reach_the_server() {
    let l = live("write");
    let sync = l.start(l.config());
    let asked = asked(&l, &sync);
    let (from, away) = (l.seen.mark(), l.sb.path().join("off.git"));
    std::fs::rename(&l.bare, &away).unwrap();
    sync.delete_for_everyone(asked);
    l.seen
        .wait(from, |s| matches!(s.state, SyncState::Failed(_)));
    std::fs::rename(&away, &l.bare).unwrap();
    question(&l, l.seen.mark(), &sync);
    assert!(l.origin_show("queries/a.sql").is_some());
}

#[test]
fn signed_out_a_save_that_would_ask_waits_for_the_next_sign_in() {
    let l = live("write");
    l.sb.teammate(&l.mate, "queries/b.sql", Some("select 2;\n"));
    let sync = l.start(l.config());
    l.seen.wait(0, |s| s.state == SyncState::Synced);
    let server = ServerUrl::parse(l.stub.uri()).unwrap();
    let account = TeamAccount::new(server, "ada");
    l.tokens.delete(&account).unwrap();
    let from = l.seen.mark();
    sync.retry();
    l.seen.wait(from, |s| s.state == SyncState::SignedOut);
    // One of two goes silently, and the second would make it a question.
    std::fs::remove_file(l.ws.join("queries/a.sql")).unwrap();
    sync.changed();
    l.seen.wait(from, |s| s.unpushed == 1);
    let (from, head) = (l.seen.mark(), l.sb.rev(&l.ws, "HEAD"));
    std::fs::remove_file(l.ws.join("queries/b.sql")).unwrap();
    sync.changed();
    l.seen.wait(from, |s| s.state == SyncState::Committing);
    let ended = l.seen.wait(from + 1, |s| s.state != SyncState::Committing);
    assert_eq!(ended.state, SyncState::SignedOut);
    assert_eq!(l.sb.rev(&l.ws, "HEAD"), head, "nothing was saved");
    l.tokens.set(&account, &fresh_token()).unwrap();
    let from = l.seen.mark();
    sync.retry();
    let got = l.seen.wait(from, unconfirmed);
    let SyncState::Unconfirmed(asked) = got.state else {
        unreachable!()
    };
    assert_eq!(asked.paths(), ["queries/a.sql", "queries/b.sql"]);
}

#[test]
fn a_file_put_back_is_told_without_a_token_as_well() {
    let l = live("write");
    l.sb.teammate(&l.mate, "queries/a.sql", Some("theirs\n"));
    let dead = l.sb.path().join("dead");
    let cut = l.sb.wrapped(&format!(
        "[ -e '{0}' ] && exit 1\ncase \" $* \" in *' --no-overwrite-ignore '*) : > '{0}'; \
         printf 'th' > queries/a.sql; exit 1;; esac\nexec \"$real\" \"$@\"",
        dead.display()
    ));
    let sync = l.start(l.config().git(cut));
    l.seen.wait(0, |s| matches!(s.state, SyncState::Failed(_)));
    drop(sync);
    let server = ServerUrl::parse(l.stub.uri()).unwrap();
    l.tokens.delete(&TeamAccount::new(server, "ada")).unwrap();
    let from = l.seen.mark();
    let sync = l.start(l.config());
    l.seen.wait(from, |s| s.state == SyncState::SignedOut);
    sync.changed();
    l.seen.wait(
        from,
        |s| matches!(&s.state, SyncState::Failed(why) if why.contains("a copy of what was there")),
    );
    assert_eq!(read(&l.ws, "queries/a.sql").as_deref(), Some("select 1;\n"));
}

#[cfg(unix)]
#[test]
fn a_file_put_back_before_a_choice_is_told_like_any_other() {
    let l = live("write");
    let sync = l.start(l.config());
    l.conflicted(&sync);
    drop(sync);
    l.sb.git(&l.mate, &["pull", "-q", "--rebase"]);
    l.sb.teammate(&l.mate, "queries/a.sql", Some("theirs\n"));
    let dead = l.sb.path().join("dead");
    let cut = l.sb.wrapped(&format!(
        "[ -e '{0}' ] && exit 1\ncase \" $* \" in *' --no-overwrite-ignore '*) : > '{0}'; \
         printf 'th' > queries/a.sql; exit 1;; esac\nexec \"$real\" \"$@\"",
        dead.display()
    ));
    let from = l.seen.mark();
    let sync = l.start(l.config().git(cut));
    l.seen
        .wait(from, |s| matches!(s.state, SyncState::Failed(_)));
    drop(sync);
    // Without a token no cycle gets to it before the choice does.
    let server = ServerUrl::parse(l.stub.uri()).unwrap();
    l.tokens.delete(&TeamAccount::new(server, "ada")).unwrap();
    let from = l.seen.mark();
    let sync = l.start(l.config());
    l.seen.wait(from, |s| s.state == SyncState::SignedOut);
    sync.settle("dbento.toml", Settle::new(Resolution::KeepMine));
    let told = l.seen.wait(from, |s| {
        let failed = s.failed.as_ref();
        failed.is_some_and(|f| f.text.contains("a copy of what was there"))
    });
    assert_eq!(told.conflicts.len(), 1, "nothing was settled");
    assert_eq!(told.conflicts[0].why, None, "it is no fault of the choice");
}
