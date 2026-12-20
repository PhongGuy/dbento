//! Reading the tuning audit log back for display: bounded, sanitized and never blocking.

use super::{Limit, open_no_block};
use serde_json::Value;
use std::io::{Read as _, Seek as _, SeekFrom};
use std::path::{Path, PathBuf};

/// The most bytes read from the end of the log.
pub const LOG_TAIL_BYTES: u64 = 256 << 10;
/// The most entries returned.
pub const LOG_MAX_ENTRIES: usize = 200;
/// The most characters of a connection name shown, the ellipsis included.
const NAME_MAX_CHARS: usize = 64;
/// The longest refusal code shown as written.
const CODE_MAX_CHARS: usize = 40;

/// One tuning attempt read back from the log, safe to show as text.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TuningLogEntry {
    /// Unix milliseconds of the attempt.
    pub at_ms: u64,
    /// The connection it targeted, without hidden characters and capped; `None` for the session.
    pub connection: Option<String>,
    /// The known limits asked for with whole values, in [`Limit::ALL`] order.
    pub changes: Vec<(Limit, u64)>,
    /// Whether it took effect.
    pub outcome: LogOutcome,
}

/// How a logged attempt ended.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LogOutcome {
    /// The change took effect.
    Applied,
    /// The change was refused.
    Refused {
        /// The refusal's code: lowercase letters and underscores, or `unknown`.
        code: String,
    },
}

/// Reading the tuning log failed.
#[non_exhaustive]
#[derive(Debug, thiserror::Error)]
pub enum ReadLogError {
    /// Opening or reading the log failed for a reason other than its absence.
    #[error("cannot read the AI tuning log {}: {source}", path.display())]
    Io {
        /// The log being read.
        path: PathBuf,
        /// What went wrong.
        source: std::io::Error,
    },
    /// The path names something other than a regular file, such as a folder or a FIFO.
    #[error("the AI tuning log {} is not a regular file", path.display())]
    NotAFile {
        /// The log being read.
        path: PathBuf,
    },
}

/// The newest `LOG_MAX_ENTRIES` entries for `workspace` from the last `LOG_TAIL_BYTES` of
/// the log, newest first. Missing file: Ok(vec![]). Never follows a symlink, never blocks.
pub fn read_tuning_log(path: &Path, workspace: &Path) -> Result<Vec<TuningLogEntry>, ReadLogError> {
    let io = |source: std::io::Error| ReadLogError::Io {
        path: path.to_path_buf(),
        source,
    };
    let mut file = match open_no_block(path, false) {
        Ok(Some(file)) => file,
        Ok(None) => return Ok(Vec::new()),
        Err(e) if e.kind() == std::io::ErrorKind::InvalidInput => {
            return Err(ReadLogError::NotAFile {
                path: path.to_path_buf(),
            });
        }
        Err(e) => return Err(io(e)),
    };
    // Start a fixed distance from the end and drop the partial line the seek lands in; the
    // `take` keeps the read bounded even while another server appends.
    let len = file.metadata().map_err(io)?.len();
    let seeked = len > LOG_TAIL_BYTES;
    if seeked {
        file.seek(SeekFrom::Start(len - LOG_TAIL_BYTES))
            .map_err(io)?;
    }
    let mut bytes = Vec::new();
    file.take(LOG_TAIL_BYTES)
        .read_to_end(&mut bytes)
        .map_err(io)?;
    let mut tail = bytes.as_slice();
    if seeked {
        tail = match tail.iter().position(|&b| b == b'\n') {
            Some(i) => &tail[i + 1..],
            None => &[],
        };
    }
    let workspace = workspace.to_string_lossy();
    Ok(tail
        .split(|&b| b == b'\n')
        .rev()
        .filter_map(|line| parse_line(line, &workspace))
        .take(LOG_MAX_ENTRIES)
        .collect())
}

/// One line as an entry, or `None` when it is not a whole entry for `workspace`.
fn parse_line(line: &[u8], workspace: &str) -> Option<TuningLogEntry> {
    let value: Value = serde_json::from_slice(line).ok()?;
    let obj = value.as_object()?;
    let at_ms = obj.get("at")?.as_u64()?;
    if obj.get("workspace")?.as_str()? != workspace {
        return None;
    }
    let connection = match obj.get("connection") {
        None | Some(Value::Null) => None,
        Some(Value::String(name)) => Some(sanitize_name(name)),
        Some(_) => return None,
    };
    let outcome = match obj.get("outcome")?.as_str()? {
        "applied" => LogOutcome::Applied,
        "refused" => LogOutcome::Refused {
            code: refusal_code(obj.get("code")),
        },
        _ => return None,
    };
    let changes = match obj.get("requested").and_then(Value::as_object) {
        Some(requested) => Limit::ALL
            .into_iter()
            .filter_map(|limit| Some((limit, requested.get(limit.request_key())?.as_u64()?)))
            .collect(),
        None => Vec::new(),
    };
    Some(TuningLogEntry {
        at_ms,
        connection,
        changes,
        outcome,
    })
}

/// The code as written when it is a plain identifier, otherwise `unknown`, so the log can
/// never put arbitrary text where a code is expected.
fn refusal_code(code: Option<&Value>) -> String {
    match code.and_then(Value::as_str) {
        Some(c)
            if (1..=CODE_MAX_CHARS).contains(&c.len())
                && c.bytes().all(|b| b.is_ascii_lowercase() || b == b'_') =>
        {
            c.to_owned()
        }
        _ => "unknown".to_owned(),
    }
}

/// The name without hidden characters (bidi controls, zero-width, control), then capped.
fn sanitize_name(name: &str) -> String {
    let visible: String = name
        .chars()
        .filter(|&c| !crate::is_hidden_char(c))
        .collect();
    if visible.chars().count() <= NAME_MAX_CHARS {
        return visible;
    }
    let mut capped: String = visible.chars().take(NAME_MAX_CHARS - 1).collect();
    capped.push('…');
    capped
}
