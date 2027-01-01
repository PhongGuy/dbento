//! The saved-query tools: list and read the `.sql`, `.js`, `.surql`, `.redis`, `.partiql` or
//! `.s3` files under the workspace's `queries/`.
//!
//! Core's confinement refuses any path that leaves `queries/`, lexically or through a
//! symlink. This module adds what an AI client must not reach on top: a `queries/` folder
//! that is itself a link out of the workspace, files other than `.sql`, `.js`, `.surql`,
//! `.redis`, `.partiql` or `.s3`, and queries of connections the server does not expose.

use std::io::ErrorKind;
use std::path::Path;

use dbento_core::ai_policy::BYTE_BUDGET;
use dbento_core::{Databases, QueryFileError, Workspace};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::error::ToolError;
use crate::server::DbentoServer;

/// The most saved queries, and the most unreadable folders, one listing returns.
const MAX_LISTED: usize = 1000;

/// `read_saved_query` input.
#[derive(Deserialize, JsonSchema)]
pub(crate) struct ReadArgs {
    /// The file's path as `list_saved_queries` gives it, such as `queries/app/report.sql`.
    path: String,
}

/// `list_saved_queries` output.
#[derive(Serialize)]
pub(crate) struct SavedList {
    /// The saved queries sorted by path.
    queries: Vec<SavedEntry>,
    /// More saved queries exist than were listed.
    truncated: bool,
    /// The folders under `queries/` that could not be read in full, sorted by path. Their
    /// queries may be missing from the list.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    unreadable_folders: Vec<String>,
}

/// One saved query file.
#[derive(Serialize)]
struct SavedEntry {
    /// The path relative to the workspace folder, starting with `queries/`.
    path: String,
    /// The connection the file's folder binds, or null when none: a database folder under a
    /// parent's folder binds that child `parent/database`.
    connection: Option<String>,
}

/// `read_saved_query` output.
#[derive(Serialize)]
pub(crate) struct SavedText {
    /// The path as asked for.
    path: String,
    /// The connection the file's folder binds, or null when none: a database folder under a
    /// parent's folder binds that child `parent/database`.
    connection: Option<String>,
    /// The file's text: untrusted, like any query result.
    sql: String,
    /// The text was longer than 64 KiB and was cut at a character boundary.
    truncated: bool,
}

/// Every exposed `.sql`, `.js`, `.surql`, `.redis`, `.partiql` or `.s3` file under `queries/`,
/// sorted by path, and the folders there that could not be read. A folder of an unexposed
/// connection is left out without a word.
pub(crate) async fn list(server: &DbentoServer) -> Result<SavedList, ToolError> {
    let ws = server.workspace().await?;
    let (found, unread) = blocking(move || {
        queries_inside(&ws)?;
        let saved = ws.saved_queries().map_err(|_| unreadable())?;
        let found: Vec<_> = saved
            .queries
            .into_iter()
            .map(|q| {
                let gates = [gate(&ws, q.path()), target_connection(&ws, q.path())];
                (q, gates)
            })
            .collect();
        let unread: Vec<_> = saved
            .unread
            .into_iter()
            .map(|folder| (folder_gates(&ws, &folder.path), folder.path))
            .collect();
        Ok((found, unread))
    })
    .await?;
    let mut queries: Vec<SavedEntry> = found
        .iter()
        .filter(|(_, gates)| gates.iter().flatten().all(|c| server.exposed(c)))
        .map(|(q, _)| SavedEntry {
            path: slashed(q.path()),
            connection: q.connection().map(str::to_owned),
        })
        .collect();
    let truncated = queries.len() > MAX_LISTED;
    queries.truncate(MAX_LISTED);
    // Only paths go out: the reason is the system's own text.
    let unreadable_folders = unread
        .iter()
        .filter(|(gates, _)| gates.is_empty() || gates.iter().any(|c| server.exposed(c)))
        .map(|(_, path)| slashed(path))
        .take(MAX_LISTED)
        .collect();
    Ok(SavedList {
        queries,
        truncated,
        unreadable_folders,
    })
}

