//! Which target each environment secret has been sent to on this machine. A value read from
//! `DBENTO_SECRET_*`, `DBENTO_AI_PASSWORD_*`, `DBENTO_SSH_PASSWORD_*`,
//! `DBENTO_SSH_JUMP_PASSWORD_*` or `DBENTO_PROXY_PASSWORD_*` goes only to a target it went to
//! before: the first use records the target, any other is refused until pinned.
//! The record keeps variable names and target digests, never values or host names.

use crate::ca::{CaPem, bind_ca, read_ca};
use crate::paths::StatePaths;
use crate::secrets::{
    HintAudience, Secret, SecretError, SecretKey, ai_password_env_var, database_env_var,
    jump_password_env_var, proxy_password_env_var, ssh_password_env_var,
};
use crate::session::withheld::login_shown;
use crate::session::{has_host_to_correct, refuses_host};
use crate::ssh::{ResolvedSsh, SshHop, replace_file};
use crate::workspace::{ConnectionConfig, Engine, SecretPin, SecretSource, TlsMode};
use dbento_workspace::{FieldKind, shown as masked};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs::File;
use std::io::ErrorKind;
use std::path::PathBuf;
use std::sync::Mutex;

/// The record file's first line; a rewrite always starts with it.
const HEADER: &str =
    "# Dbento: which target each environment secret was sent to. No values are kept.";

/// A fixed-length digest of a tagged target, the only form of a target the record keeps.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct TargetDigest(String);

impl TargetDigest {
    /// First 16 bytes of SHA-256 over `tagged`, hex-encoded.
    pub fn of(tagged: &str) -> TargetDigest {
        TargetDigest(hex::encode(&Sha256::digest(tagged.as_bytes())[..16]))
    }

    /// The 32 lowercase hex characters.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// A digest read back from the record, or `None` when the text is not 32 lowercase hex.
    fn parse(text: &str) -> Option<TargetDigest> {
        let hex = |b: u8| b.is_ascii_digit() || (b'a'..=b'f').contains(&b);
        (text.len() == 32 && text.bytes().all(hex)).then(|| TargetDigest(text.to_owned()))
    }
}

/// Where an environment secret is about to be sent: the tagged pin that is digested, and a
/// readable form for messages, where a field that may hold a login is withheld. `Debug` prints
/// only the readable form.
#[non_exhaustive]
#[derive(Clone, PartialEq, Eq)]
pub struct EnvTarget {
    tagged: String,
    readable: String,
}

impl fmt::Debug for EnvTarget {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EnvTarget")
            .field("readable", &self.readable)
            .finish_non_exhaustive()
    }
}

impl EnvTarget {
    /// The database server `conn`'s password goes to, named with the route it travels and the
    /// TLS it is sent under. With a `tls_ca`, tagged by the digest of `ca`, read from that path;
    /// without it, or for another path, `CaUnbound`.
    pub fn database(conn: &ConnectionConfig, ca: Option<&CaPem>) -> Result<EnvTarget, SecretError> {
        let mut readable = format!("{} {}", conn.engine_label(), conn.display_target());
        if let Some(ssh) = conn.ssh() {
            readable.push_str(&format!(" via {}", masked(FieldKind::SshHost, ssh.host())));
            if let Some(port) = ssh.port() {
                readable.push_str(&format!(":{port}"));
            }
        } else if let Some(proxy) = conn.proxy() {
            readable.push_str(&format!(
                " through {}://{}:{}",
                proxy.kind.name(),
                bracketed(&masked(FieldKind::Host, &proxy.host)),
                proxy.port
            ));
        }
        readable.push_str(&tls_suffix(conn, ca));
        Ok(EnvTarget {
            tagged: bound_tag(conn, &conn.secret_pin(), ca)?,
            readable: shown(&readable),
        })
    }

    /// The database server the AI login's password goes to; `None` without `ai.user`. Tagged
    /// like the database with the AI login's pin, so a changed `ai.user` is another target.
    pub fn ai(
        conn: &ConnectionConfig,
        ca: Option<&CaPem>,
    ) -> Result<Option<EnvTarget>, SecretError> {
        let (Some(pin), Some(user)) = (conn.ai_secret_pin(), conn.ai().and_then(|ai| ai.user()))
        else {
            return Ok(None);
        };
        let readable = format!(
            "{} {} as AI login {}{}",
            conn.engine_label(),
            conn.display_target(),
            masked(FieldKind::User, user),
            tls_suffix(conn, ca)
        );
        Ok(Some(EnvTarget {
            tagged: bound_tag(conn, &pin, ca)?,
            readable: shown(&readable),
        }))
    }

