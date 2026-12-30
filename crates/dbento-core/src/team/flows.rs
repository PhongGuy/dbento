//! The account and folder flows: signing in to and out of a team server, listing its
//! workspaces, refreshing a bound folder's role, and joining, syncing and settling a folder.
//! Every call blocks; tokens stay in a [`TokenStore`].

use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use super::driver::ended_by;
use super::machine::Ended;
use super::settle::{second_name, settle_path};
use super::submodule::SubmoduleMove;
use super::{
    AccountRecord, ApiError, BindingRecord, ConflictList, ConflictStore, FailureRecord,
    PotluckClient, RemoteWorkspace, Role, ServerUrl, SyncFailure, SyncOutcome, TeamAccount,
    TeamFile, TeamFileError, TeamToken, TokenStore, public_url_of, sync_once,
};
use crate::git::run::{self, Reach};
use crate::git::{
    BroughtBack, CloneError, GitError, GitOptions, HeldBack, KeptHere, LeftOut, PrivateHold,
    SyncError, TeamDeletes, bring_back, carry, clone, ensure_on_branch, held_back, keep_here, kept,
    left_out, open_question, set_up, unsent,
};
use crate::paths::StatePaths;
use crate::secrets::SecretError;
use crate::{EditPlan, SecretRename, Workspace, secret_renames};

/// What to tell a member the server no longer lists.
pub(super) const NO_ACCESS: &str = "You no longer have access to this workspace on the server. Ask \
     to be added again, then sync again. Your files stay in this folder.";

/// How a login proves who the user is.
#[non_exhaustive]
pub enum Credential {
    /// A password, exchanged for a new session token.
    Password(String),
    /// A token minted elsewhere, checked against the server's idea of its user.
    Token(TeamToken),
}

impl fmt::Debug for Credential {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Credential::Password(_) => f.write_str("Password(…)"),
            Credential::Token(_) => f.write_str("Token(…)"),
        }
    }
}

/// How a logout went on the server; the local account and token are gone either way.
#[non_exhaustive]
#[derive(Debug)]
pub struct LogoutReport {
    /// Whether the server no longer accepts the token.
    pub revoked: bool,
    /// Why the token may still be live on the server, when it might be.
    pub note: Option<String>,
}

/// Why a login failed; nothing was kept.
#[non_exhaustive]
#[derive(Debug, thiserror::Error)]
pub enum LoginError {
    /// The server refused, could not be reached or cannot host Dbento workspaces.
    #[error(transparent)]
    Api(ApiError),
    /// The token belongs to another user than the one named.
    #[error("signed in as {got}, not {expected}")]
    UserMismatch {
        /// The user named at login.
        expected: String,
        /// The token's user.
        got: String,
    },
    /// The token store failed.
    #[error(transparent)]
    Tokens(SecretError),
    /// The team file failed.
    #[error(transparent)]
    File(TeamFileError),
}

/// Why a logout failed.
#[non_exhaustive]
#[derive(Debug, thiserror::Error)]
pub enum LogoutError {
    /// There is no such account to sign out.
    #[error("not signed in to {server}; run `dbento team login {server} --user <name>`")]
    NotSignedIn {
        /// The server asked about.
        server: String,
    },
    /// The token store failed.
    #[error(transparent)]
    Tokens(SecretError),
    /// The team file failed.
    #[error(transparent)]
    File(TeamFileError),
}

/// Why the workspace list could not be read.
#[non_exhaustive]
#[derive(Debug, thiserror::Error)]
pub enum WorkspacesError {
    /// There is no account on this server.
    #[error("not signed in to {server}; run `dbento team login {server} --user <name>`")]
    NotSignedIn {
        /// The server asked about.
        server: String,
    },
    /// The account has no token in the store.
    #[error("signed out of {server}; run `dbento team login`")]
    SignedOut {
        /// The account's server.
        server: String,
    },
    /// The server refused or could not be reached.
    #[error(transparent)]
    Api(ApiError),
    /// The token store failed.
    #[error(transparent)]
    Tokens(SecretError),
    /// The team file failed.
    #[error(transparent)]
    File(TeamFileError),
}

/// Why a bound folder's role could not be refreshed.
#[non_exhaustive]
#[derive(Debug, thiserror::Error)]
pub enum RefreshError {
    /// The folder is not bound to a team workspace.
    #[error("not a team workspace; join it with `dbento team join`")]
    NotBound,
    /// The binding's account is not signed in.
    #[error("not signed in to {server}; run `dbento team login {server} --user <name>`")]
    NotSignedIn {
        /// The binding's server.
        server: String,
    },
    /// The binding's account has no token in the store.
    #[error("signed out of {server}; run `dbento team login`")]
    SignedOut {
        /// The binding's server.
        server: String,
    },
    /// The workspace is no longer in the account's list.
    #[error("{NO_ACCESS}")]
    NoAccess,
    /// The server refused or could not be reached.
    #[error(transparent)]
    Api(ApiError),
    /// The token store failed.
    #[error(transparent)]
    Tokens(SecretError),
    /// The team file failed.
    #[error(transparent)]
    File(TeamFileError),
}

