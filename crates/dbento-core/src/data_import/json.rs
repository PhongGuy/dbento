//! Reading JSON import files.
//!
//! The array splitter cuts a top-level array into its elements' bytes without parsing them, and
//! the line reader does the same for JSON Lines, so one record at a time stays under the size and
//! depth caps and keeps its file position. Each record then becomes its object's entries.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::io::{BufRead, BufReader, ErrorKind, Read};
use std::marker::PhantomData;
use std::path::Path;

use serde::de::{Deserialize, Deserializer, IgnoredAny, MapAccess, Visitor};
use serde_json::value::RawValue;

use super::csv::RECORD_LIMIT;
use super::decode::{self, read_error};
use super::{
    Cell, ExtraKey, JsonLayout, JsonOptions, MissingKey, Preview, PreviewError, ReadError,
};
use crate::{EditColumn, EditValue, Engine};

/// The deepest nesting one record may have.
pub(crate) const DEPTH_LIMIT: usize = 128;

/// The most keys one object may have, and the most distinct keys a preview may find.
pub(crate) const KEY_LIMIT: usize = 4096;

/// The fewest records the preview reads to find the file's keys.
pub(crate) const DISCOVERY: usize = 1000;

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

/// serde's message without its position, which counts within the record rather than the file.
fn json_error(e: &serde_json::Error) -> ReadError {
    let message = e.to_string();
    let position = format!(" at line {} column {}", e.line(), e.column());
    ReadError::InvalidJson {
        message: message
            .strip_suffix(&position)
            .unwrap_or(&message)
            .to_owned(),
    }
}

fn invalid(message: &str) -> ReadError {
    ReadError::InvalidJson {
        message: message.to_owned(),
    }
}

/// Tracks strings and brackets byte by byte, enough to find where a value ends and to refuse
/// deep nesting before serde, whose own recursion limit would give a less useful message.
#[derive(Default)]
struct Nesting {
    depth: usize,
    in_string: bool,
    escaped: bool,
}

impl Nesting {
    /// Outside every string and bracket.
    fn at_top(&self) -> bool {
        !self.in_string && self.depth == 0
    }

