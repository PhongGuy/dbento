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
    BindingRecord, GitOptions, HeldBack, KeptHere, LeftOut, LeftOutWhy, OpenConflict, Resolution,
    Settle, SyncConfig, SyncFailure, SyncState, SyncStatus, TeamDeletes, TeamFile, TeamSync,
    TokenStore,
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
    /// The files that stay on this machine though the user may not know, by reason.
    pub left_out: Vec<LeftOut>,
    /// The files that wait for the user to say whether they go to the team.
    pub held_back: Option<HeldBack>,
    /// The files that the user has shared and that are not sent yet.
    pub unsent: Option<HeldBack>,
    /// What the user kept here last.
    pub kept_here: Option<KeptHere>,
    /// The last failure, until a sync ends well.
    pub failed: Option<SyncFailure>,
    /// Whether the folder has changes that no sync has saved yet.
    pub waiting: bool,
}

impl TeamView {
    /// A sync in `state` with nothing else to tell.
    pub fn new(state: SyncState) -> TeamView {
        TeamView {
            state,
            unpushed: 0,
            last_synced: None,
            note: None,
            conflicts: Vec::new(),
            left_out: Vec::new(),
            held_back: None,
            unsent: None,
            kept_here: None,
            failed: None,
            waiting: false,
        }
    }

