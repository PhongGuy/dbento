//! Team mode in the app: the injected hooks every team surface reads, the view of a sync, and
//! the session that runs the sync of an open bound workspace. Without installed hooks the app
//! shows no team UI at all.

use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

use dbento_core::file_look::{Look, too_many_files};
use dbento_core::paths::StatePaths;
use dbento_core::{
    BindingRecord, GitOptions, OpenConflict, Resolution, Settle, SyncConfig, SyncFailure,
    SyncState, SyncStatus, TeamDeletes, TeamFile, TeamSync, TokenStore,
};
use gpui_kit::{App, AppContext as _, Context, Entity, EventEmitter, Global, Subscription, Task};

/// What team mode runs on: the token store, the state files, and how git and the sync run.
/// `main.rs` installs the real ones; tests install a memory store, a temp state dir and a
/// scratch git environment.
#[derive(Clone)]
pub struct TeamHooks {
    tokens: Arc<dyn TokenStore>,
    paths: StatePaths,
    git: GitOptions,
    sync: SyncConfig,
}

impl TeamHooks {
    /// Hooks over `tokens` and `paths`, with default git options and sync timing.
    pub fn new(tokens: Arc<dyn TokenStore>, paths: StatePaths) -> TeamHooks {
        TeamHooks {
            tokens,
            paths,
            git: GitOptions::new(),
            sync: SyncConfig::new(),
        }
    }

    /// The same hooks running git with `opts`.
    pub fn git(self, opts: GitOptions) -> TeamHooks {
        TeamHooks { git: opts, ..self }
    }

    /// The same hooks syncing with `config`.
    pub fn sync(self, config: SyncConfig) -> TeamHooks {
        TeamHooks {
            sync: config,
            ..self
        }
    }

    /// Where session tokens are kept.
    pub fn tokens(&self) -> &Arc<dyn TokenStore> {
        &self.tokens
    }

    /// The state files, `team.json` and the conflict copies among them.
    pub fn paths(&self) -> &StatePaths {
        &self.paths
    }

    /// How git is run.
    pub fn git_options(&self) -> &GitOptions {
        &self.git
    }

    /// The sync's intervals and limits.
    pub fn sync_config(&self) -> &SyncConfig {
        &self.sync
    }
}

struct Installed(TeamHooks);
impl Global for Installed {}

/// Installs the hooks as an app global; a second call keeps the first.
pub fn install(hooks: TeamHooks, cx: &mut App) {
    if cx.try_global::<Installed>().is_none() {
        cx.set_global(Installed(hooks));
    }
}

/// The installed hooks, if any.
pub fn hooks(cx: &App) -> Option<TeamHooks> {
    cx.try_global::<Installed>().map(|i| i.0.clone())
}

/// What the app shows of a sync: the core status, owned by the app so tests can build one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TeamView {
    /// Where the sync stands.
    pub state: SyncState,
    /// Local commits not yet on the server.
    pub unpushed: u32,
    /// When the folder last matched the server.
    pub last_synced: Option<SystemTime>,
    /// Why a read-only folder is not following the server, when it is not.
    pub note: Option<String>,
    /// The conflicts that wait for a choice.
    pub conflicts: Vec<OpenConflict>,
    /// The last failure, until a sync ends well.
    pub failed: Option<SyncFailure>,
}

impl TeamView {
    /// Whether nothing keeps the folder from syncing and no sync is running.
    fn at_rest(&self) -> bool {
        matches!(self.state, SyncState::Synced | SyncState::ReadOnly)
    }

    /// What went wrong although the sync goes on: the last choice for a conflict, or files that
    /// were put back.
    pub fn left_to_tell(&self) -> Option<&str> {
        if !self.at_rest() {
            return None;
        }
        // The note has its own label.
        let failed = self.failed.as_ref().filter(|_| self.note.is_none());
        let choice = self.conflicts.iter().find_map(|c| c.why.as_deref());
        choice.or(failed.map(|f| f.text.as_str()))
    }
}