    fn push(&mut self, byte: u8) -> Result<(), ReadError> {
        if self.in_string {
            if self.escaped {
                self.escaped = false;
            } else if byte == b'\\' {
                self.escaped = true;
            } else if byte == b'"' {
                self.in_string = false;
            }
            return Ok(());
        }
        match byte {
            b'"' => self.in_string = true,
            b'[' | b'{' => {
                self.depth += 1;
                if self.depth > DEPTH_LIMIT {
                    return Err(invalid("the record nests deeper than 128 levels"));
                }
            }
            b']' | b'}' => self.depth = self.depth.saturating_sub(1),
            _ => {}
        }
        Ok(())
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
        let (mut bytes, mut nesting) = (Vec::new(), Nesting::default());
        loop {
            let Some(byte) = self.peek()? else {
                return Err(invalid("the array is not closed"));
            };
            if nesting.at_top() && matches!(byte, b',' | b']') {
                self.bump(byte);
                self.closed = byte == b']';
                break;
            }
            self.bump(byte);
            nesting.push(byte)?;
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

/// Reads the non-blank lines of a JSON Lines file one at a time, each under the size cap.
pub(crate) struct LineElements<R> {
    input: BufReader<R>,
    offset: u64,
    next_line: u64,
    line: u64,
    limit: usize,
    done: bool,
}

impl<R: Read> LineElements<R> {
    /// A line reader over `input`, whose first byte sits at file offset `start`.
    pub(crate) fn new(input: R, start: u64) -> Self {
        Self {
            input: BufReader::new(input),
            offset: start,
            next_line: 1,
            line: 1,
            limit: RECORD_LIMIT,
            done: false,
        }
    }

    /// Where the line being read, or last read, starts.
    pub(crate) fn line(&self) -> u64 {
        self.line
    }

    /// The next non-blank line, or `None` at the end; after an error every call returns `None`.
    pub(crate) fn next_element(&mut self) -> Option<Result<Element, ReadError>> {
        if self.done {
            return None;
        }
        let result = self.read_line().transpose();
        if !matches!(result, Some(Ok(_))) {
            self.done = true;
        }
        result
    }

    fn read_line(&mut self) -> Result<Option<Element>, ReadError> {
        loop {
            let (line, offset) = (self.next_line, self.offset);
            self.line = line;
            let (mut bytes, mut ended) = (Vec::new(), false);
            // Take whole buffered runs up to the newline, refusing the line once it passes the cap.
            while !ended {
                let buf = match self.input.fill_buf() {
                    Ok(buf) => buf,
                    Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                    Err(e) => return Err(read_error(e)),
                };
                if buf.is_empty() {
                    break;
                }
                let (take, used) = match buf.iter().position(|&b| b == b'\n') {
                    Some(at) => (at, at + 1),
                    None => (buf.len(), buf.len()),
                };
                if bytes.len() + take > self.limit {
                    return Err(ReadError::RecordTooLarge { limit: self.limit });
                }
                bytes.extend_from_slice(&buf[..take]);
                ended = used > take;
                self.input.consume(used);
                self.offset += used as u64;
            }
            if ended {
                self.next_line += 1;
            }
            if bytes.last() == Some(&b'\r') {
                bytes.pop();
            }
            // A blank line is counted but holds no record; a blank last line ends the file.
            if bytes.iter().all(|b| matches!(b, b' ' | b'\t' | b'\r')) {
                if ended {
                    continue;
                }
                return Ok(None);
            }
            let mut nesting = Nesting::default();
            for &byte in &bytes {
                nesting.push(byte)?;
            }
            return Ok(Some(Element {
                line,
                offset,
                bytes,
            }));
        }
    }
}

/// One JSON object read from a file: where it starts and its entries in file order.
#[derive(Debug, PartialEq)]
pub(crate) struct JsonRecord {
    pub(crate) line: u64,
    pub(crate) entries: Vec<(String, Cell)>,
}

enum Source<R> {
    Array(Elements<R>),
    Lines(LineElements<R>),
}

/// Reads the records of a JSON array or JSON Lines file one at a time.
pub(crate) struct JsonRecords<R> {
    source: Source<R>,
    done: bool,
}

impl<R: Read> JsonRecords<R> {
    /// A reader over `input` in `layout`, whose first byte sits at file offset `start`.
    pub(crate) fn new(input: R, layout: JsonLayout, start: u64) -> Self {
        let source = match layout {
            JsonLayout::Array => Source::Array(Elements::new(input, start)),
            JsonLayout::Lines => Source::Lines(LineElements::new(input, start)),
        };
        Self {
            source,
            done: false,
        }
    }

    /// The same reader with another per-record byte limit.
    #[cfg(test)]
    pub(crate) fn with_record_limit(mut self, limit: usize) -> Self {
        match &mut self.source {
            Source::Array(elements) => elements.limit = limit,
            Source::Lines(lines) => lines.limit = limit,
        }
        self
    }

    /// The line of the record being read, or last read.
    pub(crate) fn line(&self) -> u64 {
        match &self.source {
            Source::Array(elements) => elements.line(),
            Source::Lines(lines) => lines.line(),
        }
    }

    /// The next record, or `None` at the end; after an error every call returns `None`.
    pub(crate) fn next_record(&mut self) -> Option<Result<JsonRecord, ReadError>> {
        if self.done {
            return None;
        }
        let element = match &mut self.source {
            Source::Array(elements) => elements.next_element(),
            Source::Lines(lines) => lines.next_element(),
        }?;
        let record = element.and_then(|element| {
            Ok(JsonRecord {
                line: element.line,
                entries: record_of(&element)?,
            })
        });
        if record.is_err() {
            self.done = true;
        }
        Some(record)
    }
}

/// An object's entries in file order, each value still its raw source text.
struct Entries<'a>(Vec<(String, &'a RawValue)>);

impl<'de: 'a, 'a> Deserialize<'de> for Entries<'a> {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V<'a>(PhantomData<&'a ()>);
        impl<'de: 'a, 'a> Visitor<'de> for V<'a> {
            type Value = Entries<'a>;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("a JSON object")
            }
            fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> Result<Self::Value, M::Error> {
                let mut entries = Vec::new();
                while let Some(key) = map.next_key::<String>()? {
                    entries.push((key, map.next_value::<&'a RawValue>()?));
                }
                Ok(Entries(entries))
            }
        }
        d.deserialize_map(V(PhantomData))
    }
}

