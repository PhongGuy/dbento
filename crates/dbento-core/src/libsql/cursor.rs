//! Hrana NDJSON cursor results. A cursor body is a header line, then one entry per line; the
//! statement is complete only once a terminal entry (`step_end`, `step_error` or `error`) arrives,
//! so a body that stops before one is a cut, never a short success.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use http_body_util::BodyExt;
use hyper::body::Incoming;
use serde::Deserialize;
use tokio::task::coop::consume_budget;

use crate::Secret;
use crate::libsql::client::{Conn, Origin, park, quote};
use crate::libsql::value::HValue;

/// One result column as `step_begin` names it.
#[derive(Debug, Deserialize)]
pub(crate) struct Col {
    pub(crate) name: Option<String>,
    pub(crate) decltype: Option<String>,
}

/// One cursor entry that matters to a statement.
#[derive(Debug)]
pub(crate) enum Entry {
    Begin(Vec<Col>),
    Row(Vec<HValue>),
    End {
        affected: u64,
    },
    /// `step_error`, or a top-level `error` line.
    Failed {
        code: String,
        message: String,
        /// Whether the server surely never ran the statement.
        unrun: bool,
    },
}

/// Why a cursor body ended before its statement did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Cut {
    /// The body failed or ended before a terminal entry.
    Broken,
    /// A line ran past the line cap.
    TooLong,
    /// An entry of a type this reader does not know.
    Unknown(String),
    /// A line that is not the Hrana the reader expects.
    Protocol(String),
}

/// Splits body bytes into NDJSON lines, holding a partial line until its newline arrives.
pub(crate) struct Lines {
    buffer: Vec<u8>,
    max: usize,
}

impl Lines {
    pub(crate) fn new(max: usize) -> Lines {
        Lines {
            buffer: Vec::new(),
            max,
        }
    }

    /// The complete lines in `bytes` plus what was buffered; empty lines dropped. A buffered
    /// line past `max` is `Cut::TooLong`.
    pub(crate) fn push(&mut self, bytes: &[u8]) -> Result<Vec<Vec<u8>>, Cut> {
        let mut lines = Vec::new();
        let mut rest = bytes;
        // Each newline completes the buffered part plus what precedes it, checked against the cap
        // before anything is copied.
        while let Some(i) = rest.iter().position(|b| *b == b'\n') {
            let (head, tail) = rest.split_at(i);
            self.take(head)?;
            let line = std::mem::take(&mut self.buffer);
            if !line.is_empty() {
                lines.push(line);
            }
            rest = tail.get(1..).unwrap_or_default();
        }
        self.take(rest)?;
        Ok(lines)
    }

    fn take(&mut self, bytes: &[u8]) -> Result<(), Cut> {
        if self.buffer.len() + bytes.len() > self.max {
            return Err(Cut::TooLong);
        }
        self.buffer.extend_from_slice(bytes);
        Ok(())
    }
}

/// Every entry names its `type`; read alone first, so each kind is then parsed into its own shape.
#[derive(Deserialize)]
struct Tag {
    #[serde(rename = "type")]
    kind: String,
}

#[derive(Deserialize)]
struct BeginLine {
    cols: Vec<Col>,
}

#[derive(Deserialize)]
struct RowLine {
    row: Vec<HValue>,
}

/// `last_insert_rowid` is left out: the cursor sends a number where the pipeline sends a string.
#[derive(Deserialize)]
struct EndLine {
    affected_row_count: u64,
}

#[derive(Deserialize)]
struct ErrorLine {
    error: WireError,
}

#[derive(Deserialize)]
struct WireError {
    #[serde(default)]
    message: String,
    #[serde(default)]
    code: String,
}

/// The code of an error a replica passes on from its primary, which says nothing of what ran there.
const PROXIED: &str = "PROXY_ERROR";

/// The cursor body's first line.
#[derive(Deserialize)]
struct Header {
    baton: Option<String>,
    base_url: Option<String>,
}

fn protocol(e: &serde_json::Error) -> Cut {
    Cut::Protocol(format!("a cursor line is not Hrana: {e}"))
}

/// One entry line: `replication_index` is `Ok(None)`; an unknown type is `Cut::Unknown(type)`.
/// A failure's `unrun` holds as far as the line alone tells; `Cursor` clears it once the statement
/// began.
pub(crate) fn entry(line: &[u8]) -> Result<Option<Entry>, Cut> {
    fn parse<'a, T: Deserialize<'a>>(line: &'a [u8]) -> Result<T, Cut> {
        serde_json::from_slice(line).map_err(|e| protocol(&e))
    }
    let tag: Tag = parse(line)?;
    Ok(Some(match tag.kind.as_str() {
        "step_begin" => Entry::Begin(parse::<BeginLine>(line)?.cols),
        "row" => Entry::Row(parse::<RowLine>(line)?.row),
        "step_end" => Entry::End {
            affected: parse::<EndLine>(line)?.affected_row_count,
        },
        "step_error" | "error" => {
            let error = parse::<ErrorLine>(line)?.error;
            Entry::Failed {
                unrun: tag.kind == "step_error" && error.code != PROXIED,
                code: error.code,
                message: error.message,
            }
        }
        "replication_index" => return Ok(None),
        _ => return Err(Cut::Unknown(tag.kind)),
    }))
}