impl From<SyncStatus> for TeamView {
    fn from(s: SyncStatus) -> TeamView {
        TeamView {
            state: s.state,
            unpushed: s.unpushed,
            last_synced: s.last_synced,
            note: s.note,
            conflicts: s.conflicts,
            failed: s.failed,
        }
    }
}

/// What a session tells the window beyond a redraw.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum TeamEvent {
    /// A file left the conflict list, so what is on disk may have changed under open tabs.
    Settled,
}

/// The running sync of one open bound folder, and the last status it reported.
pub struct TeamSession {
    dir: PathBuf,
    record: BindingRecord,
    sync: Option<TeamSync>,
    view: Option<TeamView>,
    revoke_note: Option<&'static str>,
    _pump: Task<()>,
    _quit: Subscription,
}

impl TeamSession {
    fn start(
        hooks: TeamHooks,
        dir: PathBuf,
        record: BindingRecord,
        cx: &mut Context<TeamSession>,
    ) -> TeamSession {
        let (tx, rx) = async_channel::unbounded::<SyncStatus>();
        let config = hooks.sync.clone().git(hooks.git.clone());
        // The driver thread only forwards; all state changes happen on the UI thread.
        let started = TeamSync::start_with(
            record.to_binding(&dir),
            Arc::clone(&hooks.tokens),
            &hooks.paths,
            config,
            move |status| {
                let _ = tx.send_blocking(status);
            },
        );
        let (sync, view) = match started {
            Ok(sync) => (Some(sync), None),
            Err(e) => (
                None,
                Some(TeamView {
                    state: SyncState::Failed(e.to_string()),
                    unpushed: 0,
                    last_synced: None,
                    note: None,
                    conflicts: Vec::new(),
                    failed: None,
                }),
            ),
        };
        let pump = cx.spawn(async move |this, cx| {
            while let Ok(status) = rx.recv().await {
                if this
                    .update(cx, |s, cx| s.show(TeamView::from(status), cx))
                    .is_err()
                {
                    return;
                }
            }
        });
        // At quit the flush runs to its bound inside the hook body, before the process exits.
        let quit = cx.on_app_quit(|s, _| {
            drop(s.sync.take());
            async {}
        });
        TeamSession {
            dir,
            record,
            sync,
            view,
            revoke_note: None,
            _pump: pump,
            _quit: quit,
        }
    }

    /// The last status the sync reported, if any yet.
    pub fn view(&self) -> Option<&TeamView> {
        self.view.as_ref()
    }

    /// Why the last sign-out may have left its token live on the server, until a sign-in.
    pub fn revoke_note(&self) -> Option<&str> {
        self.revoke_note
    }

    /// Records whether the last sign-out could not revoke its token; a sign-in passes None.
    pub fn set_revoke_note(&mut self, note: Option<&'static str>, cx: &mut Context<Self>) {
        self.revoke_note = note;
        cx.notify();
    }

    /// The bound folder.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// The folder's binding as `team.json` held it when the session started.
    pub fn record(&self) -> &BindingRecord {
        &self.record
    }

    /// The conflicts that wait for a choice; several can be on one path.
    pub fn conflicts(&self) -> &[OpenConflict] {
        open_conflicts(self.view.as_ref())
    }

    /// Whether `conflict` still waits for a choice.
    pub fn is_open(&self, conflict: &OpenConflict) -> bool {
        let same = |c: &OpenConflict| c.path == conflict.path && c.code == conflict.code;
        self.conflicts().iter().any(same)
    }

    /// The text of my newest saved side of conflicted `rel`, if a copy is kept.
    pub fn saved_copy(&self, rel: &str) -> Option<String> {
        saved_text(self.conflicts().iter().find(|c| c.path == rel)?)
    }

