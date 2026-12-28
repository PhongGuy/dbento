//! Reading a file that a database engine in this process may have open.
//!
//! On Unix, closing any descriptor of a file drops every lock the process holds on it, a SQLite
//! or DuckDB session's included. So while such a session is open, the descriptor of anything that
//! may be a database is kept and reused, and closed once the last session is gone. Windows ties a
//! lock to its handle, so there nothing is kept.

#[cfg(not(unix))]
use std::fs::File;
use std::io::{self, Read};
use std::path::Path;

#[cfg(unix)]
mod table;
#[cfg(unix)]
use table::Kind;

/// The first 16 bytes of every SQLite database.
pub const SQLITE_MAGIC: &[u8; 16] = b"SQLite format 3\0";
/// A DuckDB database's magic, which follows an 8-byte checksum.
pub const DUCKDB_MAGIC: &[u8; 4] = b"DUCK";

/// No more descriptors can be kept, and closing one could drop a session's locks.
#[derive(Debug, thiserror::Error)]
#[error("too many database files are in use; close all file connections, then try again")]
pub struct TooManyFiles;

/// Whether a look failed only because too many descriptors are kept.
pub fn too_many_files(e: &io::Error) -> bool {
    e.get_ref().is_some_and(|e| e.is::<TooManyFiles>())
}

/// The engine whose database a file is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Header {
    /// SQLite.
    Sqlite,
    /// DuckDB.
    Duckdb,
}

/// The database the first bytes of the regular file at `path` name, if any.
pub fn header(path: &Path) -> io::Result<Option<Header>> {
    // SQLite's magic fills the first 16 bytes; DuckDB's sits after an 8-byte checksum.
    let mut head = Vec::with_capacity(16);
    Look::regular(path)?.take(16).read_to_end(&mut head)?;
    Ok(if head == SQLITE_MAGIC {
        Some(Header::Sqlite)
    } else if head.get(8..12) == Some(DUCKDB_MAGIC.as_slice()) {
        Some(Header::Duckdb)
    } else {
        None
    })
}

/// A read of one file, from its start. Dropping it never drops a session's file locks.
#[derive(Debug)]
pub struct Look(#[cfg(unix)] table::Look, #[cfg(not(unix))] File);

impl Look {
    /// Looks at the regular file at `path`. Never blocks: a FIFO or a device is an error.
    pub fn regular(path: &Path) -> io::Result<Look> {
        #[cfg(unix)]
        return table::TABLE.look(path, Kind::Regular).map(Look);
        #[cfg(not(unix))]
        File::open(path).map(Look)
    }

    /// Looks at whatever is at `path`. Opening a FIFO waits for its writer.
    pub fn any(path: &Path) -> io::Result<Look> {
        #[cfg(unix)]
        return table::TABLE.look(path, Kind::Any).map(Look);
        #[cfg(not(unix))]
        File::open(path).map(Look)
    }
}

impl Read for Look {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.0.read(buf)
    }
}

/// Counts one live SQLite or DuckDB connection to a file. Take it before the engine opens, in a
/// local or field that drops after the connection.
#[must_use = "a hold dropped before its connection protects nothing"]
#[derive(Debug)]
pub struct EngineHold {
    #[cfg(unix)]
    _counted: table::Hold,
}

impl EngineHold {
    /// Counts one more connection until this is dropped.
    pub fn new() -> EngineHold {
        EngineHold {
            #[cfg(unix)]
            _counted: table::TABLE.hold(),
        }
    }
}

impl Default for EngineHold {
    fn default() -> Self {
        Self::new()
    }
}
