//! The `dbento` command line: argument parsing and the mapping of outcomes to exit codes.

mod cell;
mod confirm;
mod csv;
#[cfg(feature = "s3")]
mod download;
mod exec;
mod export_sink;
mod import;
mod import_data;
mod interrupt;
mod json;
mod mcp;
mod open;
mod output_file;
mod params;
mod run;
mod secret;
mod self_update;
mod ssh;
mod ssh_prompt;
mod table;
#[cfg(feature = "team")]
mod team;
#[cfg(feature = "team")]
mod team_conflicts;
#[cfg(feature = "team")]
mod team_folder;
#[cfg(feature = "team")]
mod team_held_back;
#[cfg(feature = "team")]
mod team_left_out;
mod temp_files;

use std::ffi::OsString;
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::Context;
use clap::{CommandFactory, Parser, Subcommand, ValueEnum, ValueHint};
use dbento_core::{
    Color, ConnectionConfig, Databases, LoginFieldKind, Workspace, login_advice, login_shown,
    login_warnings, shown_field,
};
use serde::Serialize;

/// How a run ended; the highest code wins when several things went wrong.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Exit {
    Ok = 0,
    Failed = 1,
    Refused = 2,
    Usage = 3,
    #[cfg_attr(
        not(feature = "team"),
        allow(dead_code, reason = "only team folder commands conflict")
    )]
    Conflicted = 4,
    #[cfg_attr(
        not(feature = "team"),
        allow(dead_code, reason = "only team commands sign out")
    )]
    SignedOut = 5,
    /// A team sync waits for a yes or a no, as it would delete many of the team's files.
    #[cfg_attr(
        not(feature = "team"),
        allow(dead_code, reason = "only team syncs ask")
    )]
    Unconfirmed = 6,
    /// Stopped by a signal: 128 plus its number, as a shell reports it.
    #[cfg(unix)]
    Hangup = 129,
    #[cfg(unix)]
    Interrupted = 130,
    #[cfg(unix)]
    Terminated = 143,
}

#[derive(Parser)]
#[command(name = "dbento", version, about)]
struct Cli {
    /// The workspace directory; without it the nearest dbento.toml above the working directory.
    #[arg(long, global = true, value_hint = ValueHint::DirPath)]
    workspace: Option<PathBuf>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Create dbento.toml and queries/ in the workspace directory or the working directory.
    Init,
    /// List the workspace's connections.
    Connections {
        /// The output format.
        #[arg(long, value_enum, default_value_t = ListFormat::Table)]
        format: ListFormat,
    },
    /// Run SQL on a connection and stream the results.
    Query {
        /// The connection name from dbento.toml.
        conn: String,
        /// One or more statements. SQL may begin with a `--` comment, so hyphens are allowed.
        #[arg(allow_hyphen_values = true)]
        sql: String,
        #[command(flatten)]
        exec: exec::ExecArgs,
    },
    /// Run a saved query file; its connection is its `queries/<conn>/` folder unless `--conn` is given.
    Run {
        /// The query file (.sql, .js, .surql, .redis, .partiql (DynamoDB) or .s3 (S3), matching
        /// the connection's language).
        #[arg(value_hint = ValueHint::FilePath)]
        file: PathBuf,
        /// The connection to run on.
        #[arg(long)]
        conn: Option<String>,
        #[command(flatten)]
        exec: exec::ExecArgs,
    },
    /// Download one S3 object to a file, refusing to overwrite it unless `--force` is given.
    #[cfg(feature = "s3")]
    Download(download::DownloadArgs),
    /// Import a CSV, JSON or JSON Lines file into a table in one transaction, then commit or
    /// roll back.
    ImportData(import_data::ImportDataArgs),
    /// Import connections and saved queries from another tool.
    Import {
        #[command(subcommand)]
        source: ImportSource,
    },
    /// Manage a connection's keychain secret.
    Secret {
        #[command(subcommand)]
        action: SecretAction,
    },
    /// Trust or forget the SSH host key of a connection's tunnel server.
    Ssh {
        #[command(subcommand)]
        action: SshAction,
    },
    /// Serve the workspace's databases to an AI client over stdio (MCP); writes need approval in the app.
    Mcp(mcp::McpArgs),
    /// Check for a newer dbento and install it when this copy is a standalone download.
    #[command(alias = "self-update")]
    Update(self_update::UpdateArgs),
    /// Open a file or folder in the desktop app; `dbento <path>` does the same.
    Open {
        /// The file or folder; put `--` before a path that starts with `-`.
        path: PathBuf,
    },
    /// Print a shell completion script to stdout.
    #[command(after_help = "Install (elvish and powershell source the output):\n  \
        dbento completions bash > ~/.local/share/bash-completion/completions/dbento\n  \
        dbento completions zsh > ~/.zfunc/_dbento   (~/.zfunc on fpath)\n  \
        dbento completions fish > ~/.config/fish/completions/dbento.fish\n  \
        dbento completions elvish >> ~/.config/elvish/rc.elv\n  \
        dbento completions powershell >> $PROFILE")]
    Completions {
        /// The shell to generate the script for.
        #[arg(value_enum)]
        shell: clap_complete::Shell,
    },
    /// Sync a workspace with a Potluck team server.
    #[cfg(feature = "team")]
    Team {
        #[command(subcommand)]
        action: team::TeamCommand,
    },
    /// A path in place of a subcommand, opened in the desktop app like `dbento open`.
    #[command(external_subcommand)]
    External(Vec<OsString>),
}