/// Signs `username` in on `server` and keeps the session: the token in `tokens`, the account
/// in the team file. The server is checked before any credential is sent; a password mints a
/// new token, a token is checked with `me`. Any failure leaves the earlier session in place.
pub fn team_login(
    tokens: &dyn TokenStore,
    paths: &StatePaths,
    server: &ServerUrl,
    username: &str,
    credential: Credential,
    allow_insecure_http: bool,
) -> Result<AccountRecord, LoginError> {
    let client = PotluckClient::new(server, allow_insecure_http).map_err(LoginError::Api)?;
    client.server_info().map_err(LoginError::Api)?;
    let (token, token_id, username) = match credential {
        Credential::Password(password) => {
            let signed = client
                .sign_in(username, &password)
                .map_err(LoginError::Api)?;
            (signed.token, Some(signed.token_id), signed.username)
        }
        Credential::Token(token) => {
            let got = client.me(&token).map_err(LoginError::Api)?;
            if got != username {
                return Err(LoginError::UserMismatch {
                    expected: username.to_owned(),
                    got,
                });
            }
            (token, None, got)
        }
    };
    // Only a freshly minted token is ours to give back when keeping it fails.
    let give_back = || {
        if let Some(id) = &token_id {
            let _ = client.revoke(&token, id);
        }
    };

    let file = TeamFile::new(&paths.team);
    let account = TeamAccount::new(server.clone(), username.as_str());
    let previous = file
        .load()
        .ok()
        .and_then(|d| d.account(server, Some(&username)).cloned());
    let previous_token = tokens.get(&account).ok().flatten();
    if let Err(e) = tokens.set(&account, &token) {
        give_back();
        return Err(LoginError::Tokens(e));
    }
    let record = AccountRecord::new(server, &username, token_id.clone(), allow_insecure_http);
    if let Err(e) = file.update(|d| d.put_account(record.clone())) {
        // The file still names the earlier session, so the store must hold its token again.
        let _ = match &previous_token {
            Some(old) => tokens.set(&account, old),
            None => tokens.delete(&account),
        };
        give_back();
        return Err(LoginError::File(e));
    }
    // The new session is kept; retire the one it replaced with the new token. A pasted token's
    // id is unknown and may be the replaced one, so only a freshly minted token retires it.
    if let (Some(old_id), Some(new_id)) = (previous.and_then(|p| p.token_id), &token_id)
        && old_id != *new_id
    {
        let _ = client.revoke(&token, &old_id);
    }
    Ok(record)
}

/// Revokes the account's token on the server where it can, then forgets the token and the
/// account. Bindings stay, so signing in again resumes them.
pub fn team_logout(
    tokens: &dyn TokenStore,
    paths: &StatePaths,
    server: &ServerUrl,
    username: Option<&str>,
) -> Result<LogoutReport, LogoutError> {
    let file = TeamFile::new(&paths.team);
    let not_signed_in = || LogoutError::NotSignedIn {
        server: server.to_string(),
    };
    let record = file
        .load()
        .map_err(LogoutError::File)?
        .account(server, username)
        .cloned()
        .ok_or_else(not_signed_in)?;
    let account = TeamAccount::new(server.clone(), record.username.as_str());
    let token = tokens.get(&account).map_err(LogoutError::Tokens)?;
    let report = revoke(server, &record, token.as_ref());
    tokens.delete(&account).map_err(LogoutError::Tokens)?;
    file.update(|d| d.remove_account(server, &record.username))
        .map_err(LogoutError::File)?;
    Ok(report)
}

/// Asks the server to revoke the account's token. A server that no longer knows it counts as
/// revoked; anything else is reported in a note and never stops the logout.
fn revoke(server: &ServerUrl, record: &AccountRecord, token: Option<&TeamToken>) -> LogoutReport {
    let not_revoked = |note: String| LogoutReport {
        revoked: false,
        note: Some(note),
    };
    let Some(token_id) = &record.token_id else {
        return not_revoked("the token came from --token-stdin; revoke it on the server".into());
    };
    let Some(token) = token else {
        return not_revoked("no token was stored; revoke it on the server".into());
    };
    let outcome = PotluckClient::new(server, record.insecure_http)
        .and_then(|client| client.revoke(token, token_id));
    match outcome {
        Ok(()) | Err(ApiError::Unauthenticated | ApiError::NotFound(_)) => LogoutReport {
            revoked: true,
            note: None,
        },
        Err(e) => not_revoked(format!(
            "the token was not revoked ({e}); revoke it on the server"
        )),
    }
}

/// The account's workspaces on `server`, sorted by team then slug.
pub fn team_workspaces(
    tokens: &dyn TokenStore,
    paths: &StatePaths,
    server: &ServerUrl,
    username: Option<&str>,
) -> Result<Vec<RemoteWorkspace>, WorkspacesError> {
    let record = TeamFile::new(&paths.team)
        .load()
        .map_err(WorkspacesError::File)?
        .account(server, username)
        .cloned()
        .ok_or_else(|| WorkspacesError::NotSignedIn {
            server: server.to_string(),
        })?;
    let account = TeamAccount::new(server.clone(), record.username.as_str());
    let token = tokens
        .get(&account)
        .map_err(WorkspacesError::Tokens)?
        .ok_or_else(|| WorkspacesError::SignedOut {
            server: server.to_string(),
        })?;
    let client = PotluckClient::new(server, record.insecure_http).map_err(WorkspacesError::Api)?;
    let mut list = client.workspaces(&token).map_err(WorkspacesError::Api)?;
    list.sort_by(|a, b| (&a.team, &a.slug).cmp(&(&b.team, &b.slug)));
    Ok(list)
}

