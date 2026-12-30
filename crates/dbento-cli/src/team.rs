//! `dbento team`: sign in to a Potluck team server, sign out, list its workspaces, and hand
//! the folder commands to `team_folder`. The password and token come from a prompt or stdin,
//! never argv, and the token is kept only in the token store.

use std::fmt::Display;
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use dbento_core::paths::StatePaths;
use dbento_core::{
    AccountRecord, ApiError, Credential, KeychainTokenStore, LoginError, MemoryTokenStore,
    Resolution, SecretError, ServerUrl, Settle, TeamAccount, TeamFile, TeamToken, TokenStore,
    WorkspacesError, team_login, team_logout, team_workspaces,
};

use crate::secret::read_secret;
use crate::team_folder::Answer;
use crate::{Exit, team_folder};

#[derive(clap::Subcommand)]
pub(crate) enum TeamCommand {
    /// Sign in; the password is read from the terminal prompt or the first line of stdin.
    Login {
        /// The team server's address.
        server: String,
        /// The account name.
        #[arg(long)]
        user: String,
        /// Read the password from the first line of stdin.
        #[arg(long, conflicts_with = "token_stdin")]
        password_stdin: bool,
        /// Read an existing access token from the first line of stdin instead of a password.
        #[arg(long)]
        token_stdin: bool,
        /// Allow plain http to a server that is not on this machine.
        #[arg(long)]
        insecure_http: bool,
    },
    /// Revoke the session token where possible and forget the account.
    Logout {
        /// The team server's address.
        server: String,
        /// The account, when several are signed in to the server.
        #[arg(long)]
        user: Option<String>,
    },
    /// List the workspaces open to the account.
    Workspaces {
        /// The team server's address.
        server: String,
        /// The account, when several are signed in to the server.
        #[arg(long)]
        user: Option<String>,
    },
    /// Clone a team workspace into a new or empty folder and bind it for syncing.
    ///
    /// To share an existing local workspace, a server admin imports it with
    /// `potluck admin workspace create --import`.
    Join {
        /// The team server's address.
        server: String,
        /// The workspace as `team/slug`.
        name: String,
        /// The folder to clone into; it must be missing or empty.
        #[arg(value_hint = clap::ValueHint::DirPath)]
        dir: PathBuf,
        /// The account, when several are signed in to the server.
        #[arg(long)]
        user: Option<String>,
    },
    /// Show the folder's team binding, account and sync state, without calling the server.
    Status,
    /// Save, pull and push the folder once.
    ///
    /// When many of the team's files, or `dbento.toml` or `.gitignore` alone, are missing from the
    /// folder or empty there, the sync asks before it takes them from the whole team. Without a
    /// terminal, and with `--watch`, it stops there with exit code 6 and prints the two commands
    /// that answer.
    ///
    /// A file that a rule in `.gitignore` kept on this machine stays here once the rule is gone, and
    /// everything else syncs. The sync names such files and prints the two commands that answer.
    #[command(after_long_help = "\
Exit codes:
  0  the folder is in sync, or Ctrl-C ended --watch
  1  the sync failed or was interrupted, or a saved conflict or what stays on this machine
     cannot be read
  2  the server refused the push
  3  the command line is wrong
  4  a conflict is open
  5  signed out of the server
  6  files are missing or empty and the question about them has no answer yet, or --share had
     the code of other files")]
    Sync {
        /// Keep syncing on every save and server change until Ctrl-C.
        #[arg(long, conflicts_with_all = ["delete", "bring_back", "share", "keep_here"])]
        watch: bool,
        /// Sync anyway: delete the missing files and empty the empty ones for the whole team. The
        /// code comes from the question, and counts only for the files that one named.
        #[arg(long, value_name = "CODE", conflicts_with_all = ["bring_back", "share", "keep_here"])]
        delete: Option<String>,
        /// Put every missing file of the team's back first, and the text of every empty one, a
        /// single one too.
        #[arg(long, conflicts_with_all = ["share", "keep_here"])]
        bring_back: bool,
        /// Send the files that a rule kept on this machine until it went, or that you kept here. The
        /// code comes from the question or the status, and counts only for the files that one named. To
        /// share only some of them, add those with "git add", then sync.
        #[arg(long, value_name = "CODE", conflicts_with = "keep_here")]
        share: Option<String>,
        /// Keep the files that wait for that answer on this machine for good, and those that were shared
        /// but not sent yet, then sync.
        #[arg(long)]
        keep_here: bool,
    },
    /// Settle one conflict: put your saved version in the file's place, save it beside the file, or
    /// drop it.
    ///
    /// `sync` and `status` print the commands for every open conflict and where your version is.
    /// Afterwards the conflicts that are left are listed.
    #[command(group(clap::ArgGroup::new("choice").required(true)), after_long_help = "\
Exit codes:
  0  the conflict is settled and no other is left
  1  it failed, or another saved conflict or what stays on this machine cannot be read
  2  the server refused the push
  3  the command line is wrong
  4  the conflict is settled and another conflict is open
  5  signed out of the server
  6  files are missing or empty and the question about them has no answer yet")]
    Resolve {
        /// The path relative to the workspace, as `sync` printed it. A code alone will do as well.
        #[arg(required_unless_present = "copy")]
        path: Option<String>,
        /// Put your saved version in the file's place and sync it.
        #[arg(long, group = "choice")]
        keep_mine: bool,
        /// Leave the file as it is, save your version beside it and sync that.
        #[arg(long, group = "choice")]
        keep_both: bool,
        /// Leave the file as it is and delete your saved version.
        #[arg(long, group = "choice")]
        take_theirs: bool,
        /// Which saved version is meant. The printed commands always say, so that one pasted later
        /// never settles another text.
        #[arg(long, value_name = "CODE")]
        copy: Option<String>,
        /// Put yours in place although the file changed after the conflict. The code is the one
        /// that was printed for the text that is there now.
        #[arg(long, value_name = "CODE", conflicts_with_all = ["keep_both", "take_theirs"])]
        replace: Option<String>,
    },
    /// Stop syncing the folder; its files and git history stay.
    Unlink,
}