#[derive(Subcommand)]
enum ImportSource {
    /// A DataGrip project folder or `.idea` folder.
    Datagrip(import::DataGripArgs),
    /// A DBeaver project folder or `.dbeaver` folder.
    Dbeaver(import::DBeaverArgs),
    /// A Beekeeper Studio data folder or its app.db.
    Beekeeper(import::BeekeeperArgs),
}

#[derive(Subcommand)]
enum SecretAction {
    /// Store the secret, read from the terminal prompt or the first line of stdin.
    Set {
        /// Store the passphrase of the connection's encrypted `tls_key` instead of its password.
        #[arg(long)]
        tls_key: bool,
        /// Store the password of the connection's SSH tunnel instead.
        #[arg(long)]
        ssh_password: bool,
        /// Store the passphrase of the SSH tunnel's `identity_file` instead.
        #[arg(long)]
        ssh_key_passphrase: bool,
        /// Store the password of the connection's proxy instead; it needs `proxy.user`.
        #[arg(long)]
        proxy_password: bool,
        /// Store the password of the AI login (`ai.user`) the MCP server signs in as instead.
        #[arg(long)]
        ai_password: bool,
        /// Store a jump host's secret instead: its number (1 = outermost), alias or user@host:port.
        #[arg(long, value_name = "N|ALIAS|USER@HOST:PORT")]
        jump: Option<String>,
        /// The connection name from dbento.toml.
        conn: String,
        /// Caught only to refuse it: a secret is never taken from the command line.
        #[arg(hide = true, trailing_var_arg = true, allow_hyphen_values = true)]
        extra: Vec<String>,
    },
    /// Remove the stored secret.
    Delete {
        /// Remove the stored `tls_key` passphrase instead of the password.
        #[arg(long)]
        tls_key: bool,
        /// Remove the stored SSH tunnel password instead.
        #[arg(long)]
        ssh_password: bool,
        /// Remove the stored SSH `identity_file` passphrase instead.
        #[arg(long)]
        ssh_key_passphrase: bool,
        /// Remove the stored proxy password instead.
        #[arg(long)]
        proxy_password: bool,
        /// Remove the stored AI login password instead.
        #[arg(long)]
        ai_password: bool,
        /// Remove a jump host's secret instead: its number (1 = outermost), alias or user@host:port.
        #[arg(long, value_name = "N|ALIAS|USER@HOST:PORT")]
        jump: Option<String>,
        /// The connection name from dbento.toml.
        conn: String,
    },
    /// Confirm that the connection's current servers may receive its secrets: a password saved
    /// before passwords were tied to their server, and each DBENTO_SECRET_*,
    /// DBENTO_AI_PASSWORD_*, DBENTO_SSH_PASSWORD_*, DBENTO_SSH_JUMP_PASSWORD_* or
    /// DBENTO_PROXY_PASSWORD_* variable that is set.
    Pin {
        /// The connection name from dbento.toml.
        conn: String,
        /// Confirm without a prompt; required without a terminal.
        #[arg(long)]
        yes: bool,
    },
}

#[derive(Subcommand)]
enum SshAction {
    /// Check the SSH server's host key and store it in Dbento's known_hosts.
    Trust {
        /// The connection name from dbento.toml.
        conn: String,
        /// The key's expected `SHA256:...` fingerprint, required without a terminal.
        #[arg(long)]
        fingerprint: Option<String>,
    },
    /// Remove the SSH server's stored host keys from Dbento's known_hosts.
    Forget {
        /// The connection name from dbento.toml.
        conn: String,
    },
}

#[derive(Clone, Copy, ValueEnum)]
enum ListFormat {
    Table,
    Json,
}

/// Opens exactly `flag` when given, else the nearest workspace above the working directory,
/// printing a warning for each ssh setting that will not travel to another machine and each
/// plain field that holds a login.
fn open_workspace(flag: Option<&Path>) -> anyhow::Result<Workspace> {
    open_and_warn(flag, false)
}

/// [`open_workspace`], with `all` also warning for the fields that only may hold a login.
fn open_and_warn(flag: Option<&Path>, all: bool) -> anyhow::Result<Workspace> {
    let ws = match flag {
        Some(dir) => Workspace::open(dir)?,
        None => Workspace::discover(std::env::current_dir()?)?,
    };
    if let Some(home) = secret::ssh_home() {
        for line in dbento_core::ssh_warnings(&ws, &home) {
            eprintln!("warning: {line}");
        }
    }
    let warnings = login_warnings(&ws, all);
    for warning in &warnings {
        eprintln!("warning: {warning}");
    }
    if let Some(advice) = login_advice(&warnings) {
        eprintln!("{advice}");
    }
    Ok(ws)
}

/// Which of a connection's secrets `dbento secret` acts on.
#[derive(Clone, Copy, PartialEq, Eq)]
enum SecretSlot {
    Password,
    TlsKey,
    SshPassword,
    SshKeyPassphrase,
    ProxyPassword,
    AiPassword,
}