/// Asks the server for the role of the workspace `dir` is bound to and records it when it
/// changed. Returns the binding as it now stands.
pub fn refresh_role(
    tokens: &dyn TokenStore,
    paths: &StatePaths,
    dir: &Path,
) -> Result<BindingRecord, RefreshError> {
    let file = TeamFile::new(&paths.team);
    let data = file.load().map_err(RefreshError::File)?;
    let (folder, binding) = data.binding_for(dir).ok_or(RefreshError::NotBound)?;
    let not_signed_in = || RefreshError::NotSignedIn {
        server: binding.server.clone(),
    };
    let server = ServerUrl::parse(&binding.server).map_err(|_| not_signed_in())?;
    let record = data
        .account(&server, Some(&binding.username))
        .cloned()
        .ok_or_else(not_signed_in)?;
    let account = TeamAccount::new(server.clone(), binding.username.as_str());
    let token = tokens
        .get(&account)
        .map_err(RefreshError::Tokens)?
        .ok_or_else(|| RefreshError::SignedOut {
            server: binding.server.clone(),
        })?;
    let client = PotluckClient::new(&server, record.insecure_http).map_err(RefreshError::Api)?;
    let remote = client
        .workspaces(&token)
        .map_err(RefreshError::Api)?
        .into_iter()
        .find(|w| w.team == binding.team && w.slug == binding.workspace)
        .ok_or(RefreshError::NoAccess)?;
    if remote.role == binding.role {
        return Ok(binding);
    }
    let role = remote.role;
    let io_failed = |e: std::io::Error| {
        RefreshError::File(TeamFileError::Io {
            path: paths.team.clone(),
            message: e.to_string(),
        })
    };
    // Only the role changes, and only if the binding is still there: an unlink meanwhile wins.
    let key = folder.to_string_lossy().into_owned();
    let rewritten = file
        .update(|d| {
            let mut current = d.bindings().get(&key).cloned()?;
            current.role = role;
            Some(d.put_binding(&folder, current.clone()).map(|()| current))
        })
        .map_err(RefreshError::File)?;
    rewritten.ok_or(RefreshError::NotBound)?.map_err(io_failed)
}

/// One finished sync of a bound folder.
#[non_exhaustive]
#[derive(Debug)]
pub struct FolderSync {
    /// The bound folder that synced.
    pub dir: PathBuf,
    /// Its binding as it now stands.
    pub binding: BindingRecord,
    /// How the cycle ended.
    pub outcome: SyncOutcome,
    /// Connections the server's changes renamed, whose saved secrets can follow.
    pub renames: Vec<SecretRename>,
    /// The files it left here as the rule that hid them is gone, until the user says whether they go
    /// to the team.
    pub held_back: Option<HeldBack>,
}

/// Which side of a conflicted path to keep.
#[non_exhaustive]
#[derive(Debug, Clone, Copy)]
pub enum Resolution {
    /// Put the saved local side in the file's place and push it.
    KeepMine,
    /// Leave the file as it is, save the local side beside it under a free name and push that.
    KeepBoth,
    /// Leave the file as it is and drop the saved local side.
    TakeTheirs,
}

/// How to settle one conflict.
#[non_exhaustive]
#[derive(Debug, Clone)]
pub struct Settle {
    /// Which side to keep.
    pub choice: Resolution,
    /// The code of the saved version meant, needed when the path has several.
    pub copy: Option<String>,
    /// The code of the newer text in the folder that [`Resolution::KeepMine`] may replace.
    pub replace: Option<String>,
}

impl Settle {
    /// `choice` for the only saved version of a path, replacing no newer text.
    pub fn new(choice: Resolution) -> Settle {
        Settle {
            choice,
            copy: None,
            replace: None,
        }
    }

    /// The same for the saved version `code` stands for.
    pub fn copy(mut self, code: impl Into<String>) -> Settle {
        self.copy = Some(code.into());
        self
    }

    /// The same, also over the newer text `code` stands for.
    pub fn replace(mut self, code: impl Into<String>) -> Settle {
        self.replace = Some(code.into());
        self
    }
}

/// Why a folder could not join a team workspace.
#[non_exhaustive]
#[derive(Debug, thiserror::Error)]
pub enum JoinError {
    /// There is no account on this server.
    #[error("not signed in to {server}; run `dbento team login {server} --user <name>`")]
    NotSignedIn {
        /// The server asked about.
        server: String,
    },
    /// The account has no token in the store.
    #[error("signed out of {server}; run `dbento team login`")]
    SignedOut {
        /// The account's server.
        server: String,
    },
    /// The account's list has no such Dbento workspace.
    #[error("no workspace {0} of kind dbento is open to you on the server")]
    NoSuchWorkspace(String),
    /// The folder holds files that are not this workspace's clone.
    #[error("{} is not empty; join into a new or empty folder", .0.display())]
    NotEmpty(PathBuf),
    /// The folder, or one around it, is bound already.
    #[error("{} is already joined to a team workspace", .0.display())]
    AlreadyBound(PathBuf),
    /// The server refused or could not be reached.
    #[error(transparent)]
    Api(ApiError),
    /// Cloning failed.
    #[error(transparent)]
    Clone(CloneError),
    /// The token store failed.
    #[error(transparent)]
    Tokens(SecretError),
    /// The team file failed.
    #[error(transparent)]
    File(TeamFileError),
}