    /// The text of the server's side of conflicted `rel`, which is on disk; empty when there is
    /// none to read. Err is the notice text when too many database files are in use to look.
    pub fn server_side(&self, rel: &str) -> Result<String, String> {
        let mut text = String::new();
        // The path may be a database a session has open.
        let read = Look::regular(&self.dir.join(rel)).and_then(|mut l| l.read_to_string(&mut text));
        match read {
            Ok(_) => Ok(text),
            Err(e) if too_many_files(&e) => Err(format!("{rel} cannot be read: {e}")),
            Err(_) => Ok(String::new()),
        }
    }

    /// Shows `view` as the sync's status, telling the window when a conflict left the list.
    pub fn show(&mut self, view: TeamView, cx: &mut Context<Self>) {
        let now = open_conflicts(Some(&view));
        let settled = self
            .conflicts()
            .iter()
            .any(|c| !now.iter().any(|n| n.path == c.path && n.code == c.code));
        self.view = Some(view);
        if settled {
            cx.emit(TeamEvent::Settled);
        }
        cx.notify();
    }

    /// A file in the folder changed.
    pub fn changed(&self) {
        if let Some(sync) = &self.sync {
            sync.changed();
        }
    }

    /// Retries whatever holds the sync.
    pub fn retry(&self) {
        if let Some(sync) = &self.sync {
            sync.retry();
        }
    }

    /// Answers the question `asked` with yes: its files go for the whole team.
    pub fn delete_for_everyone(&self, asked: &TeamDeletes) {
        if let Some(sync) = &self.sync {
            sync.delete_for_everyone(asked.clone());
        }
    }

    /// Puts every missing file of the team's back in the folder.
    pub fn bring_back(&self) {
        if let Some(sync) = &self.sync {
            sync.bring_back();
        }
    }

    /// Settles `conflict` with the local side it stands for.
    pub fn keep_mine(&self, conflict: &OpenConflict) {
        self.settle(conflict, Resolution::KeepMine);
    }

    /// Settles `conflict` with the server's side.
    pub fn take_theirs(&self, conflict: &OpenConflict) {
        self.settle(conflict, Resolution::TakeTheirs);
    }

    fn settle(&self, conflict: &OpenConflict, choice: Resolution) {
        if let Some(sync) = &self.sync {
            let how = Settle::new(choice).copy(conflict.code.clone());
            sync.settle(&conflict.path, how);
        }
    }

    /// Hands the sync to a std thread to drop; resolves once that drop (its flush) ends.
    /// `None` when the sync is already stopped or never started.
    pub fn stop(&mut self) -> Option<impl Future<Output = ()> + Send + 'static + use<>> {
        let sync = self.sync.take()?;
        let (done, finished) = async_channel::bounded::<()>(1);
        // TeamSync::drop waits up to its bound, so never on the UI thread. A thread that cannot
        // start drops both inside spawn's error, and the future resolves at once.
        let _ = std::thread::Builder::new()
            .name("dbento-team-stop".into())
            .spawn(move || {
                drop(sync);
                drop(done);
            });
        Some(async move {
            let _ = finished.recv().await;
        })
    }
}

impl EventEmitter<TeamEvent> for TeamSession {}

/// The text of the local side that `conflict` keeps; `None` for a delete or an unreadable copy.
pub fn saved_text(conflict: &OpenConflict) -> Option<String> {
    std::fs::read_to_string(conflict.copy.as_ref()?).ok()
}

fn open_conflicts(view: Option<&TeamView>) -> &[OpenConflict] {
    view.filter(|v| v.at_rest())
        .map_or(&[], |v| v.conflicts.as_slice())
}

impl Drop for TeamSession {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

/// The session for the bound folder at or above `dir`; None without hooks or a binding.
pub fn session_for(dir: &Path, cx: &mut App) -> Option<Entity<TeamSession>> {
    let hooks = hooks(cx)?;
    // An unreadable team.json is treated as no binding; the CLI reports it.
    let data = TeamFile::new(&hooks.paths.team).load().ok()?;
    let (folder, record) = data.binding_for(dir)?;
    Some(cx.new(|cx| TeamSession::start(hooks, folder, record, cx)))
}