impl SecretSlot {
    /// The slot the flags name and the `--jump` selector, whether they lead or trail the
    /// connection name. At most one slot flag and one `--jump` are allowed, and any other
    /// trailing text is refused, since it may be a pasted secret; no refusal quotes it.
    fn from_flags(
        tls_key: bool,
        ssh_password: bool,
        ssh_key_passphrase: bool,
        proxy_password: bool,
        ai_password: bool,
        mut jump: Option<String>,
        extra: &[String],
    ) -> anyhow::Result<(SecretSlot, Option<String>)> {
        let mut named = Vec::new();
        for (set, slot) in [
            (tls_key, SecretSlot::TlsKey),
            (ssh_password, SecretSlot::SshPassword),
            (ssh_key_passphrase, SecretSlot::SshKeyPassphrase),
            (proxy_password, SecretSlot::ProxyPassword),
            (ai_password, SecretSlot::AiPassword),
        ] {
            if set {
                named.push(slot);
            }
        }
        let mut rest = extra.iter();
        while let Some(arg) = rest.next() {
            named.push(match arg.as_str() {
                "--tls-key" => SecretSlot::TlsKey,
                "--ssh-password" => SecretSlot::SshPassword,
                "--ssh-key-passphrase" => SecretSlot::SshKeyPassphrase,
                "--proxy-password" => SecretSlot::ProxyPassword,
                "--ai-password" => SecretSlot::AiPassword,
                "--jump" => {
                    let Some(selector) = rest.next() else {
                        anyhow::bail!(
                            "--jump needs a jump host: its number, alias or user@host:port"
                        );
                    };
                    if jump.replace(selector.clone()).is_some() {
                        anyhow::bail!("use --jump at most once");
                    }
                    continue;
                }
                _ => anyhow::bail!(
                    "the secret is read from a prompt or stdin, never from the command line"
                ),
            });
        }
        let slot = match named.as_slice() {
            [] => SecretSlot::Password,
            [slot] => *slot,
            _ => anyhow::bail!(
                "use at most one of --tls-key, --ssh-password, --ssh-key-passphrase, --proxy-password and --ai-password"
            ),
        };
        if jump.is_some() && slot.jump().is_none() {
            anyhow::bail!("--jump goes with --ssh-password or --ssh-key-passphrase");
        }
        Ok((slot, jump))
    }

    /// The jump host secret this slot names, for the two SSH slots only.
    fn jump(self) -> Option<secret::JumpSecret> {
        match self {
            SecretSlot::SshPassword => Some(secret::JumpSecret::Password),
            SecretSlot::SshKeyPassphrase => Some(secret::JumpSecret::KeyPassphrase),
            SecretSlot::Password
            | SecretSlot::TlsKey
            | SecretSlot::ProxyPassword
            | SecretSlot::AiPassword => None,
        }
    }
}

/// Whether `secret set`'s argv holds a glued `--jump=<text>` after the connection name. clap
/// folds that token into `jump` instead of the trailing catch-all, so it is refused here like
/// any other trailing text; before the name it is ordinary flag syntax.
fn glued_jump_after_name(args: impl IntoIterator<Item = std::ffi::OsString>) -> bool {
    let args: Vec<String> = args
        .into_iter()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    let Some(set) = args
        .windows(2)
        .position(|w| w[0] == "secret" && w[1] == "set")
    else {
        return false;
    };
    // Skip the leading flags (and `--jump`'s value) to find the name; everything after it trails.
    let mut rest = args.iter().skip(set + 2);
    while let Some(arg) = rest.next() {
        match arg.as_str() {
            "--jump" => {
                rest.next();
            }
            "--" => {
                rest.next();
                break;
            }
            flag if flag.starts_with('-') => {}
            _ => break,
        }
    }
    rest.any(|arg| arg.starts_with("--jump="))
}

/// `dbento secret set --jump`: the hop is picked before any input is read, so a bad selector
/// never prompts, and the secret is stored under that hop's login.
fn set_jump_secret(
    ws: &Workspace,
    conn: &str,
    which: secret::JumpSecret,
    selector: &str,
) -> anyhow::Result<()> {
    secret::ssh_connection(ws, conn)?;
    let hop = secret::pick_hop(ws, conn, &require_ssh_home()?, selector)?;
    let secret = if std::io::stdin().is_terminal() {
        let typed = rpassword::prompt_password(secret::jump_prompt(which, conn, &hop))?;
        secret::read_secret(&mut typed.as_bytes())?
    } else {
        secret::read_secret(&mut std::io::stdin().lock())?
    };
    secret::set_jump_secret(ws, conn, &secret::store(), which, &hop, &secret)?;
    eprintln!(
        "stored the SSH {} for jump host {} of '{conn}' ({})",
        which.noun(),
        hop.n,
        hop.shown
    );
    Ok(())
}