/// Parses one element as an object and turns each value into a cell: strings unescaped, null
/// and booleans as themselves, numbers, objects and arrays as their source text.
fn record_of(element: &Element) -> Result<Vec<(String, Cell)>, ReadError> {
    std::str::from_utf8(&element.bytes).map_err(|e| ReadError::InvalidUtf8 {
        offset: element.offset + e.valid_up_to() as u64,
    })?;
    let first = element
        .bytes
        .iter()
        .find(|b| !matches!(b, b' ' | b'\t' | b'\n' | b'\r'));
    let found = match first {
        Some(b'[') => Some("array"),
        Some(b'"') => Some("string"),
        Some(b't' | b'f') => Some("boolean"),
        Some(b'n') => Some("null"),
        Some(b'-' | b'0'..=b'9') => Some("number"),
        _ => None,
    };
    if let Some(found) = found {
        // Only well-formed JSON of the wrong type is "not an object"; `tru` or `"x` is bad JSON.
        serde_json::from_slice::<IgnoredAny>(&element.bytes).map_err(|e| json_error(&e))?;
        return Err(ReadError::NotAnObject { found });
    }
    let entries = serde_json::from_slice::<Entries>(&element.bytes).map_err(|e| json_error(&e))?;
    if entries.0.len() > KEY_LIMIT {
        return Err(ReadError::TooManyKeys { limit: KEY_LIMIT });
    }
    // serde_json's own map would keep the last of two equal keys; this compares unescaped keys.
    let mut seen = HashSet::with_capacity(entries.0.len());
    if let Some((key, _)) = entries.0.iter().find(|(key, _)| !seen.insert(key.as_str())) {
        return Err(ReadError::DuplicateKey { key: key.clone() });
    }
    entries
        .0
        .into_iter()
        .map(|(key, raw)| Ok((key, cell_of(raw)?)))
        .collect()
}

fn cell_of(raw: &RawValue) -> Result<Cell, ReadError> {
    let text = raw.get();
    Ok(match text.as_bytes().first() {
        Some(b'"') => Cell::Text(serde_json::from_str::<String>(text).map_err(|e| json_error(&e))?),
        Some(b'n') => Cell::Null,
        Some(b't') => Cell::Bool(true),
        Some(b'f') => Cell::Bool(false),
        _ => Cell::Text(text.to_owned()),
    })
}

/// The first `limit` records with the keys of every record read as columns, in first-seen
/// order. At least `DISCOVERY` records are read so a key that starts late still shows.
pub(crate) fn preview(
    path: &Path,
    options: &JsonOptions,
    limit: usize,
) -> Result<Preview, PreviewError> {
    let text = decode::open(path, options.encoding).map_err(PreviewError::File)?;
    let mut records = JsonRecords::new(text.reader, options.layout, text.start);
    // A missing opening bracket or too many keys is the whole file's fault, not one record's.
    let located = |error: ReadError, record: u64, line: u64| {
        if matches!(error, ReadError::NotAnArray | ReadError::TooManyKeys { .. }) {
            PreviewError::File(error)
        } else {
            PreviewError::Read {
                record,
                line,
                error,
            }
        }
    };
    let (mut columns, mut index) = (Vec::new(), HashMap::new());
    let (mut kept, mut read) = (Vec::new(), 0);
    while read < DISCOVERY.max(limit + 1) {
        let Some(record) = records.next_record() else {
            break;
        };
        read += 1;
        let at = u64::try_from(read).unwrap_or(u64::MAX);
        let record = record.map_err(|e| located(e, at, records.line()))?;
        let mut row = Vec::new();
        for (key, cell) in record.entries {
            let at = *index.entry(key).or_insert_with_key(|key| {
                columns.push(key.clone());
                columns.len() - 1
            });
            row.push((at, cell));
        }
        if columns.len() > KEY_LIMIT {
            return Err(PreviewError::File(ReadError::TooManyKeys {
                limit: KEY_LIMIT,
            }));
        }
        if kept.len() < limit {
            kept.push(row);
        }
    }
    // Rows are padded to the final width, so a key first seen late reads NULL before it.
    let rows = kept
        .into_iter()
        .map(|cells| {
            let mut row = vec![EditValue::Null; columns.len()];
            for (at, cell) in cells {
                row[at] = match cell {
                    Cell::Null => EditValue::Null,
                    Cell::Text(text) => EditValue::Text(text),
                    Cell::Bool(b) => EditValue::Text(b.to_string()),
                };
            }
            row
        })
        .collect();
    Ok(Preview {
        columns,
        rows,
        more: read > limit,
    })
}