/// Why a bound folder could not sync.
#[non_exhaustive]
#[derive(Debug, thiserror::Error)]
pub enum FolderSyncError {
    /// The folder is not bound to a team workspace.
    #[error("not a team workspace; join it with `dbento team join`")]
    NotBound,
    /// The binding's account is not signed in.
    #[error("not signed in to {server}; run `dbento team login {server} --user <name>`")]
    NotSignedIn {
        /// The binding's server.
        server: String,
    },
    /// The binding's account has no token, or the server no longer accepts it.
    #[error("signed out of {server}; run `dbento team login`")]
    SignedOut {
        /// The binding's server.
        server: String,
    },
    /// The workspace is no longer in the account's list.
    #[error("{NO_ACCESS}")]
    NoAccess,
    /// The server refused or could not be reached.
    #[error(transparent)]
    Api(ApiError),
    /// The git cycle failed.
    #[error(transparent)]
    Sync(SyncError),
    /// The token store failed.
    #[error(transparent)]
    Tokens(SecretError),
    /// The team file failed.
    #[error(transparent)]
    File(TeamFileError),
}

/// Why a conflicted path could not be settled.
#[non_exhaustive]
#[derive(Debug, thiserror::Error)]
pub enum TeamResolveError {
    /// The path is empty, absolute or climbs out of the folder.
    #[error("{0} is not a path inside the workspace")]
    BadPath(String),
    /// The folder is not bound to a team workspace.
    #[error("not a team workspace; join it with `dbento team join`")]
    NotBound,
    /// No conflict kept a local side of this path.
    #[error("no saved copy of {0}; nothing to resolve")]
    NoSavedCopy(String),
    /// The folder holds a text at the path that is newer than the conflict; nothing was replaced.
    #[error("{path} changed again after this conflict. Nothing was replaced.")]
    Changed {
        /// The path asked about.
        path: String,
        /// Stands for the text in the folder now, for [`Settle::replace`].
        code: String,
        /// The file that keeps the local text; `None` when the local side is a delete.
        copy: Option<PathBuf>,
    },
    /// The path has several saved versions, or none of the code given; nothing was changed.
    #[error("{}", versions(path, codes))]
    Several {
        /// The path asked about.
        path: String,
        /// The code of each saved version, newest first, for [`Settle::copy`].
        codes: Vec<String>,
        /// The file that keeps each of them, in the same order; `None` for a delete.
        copies: Vec<Option<PathBuf>>,
    },
    /// A folder took the file's place; nothing was changed.
    #[error("{path} is a folder now. Move it out of the workspace and try again{}.", or_both(second_name(path).as_deref()))]
    FolderThere {
        /// The path asked about.
        path: String,
    },
    /// A folder above the path is a file now; nothing was changed.
    #[error(
        "{folder} is a file now, not a folder. Move it out of the workspace and try again{}.",
        or_both(both.as_deref())
    )]
    FileThere {
        /// The path asked about.
        path: String,
        /// The folder that is a file now.
        folder: String,
        /// Where [`Resolution::KeepBoth`] would save the local side, if it can.
        both: Option<String>,
    },
    /// Only one side of this conflict can be kept; nothing was changed.
    #[error("{0} cannot be kept twice; keep yours or theirs")]
    OnlyOne(String),
    /// The conflict is about a repository inside the workspace, whose files Dbento never touches;
    /// nothing was changed.
    #[error(
        "{} is a git repository of its own, so only git can put your side back. Nothing was changed.",
        .0.path
    )]
    Submodule(SubmoduleMove),
    /// A database is at the path, or it could not be checked for one; nothing was written.
    #[error("{0}")]
    Database(String),
    /// A folder on the way to the path is a link, so the file may lie outside the workspace;
    /// nothing was written.
    #[error("{0} is a link to another folder; put a real folder there, then try again")]
    LinkedFolder(String),
    /// Reading or writing the files failed.
    #[error("{0}")]
    Io(String),
    /// Another sync held the repository lock for the whole wait; nothing was written.
    #[error("another Dbento is syncing this workspace; try again")]
    Busy,
    /// A sync that was cut off had to be undone first, and files the user has to hear of were put
    /// back; nothing was settled.
    #[error("{0}")]
    PutBack(String),
    /// Keeping mine wrote the file back, but the sync after it failed.
    #[error(transparent)]
    Sync(FolderSyncError),
}