/// `dbento secret delete --jump`, which succeeds whether or not a secret was stored.
fn delete_jump_secret(
    ws: &Workspace,
    conn: &str,
    which: secret::JumpSecret,
    selector: &str,
) -> anyhow::Result<()> {
    secret::ssh_connection(ws, conn)?;
    let home = require_ssh_home()?;
    let deleted = secret::delete_jump_secret(ws, conn, &home, &secret::store(), which, selector)?;
    eprintln!(
        "{}",
        secret::jump_deleted_report(ws, conn, &home, which, &deleted)
    );
    Ok(())
}

/// The SSH home, or an error when neither it nor the user name can be found.
fn require_ssh_home() -> anyhow::Result<dbento_core::SshHome> {
    secret::ssh_home()
        .context("cannot find the home directory or user name for ~/.ssh; set $HOME and $USER")
}

/// What `secret set` stores for `conn` in `slot`, and the prompt it asks with. Refuses a
/// connection that `slot` does not fit, so nobody types a secret for nothing.
fn secret_prompt(
    ws: &Workspace,
    conn: &str,
    slot: SecretSlot,
    home: impl FnOnce() -> anyhow::Result<dbento_core::SshHome>,
) -> anyhow::Result<(&'static str, String)> {
    Ok(match slot {
        SecretSlot::Password => {
            secret::keychain_connection(ws, conn)?;
            ("secret", format!("Secret for '{conn}': "))
        }
        SecretSlot::TlsKey => {
            secret::key_connection(ws, conn)?;
            ("key passphrase", format!("Key passphrase for '{conn}': "))
        }
        SecretSlot::SshPassword => {
            let config = secret::ssh_connection(ws, conn)?;
            let login = secret::ssh_login(ws, conn, &home()?)?;
            (
                "SSH password",
                format!(
                    "SSH password for '{conn}' ({}): ",
                    login_shown(config, &login)
                ),
            )
        }
        SecretSlot::SshKeyPassphrase => {
            secret::ssh_connection(ws, conn)?;
            (
                "SSH key passphrase",
                format!("SSH key passphrase for '{conn}': "),
            )
        }
        SecretSlot::ProxyPassword => {
            let login = secret::proxy_connection(ws, conn)?
                .0
                .proxy()
                .and_then(|p| p.shown_login())
                .unwrap_or_default();
            (
                "proxy password",
                format!("Proxy password for '{conn}' ({login}): "),
            )
        }
        SecretSlot::AiPassword => {
            let user = secret::ai_storable_connection(ws, conn)?
                .ai()
                .and_then(|ai| ai.user())
                .unwrap_or_default();
            (
                "AI login password",
                format!(
                    "AI login password for '{conn}' ({}): ",
                    shown_field(LoginFieldKind::User, user)
                ),
            )
        }
    })
}

#[derive(Serialize)]
struct ConnectionRow {
    name: String,
    engine: &'static str,
    target: String,
    read_only: bool,
    // Both print null when unset, as the query JSON and the MCP connection list do.
    color: Option<&'static str>,
    folder: Option<String>,
}

#[derive(Serialize)]
struct ConnectionList {
    dbento: u32,
    connections: Vec<ConnectionRow>,
}

fn color_name(c: Color) -> &'static str {
    match c {
        Color::Red => "red",
        Color::Orange => "orange",
        Color::Yellow => "yellow",
        Color::Green => "green",
        Color::Teal => "teal",
        Color::Blue => "blue",
        Color::Purple => "purple",
        Color::Gray => "gray",
    }
}

fn connections(ws: &Workspace, format: ListFormat) -> anyhow::Result<()> {
    let row = |c: &ConnectionConfig| ConnectionRow {
        name: c.name().to_owned(),
        engine: c.engine().name(),
        target: c.display_target(),
        read_only: c.read_only(),
        color: c.effective_color().map(color_name),
        folder: c
            .folder()
            .map(|f| shown_field(LoginFieldKind::Name, f.as_str()).into_owned()),
    };
    // Each listed child follows its parent; an `all` parent's children are unknown until
    // the server is asked, so only the parent is listed.
    let mut rows = Vec::new();
    for c in ws.connections() {
        rows.push(row(c));
        if let Some(Databases::Listed(dbs)) = c.databases() {
            for db in dbs {
                if let Some(child) = ws.connection(&format!("{}/{db}", c.name())) {
                    rows.push(row(&child));
                }
            }
        }
    }
    match format {
        ListFormat::Json => println!(
            "{}",
            serde_json::to_string(&ConnectionList {
                dbento: 1,
                connections: rows
            })?
        ),
        ListFormat::Table => {
            let cells: Vec<Vec<String>> = rows
                .iter()
                .map(|r| {
                    vec![
                        r.name.clone(),
                        r.engine.to_owned(),
                        r.target.clone(),
                        r.read_only.to_string(),
                        r.color.unwrap_or_default().to_owned(),
                        r.folder.clone().unwrap_or_default(),
                    ]
                })
                .collect();
            let headers = ["name", "engine", "target", "read_only", "color", "folder"];
            println!("{}", table::render(&headers, &cells));
        }
    }
    Ok(())
}

/// The subcommands shown in help, the only names a mistyped word is matched against;
/// hidden aliases such as `self-update` are left out.
fn visible_subcommand_names() -> Vec<String> {
    Cli::command()
        .get_subcommands()
        .filter(|c| !c.is_hide_set())
        .map(|c| c.get_name().to_owned())
        .collect()
}