/// The columns `preview` would show: the keys of the first `DISCOVERY` records in first-seen
/// order. A bad record ends the scan quietly, so the import reports it at its own record.
pub(crate) fn discover_columns(
    path: &Path,
    options: &JsonOptions,
) -> Result<Vec<String>, ReadError> {
    let text = decode::open(path, options.encoding)?;
    let mut records = JsonRecords::new(text.reader, options.layout, text.start);
    let (mut columns, mut seen) = (Vec::new(), HashSet::new());
    for _ in 0..DISCOVERY {
        let Some(Ok(record)) = records.next_record() else {
            break;
        };
        for (key, _) in record.entries {
            if seen.insert(key.clone()) {
                columns.push(key);
            }
        }
        if columns.len() > KEY_LIMIT {
            return Err(ReadError::TooManyKeys { limit: KEY_LIMIT });
        }
    }
    Ok(columns)
}

/// Places a record's entries under the previewed columns, checking keys only where they
/// matter: a missing key fails only for a mapped column.
pub(crate) struct KeyIndex {
    columns: HashMap<String, usize>,
    names: Vec<String>,
    mapped: Vec<bool>,
    missing: MissingKey,
    extra: ExtraKey,
}

impl KeyIndex {
    /// An index over the previewed `columns`, of which those at `mapped` go to the table.
    pub(crate) fn new(
        columns: &[String],
        mapped: &[usize],
        missing: MissingKey,
        extra: ExtraKey,
    ) -> Self {
        let mut is_mapped = vec![false; columns.len()];
        for &i in mapped {
            if let Some(slot) = is_mapped.get_mut(i) {
                *slot = true;
            }
        }
        Self {
            columns: columns
                .iter()
                .enumerate()
                .map(|(i, c)| (c.clone(), i))
                .collect(),
            names: columns.to_vec(),
            mapped: is_mapped,
            missing,
            extra,
        }
    }

    /// One cell per column; a key not found reads NULL unless its column is mapped and
    /// missing keys are errors.
    pub(crate) fn row(&self, entries: Vec<(String, Cell)>) -> Result<Vec<Cell>, ReadError> {
        let mut cells: Vec<Option<Cell>> = vec![None; self.names.len()];
        for (key, cell) in entries {
            match self.columns.get(&key) {
                Some(&at) => cells[at] = Some(cell),
                None if self.extra == ExtraKey::Error => {
                    return Err(ReadError::UnexpectedKey { key });
                }
                None => {}
            }
        }
        cells
            .into_iter()
            .zip(&self.mapped)
            .zip(&self.names)
            .map(|((cell, &mapped), name)| match cell {
                Some(cell) => Ok(cell),
                None if mapped && self.missing == MissingKey::Error => {
                    Err(ReadError::MissingKey { key: name.clone() })
                }
                None => Ok(Cell::Null),
            })
            .collect()
    }
}

/// Whether a JSON boolean goes into `column` as `1`/`0` rather than `true`/`false`: MySQL
/// numeric types, whose strict mode refuses the words, and SQLite INTEGER or NUMERIC affinity.
pub(crate) fn numeric_bool(engine: Engine, column: &EditColumn) -> bool {
    let ty = column.meta().type_name();
    if engine == Engine::Mysql {
        // The base word only: a substring test would count `enum(...)` as numeric.
        const NUMERIC: [&str; 15] = [
            "tinyint",
            "smallint",
            "mediumint",
            "int",
            "integer",
            "bigint",
            "decimal",
            "dec",
            "numeric",
            "fixed",
            "float",
            "double",
            "real",
            "bool",
            "boolean",
        ];
        let base = ty.split(['(', ' ']).next().unwrap_or_default();
        return NUMERIC.iter().any(|n| base.eq_ignore_ascii_case(n));
    }
    if engine == Engine::Sqlite || engine == Engine::Libsql {
        // SQLite's affinity rules in their order; a STRICT `ANY` column keeps text as text.
        let t = ty.trim().to_ascii_uppercase();
        if t.contains("INT") {
            return true;
        }
        let text = ["CHAR", "CLOB", "TEXT", "BLOB"]
            .iter()
            .any(|s| t.contains(s));
        let real = ["REAL", "FLOA", "DOUB"].iter().any(|s| t.contains(s));
        return !(text || real || t.is_empty() || t == "ANY");
    }
    false
}
