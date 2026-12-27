//! One SQLite or DuckDB file opened without a workspace: a header sniff, a one-connection
//! workspace kept in memory over a virtual directory, and a probe for whether the file
//! would take a writable session.

use std::io::Read as _;
use std::path::{Path, PathBuf};

use dbento_workspace::file_look::{DUCKDB_MAGIC, EngineHold, Look, SQLITE_MAGIC, too_many_files};
use sha2::{Digest as _, Sha256};

use crate::workspace::{Engine, Workspace};

/// What a file on the command line or in the open dialog holds.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FileKind {
    /// A SQLite database.
    Sqlite,
    /// A DuckDB database.
    Duckdb,
    /// A `.sql` script.
    Script,
}

/// Why a file could not be opened as a database.
#[non_exhaustive]
#[derive(Debug, thiserror::Error)]
pub enum FileOpenError {
    /// The file is missing.
    #[error("{} does not exist", path.display())]
    NotFound {
        /// The missing file.
        path: PathBuf,
    },
    /// The file holds neither a SQLite nor a DuckDB header.
    #[error("{} is not a SQLite or DuckDB database", path.display())]
    NotADatabase {
        /// The file.
        path: PathBuf,
    },
    /// The path cannot be written into a connection's `path`.
    #[error("{} is not valid UTF-8, which a connection path needs", path.display())]
    NonUtf8Path {
        /// The file.
        path: PathBuf,
    },
    /// The file could not be read.
    #[error("cannot read {}: {message}", path.display())]
    Io {
        /// The file.
        path: PathBuf,
        /// The operating system's error.
        message: String,
    },
    /// The file is read-only to this user, so no writable session can open it.
    #[error("{} is write-protected", path.display())]
    WriteProtected {
        /// The file.
        path: PathBuf,
    },
    /// The engine refused the open.
    #[error("cannot open the database: {message}")]
    Open {
        /// The engine's message.
        message: String,
    },
}

/// Extensions under which a zero-byte file is taken as a new, empty SQLite database.
const EMPTY_SQLITE_EXTENSIONS: [&str; 3] = ["sqlite", "sqlite3", "db"];

/// One file extension Dbento offers to open from the operating system.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AssociatedExtension {
    /// The extension, lowercase, without its dot.
    pub extension: &'static str,
    /// Whether opening it needs the DuckDB engine, which some builds lack.
    pub needs_duckdb: bool,
}

const fn associated(extension: &'static str, needs_duckdb: bool) -> AssociatedExtension {
    AssociatedExtension {
        extension,
        needs_duckdb,
    }
}

/// Every extension the packages register, in this order: sqlite, sqlite3, db, db3, duckdb, sql.
pub const ASSOCIATED_EXTENSIONS: [AssociatedExtension; 6] = [
    associated("sqlite", false),
    associated("sqlite3", false),
    associated("db", false),
    associated("db3", false),
    associated("duckdb", true),
    associated("sql", false),
];

/// Tells what `path` holds: `.sql` by name alone, a database by its first 16 bytes.
pub fn sniff(path: &Path) -> Result<FileKind, FileOpenError> {
    if has_extension(path, &["sql"]) {
        return Ok(FileKind::Script);
    }
    let head = read_head(path).map_err(|e| io_error(path, &e))?;
    match header_kind(&head) {
        Some(kind) => Ok(kind),
        None if head.is_empty() && has_extension(path, &EMPTY_SQLITE_EXTENSIONS) => {
            Ok(FileKind::Sqlite)
        }
        None => Err(FileOpenError::NotADatabase {
            path: path.to_owned(),
        }),
    }
}

/// Whether the first bytes of `path` are a SQLite or DuckDB header, whatever its name; false
/// when it cannot be read. True when too many database files are in use to look at it, so a save
/// never replaces a database unseen.
pub fn holds_database(path: &Path) -> bool {
    database_in_the_way(path, "").is_some()
}

/// Why a save must not replace `path`, which the text calls `name`: [`holds_database`] is true
/// of it. When it could not be looked at, the text says what to do about that.
pub fn database_in_the_way(path: &Path, name: &str) -> Option<String> {
    match read_head(path) {
        Ok(head) => header_kind(&head).map(|_| format!("{name} is a database file")),
        Err(e) => too_many_files(&e).then(|| format!("{name} cannot be checked: {e}")),
    }
}

/// The first 16 bytes of `path`, fewer for a shorter file.
fn read_head(path: &Path) -> std::io::Result<Vec<u8>> {
    let mut head = Vec::with_capacity(16);
    Look::regular(path)?.take(16).read_to_end(&mut head)?;
    Ok(head)
}

/// The database a file header names. SQLite's magic fills the first 16 bytes; DuckDB's sits
/// after an 8-byte checksum.
fn header_kind(head: &[u8]) -> Option<FileKind> {
    if head == SQLITE_MAGIC {
        Some(FileKind::Sqlite)
    } else if head.get(8..12) == Some(DUCKDB_MAGIC.as_slice()) {
        Some(FileKind::Duckdb)
    } else {
        None
    }
}