    /// The target `conn`'s password was recorded under before TLS joined the pin; `None` for
    /// an engine whose pin did not change.
    #[doc(hidden)]
    pub fn database_v1(conn: &ConnectionConfig) -> Option<EnvTarget> {
        let pin = conn.secret_pin_v1()?;
        Some(EnvTarget {
            tagged: format!("db:{}", pin.as_str()),
            readable: shown(&format!(
                "{} {}",
                conn.engine_label(),
                conn.display_target()
            )),
        })
    }

    /// As `database_v1`, for the AI login; `None` also without `ai.user`.
    #[doc(hidden)]
    pub fn ai_v1(conn: &ConnectionConfig) -> Option<EnvTarget> {
        let pin = conn.ai_secret_pin_v1()?;
        let user = conn.ai()?.user()?;
        Some(EnvTarget {
            tagged: format!("db:{}", pin.as_str()),
            readable: shown(&format!(
                "{} {} as AI login {}",
                conn.engine_label(),
                conn.display_target(),
                masked(FieldKind::User, user)
            )),
        })
    }

    /// `database_v1`, only where `conn` lets a v1 record carry over to its current target.
    pub(crate) fn database_carried(conn: &ConnectionConfig) -> Option<EnvTarget> {
        EnvTarget::database_v1(conn).filter(|_| conn.pin_migrates_from_v1())
    }

    /// As `database_carried`, for the AI login.
    pub(crate) fn ai_carried(conn: &ConnectionConfig) -> Option<EnvTarget> {
        EnvTarget::ai_v1(conn).filter(|_| conn.pin_migrates_from_v1())
    }

    /// The SSH server an SSH password logs in to.
    pub fn ssh(conn: &ConnectionConfig, resolved: &ResolvedSsh) -> EnvTarget {
        let login = resolved.login();
        EnvTarget {
            tagged: format!("ssh:{login}"),
            readable: shown(&format!("ssh {}", login_shown(conn, &login))),
        }
    }

    /// The jump host a hop password logs in to: tagged like an SSH server, so a pin follows
    /// the login, and named as a jump in messages.
    pub fn jump(conn: &ConnectionConfig, hop: &SshHop) -> EnvTarget {
        let login = hop.login();
        EnvTarget {
            tagged: format!("ssh:{login}"),
            readable: shown(&format!("ssh jump {}", login_shown(conn, &login))),
        }
    }

    /// The proxy a proxy password logs in to; `None` without a proxy user.
    pub fn proxy(conn: &ConnectionConfig) -> Option<EnvTarget> {
        let proxy = conn.proxy()?;
        let login = proxy.login()?;
        Some(EnvTarget {
            tagged: format!("proxy:{login}"),
            readable: shown(&format!("proxy {}", proxy.shown_login()?)),
        })
    }

    /// The digest the record keeps for this target.
    pub fn digest(&self) -> TargetDigest {
        TargetDigest::of(&self.tagged)
    }

    /// The target as messages name it.
    pub fn readable(&self) -> &str {
        &self.readable
    }
}

/// `db:<pin>`, with `|ca:<hex>` when the pin names a CA: the identity a bound key's entry has.
fn bound_tag(
    conn: &ConnectionConfig,
    pin: &SecretPin,
    ca: Option<&CaPem>,
) -> Result<String, SecretError> {
    // The key's own binding folds the digest in, so the tag and the keychain agree on it.
    let key = bind_ca(&SecretKey::password("", conn.name(), pin), ca)?;
    let id = key.bound_id()?;
    Ok(format!("db:{}", id.pin().unwrap_or_default()))
}