/// One running cursor request. It owns its connection: dropping the cursor closes the socket,
/// which stops the statement on the server; a body read to its end parks the connection for reuse.
pub(crate) struct Cursor {
    body: Incoming,
    conn: Option<Conn>,
    idle: Arc<Mutex<Option<Conn>>>,
    origin: Origin,
    /// Redacted from the server's error text.
    token: Option<Secret>,
    lines: Lines,
    queue: VecDeque<Vec<u8>>,
    header: bool,
    baton: Option<String>,
    began: bool,
    ended: bool,
    cut: Option<Cut>,
}

impl Cursor {
    pub(crate) fn new(
        body: Incoming,
        conn: Conn,
        idle: Arc<Mutex<Option<Conn>>>,
        origin: Origin,
        max_line: usize,
        token: Option<Secret>,
    ) -> Cursor {
        Cursor {
            body,
            conn: Some(conn),
            idle,
            origin,
            token,
            lines: Lines::new(max_line),
            queue: VecDeque::new(),
            header: false,
            baton: None,
            began: false,
            ended: false,
            cut: None,
        }
    }

    /// The next entry. The header line is read first, silently. After a terminal entry
    /// (`End`, `Failed`) the rest of the body is read and ignored, and the end is `Ok(None)`.
    /// Before one, a body error or end is `Cut::Broken`.
    pub(crate) async fn next(&mut self) -> Result<Option<Entry>, Cut> {
        if let Some(cut) = &self.cut {
            return Err(cut.clone());
        }
        if self.ended {
            self.finish().await;
            return Ok(None);
        }
        let next = self.read().await;
        if let Err(cut) = &next {
            self.cut = Some(cut.clone());
            self.conn = None;
        }
        next
    }

    async fn read(&mut self) -> Result<Option<Entry>, Cut> {
        loop {
            // What is already received never waits, and a timer beside this call is looked at only
            // when it does, so every line and frame counts against the task's turn. It gives way
            // before a line is taken, so a dropped call loses none.
            consume_budget().await;
            if let Some(line) = self.queue.pop_front() {
                if !self.header {
                    self.read_header(&line)?;
                    continue;
                }
                let Some(entry) = entry(&line)? else { continue };
                match &entry {
                    Entry::Begin(_) => self.began = true,
                    Entry::End { .. } | Entry::Failed { .. } => self.ended = true,
                    Entry::Row(_) => {}
                }
                // The server's error text is quoted to the user, so it is redacted and cut short.
                let token = self.token.as_ref().map(Secret::expose);
                return Ok(Some(match entry {
                    // The server names the columns once a statement is prepared and before it
                    // runs, so the step's own error ahead of them is about one that never ran.
                    Entry::Failed {
                        code,
                        message,
                        unrun,
                    } => Entry::Failed {
                        code: quote(&code, token),
                        message: quote(&message, token),
                        unrun: unrun && !self.began,
                    },
                    other @ (Entry::Begin(_) | Entry::Row(_) | Entry::End { .. }) => other,
                }));
            }
            match self.body.frame().await {
                Some(Ok(frame)) => {
                    if let Ok(data) = frame.into_data() {
                        self.queue.extend(self.lines.push(&data)?);
                    }
                }
                Some(Err(_)) | None => return Err(Cut::Broken),
            }
        }
    }

    fn read_header(&mut self, line: &[u8]) -> Result<(), Cut> {
        let header: Header = serde_json::from_slice(line).map_err(|e| protocol(&e))?;
        if let Some(base) = header.base_url.as_deref()
            && !self.origin.same_as(base)
        {
            return Err(Cut::Protocol(
                "the server moved the stream to another origin".to_owned(),
            ));
        }
        self.header = true;
        self.baton = header.baton;
        Ok(())
    }

    /// Reads and ignores what follows the terminal entry; only a body that ends cleanly gives its
    /// connection back.
    async fn finish(&mut self) {
        self.queue.clear();
        let Some(conn) = self.conn.take() else { return };
        loop {
            // As in `read`: a body that goes on must not hide the bound on it.
            consume_budget().await;
            match self.body.frame().await {
                Some(Ok(_)) => {}
                Some(Err(_)) => return,
                None => return park(&self.idle, conn),
            }
        }
    }

    /// The baton from the header; `None` before it.
    pub(crate) fn baton(&self) -> Option<&str> {
        self.baton.as_deref()
    }

    /// Whether a `Begin` was returned.
    pub(crate) fn began(&self) -> bool {
        self.began
    }
}

#[cfg(test)]
mod tests;