/// Clones workspace `full_name` (`team/slug`) of `server` into `dir` and binds the folder.
/// `dir` must be missing, empty, or a clone of that workspace left by an earlier join that
/// stopped before binding it. Returns the recorded binding.
pub fn team_join(
    tokens: &dyn TokenStore,
    paths: &StatePaths,
    server: &ServerUrl,
    username: Option<&str>,
    full_name: &str,
    dir: &Path,
    base: &GitOptions,
) -> Result<BindingRecord, JoinError> {
    let file = TeamFile::new(&paths.team);
    let data = file.load().map_err(JoinError::File)?;
    let record = data
        .account(server, username)
        .cloned()
        .ok_or_else(|| JoinError::NotSignedIn {
            server: server.to_string(),
        })?;
    let account = TeamAccount::new(server.clone(), record.username.as_str());
    let token = tokens
        .get(&account)
        .map_err(JoinError::Tokens)?
        .ok_or_else(|| JoinError::SignedOut {
            server: server.to_string(),
        })?;
    if let Some((bound, _)) = data.binding_for(dir) {
        return Err(JoinError::AlreadyBound(bound));
    }
    // A non-empty folder is only acceptable as this workspace's own clone, checked once the
    // workspace is known; anything else is refused before the network is asked.
    let occupied = match fs::read_dir(dir) {
        Ok(mut entries) => entries.next().is_some(),
        Err(e) if e.kind() == io::ErrorKind::NotFound => false,
        Err(e) => return Err(JoinError::Clone(CloneError::Io(e))),
    };
    let is_clone = dir.join(".git").symlink_metadata().is_ok();
    if occupied && !is_clone {
        return Err(JoinError::NotEmpty(dir.to_owned()));
    }
    let created = fs::symlink_metadata(dir).is_err();

    let no_such = || JoinError::NoSuchWorkspace(full_name.to_owned());
    let (team, slug) = full_name.split_once('/').ok_or_else(no_such)?;
    let client = PotluckClient::new(server, record.insecure_http).map_err(JoinError::Api)?;
    let remote = client
        .workspaces(&token)
        .map_err(JoinError::Api)?
        .into_iter()
        .find(|w| w.team == team && w.slug == slug)
        .ok_or_else(no_such)?;
    let public_url = public_url_of(&remote.git_url).map_err(JoinError::Api)?;
    // Git carries the token to this address, so it meets the same plain-http rule as the API.
    let cleartext = ServerUrl::parse(&public_url).is_ok_and(|url| url.is_insecure_http());
    if cleartext && !record.insecure_http {
        return Err(JoinError::Api(ApiError::InsecureHttp));
    }
    let binding = BindingRecord::new(
        server.as_str(),
        &public_url,
        &record.username,
        &remote.team,
        &remote.slug,
        &remote.default_branch,
        &remote.role,
    );
    let opts = base.clone().team_env(&public_url, token.expose());
    let target = binding.to_binding(dir);
    if occupied {
        if !is_clone_of(&target, &remote.git_url, &opts) {
            return Err(JoinError::NotEmpty(dir.to_owned()));
        }
        set_up(&target, &opts).map_err(JoinError::Clone)?;
    } else if let Err(e) = clone(&remote.git_url, &target, &opts) {
        if created {
            let _ = fs::remove_dir_all(dir);
        }
        return Err(JoinError::Clone(e));
    }
    let io_failed = |e: io::Error| {
        JoinError::File(TeamFileError::Io {
            path: paths.team.clone(),
            message: e.to_string(),
        })
    };
    file.update(|d| d.put_binding(dir, binding.clone()))
        .map_err(JoinError::File)?
        .map_err(io_failed)?;
    Ok(binding)
}

/// Whether the clone at `binding.dir` fetches from `git_url` and sits on the bound branch.
fn is_clone_of(binding: &super::Binding, git_url: &str, opts: &GitOptions) -> bool {
    let args = ["remote", "get-url", "origin"];
    let origin = match run::git_ok(&args, &binding.dir, Reach::Local, opts) {
        Ok(out) => String::from_utf8_lossy(&out.stdout).trim().to_owned(),
        Err(_) => return false,
    };
    origin == git_url && ensure_on_branch(binding, opts).is_ok()
}

/// One sync of the folder bound at or around `dir`: refreshes the role, runs one git cycle
/// and reports the connections the server's changes renamed. A git failure the server
/// confirms as a rejected token is `SignedOut`. A failure is recorded in the team file until a
/// sync ends well.
pub fn team_sync(
    tokens: &dyn TokenStore,
    paths: &StatePaths,
    dir: &Path,
    base: &GitOptions,
) -> Result<FolderSync, FolderSyncError> {
    let mut offline = false;
    let done = sync_folder(tokens, paths, dir, base, &mut offline);
    if let Err(e) = &done
        && !offline
        && let Some(why) = lasting(e)
    {
        let file = TeamFile::new(&paths.team);
        if let Some((folder, binding)) = file.load().ok().and_then(|d| d.binding_for(dir)) {
            let failed = SyncFailure::new(SystemTime::now(), why);
            // The error itself is what the caller has to hear of.
            let _ = record_sync(&file, &folder, binding, false, Some(&failed));
        }
    }
    done
}

