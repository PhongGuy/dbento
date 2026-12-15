//! A streaming RFC 4180 record reader that remembers which fields were quoted.

use std::io::{BufRead, BufReader, Chain, Cursor, ErrorKind, Read};

use super::decode::read_error;
use super::{CsvOptions, NullMarker, ReadError};

/// The most field bytes one record may hold.
pub(crate) const RECORD_LIMIT: usize = 8 << 20;

const BOM: &[u8] = b"\xef\xbb\xbf";

/// One field's text and whether it was quoted.
#[derive(Debug, PartialEq)]
pub(crate) struct Field {
    pub(crate) text: String,
    pub(crate) quoted: bool,
}

/// One record and the line it starts on.
#[derive(Debug, PartialEq)]
pub(crate) struct Record {
    pub(crate) line: u64,
    pub(crate) fields: Vec<Field>,
}

/// Where the reader is inside the current field.
#[derive(Clone, Copy, PartialEq)]
enum State {
    FieldStart,
    Unquoted,
    Quoted,
    QuoteInQuoted,
}

/// The bytes of the field being read and where they came from in the file.
#[derive(Default)]
struct FieldBuf {
    bytes: Vec<u8>,
    quoted: bool,
    /// File offset of the first content byte.
    start: u64,
    /// Content indexes after which the file skipped one byte (an escape or closing quote).
    gaps: Vec<usize>,
}

/// Reads records one at a time from any byte source.
pub(crate) struct CsvRecords<R> {
    /// The cursor holds the opening bytes read while looking for a byte order mark.
    input: BufReader<Chain<Cursor<Vec<u8>>, R>>,
    delimiter: u8,
    quote: u8,
    limit: usize,
    offset: u64,
    next_line: u64,
    line: u64,
    expected: Option<usize>,
    started: bool,
    done: bool,
}

impl<R: Read> CsvRecords<R> {
    /// A reader over `input`, refusing a delimiter or quote that cannot split records.
    pub(crate) fn new(input: R, options: &CsvOptions) -> Result<Self, ReadError> {
        let (delimiter, quote) = (options.delimiter, options.quote);
        if !delimiter.is_ascii() || !quote.is_ascii() {
            return Err(ReadError::InvalidOptions(
                "the delimiter and quote must be ASCII",
            ));
        }
        if delimiter == quote {
            return Err(ReadError::InvalidOptions(
                "the delimiter and quote must differ",
            ));
        }
        if [delimiter, quote]
            .iter()
            .any(|&b| matches!(b, b'\r' | b'\n'))
        {
            return Err(ReadError::InvalidOptions(
                "the delimiter and quote cannot be a line break",
            ));
        }
        Ok(Self {
            input: BufReader::new(Cursor::new(Vec::new()).chain(input)),
            delimiter,
            quote,
            limit: RECORD_LIMIT,
            offset: 0,
            next_line: 1,
            line: 1,
            expected: None,
            started: false,
            done: false,
        })
    }

    /// The same reader with another per-record byte limit.
    #[cfg(test)]
    pub(crate) fn with_record_limit(mut self, limit: usize) -> Self {
        self.limit = limit;
        self
    }

    /// The same reader with `offset` as the file offset of the input's first byte, for input
    /// whose opener already applied the byte order mark rules, so a leading U+FEFF stays text.
    pub(crate) fn starting_at(mut self, offset: u64) -> Self {
        self.offset = offset;
        self.started = true;
        self
    }

    /// Where the record being read, or last read, starts.
    pub(crate) fn line(&self) -> u64 {
        self.line
    }