/// ` [tls verify]`, ` [tls off]` or ` [tls verify, ca <fingerprint>]` for an engine whose pin
/// names its TLS; libSQL always verifies, so it shows only its CA. Empty for other engines.
fn tls_suffix(conn: &ConnectionConfig, ca: Option<&CaPem>) -> String {
    let mut parts = Vec::new();
    match conn.engine() {
        Engine::Postgres | Engine::Mysql | Engine::Mssql | Engine::Redis | Engine::Surrealdb => {
            match conn.tls() {
                Some(TlsMode::Verify) => parts.push("tls verify".to_owned()),
                Some(TlsMode::Off) => parts.push("tls off".to_owned()),
                None => {}
            }
        }
        Engine::Libsql => {}
        Engine::Sqlite | Engine::Duckdb | Engine::Mongodb | Engine::Dynamodb | Engine::S3 => {
            return String::new();
        }
    }
    if let Some(ca) = ca.filter(|_| conn.secret_pin().tls_ca().is_some()) {
        parts.push(format!("ca {}", ca.fingerprint()));
    }
    if parts.is_empty() {
        String::new()
    } else {
        format!(" [{}]", parts.join(", "))
    }
}

/// `text` with every hidden character as `\u{hex}`, so a spoofed host cannot pass for another in
/// a message or a dialog. Backslashes stay single, keeping Windows file paths readable.
fn shown(text: &str) -> String {
    text.chars()
        .map(|c| {
            if crate::is_hidden_char(c) {
                format!("\\u{{{:x}}}", u32::from(c))
            } else {
                c.to_string()
            }
        })
        .collect()
}

/// An IPv6 literal in brackets, so the port that follows stays readable.
fn bracketed(host: &str) -> String {
    if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]")
    } else {
        host.to_owned()
    }
}

/// The per-machine record of which targets each environment variable's value was sent to.
pub trait EnvTargets: Send + Sync {
    /// The digests `variable`'s value was sent to; empty when it has no record.
    fn trusted(&self, variable: &str) -> Result<Vec<TargetDigest>, SecretError>;
    /// Adds `digest` to `variable`'s set; adding a present one changes nothing.
    fn add(&self, variable: &str, digest: &TargetDigest) -> Result<(), SecretError>;
}

type Entries = BTreeMap<String, BTreeSet<TargetDigest>>;

/// The record as a file of `<VARIABLE> <digest>` lines under Dbento's state folder.
#[derive(Debug, Clone)]
pub struct FileEnvTargets {
    path: Option<PathBuf>,
}

impl FileEnvTargets {
    /// `None` means no state location: reads find nothing, writes fail with EnvTargetsUnwritable.
    pub fn new(path: Option<PathBuf>) -> FileEnvTargets {
        FileEnvTargets { path }
    }

    /// The record at `paths.env_secret_targets`, or one with no location without state paths.
    pub fn from_state(paths: Option<&StatePaths>) -> FileEnvTargets {
        FileEnvTargets::new(paths.map(|p| p.env_secret_targets.clone()))
    }

    /// Every entry in the file. An absent file, or one under a regular file, is an empty
    /// record; comments, blank and malformed lines are skipped, which only removes trust.
    fn read(&self) -> Result<Entries, SecretError> {
        let mut entries = Entries::new();
        let Some(path) = &self.path else {
            return Ok(entries);
        };
        let text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
                return Ok(entries);
            }
            Err(e) => {
                return Err(SecretError::EnvTargetsUnreadable {
                    path: path.clone(),
                    message: e.to_string(),
                });
            }
        };
        for line in text.lines().map(str::trim) {
            if line.starts_with('#') {
                continue;
            }
            let mut words = line.split_whitespace();
            if let (Some(variable), Some(digest), None) = (words.next(), words.next(), words.next())
                && let Some(digest) = TargetDigest::parse(digest)
            {
                entries
                    .entry(variable.to_owned())
                    .or_default()
                    .insert(digest);
            }
        }
        Ok(entries)
    }
}

impl EnvTargets for FileEnvTargets {
    fn trusted(&self, variable: &str) -> Result<Vec<TargetDigest>, SecretError> {
        Ok(self
            .read()?
            .remove(variable)
            .map(|set| set.into_iter().collect())
            .unwrap_or_default())
    }