/// Runs one team command. Every failure is printed here as `error: <message>`, so this never
/// hands an error back to `main`.
pub(crate) async fn run(workspace: Option<&Path>, cmd: TeamCommand) -> Exit {
    let Some(paths) = StatePaths::from_env() else {
        return failed("cannot find a state directory; set DBENTO_STATE_DIR");
    };
    let tokens = token_store(&paths);
    // Folder commands act on `--workspace`, else the working directory, made absolute so a
    // binding is found by the same key it was recorded under.
    let folder = || match workspace {
        Some(dir) => std::path::absolute(dir),
        None => std::env::current_dir(),
    };
    match cmd {
        TeamCommand::Join {
            server,
            name,
            dir,
            user,
        } => match std::path::absolute(&dir) {
            Ok(dir) => team_folder::join(
                tokens.as_ref(),
                &paths,
                &server,
                &name,
                &dir,
                user.as_deref(),
            ),
            Err(e) => failed(e),
        },
        TeamCommand::Status => match folder() {
            Ok(dir) => team_folder::status(tokens.as_ref(), &paths, &dir),
            Err(e) => failed(e),
        },
        TeamCommand::Sync {
            watch,
            delete,
            bring_back,
            share,
            keep_here,
        } => {
            let answer = match (delete, share) {
                (Some(code), _) => Answer::Delete(code),
                (None, Some(code)) => Answer::Share(code),
                (None, None) if bring_back => Answer::BringBack,
                (None, None) if keep_here => Answer::KeepHere,
                (None, None) => Answer::Ask,
            };
            match folder() {
                Ok(dir) if watch => team_folder::watch(tokens, &paths, &dir),
                Ok(dir) => team_folder::sync(tokens.as_ref(), &paths, &dir, answer).await,
                Err(e) => failed(e),
            }
        }
        TeamCommand::Resolve {
            path,
            keep_mine,
            keep_both,
            take_theirs: _,
            copy,
            replace,
        } => {
            let mut how = Settle::new(match (keep_mine, keep_both) {
                (true, _) => Resolution::KeepMine,
                (_, true) => Resolution::KeepBoth,
                _ => Resolution::TakeTheirs,
            });
            how.copy = copy;
            how.replace = replace;
            match folder() {
                Ok(dir) => {
                    team_folder::resolve(tokens.as_ref(), &paths, &dir, path.as_deref(), how)
                }
                Err(e) => failed(e),
            }
        }
        TeamCommand::Unlink => match folder() {
            Ok(dir) => team_folder::unlink(&paths, &dir),
            Err(e) => failed(e),
        },
        TeamCommand::Login {
            server,
            user,
            password_stdin,
            token_stdin,
            insecure_http,
        } => login(
            tokens.as_ref(),
            &paths,
            &server,
            &user,
            password_stdin,
            token_stdin,
            insecure_http,
        ),
        TeamCommand::Logout { server, user } => {
            let server = match parse_server(&server) {
                Ok(server) => server,
                Err(exit) => return exit,
            };
            match team_logout(tokens.as_ref(), &paths, &server, user.as_deref()) {
                Ok(report) => {
                    eprintln!("signed out of {server}");
                    if let Some(note) = report.note {
                        eprintln!("note: {note}");
                    }
                    Exit::Ok
                }
                Err(e) => failed(e),
            }
        }
        TeamCommand::Workspaces { server, user } => {
            let server = match parse_server(&server) {
                Ok(server) => server,
                Err(exit) => return exit,
            };
            match team_workspaces(tokens.as_ref(), &paths, &server, user.as_deref()) {
                Ok(list) => {
                    for ws in list {
                        println!(
                            "{}/{}  {}  {}",
                            ws.team, ws.slug, ws.role, ws.default_branch
                        );
                    }
                    Exit::Ok
                }
                Err(e) => workspaces_failed(&e),
            }
        }
    }
}