    /// Whether the folder follows the server and no sync is running.
    pub fn is_well(&self) -> bool {
        matches!(self.state, SyncState::Synced | SyncState::ReadOnly) && self.note.is_none()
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
            left_out: s.left_out,
            held_back: s.held_back,
            unsent: s.unsent,
            kept_here: s.kept_here,
            failed: s.failed,
            waiting: s.waiting,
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
    /// The reasons files are left out for that the user has hidden, while they stand.
    hidden: Vec<LeftOutWhy>,
    /// Whether the user has read what they kept here.
    kept_read: bool,
    revoke_note: Option<&'static str>,
    sign_out_error: Option<String>,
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
            Err(e) => {
                let why = e.to_string();
                let failed = Some(SyncFailure::new(SystemTime::now(), why.as_str()));
                let view = TeamView::new(SyncState::Failed(why));
                (None, Some(TeamView { failed, ..view }))
            }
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
            hidden: Vec::new(),
            kept_read: false,
            revoke_note: None,
            sign_out_error: None,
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

    /// Why the last sign-out failed, until it is dismissed or the account signs out or in.
    pub fn sign_out_error(&self) -> Option<&str> {
        self.sign_out_error.as_deref()
    }

    /// Records why a sign-out failed; None dismisses it.
    pub fn set_sign_out_error(&mut self, why: Option<String>, cx: &mut Context<Self>) {
        self.sign_out_error = why;
        cx.notify();
    }

    /// Records whether the last sign-out could not revoke its token; a sign-in passes None.
    /// Either ends an earlier sign-out error.
    pub fn set_revoke_note(&mut self, note: Option<&'static str>, cx: &mut Context<Self>) {
        self.revoke_note = note;
        self.sign_out_error = None;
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

    /// The conflicts that wait for a choice, whatever the state; several can be on one path.
    pub fn conflicts(&self) -> &[OpenConflict] {
        self.view.as_ref().map_or(&[], |v| v.conflicts.as_slice())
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

    /// What is in the folder at the path of `conflict`, the server's side unless it changed since,
    /// with the code that lets keeping mine replace this very text. Empty and without a code when
    /// nothing is there. Err is the notice text when too many database files are in use to look.
    pub fn server_side(&self, conflict: &OpenConflict) -> Result<(String, Option<String>), String> {
        let rel = &conflict.path;
        let mut text = Vec::new();
        // The path may be a database a session has open.
        let read = Look::regular(&self.dir.join(rel)).and_then(|mut l| l.read_to_end(&mut text));
        match read {
            // No code for what cannot be shown: nobody has agreed to lose it.
            Ok(_) => Ok(match String::from_utf8(text) {
                Ok(text) => {
                    let code = conflict.code_there(text.as_bytes());
                    (text, Some(code))
                }
                Err(_) => (NO_TEXT.to_owned(), None),
            }),
            Err(e) if too_many_files(&e) => Err(format!("{rel} cannot be read: {e}")),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok((String::new(), None)),
            Err(_) => Ok((NO_TEXT.to_owned(), None)),
        }
    }

    /// Shows `view` as the sync's status, telling the window when a conflict left the list.
    pub fn show(&mut self, view: TeamView, cx: &mut Context<Self>) {
        let now = &view.conflicts;
        let settled = self
            .conflicts()
            .iter()
            .any(|c| !now.iter().any(|n| n.path == c.path && n.code == c.code));
        // Once a reason is over, the next time it comes up is news.
        self.hidden
            .retain(|why| view.left_out.iter().any(|left| is_same(why, &left.why)));
        self.kept_read &= view.kept_here.is_some();
        self.view = Some(view);
        if settled {
            cx.emit(TeamEvent::Settled);
        }
        cx.notify();
    }

    /// The files left out whose reason is not hidden, unless a question about the files is open:
    /// that tells what the next sync does.
    pub fn left_out(&self) -> impl Iterator<Item = &LeftOut> {
        let view = self.view.as_ref().filter(|view| {
            !matches!(
                view.state,
                SyncState::Unconfirmed(_) | SyncState::BackBlocked { .. }
            )
        });
        let left = view.map_or(&[][..], |view| view.left_out.as_slice());
        left.iter()
            .filter(|left| !self.hidden.iter().any(|why| is_same(why, &left.why)))
    }

    /// Shows nothing about files left out for the reason `why` while it stands and the folder is
    /// open.
    pub fn hide_left_out(&mut self, why: LeftOutWhy, cx: &mut Context<Self>) {
        self.hidden.push(why);
        cx.notify();
    }

    /// What the user kept here last, until they have read it.
    pub fn kept_here(&self) -> Option<&KeptHere> {
        let kept = self.view.as_ref()?.kept_here.as_ref();
        kept.filter(|_| !self.kept_read)
    }

    /// Ends [`TeamSession::kept_here`].
    pub fn hide_kept_here(&mut self, cx: &mut Context<Self>) {
        self.kept_read = true;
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

    /// Sends the files of `held`, which a rule kept here until it went.
    pub fn share(&self, held: &HeldBack) {
        if let Some(sync) = &self.sync {
            sync.share(held.clone());
        }
    }

    /// Keeps every such file on this machine for good.
    pub fn keep_here(&self) {
        if let Some(sync) = &self.sync {
            sync.keep_here();
        }
    }

    /// Settles `conflict` with the local side it stands for, also over the newer text in the folder
    /// that the code `replace` stands for.
    pub fn keep_mine(&self, conflict: &OpenConflict, replace: Option<String>) {
        self.settle(conflict, Resolution::KeepMine, replace);
    }

    /// Settles `conflict` by saving the local side under a second name.
    pub fn keep_both(&self, conflict: &OpenConflict) {
        self.settle(conflict, Resolution::KeepBoth, None);
    }

    /// Settles `conflict` with the server's side.
    pub fn take_theirs(&self, conflict: &OpenConflict) {
        self.settle(conflict, Resolution::TakeTheirs, None);
    }

    fn settle(&self, conflict: &OpenConflict, choice: Resolution, replace: Option<String>) {
        if let Some(sync) = &self.sync {
            let mut how = Settle::new(choice).copy(conflict.code.clone());
            how.replace = replace;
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

/// Whether both are one reason. A rule stays the same on another line of its file, and a repository
/// when it is staged.
fn is_same(a: &LeftOutWhy, b: &LeftOutWhy) -> bool {
    let is_root = |why| matches!(why, &LeftOutWhy::RootRepository { .. });
    if is_root(a) && is_root(b) {
        return true;
    }
    if let LeftOutWhy::Rule { file, pattern, .. } = a
        && let LeftOutWhy::Rule {
            file: other,
            pattern: rule,
            ..
        } = b
    {
        return (file, pattern) == (other, rule);
    }
    a == b
}

/// What Compare shows for a version it cannot read as text, which is not the same as no text.
const NO_TEXT: &str = "(this version cannot be shown as text)\n";

/// The local side of `conflict` as Compare shows it; empty for a delete.
pub fn my_side(conflict: &OpenConflict) -> String {
    match conflict.copy {
        Some(_) => saved_text(conflict).unwrap_or_else(|| NO_TEXT.to_owned()),
        None => String::new(),
    }
}

/// The text of the local side that `conflict` keeps; `None` for a delete or an unreadable copy.
pub fn saved_text(conflict: &OpenConflict) -> Option<String> {
    std::fs::read_to_string(conflict.copy.as_ref()?).ok()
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