    fn add(&self, variable: &str, digest: &TargetDigest) -> Result<(), SecretError> {
        let unwritable = |message: String| SecretError::EnvTargetsUnwritable {
            variable: variable.to_owned(),
            message,
        };
        let Some(path) = &self.path else {
            return Err(unwritable(
                "no folder for Dbento's state was found".to_owned(),
            ));
        };
        // Read, merge and rewrite the whole file, so a write never keeps a malformed line. The
        // record is replaced by rename, so writers serialize on a sidecar lock file instead; a
        // fresh handle per call makes two adds in one process exclude each other too.
        if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
            std::fs::create_dir_all(dir).map_err(|e| unwritable(e.to_string()))?;
        }
        let mut lock_name = path.file_name().unwrap_or_default().to_os_string();
        lock_name.push(".lock");
        let lock = File::options()
            .create(true)
            .truncate(false)
            .write(true)
            .open(path.with_file_name(lock_name))
            .map_err(|e| unwritable(e.to_string()))?;
        lock.lock().map_err(|e| unwritable(e.to_string()))?;
        let mut entries = self.read()?;
        if !entries
            .entry(variable.to_owned())
            .or_default()
            .insert(digest.clone())
        {
            return Ok(());
        }
        let mut text = format!("{HEADER}\n");
        for (name, digests) in &entries {
            for d in digests {
                text.push_str(&format!("{name} {}\n", d.as_str()));
            }
        }
        replace_file(path, &text).map_err(|e| unwritable(e.to_string()))
    }
}

/// The record in process memory, for tests and callers that must not touch the machine's.
#[derive(Debug, Default)]
pub struct MemoryEnvTargets {
    entries: Mutex<Entries>,
}

impl MemoryEnvTargets {
    /// An empty record.
    pub fn new() -> MemoryEnvTargets {
        MemoryEnvTargets::default()
    }

    fn entries(&self) -> std::sync::MutexGuard<'_, Entries> {
        self.entries.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl EnvTargets for MemoryEnvTargets {
    fn trusted(&self, variable: &str) -> Result<Vec<TargetDigest>, SecretError> {
        Ok(self
            .entries()
            .get(variable)
            .map(|set| set.iter().cloned().collect())
            .unwrap_or_default())
    }

    fn add(&self, variable: &str, digest: &TargetDigest) -> Result<(), SecretError> {
        self.entries()
            .entry(variable.to_owned())
            .or_default()
            .insert(digest.clone());
        Ok(())
    }
}

/// `value` back only when `variable` may go to `target`: no value touches nothing, no record
/// records `target` first, a known target passes, anything else is EnvTargetChanged. A record
/// holding `earlier` (the same target under an older pin) gains `target` and passes.
/// A host that holds a login is never recorded, or its correction would read as a new target.
/// `connection` and `owner` in the error are `conn.name()` and `conn.secret_owner()`.
pub(crate) fn admit_env_value(
    targets: &dyn EnvTargets,
    variable: &str,
    conn: &ConnectionConfig,
    target: &EnvTarget,
    earlier: Option<&EnvTarget>,
    value: Option<String>,
) -> Result<Option<Secret>, SecretError> {
    // Wrapped first, so a refused value is wiped when it drops.
    let Some(secret) = value.map(Secret::new) else {
        return Ok(None);
    };
    // The connect refuses this host and sends nothing, so its error is the one to show.
    if refuses_host(conn) {
        return Ok(Some(secret));
    }
    let digest = target.digest();
    let trusted = targets.trusted(variable)?;
    let carried = earlier.is_some_and(|e| trusted.contains(&e.digest()));
    if trusted.is_empty() || (carried && !trusted.contains(&digest)) {
        if !has_host_to_correct(conn) {
            targets.add(variable, &digest)?;
        }
    } else if !trusted.contains(&digest) {
        return Err(SecretError::EnvTargetChanged {
            variable: variable.to_owned(),
            connection: conn.name().to_owned(),
            owner: conn.secret_owner().to_owned(),
            target: target.readable().to_owned(),
        });
    }
    Ok(Some(secret))
}

/// Adds `target` to `variable`'s set: only for an explicit user action.
pub fn pin_env_target(
    targets: &dyn EnvTargets,
    variable: &str,
    target: &EnvTarget,
) -> Result<(), SecretError> {
    targets.add(variable, &target.digest())
}

/// One pinned variable a connection would read, and the target its value would go to.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnvUse {
    /// The variable's name, never its value.
    pub variable: String,
    /// Where the value would be sent.
    pub target: EnvTarget,
}