/// The completion script for `shell`, built in memory because clap_complete panics on a
/// failed write; the caller reports a closed stdout as an ordinary error instead.
fn completion_script(shell: clap_complete::Shell) -> Vec<u8> {
    let mut script = Vec::new();
    clap_complete::generate(shell, &mut Cli::command(), "dbento", &mut script);
    script
}

async fn run(cli: Cli) -> anyhow::Result<Exit> {
    match cli.command {
        Command::Completions { shell } => {
            use std::io::Write;
            std::io::stdout()
                .lock()
                .write_all(&completion_script(shell))?;
        }
        Command::Open { path } => open::open_path(path.as_os_str(), cli.workspace.is_some())?,
        Command::External(words) => {
            let names = visible_subcommand_names();
            open::open_word(
                &words,
                cli.workspace.is_some(),
                names.iter().map(String::as_str),
            )?;
        }
        Command::Init => {
            let dir = match &cli.workspace {
                Some(dir) => dir.clone(),
                None => std::env::current_dir()?,
            };
            // `init` writes into an existing directory; `--workspace` may name a new one.
            std::fs::create_dir_all(&dir)?;
            Workspace::init(&dir)?;
            eprintln!("created dbento.toml and queries/ in {}", dir.display());
        }
        Command::Connections { format } => {
            // A `:` in a user is often right, so only this command tells it.
            let ws = open_and_warn(cli.workspace.as_deref(), true)?;
            connections(&ws, format)?;
        }
        Command::Query { conn, sql, exec } => {
            let ws = open_workspace(cli.workspace.as_deref())?;
            let config = ws.resolve(&conn).map_err(|e| anyhow::anyhow!("{e}"))?;
            return exec::execute(&ws, &config, &sql, &exec).await;
        }
        Command::Run { file, conn, exec } => {
            let ws = open_workspace(cli.workspace.as_deref())?;
            let sql = std::fs::read_to_string(&file)
                .map_err(|e| anyhow::anyhow!("cannot read {}: {e}", file.display()))?;
            let name = match conn {
                Some(name) => name,
                None => run::bound_connection(&ws, &file)?.ok_or_else(|| {
                    anyhow::anyhow!(
                        "{} is not in a connection's queries folder; pass --conn",
                        file.display()
                    )
                })?,
            };
            let config = ws.resolve(&name).map_err(|e| anyhow::anyhow!("{e}"))?;
            // A file of another language would only reach the server to fail confusingly.
            if let Some(why) = run::language_mismatch(&file, config.engine()) {
                anyhow::bail!(why);
            }
            return exec::execute(&ws, &config, &sql, &exec).await;
        }
        #[cfg(feature = "s3")]
        Command::Download(args) => {
            let ws = open_workspace(cli.workspace.as_deref())?;
            let config = ws
                .resolve(args.conn())
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            return download::download(&ws, &config, &args).await;
        }
        Command::ImportData(args) => {
            let ws = open_workspace(cli.workspace.as_deref())?;
            let config = ws
                .resolve(args.conn())
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            return import_data::import_data(&ws, &config, &args).await;
        }
        Command::Import {
            source: ImportSource::Datagrip(args),
        } => return import::datagrip(cli.workspace.as_deref(), &args),
        Command::Import {
            source: ImportSource::Dbeaver(args),
        } => return import::dbeaver(cli.workspace.as_deref(), &args),
        Command::Import {
            source: ImportSource::Beekeeper(args),
        } => return import::beekeeper(cli.workspace.as_deref(), &args),
        Command::Ssh { action } => {
            let ws = open_workspace(cli.workspace.as_deref())?;
            return match action {
                SshAction::Trust { conn, fingerprint } => {
                    ssh::trust(&ws, &conn, fingerprint.as_deref()).await
                }
                SshAction::Forget { conn } => ssh::forget(&ws, &conn),
            };
        }
        Command::Mcp(args) => return mcp::serve(cli.workspace.as_deref(), &args).await,
        Command::Update(args) => return Ok(self_update::run(&args).await),
        #[cfg(feature = "team")]
        Command::Team { action } => {
            return Ok(team::run(cli.workspace.as_deref(), action).await);
        }
        Command::Secret { action } => {
            let ws = open_workspace(cli.workspace.as_deref())?;
            match action {
                SecretAction::Set {
                    tls_key,
                    ssh_password,
                    ssh_key_passphrase,
                    proxy_password,
                    ai_password,
                    jump,
                    conn,
                    extra,
                } => {
                    if glued_jump_after_name(std::env::args_os()) {
                        anyhow::bail!(
                            "the secret is read from a prompt or stdin, never from the command line"
                        );
                    }
                    let (slot, jump) = SecretSlot::from_flags(
                        tls_key,
                        ssh_password,
                        ssh_key_passphrase,
                        proxy_password,
                        ai_password,
                        jump,
                        &extra,
                    )?;
                    secret::refuse_bad_host(&ws, &conn, secret::ssh_home().as_ref())?;
                    if let (Some(selector), Some(which)) = (jump, slot.jump()) {
                        set_jump_secret(&ws, &conn, which, &selector)?;
                        return Ok(Exit::Ok);
                    }
                    // Refuse before prompting, so a bad connection never asks for a secret.
                    let (what, prompt) = secret_prompt(&ws, &conn, slot, require_ssh_home)?;
                    let secret = if std::io::stdin().is_terminal() {
                        let typed = rpassword::prompt_password(prompt)?;
                        secret::read_secret(&mut typed.as_bytes())?
                    } else {
                        secret::read_secret(&mut std::io::stdin().lock())?
                    };
                    let store = secret::store();
                    match slot {
                        SecretSlot::Password => secret::set(&ws, &conn, &store, &secret)?,
                        SecretSlot::TlsKey => {
                            secret::set_key_passphrase(&ws, &conn, &store, &secret)?;
                        }
                        SecretSlot::SshPassword => {
                            let home = require_ssh_home()?;
                            secret::set_ssh_password(&ws, &conn, &home, &store, &secret)?;
                        }
                        SecretSlot::SshKeyPassphrase => {
                            secret::set_ssh_key_passphrase(&ws, &conn, &store, &secret)?;
                        }
                        SecretSlot::ProxyPassword => {
                            secret::set_proxy_password(&ws, &conn, &store, &secret)?;
                        }
                        SecretSlot::AiPassword => {
                            secret::set_ai_password(&ws, &conn, &store, &secret)?;
                        }
                    }
                    eprintln!("stored the {what} for '{conn}'");
                }
                SecretAction::Delete {
                    tls_key,
                    ssh_password,
                    ssh_key_passphrase,
                    proxy_password,
                    ai_password,
                    jump,
                    conn,
                } => {
                    let (slot, jump) = SecretSlot::from_flags(
                        tls_key,
                        ssh_password,
                        ssh_key_passphrase,
                        proxy_password,
                        ai_password,
                        jump,
                        &[],
                    )?;
                    if let (Some(selector), Some(which)) = (jump, slot.jump()) {
                        delete_jump_secret(&ws, &conn, which, &selector)?;
                        return Ok(Exit::Ok);
                    }
                    let store = secret::store();
                    let what = match slot {
                        SecretSlot::Password => {
                            secret::delete(&ws, &conn, &store)?;
                            "secret"
                        }
                        SecretSlot::TlsKey => {
                            secret::delete_key_passphrase(&ws, &conn, &store)?;
                            "key passphrase"
                        }
                        SecretSlot::SshPassword => {
                            // The ssh table is checked first, so a direct connection's refusal
                            // does not depend on finding a home.
                            secret::ssh_connection(&ws, &conn)?;
                            let home = require_ssh_home()?;
                            secret::delete_ssh_password(&ws, &conn, &home, &store)?;
                            "SSH password"
                        }
                        SecretSlot::SshKeyPassphrase => {
                            secret::delete_ssh_key_passphrase(&ws, &conn, &store)?;
                            "SSH key passphrase"
                        }
                        SecretSlot::ProxyPassword => {
                            secret::delete_proxy_password(&ws, &conn, &store)?;
                            "proxy password"
                        }
                        SecretSlot::AiPassword => {
                            secret::delete_ai_password(&ws, &conn, &store)?;
                            "AI login password"
                        }
                    };
                    eprintln!("deleted the {what} for '{conn}'");
                }
                SecretAction::Pin { conn, yes } => return pin_secret(&ws, &conn, yes).await,
            }
        }
    }
    Ok(Exit::Ok)
}