/// A workspace holding one connection to `canonical`, rooted at `virtual_dir`.
///
/// Built from text in memory, so nothing is written or created on disk. The connection is
/// named after the file stem. A script is `NotADatabase`; a non-UTF-8 path is `NonUtf8Path`.
pub fn file_workspace(
    canonical: &Path,
    kind: FileKind,
    read_only: bool,
    virtual_dir: PathBuf,
) -> Result<Workspace, FileOpenError> {
    let engine = match kind {
        FileKind::Sqlite => Engine::Sqlite,
        FileKind::Duckdb => Engine::Duckdb,
        FileKind::Script => {
            return Err(FileOpenError::NotADatabase {
                path: canonical.to_owned(),
            });
        }
    };
    let Some(path) = canonical.to_str() else {
        return Err(FileOpenError::NonUtf8Path {
            path: canonical.to_owned(),
        });
    };
    // Serializing a table, never formatting strings, keeps quotes and backslashes in the
    // path literal; an absolute path is taken as is, never as a URI.
    let mut connection = toml::Table::new();
    connection.insert("engine".into(), engine.name().into());
    connection.insert("path".into(), path.into());
    connection.insert("read_only".into(), read_only.into());
    let mut connections = toml::Table::new();
    connections.insert(connection_name(canonical), connection.into());
    let mut root = toml::Table::new();
    root.insert("dbento".into(), 1.into());
    root.insert("connections".into(), connections.into());
    let text = toml::to_string(&root).map_err(|e| FileOpenError::Open {
        message: e.to_string(),
    })?;
    Workspace::from_text(virtual_dir.clone(), &virtual_dir.join("dbento.toml"), &text).map_err(
        |e| FileOpenError::Open {
            message: e.to_string(),
        },
    )
}

/// The app-owned state directory for one file: `files_root` joined with the lowercase hex
/// SHA-256 of the path's bytes.
pub fn file_session_dir(files_root: &Path, canonical: &Path) -> PathBuf {
    let digest = Sha256::digest(canonical.as_os_str().as_encoded_bytes());
    files_root.join(hex::encode(&digest[..]))
}

/// Whether a writable session could open `canonical` now.
///
/// `WriteProtected` when the file is read-only to this user; `Open` when the engine refuses
/// a read-write open, such as a DuckDB file still open read-only in this process.
pub fn probe_writable(canonical: &Path, kind: FileKind) -> Result<(), FileOpenError> {
    let meta = std::fs::metadata(canonical).map_err(|e| io_error(canonical, &e))?;
    match kind {
        FileKind::Sqlite => probe_sqlite(canonical),
        FileKind::Duckdb => {
            if meta.permissions().readonly() {
                return Err(FileOpenError::WriteProtected {
                    path: canonical.to_owned(),
                });
            }
            probe_duckdb(canonical)
        }
        FileKind::Script => Err(FileOpenError::NotADatabase {
            path: canonical.to_owned(),
        }),
    }
}

// SQLite opens a file it cannot write read-only instead of failing, so the open must be
// asked afterwards. No CREATE (the file exists) and no URI (the path is never a URI).
fn probe_sqlite(path: &Path) -> Result<(), FileOpenError> {
    let open_error = |e: rusqlite::Error| FileOpenError::Open {
        message: e.to_string(),
    };
    let _hold = EngineHold::new();
    let conn =
        rusqlite::Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE)
            .map_err(open_error)?;
    if conn.is_readonly(rusqlite::MAIN_DB).map_err(open_error)? {
        return Err(FileOpenError::WriteProtected {
            path: path.to_owned(),
        });
    }
    Ok(())
}

#[cfg(feature = "duckdb")]
fn probe_duckdb(path: &Path) -> Result<(), FileOpenError> {
    use crate::session::ConnectError;
    // The registry's own message is kept bare; any other failure reads as it displays.
    crate::duckdb::probe_read_write(path).map_err(|e| {
        if let ConnectError::Open { message } = e {
            FileOpenError::Open { message }
        } else if let ConnectError::NotFound { path } = e {
            FileOpenError::NotFound { path }
        } else {
            FileOpenError::Open {
                message: e.to_string(),
            }
        }
    })
}

#[cfg(not(feature = "duckdb"))]
fn probe_duckdb(_path: &Path) -> Result<(), FileOpenError> {
    Err(FileOpenError::Open {
        message: "this build has no DuckDB support".to_owned(),
    })
}

/// The file stem with every character outside `[A-Za-z0-9_-]` as `-`, or `file` without one.
fn connection_name(path: &Path) -> String {
    let Some(stem) = path.file_stem() else {
        return "file".to_owned();
    };
    stem.to_string_lossy()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '-'
            }
        })
        .collect()
}

fn has_extension(path: &Path, wanted: &[&str]) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| wanted.iter().any(|w| e.eq_ignore_ascii_case(w)))
}

fn io_error(path: &Path, e: &std::io::Error) -> FileOpenError {
    if e.kind() == std::io::ErrorKind::NotFound {
        FileOpenError::NotFound {
            path: path.to_owned(),
        }
    } else {
        FileOpenError::Io {
            path: path.to_owned(),
            message: e.to_string(),
        }
    }
}