/// The pinned variables `conn` would read that `env` sets: database, AI login, SSH, each jump
/// host's `DBENTO_SSH_JUMP_PASSWORD_*` outermost first, then proxy. The SSH and jump host
/// passwords count only when `resolved` is given; hops sharing an alias each keep their own entry.
/// The `tls_ca` file is read here; when it cannot be read, a password bound to it is left out,
/// since the resolvers refuse before reading its variable.
pub fn pinned_env_uses(
    conn: &ConnectionConfig,
    resolved: Option<&ResolvedSsh>,
    env: &dyn Fn(&str) -> Option<String>,
) -> Vec<EnvUse> {
    // The same variable and target each resolver would hand to `admit_env_value`.
    let owner = conn.secret_owner();
    let route = resolved.filter(|_| conn.ssh().is_some());
    let ssh = route.map(|r| (ssh_password_env_var(owner), EnvTarget::ssh(conn, r)));
    let jumps = route.into_iter().flat_map(|r| &r.jumps).map(|hop| {
        (
            jump_password_env_var(&hop.alias),
            EnvTarget::jump(conn, hop),
        )
    });
    let proxy = EnvTarget::proxy(conn).map(|t| (proxy_password_env_var(owner), t));
    let ca = read_ca(conn).ok().flatten();
    let database = database_env_var(conn).zip(EnvTarget::database(conn, ca.as_ref()).ok());
    // `secret = "none"` leaves the AI login without a password too, so nothing is read.
    let ai = EnvTarget::ai(conn, ca.as_ref())
        .ok()
        .flatten()
        .filter(|_| !matches!(conn.secret_source(), SecretSource::None))
        .map(|t| (ai_password_env_var(owner), t));
    [database, ai, ssh]
        .into_iter()
        .flatten()
        .chain(jumps)
        .chain(proxy)
        .filter(|(variable, _)| env(variable).is_some())
        .map(|(variable, target)| EnvUse { variable, target })
        .collect()
}

/// The uses `pinned_env_uses` lists whose variable already has a trusted set that lacks the
/// use's target: exactly what the resolvers would refuse with EnvTargetChanged. Reads the
/// record only, never adds to it; a record that cannot be read is an error.
pub fn refused_env_uses(
    conn: &ConnectionConfig,
    resolved: Option<&ResolvedSsh>,
    env: &dyn Fn(&str) -> Option<String>,
    targets: &dyn EnvTargets,
) -> Result<Vec<EnvUse>, SecretError> {
    if refuses_host(conn) {
        return Ok(Vec::new());
    }
    // Same rule as `admit_env_value`: an empty set would be pinned on first use, not refused.
    // Twin hops share a variable, so each set is read once.
    // A set holding the v1 target the resolver would carry over is admitted, not refused.
    let mut sets: BTreeMap<String, Vec<TargetDigest>> = BTreeMap::new();
    let carried: BTreeMap<String, TargetDigest> = [
        database_env_var(conn).zip(EnvTarget::database_carried(conn)),
        EnvTarget::ai_carried(conn).map(|t| (ai_password_env_var(conn.secret_owner()), t)),
    ]
    .into_iter()
    .flatten()
    .map(|(variable, t)| (variable, t.digest()))
    .collect();
    let mut refused = Vec::new();
    for u in pinned_env_uses(conn, resolved, env) {
        if !sets.contains_key(&u.variable) {
            sets.insert(u.variable.clone(), targets.trusted(&u.variable)?);
        }
        let trusted = sets.get(&u.variable).map(Vec::as_slice).unwrap_or_default();
        let carries = carried
            .get(&u.variable)
            .is_some_and(|d| trusted.contains(d));
        if !trusted.is_empty() && !carries && !trusted.contains(&u.target.digest()) {
            refused.push(u);
        }
    }
    Ok(refused)
}

/// How to fix an EnvTargetChanged for `audience`, naming its `owner`; None for any other error.
/// `named_by_file` is true when the variable is the one `secret = { env }` names, which never
/// reads the keychain.
pub fn env_target_fix(
    e: &SecretError,
    audience: HintAudience,
    named_by_file: bool,
) -> Option<String> {
    // A derived child reads its owner's variable, so the pin always goes through the owner.
    let SecretError::EnvTargetChanged { owner, .. } = e else {
        return None;
    };
    let pin = format!("`dbento secret pin {owner}`");
    Some(match (audience, named_by_file) {
        (HintAudience::Cli | HintAudience::Ai, _) => {
            format!("If you made this change, run {pin} (add --yes without a terminal).")
        }
        (HintAudience::App, false) => format!(
            "Enter the password in the connection form (it is then tied to this server) or run {pin}."
        ),
        (HintAudience::App, true) => {
            format!("Switch the password source to Keychain and enter it, or run {pin}.")
        }
    })
}

#[cfg(test)]
mod tests;