/// `dbento secret pin`: shows the targets, asks a person at a terminal unless `--yes`
/// answered, then moves the legacy password to the key of its target and lets each set
/// environment secret go to its current target.
async fn pin_secret(ws: &Workspace, conn: &str, yes: bool) -> anyhow::Result<Exit> {
    let store = secret::store();
    let ssh = ssh::ssh_env();
    let env = |v: &str| std::env::var(v).ok();
    secret::refuse_bad_host(ws, conn, ssh.as_ref().map(dbento_core::SshEnv::home))?;
    let plan = secret::plan_pin(
        ws,
        conn,
        &store,
        &env,
        ssh.as_ref().map(dbento_core::SshEnv::home),
        secret::jump_password_var_set(std::env::vars_os().map(|(name, _)| name)),
        yes,
        confirm::stdin_is_terminal(),
    )?;
    if plan.keychain {
        eprintln!("'{conn}' connects to {}", plan.target);
    }
    for u in &plan.env {
        eprintln!("{} would be sent to {}", u.variable, u.target.readable());
    }
    if plan.ask {
        let interrupt = interrupt::Interrupt::install()
            .map_err(|e| anyhow::Error::new(e).context("cannot handle Ctrl-C"))?;
        if !confirm::confirm(&plan.question(conn), false, &interrupt).await {
            return Ok(Exit::Refused);
        }
    }
    if plan.keychain {
        match secret::pin(ws, conn, &store, plan.ca.as_ref())? {
            dbento_core::Adopted::Moved => {
                eprintln!("the saved password of '{conn}' is now pinned to this server");
            }
            dbento_core::Adopted::TargetTaken => {
                eprintln!("a password is already saved for this server; nothing changed");
            }
            dbento_core::Adopted::NothingStored => {
                anyhow::bail!(
                    "the saved password of {conn:?} disappeared before it could be pinned"
                )
            }
            _ => anyhow::bail!("the saved password of {conn:?} was not pinned"),
        }
    }
    secret::pin_env(&plan, &secret::env_targets())?;
    for u in &plan.env {
        eprintln!("{} may now be sent to {}", u.variable, u.target.readable());
    }
    Ok(Exit::Ok)
}