/// [`team_sync`] without the record of a failure; `offline` tells that git failed for want of a
/// server.
fn sync_folder(
    tokens: &dyn TokenStore,
    paths: &StatePaths,
    dir: &Path,
    base: &GitOptions,
    offline: &mut bool,
) -> Result<FolderSync, FolderSyncError> {
    let file = TeamFile::new(&paths.team);
    let data = file.load().map_err(FolderSyncError::File)?;
    let (folder, stored) = data.binding_for(dir).ok_or(FolderSyncError::NotBound)?;
    let not_signed_in = || FolderSyncError::NotSignedIn {
        server: stored.server.clone(),
    };
    let signed_out = || FolderSyncError::SignedOut {
        server: stored.server.clone(),
    };
    let server = ServerUrl::parse(&stored.server).map_err(|_| not_signed_in())?;
    let record = data
        .account(&server, Some(&stored.username))
        .cloned()
        .ok_or_else(not_signed_in)?;
    let account = TeamAccount::new(server.clone(), stored.username.as_str());
    let token = tokens
        .get(&account)
        .map_err(FolderSyncError::Tokens)?
        .ok_or_else(signed_out)?;

    // Offline the stored role stands; git then reports whether the server is reachable.
    let binding = match refresh_role(tokens, paths, &folder) {
        Ok(b) => b,
        Err(RefreshError::Api(ApiError::Offline(_))) => stored.clone(),
        Err(RefreshError::Api(ApiError::Unauthenticated) | RefreshError::SignedOut { .. }) => {
            return Err(signed_out());
        }
        Err(RefreshError::NotBound) => return Err(FolderSyncError::NotBound),
        Err(RefreshError::NotSignedIn { .. }) => return Err(not_signed_in()),
        Err(RefreshError::NoAccess) => return Err(FolderSyncError::NoAccess),
        Err(RefreshError::Api(e)) => return Err(FolderSyncError::Api(e)),
        Err(RefreshError::Tokens(e)) => return Err(FolderSyncError::Tokens(e)),
        Err(RefreshError::File(e)) => return Err(FolderSyncError::File(e)),
    };

    let before = Workspace::open(&folder).ok();
    let (binding, outcome) =
        match sync_once(&binding.to_binding(&folder), token.expose(), paths, base) {
            Ok(outcome) => (binding, outcome),
            // Whoever stopped it is not kept waiting for the server.
            Err(e @ SyncError::Git(GitError::Cancelled)) => return Err(FolderSyncError::Sync(e)),
            Err(SyncError::Git(e)) => {
                // Git cannot tell a rejected token or a lost write role from other failures; the
                // API can. A demotion reruns the cycle once as a reader, so the save stays local.
                let failure = PotluckClient::new(&server, record.insecure_http)
                    .map_or(GitFailure::Other, |client| {
                        diagnose(tokens, paths, &folder, &client, &token)
                    });
                match failure {
                    GitFailure::SignedOut => return Err(signed_out()),
                    GitFailure::NoAccess => return Err(FolderSyncError::NoAccess),
                    GitFailure::Demoted(rec) => {
                        match sync_once(&rec.to_binding(&folder), token.expose(), paths, base) {
                            Ok(outcome) => (*rec, outcome),
                            Err(e) => return Err(FolderSyncError::Sync(e)),
                        }
                    }
                    unexplained @ (GitFailure::Offline | GitFailure::Other) => {
                        *offline = matches!(unexplained, GitFailure::Offline);
                        return Err(FolderSyncError::Sync(SyncError::Git(e)));
                    }
                }
            }
            Err(e) => return Err(FolderSyncError::Sync(e)),
        };
    let after = Workspace::open(&folder).ok();
    let renames = match (&before, &after) {
        (Some(old), Some(new)) => secret_renames(old, new),
        _ => Vec::new(),
    };

    let now = SystemTime::now();
    let (matched, failed) = match &outcome {
        SyncOutcome::Synced | SyncOutcome::ReadOnly => (true, None),
        SyncOutcome::Conflicted(_) => (false, None),
        SyncOutcome::Refused(refusal) => (false, Some(SyncFailure::refused(now, refusal.clone()))),
        SyncOutcome::ReadOnlyBlocked(block) => {
            (false, Some(SyncFailure::new(now, block.to_string())))
        }
    };
    let recorded = record_sync(&file, &folder, binding.clone(), matched, failed.as_ref());
    let binding = match recorded {
        Err(e) if matched => return Err(e),
        // What the server refused matters more than that it could not be recorded.
        recorded => recorded.unwrap_or(binding),
    };
    let held_back = match held_back(&binding.to_binding(&folder), base) {
        Err(e) if matched => return Err(FolderSyncError::Sync(e)),
        // A conflict or a refusal matters more, and the next sync tells this.
        held => held.unwrap_or_default(),
    };
    Ok(FolderSync {
        dir: folder,
        binding,
        outcome,
        renames,
        held_back,
    })
}

/// Puts every file of the team's that is missing from the folder bound at or around `dir` back, and
/// the text of every one that is empty there, those already committed but not sent included, without
/// the server. Each comes back as the branch holds it, or, when an unsent commit took it away, as
/// the folder and the team last both had it, so that the next sync merges what the team did since.
/// One the team deleted too stays gone, but for a `.gitignore` that kept files here. Files that one
/// hides and that were saved but not sent stay on this machine again. With anything in the way it
/// refuses with `BackBlocked` and overwrites nothing.
pub fn team_bring_back(
    paths: &StatePaths,
    dir: &Path,
    base: &GitOptions,
) -> Result<BroughtBack, FolderSyncError> {
    let data = TeamFile::new(&paths.team)
        .load()
        .map_err(FolderSyncError::File)?;
    let (folder, record) = data.binding_for(dir).ok_or(FolderSyncError::NotBound)?;
    bring_back(&record.to_binding(&folder), base).map_err(FolderSyncError::Sync)
}

/// What the server says about a git failure.
pub(crate) enum GitFailure {
    /// The server no longer accepts the token.
    SignedOut,
    /// The account may no longer push; the binding as now recorded.
    Demoted(Box<BindingRecord>),
    /// The workspace is gone from the account's list.
    NoAccess,
    /// The server cannot be reached.
    Offline,
    /// Nothing the server says explains it.
    Other,
}

/// Asks the server why git failed for bound `folder`: `me` tells a rejected token or an
/// unreachable server apart, then a role refresh tells a lost write role or lost access.
pub(crate) fn diagnose(
    tokens: &dyn TokenStore,
    paths: &StatePaths,
    folder: &Path,
    client: &PotluckClient,
    token: &TeamToken,
) -> GitFailure {
    match client.me(token) {
        Err(ApiError::Unauthenticated) => return GitFailure::SignedOut,
        Err(ApiError::Offline(_)) => return GitFailure::Offline,
        Ok(_) | Err(_) => {}
    }
    match refresh_role(tokens, paths, folder) {
        Ok(rec) if rec.to_binding(folder).role == Role::Read => GitFailure::Demoted(Box::new(rec)),
        Err(RefreshError::NoAccess) => GitFailure::NoAccess,
        Ok(_) | Err(_) => GitFailure::Other,
    }
}