    /// The next record, or `None` at the end; after an error every call returns `None`.
    pub(crate) fn next_record(&mut self) -> Option<Result<Record, ReadError>> {
        if self.done {
            return None;
        }
        let result = self.read_record();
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

    /// Steps over a byte order mark at the start of the file, still counting it in offsets.
    /// The first bytes are read straight from the source, however short its reads, and put
    /// back in front of it when they are not a mark.
    fn skip_bom(&mut self) -> Result<(), ReadError> {
        self.started = true;
        let (front, source) = self.input.get_mut().get_mut();
        let mut head = Vec::with_capacity(BOM.len());
        while head.len() < BOM.len() {
            let mut byte = [0u8];
            match source.read(&mut byte) {
                Ok(0) => break,
                Ok(_) => head.extend_from_slice(&byte),
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                Err(e) => return Err(read_error(e)),
            }
        }
        if head == BOM {
            self.offset += BOM.len() as u64;
        } else {
            *front = Cursor::new(head);
        }
        Ok(())
    }

    /// A state machine over single bytes: a delimiter ends a field, LF or CRLF ends a record,
    /// a doubled quote inside quotes is one quote, and anything else is field content.
    fn read_record(&mut self) -> Option<Result<Record, ReadError>> {
        if !self.started
            && let Err(e) = self.skip_bom()
        {
            return Some(Err(e));
        }
        // The line moves before the first peek, so a read fault there names this record's line.
        self.line = self.next_line;
        match self.peek() {
            Ok(None) => return None,
            Ok(Some(_)) => {}
            Err(e) => return Some(Err(e)),
        }
        Some(self.read_fields())
    }

    fn read_fields(&mut self) -> Result<Record, ReadError> {
        let mut fields = Vec::new();
        let mut field = FieldBuf {
            start: self.offset,
            ..FieldBuf::default()
        };
        let mut state = State::FieldStart;
        let mut size = 0usize;
        loop {
            let Some(byte) = self.peek()? else {
                if state == State::Quoted {
                    return Err(ReadError::UnclosedQuote);
                }
                fields.push(finish(field)?);
                break;
            };
            self.bump(byte);
            let ends_line = byte == b'\n' || (byte == b'\r' && self.peek()? == Some(b'\n'));
            match state {
                State::Quoted => {
                    if byte == self.quote {
                        state = State::QuoteInQuoted;
                        continue;
                    }
                }
                State::FieldStart | State::Unquoted | State::QuoteInQuoted => {
                    if byte == self.delimiter || ends_line {
                        fields.push(finish(field)?);
                        // Empty fields cost memory too, so their count is bounded as well.
                        if fields.len() > self.limit {
                            return Err(ReadError::RecordTooLarge { limit: self.limit });
                        }
                        if ends_line {
                            if byte == b'\r' {
                                self.bump(b'\n');
                            }
                            break;
                        }
                        field = FieldBuf {
                            start: self.offset,
                            ..FieldBuf::default()
                        };
                        state = State::FieldStart;
                        continue;
                    }
                    if state == State::FieldStart && byte == self.quote {
                        field.quoted = true;
                        field.start = self.offset;
                        state = State::Quoted;
                        continue;
                    }
                    if state == State::QuoteInQuoted {
                        // The quote just closed was either an escape or the field's end.
                        field.gaps.push(field.bytes.len());
                        state = if byte == self.quote {
                            State::Quoted
                        } else {
                            State::Unquoted
                        };
                    } else {
                        state = State::Unquoted;
                    }
                }
            }
            size += 1;
            if size > self.limit {
                return Err(ReadError::RecordTooLarge { limit: self.limit });
            }
            field.bytes.push(byte);
        }
        let found = fields.len();
        let expected = *self.expected.get_or_insert(found);
        if found != expected {
            return Err(ReadError::FieldCount { expected, found });
        }
        Ok(Record {
            line: self.line,
            fields,
        })
    }
}

/// Validates a field's bytes as UTF-8, naming the file offset of the first bad byte.
fn finish(field: FieldBuf) -> Result<Field, ReadError> {
    match String::from_utf8(field.bytes) {
        Ok(text) => Ok(Field {
            text,
            quoted: field.quoted,
        }),
        Err(e) => {
            let at = e.utf8_error().valid_up_to();
            let skipped = field.gaps.iter().filter(|&&g| g <= at).count();
            Err(ReadError::InvalidUtf8 {
                offset: field.start + (at + skipped) as u64,
            })
        }
    }
}

/// The field as a value: `None` is NULL, which only an unquoted field can be.
pub(crate) fn field_value(field: Field, null: &NullMarker) -> Option<String> {
    let is_null = !field.quoted
        && match null {
            NullMarker::EmptyUnquoted => field.text.is_empty(),
            NullMarker::Text(marker) => field.text == *marker,
            NullMarker::Never => false,
        };
    (!is_null).then_some(field.text)
}