/// The first token when it is `secret` or `team`, whose arguments may hold a pasted secret,
/// after only `--workspace <dir>` or `--workspace=<dir>`. Any other flag first means neither.
fn secret_bearing_subcommand(args: impl Iterator<Item = String>) -> Option<&'static str> {
    let mut args = args;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--workspace" => {
                args.next();
            }
            a if a.starts_with("--workspace=") => {}
            "secret" => return Some("secret"),
            "team" if cfg!(feature = "team") => return Some("team"),
            _ => return None,
        }
    }
    None
}

/// clap needs a subcommand's name to be UTF-8, so a first word that is not is taken as the
/// path of `dbento <path>` here, as clap takes a UTF-8 one.
fn parse_args(args: Vec<OsString>) -> Result<Cli, clap::Error> {
    if let Some(rest) = args.get(1..)
        && rest.first().is_some_and(|word| word.to_str().is_none())
    {
        return Ok(Cli {
            workspace: None,
            command: Command::External(rest.to_vec()),
        });
    }
    Cli::try_parse_from(args)
}

fn main() -> ExitCode {
    // clap exits 2 on a usage error; that code is reserved here, so every parse error is 3.
    let cli = match parse_args(std::env::args_os().collect()) {
        Ok(cli) => cli,
        Err(e) => {
            // A clap message quotes the offending argument, which could be a secret.
            if e.use_stderr()
                && let Some(name) = secret_bearing_subcommand(
                    std::env::args_os()
                        .skip(1)
                        .map(|a| a.to_string_lossy().into_owned()),
                )
            {
                eprintln!(
                    "error: invalid arguments for `dbento {name}`; see `dbento {name} --help`"
                );
                return ExitCode::from(Exit::Usage as u8);
            }
            let _ = e.print();
            return ExitCode::from(if e.use_stderr() { Exit::Usage as u8 } else { 0 });
        }
    };
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(e) => {
            eprintln!("error: {e}");
            return ExitCode::from(Exit::Usage as u8);
        }
    };
    // Proxies are stopped off the runtime, before it goes, even when the command panics.
    // A panic is held until the signal code is checked: after a hangup a print can panic
    // while the proxies are being stopped, and that must not turn exit 129 into 101.
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        dbento_core::stopping_proxies(|| runtime.block_on(run(cli)))
    }));
    // Dropping the runtime would wait for a prompt read that never returns after a Ctrl-C.
    runtime.shutdown_background();
    // A TERM or HUP decides the code, and stderr may be gone after a hangup.
    #[cfg(unix)]
    if let Some(code) = interrupt::signalled() {
        return ExitCode::from(code);
    }
    let result = result.unwrap_or_else(|payload| std::panic::resume_unwind(payload));
    match result {
        Ok(exit) => ExitCode::from(exit as u8),
        Err(e) => {
            eprintln!("error: {e:#}");
            ExitCode::from(Exit::Usage as u8)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Result<Cli, clap::Error> {
        parse_args(
            std::iter::once("dbento")
                .chain(args.iter().copied())
                .map(OsString::from)
                .collect(),
        )
    }

    fn external(args: &[&str]) -> Vec<OsString> {
        match parse(args).map(|cli| cli.command) {
            Ok(Command::External(words)) => words,
            Ok(_) => panic!("{args:?} parsed as another subcommand"),
            Err(e) => panic!("{args:?} did not parse: {e}"),
        }
    }

    #[test]
    fn no_secret_prompt_shows_a_password() {
        let text = "dbento = 1\n[connections.c]\nengine = \"postgres\"\nhost = \"h\"\ndatabase = \"d\"\nuser = \"u\"\nai = { user = \"bot:hunter2\" }\nssh = { host = \"b\", user = \"ops:hunter2\" }\n[connections.p]\nengine = \"postgres\"\nhost = \"h\"\ndatabase = \"d\"\nuser = \"u\"\nproxy = { type = \"http\", host = \"x\", port = 1, user = \"me%3Ahunter2\" }\n";
        let ws = Workspace::from_text("/w".into(), std::path::Path::new("/w/dbento.toml"), text);
        let (ws, dir) = (ws.unwrap(), tempfile::tempdir().unwrap());
        let prompt = |conn, slot| {
            let home = || Ok(dbento_core::SshHome::new(dir.path(), "tester"));
            secret_prompt(&ws, conn, slot, home).unwrap().1
        };
        assert_eq!(
            prompt("c", SecretSlot::SshPassword),
            "SSH password for 'c' ((withheld)@b:22): "
        );
        assert_eq!(
            prompt("c", SecretSlot::AiPassword),
            "AI login password for 'c' ((withheld)): "
        );
        let proxy = prompt("p", SecretSlot::ProxyPassword);
        assert!(
            proxy.contains("(withheld)@x:1") && !proxy.contains("hunter2"),
            "{proxy}"
        );
    }

    #[test]
    fn a_bare_path_is_an_external_subcommand() {
        assert_eq!(
            external(&["notes/q.sql"]),
            vec![OsString::from("notes/q.sql")]
        );
    }

    #[test]
    fn a_subcommand_wins_over_a_same_named_file() {
        assert!(matches!(
            parse(&["init"]).map(|c| c.command),
            Ok(Command::Init)
        ));
        let Ok(Command::Open { path }) = parse(&["open", "run"]).map(|c| c.command) else {
            panic!("`open run` did not parse as open");
        };
        assert_eq!(path, PathBuf::from("run"));
        assert_eq!(external(&["./run"]), vec![OsString::from("./run")]);
    }

    #[test]
    fn words_after_the_path_reach_the_open_step_to_be_refused() {
        // Once a word is taken as a path, clap passes everything after it on untouched, so
        // `--help` and `--workspace` there are extra arguments, not flags.
        assert_eq!(external(&["q.sql", "more.sql"]).len(), 2);
        assert_eq!(
            external(&["q.sql", "--help"]),
            vec![OsString::from("q.sql"), "--help".into()]
        );
        assert_eq!(external(&["q.sql", "--workspace", "w"]).len(), 3);
    }

    #[test]
    fn workspace_before_the_path_parses_and_is_refused_later() {
        let cli = parse(&["--workspace", "w", "q.sql"]).unwrap();
        assert_eq!(cli.workspace, Some(PathBuf::from("w")));
        assert!(matches!(cli.command, Command::External(_)));
    }

    #[test]
    fn a_double_dash_lets_a_path_start_with_a_hyphen() {
        let Ok(Command::Open { path }) = parse(&["open", "--", "-x.sql"]).map(|c| c.command) else {
            panic!("`open -- -x.sql` did not parse");
        };
        assert_eq!(path, PathBuf::from("-x.sql"));
        assert_eq!(external(&["--", "-x.sql"]), vec![OsString::from("-x.sql")]);
    }

    #[test]
    fn an_unknown_flag_is_still_a_usage_error() {
        assert!(parse(&["--frobnicate"]).is_err());
    }

    #[test]
    fn no_arguments_still_prints_help() {
        let Err(e) = parse(&[]) else {
            panic!("no arguments parsed");
        };
        assert_eq!(
            e.kind(),
            clap::error::ErrorKind::DisplayHelpOnMissingArgumentOrSubcommand
        );
    }

    #[test]
    fn open_is_listed_in_help() {
        let cli = Cli::command();
        let open = cli
            .get_subcommands()
            .find(|c| c.get_name() == "open")
            .expect("an open subcommand");
        assert!(!open.is_hide_set());
        assert!(open.get_about().is_some());
    }

    #[test]
    fn update_and_its_old_name_parse_as_update() {
        // A file of the same name can never change this: parsing never looks at the disk.
        for name in ["update", "self-update"] {
            assert!(
                matches!(parse(&[name]).map(|c| c.command), Ok(Command::Update(_))),
                "{name}"
            );
        }
    }

    #[test]
    fn a_typo_suggests_update_and_never_the_hidden_alias() {
        let names = visible_subcommand_names();
        assert!(names.iter().any(|n| n == "update"));
        assert!(!names.iter().any(|n| n == "self-update"));
        let suggested = open::suggest("updte".as_ref(), names.iter().map(String::as_str));
        assert_eq!(suggested.as_deref(), Some("update"));
    }

    /// Every visible subcommand at every depth, so a new one is checked without editing a list.
    fn visible_names(cmd: &clap::Command, names: &mut Vec<String>) {
        for sub in cmd.get_subcommands().filter(|s| !s.is_hide_set()) {
            names.push(sub.get_name().to_owned());
            visible_names(sub, names);
        }
    }

    #[test]
    fn every_completion_script_names_every_visible_subcommand() {
        let mut names = Vec::new();
        visible_names(&Cli::command(), &mut names);
        assert!(names.iter().any(|n| n == "completions"));
        for shell in clap_complete::Shell::value_variants() {
            let script = String::from_utf8(completion_script(*shell)).unwrap();
            for name in &names {
                assert!(
                    script.contains(name.as_str()),
                    "{shell} script lacks `{name}`"
                );
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_non_utf8_path_parses() {
        use std::os::unix::ffi::OsStrExt;
        let name = std::ffi::OsStr::from_bytes(b"caf\xe9.sql");
        // clap needs an external subcommand's name to be UTF-8, so this goes around it.
        assert!(Cli::try_parse_from([OsString::from("dbento"), name.to_owned()]).is_err());
        let cli = parse_args(vec!["dbento".into(), name.to_owned(), "more".into()]).unwrap();
        let Command::External(words) = cli.command else {
            panic!("a non-UTF-8 path did not parse as a path");
        };
        assert_eq!(words, vec![name.to_owned(), "more".into()]);
        let cli = Cli::try_parse_from([OsString::from("dbento"), "open".into(), name.to_owned()])
            .unwrap();
        assert!(matches!(cli.command, Command::Open { path } if path.as_os_str() == name));
    }
}