fn login(
    tokens: &dyn TokenStore,
    paths: &StatePaths,
    server: &str,
    user: &str,
    password_stdin: bool,
    token_stdin: bool,
    insecure_http: bool,
) -> Exit {
    let server = match parse_server(server) {
        Ok(server) => server,
        Err(exit) => return exit,
    };
    // Refuse plain http before asking for anything, so no credential is ever read for it.
    if server.is_insecure_http() && !insecure_http {
        return failed(ApiError::InsecureHttp);
    }
    let credential = match read_credential(&server, user, password_stdin, token_stdin) {
        Ok(credential) => credential,
        Err(message) => return failed(message),
    };
    match team_login(tokens, paths, &server, user, credential, insecure_http) {
        Ok(record) => {
            eprintln!("signed in as {} on {server}", record.username);
            Exit::Ok
        }
        Err(LoginError::Api(e)) => api_failed(&e),
        Err(e) => failed(e),
    }
}

/// The password or token from stdin when a flag asks for it, else from a terminal prompt.
fn read_credential(
    server: &ServerUrl,
    user: &str,
    password_stdin: bool,
    token_stdin: bool,
) -> Result<Credential, String> {
    // The read error never quotes the input, which may be the secret itself.
    let read = |input: &mut dyn std::io::BufRead| {
        read_secret(input)
            .map(|s| s.expose().to_owned())
            .map_err(|e| format!("{e:#}"))
    };
    if token_stdin {
        let text = read(&mut std::io::stdin().lock())?;
        return TeamToken::parse(&text)
            .map(Credential::Token)
            .ok_or_else(|| "that is not a team access token (plk_...)".to_owned());
    }
    if password_stdin {
        return read(&mut std::io::stdin().lock()).map(Credential::Password);
    }
    if !std::io::stdin().is_terminal() {
        return Err(
            "no terminal to ask for the password; pass --password-stdin or --token-stdin".into(),
        );
    }
    let typed = rpassword::prompt_password(format!("Password for {user} on {server}: "))
        .map_err(|e| format!("cannot read the password: {e}"))?;
    read(&mut typed.as_bytes()).map(Credential::Password)
}

fn parse_server(text: &str) -> Result<ServerUrl, Exit> {
    ServerUrl::parse(text).map_err(failed)
}

pub(crate) fn failed(e: impl Display) -> Exit {
    eprintln!("error: {e}");
    Exit::Failed
}

