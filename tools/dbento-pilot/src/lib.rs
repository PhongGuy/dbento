//! Dbento under gpui-pilot's headless host: the launch glue an agent drives.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context as _, bail};
use dbento_app::app::{AppPaths, Services, start};
use dbento_app::launch::Target;
use dbento_app::persist::save_json;
use dbento_app::settings::Settings;
use dbento_app::ssh::SshContext;
use dbento_app::team::{self, TeamHooks};
use dbento_app::theme::Appearance;
use dbento_app::updates::{self, UpdateHooks};
use dbento_core::paths::{STATE_DIR_VAR, StatePaths};
use dbento_core::{
    AccountRecord, MemoryStore, MemoryTokenStore, Secret, SecretError, SecretKey, SecretStore,
    SshEnv, SshHome, TeamFile, TeamToken, TokenStore,
};
use gpui_kit::{AnyWindowHandle, App, AssetSource, Task};
use gpui_pilot_host::{Launch, PilotApp};

/// Set to `dark`, `light` or `system` (through the launch call's `env`) to seed that
/// appearance into a launch whose settings file does not exist yet. The headless host reports
/// a dark system, so `light` is the only way to a light shot.
pub const THEME_VAR: &str = "DBENTO_PILOT_THEME";

/// A session token (through the launch call's `env`) the run starts signed in with, for every
/// account the state folder's `team.json` records; the same variable the CLI's test store reads.
pub const TEAM_TOKEN_VAR: &str = "DBENTO_TEST_TEAM_TOKEN";

/// A folder (through the launch call's `env`) that stands in for the SSH home, read by the
/// parser alone with no agent, so a scenario never runs the system ssh or reads `~/.ssh`;
/// the same variable the CLI's debug builds read.
pub const SSH_HOME_VAR: &str = "DBENTO_TEST_SSH_HOME";

/// A path (through the launch call's `env`) at which the run's in-memory keychain is locked
/// while a file is there, so a scenario locks and unlocks it from outside.
pub const KEYCHAIN_LOCK_VAR: &str = "DBENTO_PILOT_KEYCHAIN_LOCK";

/// Secrets in memory that cannot be reached while the lock file exists.
#[derive(Default)]
struct LockableStore {
    inner: MemoryStore,
    lock: Option<PathBuf>,
}

impl LockableStore {
    fn unlocked(&self) -> Result<&MemoryStore, SecretError> {
        match &self.lock {
            Some(lock) if lock.exists() => Err(SecretError::Unavailable {
                message: "it is locked".to_owned(),
            }),
            _ => Ok(&self.inner),
        }
    }
}

impl SecretStore for LockableStore {
    fn get(&self, key: &SecretKey) -> Result<Option<Secret>, SecretError> {
        self.unlocked()?.get(key)
    }
    fn set(&self, key: &SecretKey, secret: &Secret) -> Result<(), SecretError> {
        self.unlocked()?.set(key, secret)
    }
    fn delete(&self, key: &SecretKey) -> Result<(), SecretError> {
        self.unlocked()?.delete(key)
    }
}

/// Dbento's own startup, run inside the host against the launch's fresh data directory.
/// The one optional launch argument is a database file (see [`file_arg`]) or the workspace
/// folder (see [`workspace_arg`]).
pub struct Dbento;

impl PilotApp for Dbento {
    fn assets(&self) -> Option<Arc<dyn AssetSource>> {
        Some(Arc::new(dbento_app::ui::AppAssets))
    }

    fn init(&self, cx: &mut App) {
        dbento_app::theme::init_kit(cx);
        dbento_app::theme::install(cx);
        dbento_app::tokio_bridge::init(cx);
        // Like the real binary, a piloted run follows outside edits to its workspace.
        dbento_app::workspace_reload::enable_watching(cx);
    }

    fn open(&self, launch: Launch, cx: &mut App) -> Task<anyhow::Result<AnyWindowHandle>> {
        // Everything that can fail before the window is built fails here, before anything is
        // installed, so the host answers LaunchFailed.
        let prepared = (|| -> anyhow::Result<_> {
            // Secrets stay in memory, so a piloted run never reaches the keychain. The state
            // folder follows DBENTO_STATE_DIR so a QA run shares it with `dbento mcp`.
            let dir = state_dir(&launch.data_dir, std::env::var_os(STATE_DIR_VAR));
            // SSH reads the real home and agent, as a user's run would, unless the launch env
            // names a stand-in home.
            let state = StatePaths::in_dir(&dir);
            let services = Services {
                paths: AppPaths::in_dir(&dir),
                store: Arc::new(LockableStore {
                    lock: std::env::var_os(KEYCHAIN_LOCK_VAR).map(PathBuf::from),
                    ..LockableStore::default()
                }),
                env: Arc::new(|v| std::env::var(v).ok()),
                secrets_in_memory: false,
                ssh: SshContext::new(ssh_env(&state, std::env::var_os(SSH_HOME_VAR)), Some(state)),
                // The pilot session never trims; returning memory is the real binary's job.
                release_memory: None,
            };
            seed_appearance(&dir, std::env::var(THEME_VAR).ok().as_deref())?;
            // A file argument opens that file on its own; anything else is a workspace folder.
            let target = match file_arg(&launch.args)? {
                Some(file) => Some(Target::File(file)),
                None => workspace_arg(&launch.args)?.map(Target::Workspace),
            };
            Ok((dir, services, target))
        })();
        let (dir, services, target) = match prepared {
            Ok(prepared) => prepared,
            Err(e) => return Task::ready(Err(e)),
        };
        // Before the updater, as in the real binary, so a quit saves before it installs.
        dbento_app::quit_save::install(cx);
        // The updater keeps its state beside the app's; with no feed in the launch env a
        // debug build stays Disabled, so a scenario reaches the network only when it asks.
        updates::install(
            Some(AppPaths::in_dir(&dir).update_state),
            UpdateHooks::real(),
            cx,
        );
        team::install(
            team_hooks(&dir, std::env::var(TEAM_TOKEN_VAR).ok().as_deref()),
            cx,
        );
        // Awaited so that a failure to open the window reaches the host as the launch result.
        let opening = start(services, target, cx);
        cx.spawn(async move |_| Ok(opening.await?.0))
    }
}

