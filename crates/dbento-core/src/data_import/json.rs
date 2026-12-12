//! Reading JSON import files.
//!
//! The array splitter cuts a top-level array into its elements' bytes without parsing them, so
//! one record at a time stays under the size and depth caps and keeps its file position.
#![expect(
    dead_code,
    reason = "the import run is the caller and is not wired in yet"
)]

use std::io::{BufRead, BufReader, ErrorKind, Read};

use super::ReadError;
use super::csv::RECORD_LIMIT;
use super::decode::read_error;

/// The deepest nesting one record may have.
pub(crate) const DEPTH_LIMIT: usize = 128;

/// One element of the array: its bytes, trimmed, and where they start.
#[derive(Debug, PartialEq)]
pub(crate) struct Element {
    pub(crate) line: u64,
    pub(crate) offset: u64,
    pub(crate) bytes: Vec<u8>,
}

/// Reads the elements of a JSON array one at a time from any byte source.
pub(crate) struct Elements<R> {
    input: BufReader<R>,
    offset: u64,
    next_line: u64,
    line: u64,
    limit: usize,
    opened: bool,
    closed: bool,
    done: bool,
}

fn invalid(message: &str) -> ReadError {
    ReadError::InvalidJson {
        message: message.to_owned(),
    }
}

impl<R: Read> Elements<R> {
    /// A splitter over `input`, whose first byte sits at file offset `start`.
    pub(crate) fn new(input: R, start: u64) -> Self {
        Self {
            input: BufReader::new(input),
            offset: start,
            next_line: 1,
            line: 1,
            limit: RECORD_LIMIT,
            opened: false,
            closed: false,
            done: false,
        }
    }

    /// The same splitter with another per-element byte limit.
    #[cfg(test)]
    pub(crate) fn with_record_limit(mut self, limit: usize) -> Self {
        self.limit = limit;
        self
    }

    /// Where the element being read, or last read, starts.
    pub(crate) fn line(&self) -> u64 {
        self.line
    }

    /// The next element, or `None` at the end; after an error every call returns `None`.
    pub(crate) fn next_element(&mut self) -> Option<Result<Element, ReadError>> {
        if self.done {
            return None;
        }
        let result = self.read_element().transpose();
        if !matches!(result, Some(Ok(_))) {
            self.done = true;
        }
        result
    }

    fn peek(&mut self) -> Result<Option<u8>, ReadError> {
        loop {
            match self.input.fill_buf() {
                Ok(buf) => return Ok(buf.first().copied()),
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                Err(e) => return Err(read_error(e)),
            }
        }
    }

    fn bump(&mut self, byte: u8) {
        self.input.consume(1);
        self.offset += 1;
        if byte == b'\n' {
            self.next_line += 1;
        }
    }

    fn skip_space(&mut self) -> Result<Option<u8>, ReadError> {
        loop {
            match self.peek()? {
                Some(byte @ (b' ' | b'\t' | b'\n' | b'\r')) => self.bump(byte),
                other => return Ok(other),
            }
        }
    }

    fn read_element(&mut self) -> Result<Option<Element>, ReadError> {
        // The first call opens the array, and an empty one closes at once.
        if !self.opened {
            if self.skip_space()? != Some(b'[') {
                return Err(ReadError::NotAnArray);
            }
            self.bump(b'[');
            self.opened = true;
            if self.skip_space()? == Some(b']') {
                self.bump(b']');
                self.closed = true;
            }
        }
        // After the closing bracket only space may follow.
        if self.closed {
            let next = self.skip_space()?;
            self.line = self.next_line;
            return match next {
                Some(_) => Err(invalid("text follows the end of the array")),
                None => Ok(None),
            };
        }
        self.skip_space()?;
        let (line, offset) = (self.next_line, self.offset);
        self.line = line;
        // Strings and nesting are tracked only to find the comma or bracket that ends the
        // element; serde validates what lies between.
        let (mut bytes, mut depth, mut in_string, mut escaped) = (Vec::new(), 0usize, false, false);
        loop {
            let Some(byte) = self.peek()? else {
                return Err(invalid("the array is not closed"));
            };
            if !in_string && depth == 0 && matches!(byte, b',' | b']') {
                self.bump(byte);
                self.closed = byte == b']';
                break;
            }
            self.bump(byte);
            if in_string {
                if escaped {
                    escaped = false;
                } else if byte == b'\\' {
                    escaped = true;
                } else if byte == b'"' {
                    in_string = false;
                }
            } else {
                match byte {
                    b'"' => in_string = true,
                    b'[' | b'{' => {
                        depth += 1;
                        if depth > DEPTH_LIMIT {
                            return Err(invalid("the record nests deeper than 128 levels"));
                        }
                    }
                    b']' | b'}' => depth = depth.saturating_sub(1),
                    _ => {}
                }
            }
            if bytes.len() >= self.limit {
                return Err(ReadError::RecordTooLarge { limit: self.limit });
            }
            bytes.push(byte);
        }
        while bytes
            .last()
            .is_some_and(|b| matches!(b, b' ' | b'\t' | b'\n' | b'\r'))
        {
            bytes.pop();
        }
        if bytes.is_empty() {
            return Err(invalid("expected a value"));
        }
        Ok(Some(Element {
            line,
            offset,
            bytes,
        }))
    }
}