/// Records how a sync of the folder went, unless it was unbound meanwhile: now as its last sync
/// when it `matched` the server, and the failure to show from here on.
pub(crate) fn record_sync(
    file: &TeamFile,
    folder: &Path,
    mut binding: BindingRecord,
    matched: bool,
    failed: Option<&SyncFailure>,
) -> Result<BindingRecord, FolderSyncError> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or_default();
    let failed = failed.map(FailureRecord::of);
    let enter = |binding: &mut BindingRecord| {
        if matched {
            binding.last_synced = Some(now);
        }
        binding.failed.clone_from(&failed);
    };
    let key = folder.to_string_lossy().into_owned();
    // Another process may have written since the caller read the file.
    let recorded = file
        .update_if(|d| {
            let Some(mut current) = d.bindings().get(&key).cloned() else {
                return (None, false);
            };
            if !matched && current.failed == failed {
                return (Some(Ok(current)), false);
            }
            enter(&mut current);
            let put = d.put_binding(folder, current.clone());
            (Some(put.map(|()| current)), true)
        })
        .map_err(FolderSyncError::File)?;
    match recorded {
        Some(Ok(current)) => Ok(current),
        Some(Err(e)) => Err(FolderSyncError::File(TeamFileError::Io {
            path: file.path().to_owned(),
            message: e.to_string(),
        })),
        None => {
            enter(&mut binding);
            Ok(binding)
        }
    }
}

/// What a sync that ended with `e` leaves to be told; nothing where it only did not get to run.
fn lasting(e: &FolderSyncError) -> Option<String> {
    match e {
        FolderSyncError::Sync(e) => match ended_by(e) {
            Ended::Failed(why) | Ended::PutBack(why) => Some(why),
            Ended::Synced
            | Ended::ReadOnly
            | Ended::Blocked(_)
            | Ended::Refused(_)
            | Ended::Busy
            | Ended::Offline
            | Ended::SignedOut
            | Ended::GitMissing
            | Ended::Unconfirmed(_)
            | Ended::BackBlocked(_)
            | Ended::PollSame => None,
        },
        FolderSyncError::Api(ApiError::Offline(_) | ApiError::Unauthenticated)
        | FolderSyncError::NotBound
        | FolderSyncError::NotSignedIn { .. }
        | FolderSyncError::SignedOut { .. }
        | FolderSyncError::File(_) => None,
        FolderSyncError::NoAccess | FolderSyncError::Api(_) | FolderSyncError::Tokens(_) => {
            Some(e.to_string())
        }
    }
}

fn versions(path: &str, codes: &[String]) -> String {
    match codes {
        [only] => {
            format!("{path} has one saved version, with the code {only}. Nothing was changed.")
        }
        _ => format!(
            "{path} has {} saved versions. Say which one you mean. Nothing was changed.",
            codes.len()
        ),
    }
}

/// The offer to save the text beside its old name; nothing where that is no choice.
fn or_both(name: Option<&str>) -> String {
    name.map_or_else(String::new, |name| {
        format!(", or use Keep both to save yours as {name}")
    })
}

/// The open conflicts of the folder bound at or around `dir`, without the lock and without the
/// server.
pub fn team_conflicts(
    paths: &StatePaths,
    dir: &Path,
    opts: &GitOptions,
) -> Result<ConflictList, FolderSyncError> {
    let data = TeamFile::new(&paths.team)
        .load()
        .map_err(FolderSyncError::File)?;
    let (folder, _) = data.binding_for(dir).ok_or(FolderSyncError::NotBound)?;
    ConflictStore::open(paths, &folder, opts)
        .and_then(|store| store.list(opts))
        .map_err(FolderSyncError::Sync)
}

/// The question the next sync of the folder bound at or around `dir` would ask before it deletes or
/// empties files for the team, as far as the last fetch tells; `None` when it would ask nothing, as for a
/// reader. Without the lock and the server, and it changes neither the folder, the index nor the
/// branch. While a sync runs or after one that was cut off it fails with `UnderWay`.
pub fn team_question(
    paths: &StatePaths,
    dir: &Path,
    opts: &GitOptions,
) -> Result<Option<TeamDeletes>, FolderSyncError> {
    let data = TeamFile::new(&paths.team)
        .load()
        .map_err(FolderSyncError::File)?;
    let (folder, record) = data.binding_for(dir).ok_or(FolderSyncError::NotBound)?;
    let binding = record.to_binding(&folder);
    match binding.role {
        Role::Read => Ok(None),
        Role::Write => open_question(&binding, opts).map_err(FolderSyncError::Sync),
    }
}

/// The files that syncing the folder bound at or around `dir` leaves on this machine though the user
/// may not know, by [reason](crate::LeftOutWhy). Empty for a reader, who sends nothing. It is worked
/// out afresh, without the lock and the server, and changes nothing.
pub fn team_left_out(
    paths: &StatePaths,
    dir: &Path,
    opts: &GitOptions,
) -> Result<Vec<LeftOut>, FolderSyncError> {
    look_for_left_out(paths, dir, opts, false)
}

/// [`team_left_out`] with what looks like a choice as well: files a narrower rule of the team
/// hides, databases and keys that no rule does, and repositories that are not ahead of the team's.
pub fn team_kept_here(
    paths: &StatePaths,
    dir: &Path,
    opts: &GitOptions,
) -> Result<Vec<LeftOut>, FolderSyncError> {
    look_for_left_out(paths, dir, opts, true)
}