/// Team hooks over the state folder `dir` with tokens kept in memory, so a piloted run never
/// reaches the keychain. A `seed` that parses as a token is stored for every recorded account.
pub fn team_hooks(dir: &Path, seed: Option<&str>) -> TeamHooks {
    let paths = StatePaths::in_dir(dir);
    let tokens = MemoryTokenStore::new();
    if let Some(token) = seed.and_then(TeamToken::parse) {
        let accounts = TeamFile::new(&paths.team)
            .load()
            .map(|d| d.accounts().to_vec())
            .unwrap_or_default();
        for account in accounts.iter().filter_map(AccountRecord::account) {
            let _ = tokens.set(&account, &token);
        }
    }
    TeamHooks::new(Arc::new(tokens), paths)
}

/// The folder the app keeps its files in: the launch env's `DBENTO_STATE_DIR` when set and
/// non-empty, else the launch's own data folder.
pub fn state_dir(data_dir: &Path, var: Option<OsString>) -> PathBuf {
    match var {
        Some(dir) if !dir.is_empty() => PathBuf::from(dir),
        _ => data_dir.to_path_buf(),
    }
}

/// The SSH environment: with `test_home` set and non-empty, that folder as a parser-only home
/// (user `tester`, no agent) beside `state`'s known_hosts; else the real one.
pub fn ssh_env(state: &StatePaths, test_home: Option<OsString>) -> Option<SshEnv> {
    match test_home {
        Some(dir) if !dir.is_empty() => Some(SshEnv::new(
            SshHome::new(dir, "tester"),
            state.ssh_known_hosts.clone(),
        )),
        _ => SshEnv::from_env(state),
    }
}

/// The workspace folder named by the launch `args`, or `None` without one. Errors:
/// "workspace path `<a>` must be absolute", "workspace path `<a>` is not a directory",
/// "dbento-pilot takes at most one workspace path".
pub fn workspace_arg(args: &[String]) -> anyhow::Result<Option<PathBuf>> {
    let [arg] = args else {
        if args.is_empty() {
            return Ok(None);
        }
        bail!("dbento-pilot takes at most one workspace path");
    };
    let path = Path::new(arg);
    if !path.is_absolute() {
        bail!("workspace path `{arg}` must be absolute");
    }
    if !path.is_dir() {
        bail!("workspace path `{arg}` is not a directory");
    }
    Ok(Some(path.to_path_buf()))
}

/// The database file named by the launch `args`: the one argument when it is an absolute
/// regular file, else `None` (no argument, several, or a directory, left to [`workspace_arg`]).
/// Errors: "path `<a>` must be absolute".
pub fn file_arg(args: &[String]) -> anyhow::Result<Option<PathBuf>> {
    let [arg] = args else {
        return Ok(None);
    };
    let path = Path::new(arg);
    if !path.is_absolute() {
        bail!("path `{arg}` must be absolute");
    }
    Ok(path.is_file().then(|| path.to_path_buf()))
}

/// Writes a settings file holding the appearance `value` (`dark`, `light` or `system`) into
/// `data_dir` when none exists, so a `keep_data` relaunch keeps what the app saved. `None`
/// writes nothing; another value is an error naming [`THEME_VAR`].
pub fn seed_appearance(data_dir: &Path, value: Option<&str>) -> anyhow::Result<()> {
    let Some(value) = value else {
        return Ok(());
    };
    let appearance = match value {
        "dark" => Appearance::Dark,
        "light" => Appearance::Light,
        "system" => Appearance::System,
        other => bail!("{THEME_VAR} must be dark, light or system, not `{other}`"),
    };
    let path = AppPaths::in_dir(data_dir).settings;
    if path.exists() {
        return Ok(());
    }
    let mut settings = Settings::default();
    settings.appearance = appearance;
    save_json(&path, &settings).with_context(|| format!("cannot seed {}", path.display()))
}