/// A 401 means the session is gone, which callers tell apart from other failures by exit code.
pub(crate) fn api_failed(e: &ApiError) -> Exit {
    match e {
        ApiError::Unauthenticated => {
            eprintln!("error: {e}");
            Exit::SignedOut
        }
        ApiError::RateLimited { retry_after_secs } => {
            eprintln!("error: {}", rate_limit_message(*retry_after_secs));
            Exit::Failed
        }
        _ => failed(e),
    }
}

/// The longest server wait worth naming; a zero or longer one reads as "later".
const NAMED_WAIT_MAX_SECS: u64 = 3600;

fn rate_limit_message(retry_after_secs: Option<u64>) -> String {
    match retry_after_secs {
        Some(secs @ 1..=NAMED_WAIT_MAX_SECS) => {
            format!("too many attempts; try again in {secs} s")
        }
        _ => "too many attempts; try again later".to_owned(),
    }
}

fn workspaces_failed(e: &WorkspacesError) -> Exit {
    match e {
        WorkspacesError::SignedOut { .. } => {
            eprintln!("error: {e}");
            Exit::SignedOut
        }
        WorkspacesError::Api(api) => api_failed(api),
        _ => failed(e),
    }
}

/// The platform keychain's token store, opened on first use. With `DBENTO_TEST_NO_KEYCHAIN`
/// set (debug builds) every call fails `SecretError::Unavailable` without opening it.
#[derive(Default)]
pub(crate) struct LazyTokenKeychain {
    store: OnceLock<Result<KeychainTokenStore, SecretError>>,
}

impl LazyTokenKeychain {
    fn store(&self) -> Result<&KeychainTokenStore, SecretError> {
        if cfg!(debug_assertions) && std::env::var_os("DBENTO_TEST_NO_KEYCHAIN").is_some() {
            return Err(SecretError::Unavailable {
                message: "disabled by DBENTO_TEST_NO_KEYCHAIN".into(),
            });
        }
        self.store
            .get_or_init(KeychainTokenStore::new)
            .as_ref()
            .map_err(Clone::clone)
    }
}

impl TokenStore for LazyTokenKeychain {
    fn get(&self, account: &TeamAccount) -> Result<Option<TeamToken>, SecretError> {
        self.store()?.get(account)
    }

    fn set(&self, account: &TeamAccount, token: &TeamToken) -> Result<(), SecretError> {
        self.store()?.set(account, token)
    }

    fn delete(&self, account: &TeamAccount) -> Result<(), SecretError> {
        self.store()?.delete(account)
    }
}

/// Where session tokens live: the keychain, or in debug builds with
/// `DBENTO_TEST_TOKEN_STORE=memory` a memory store, so tests never reach the real keychain.
pub(crate) fn token_store(paths: &StatePaths) -> Arc<dyn TokenStore> {
    if cfg!(debug_assertions)
        && std::env::var_os("DBENTO_TEST_TOKEN_STORE").is_some_and(|v| v == "memory")
    {
        // Each test process starts from its parent's per-run token, for every recorded account.
        let store = MemoryTokenStore::new();
        if let Some(seed) = std::env::var("DBENTO_TEST_TEAM_TOKEN")
            .ok()
            .and_then(|t| TeamToken::parse(&t))
        {
            let accounts = TeamFile::new(&paths.team)
                .load()
                .map(|d| d.accounts().to_vec())
                .unwrap_or_default();
            for account in accounts.iter().filter_map(AccountRecord::account) {
                let _ = store.set(&account, &seed);
            }
        }
        return Arc::new(store);
    }
    Arc::new(LazyTokenKeychain::default())
}

#[cfg(test)]
mod tests {
    use super::rate_limit_message;

    #[test]
    fn a_usable_wait_is_named_and_a_zero_or_absurd_one_says_later() {
        let later = "too many attempts; try again later";
        assert_eq!(
            rate_limit_message(Some(30)),
            "too many attempts; try again in 30 s"
        );
        assert_eq!(
            rate_limit_message(Some(3600)),
            "too many attempts; try again in 3600 s"
        );
        for secs in [None, Some(0), Some(3601), Some(u64::MAX)] {
            assert_eq!(rate_limit_message(secs), later, "{secs:?}");
        }
    }
}