fn look_for_left_out(
    paths: &StatePaths,
    dir: &Path,
    opts: &GitOptions,
    all: bool,
) -> Result<Vec<LeftOut>, FolderSyncError> {
    left_out(&bound(paths, dir)?, opts, all).map_err(FolderSyncError::Sync)
}

/// The files that a rule kept on this machine and that syncing the folder bound at or around `dir`
/// still leaves here though the rule is gone, as nobody has said yet whether they go to the team.
/// `None` for a reader, who sends nothing. It goes by what the last sync noted, without the lock and
/// the server, and changes nothing. Ask it only once [`team_question`] has nothing to ask.
pub fn team_held_back(
    paths: &StatePaths,
    dir: &Path,
    opts: &GitOptions,
) -> Result<Option<HeldBack>, FolderSyncError> {
    held_back(&bound(paths, dir)?, opts).map_err(FolderSyncError::Sync)
}

/// The files that syncing the folder bound at or around `dir` leaves here as the user has kept them
/// with [`team_keep_here`], though no rule hides them; as [`team_held_back`] otherwise. Changing one's
/// mind is [`GitOptions::share`] with this.
pub fn team_kept(
    paths: &StatePaths,
    dir: &Path,
    opts: &GitOptions,
) -> Result<Option<HeldBack>, FolderSyncError> {
    kept(&bound(paths, dir)?, opts).map_err(FolderSyncError::Sync)
}

/// The files that the user has shared with [`GitOptions::share`], or added in git by themselves, and
/// that are saved but not sent yet, as after a sync without the server. The next sync sends them
/// unless [`team_keep_here`] takes them back; as [`team_held_back`] otherwise.
pub fn team_unsent(
    paths: &StatePaths,
    dir: &Path,
    opts: &GitOptions,
) -> Result<Option<HeldBack>, FolderSyncError> {
    unsent(&bound(paths, dir)?, opts).map_err(FolderSyncError::Sync)
}

/// Answers [`team_held_back`] with no: its files stay on this machine for good, and so does every
/// other in a folder of the user's own that was private. Those of [`team_unsent`] leave the save and
/// stay as well. `None` when there are neither. It sends nothing.
pub fn team_keep_here(
    paths: &StatePaths,
    dir: &Path,
    opts: &GitOptions,
) -> Result<Option<KeptHere>, FolderSyncError> {
    keep_here(&bound(paths, dir)?, opts).map_err(FolderSyncError::Sync)
}

/// The binding of the folder bound at or around `dir`.
fn bound(paths: &StatePaths, dir: &Path) -> Result<super::Binding, FolderSyncError> {
    let data = TeamFile::new(&paths.team)
        .load()
        .map_err(FolderSyncError::File)?;
    let (folder, record) = data.binding_for(dir).ok_or(FolderSyncError::NotBound)?;
    Ok(record.to_binding(&folder))
}

/// Gets the saved queries of `plan`'s connection ready to move with its rename, which has to come
/// before the plan is applied: where a team syncs the workspace, what a rule keeps on this machine in
/// `queries/<old>/` stays here in `queries/<new>/` as well. Hold what this returns until
/// [`EditPlan::move_queries`] is done. After an error neither is to be done, as private queries could
/// be sent. It waits only a short while for a sync that runs.
pub fn team_carry_private(
    paths: &StatePaths,
    plan: &EditPlan,
    opts: &GitOptions,
) -> Result<PrivateHold, FolderSyncError> {
    let Some((old, new)) = plan.renamed_connection() else {
        return Ok(PrivateHold::none());
    };
    let dir = plan.workspace().dir();
    let data = TeamFile::new(&paths.team)
        .load()
        .map_err(FolderSyncError::File)?;
    match data.binding_for(dir) {
        // A workspace somewhere inside a bound folder is not what that syncs.
        Some((folder, _)) if fs::canonicalize(dir).is_ok_and(|dir| dir == folder) => {
            carry(&folder, old, new, opts).map_err(FolderSyncError::Sync)
        }
        _ => Ok(PrivateHold::none()),
    }
}

/// Settles one conflict on `rel` in the folder bound at or around `dir`, as `how` says, and
/// returns the sync that keeping mine or both ran. A text in the folder is replaced only if the
/// pull put it there, if it is the saved one or if `how` names its code: `Changed` otherwise.
/// `Several` asks which version is meant. After any error but `Sync` the conflict stays open and
/// no text is lost.
pub fn team_resolve(
    tokens: &dyn TokenStore,
    paths: &StatePaths,
    dir: &Path,
    rel: &str,
    how: &Settle,
    base: &GitOptions,
) -> Result<Option<FolderSync>, TeamResolveError> {
    let data = TeamFile::new(&paths.team)
        .load()
        .map_err(|e| TeamResolveError::Io(e.to_string()))?;
    let (folder, _) = data.binding_for(dir).ok_or(TeamResolveError::NotBound)?;
    settle_path(paths, &folder, rel, how, base)?;
    // The lock is free again here, so the sync can take it for itself.
    match how.choice {
        Resolution::KeepMine | Resolution::KeepBoth => team_sync(tokens, paths, &folder, base)
            .map(Some)
            .map_err(TeamResolveError::Sync),
        Resolution::TakeTheirs => Ok(None),
    }
}