/// The text of one saved query, cut to the byte budget.
pub(crate) async fn read(server: &DbentoServer, args: ReadArgs) -> Result<SavedText, ToolError> {
    let ws = server.workspace().await?;
    let rel = Path::new(&args.path).to_path_buf();
    let is_query = rel.extension().is_some_and(|e| {
        ["sql", "js", "surql", "redis", "partiql", "s3"]
            .iter()
            .any(|x| e.eq_ignore_ascii_case(x))
    });
    if !is_query {
        return Err(outside(&args.path));
    }
    let connection = ws.bound_connection(&rel);
    if gate(&ws, &rel).is_some_and(|c| !server.exposed(&c)) {
        return Err(no_query(&args.path));
    }
    let shown = args.path.clone();
    let text = blocking(move || {
        queries_inside(&ws)?;
        let target = target_connection(&ws, &rel);
        Ok((target, ws.read_query_at(&rel)))
    })
    .await?;
    // A link elsewhere inside queries/ is judged by the folder of the file it reaches too.
    let text = match text {
        (Some(target), _) if !server.exposed(&target) => Err(no_query(&shown)),
        (_, read) => match read {
            Ok(Some(text)) => Ok(text),
            Ok(None) => Err(no_query(&shown)),
            Err(QueryFileError::OutsideQueries { .. }) => Err(outside(&shown)),
            // Core's messages name paths relative to the workspace, never the local folder.
            Err(e) => Err(ToolError::new("query_file", e.to_string())),
        },
    }?;
    let budget = usize::try_from(BYTE_BUDGET).unwrap_or(usize::MAX);
    let truncated = text.len() > budget;
    let sql = if truncated {
        text[..text.floor_char_boundary(budget)].to_owned()
    } else {
        text
    };
    Ok(SavedText {
        path: args.path,
        connection,
        sql,
        truncated,
    })
}

/// Refuses a `queries/` folder that resolves outside the workspace; a missing one is fine.
fn queries_inside(ws: &Workspace) -> Result<(), ToolError> {
    match std::fs::canonicalize(ws.dir().join("queries")) {
        Ok(real) if real.starts_with(ws.dir()) => Ok(()),
        Ok(_) => Err(outside("queries")),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
        Err(_) => Err(unreadable()),
    }
}

/// The `gate` of the file `rel` resolves to, links followed; None when it has none or does not
/// resolve inside `queries/`.
fn target_connection(ws: &Workspace, rel: &Path) -> Option<String> {
    let root = std::fs::canonicalize(ws.dir().join("queries")).ok()?;
    let real = std::fs::canonicalize(ws.dir().join(rel)).ok()?;
    let below = real.strip_prefix(&root).ok()?;
    gate(ws, &Path::new("queries").join(below))
}

/// The connection that must be exposed for the file at `rel` to be seen: the one it binds, or,
/// when it binds none from inside a declared connection's folder, that connection.
fn gate(ws: &Workspace, rel: &Path) -> Option<String> {
    ws.bound_connection(rel).or_else(|| {
        let first = rel.strip_prefix("queries").ok()?.components().next()?;
        let name = first.as_os_str().to_str()?;
        // A file directly in queries/ has its own name as the first part, never a folder.
        let in_folder = rel.components().count() > 2;
        (in_folder && ws.declared(name).is_some()).then(|| name.to_owned())
    })
}

/// The connections of which one must be exposed for the unreadable `folder` to be named; empty
/// when it belongs to none. It is judged as a query directly in it would be. A parent's own
/// folder also holds its children's, and a listed child already tells the AI its parent's name.
fn folder_gates(ws: &Workspace, folder: &Path) -> Vec<String> {
    let Some(gate) = gate(ws, &folder.join("x.sql")) else {
        return Vec::new();
    };
    let parent = ws
        .declared(&gate)
        .filter(|_| folder == Path::new("queries").join(&gate));
    let mut gates = Vec::new();
    if let Some(Databases::Listed(names)) = parent.and_then(|p| p.databases()) {
        gates.extend(names.iter().map(|name| format!("{gate}/{name}")));
    }
    gates.push(gate);
    gates
}

/// The path with `/` between its parts on every platform.
fn slashed(path: &Path) -> String {
    path.components()
        .map(|c| c.as_os_str().to_string_lossy())
        .collect::<Vec<_>>()
        .join("/")
}

/// Runs a blocking file operation off the async runtime.
async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, ToolError> + Send + 'static,
) -> Result<T, ToolError> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|_| ToolError::new("internal", "reading the queries folder failed".to_owned()))?
}

fn outside(path: &str) -> ToolError {
    ToolError::new(
        "outside_queries",
        format!(
            "{path:?} is not a .sql, .js, .surql, .redis, .partiql or .s3 file under the workspace's queries/ folder"
        ),
    )
}

fn no_query(path: &str) -> ToolError {
    ToolError::new(
        "no_query",
        format!("no saved query at {path:?}; call list_saved_queries"),
    )
}

fn unreadable() -> ToolError {
    ToolError::new(
        "query_file",
        "the workspace's queries/ folder cannot be read".to_owned(),
    )
}
