//! Turning an import file's bytes into UTF-8 text.
//!
//! A byte order mark picks the encoding under auto and must agree with a chosen one. UTF-8
//! passes through untouched so the CSV reader can place its own errors; any other encoding is
//! decoded without replacement, and a malformed sequence fails with its file offset.

use std::fmt;
use std::io::{self, Cursor, ErrorKind, Read};
use std::path::Path;

use dbento_workspace::file_look::Look;
use encoding_rs::{Decoder, DecoderResult, Encoding};

use super::ReadError;

/// The text encoding an import file is read in; the default reads a byte order mark, else UTF-8.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TextEncoding {
    /// `None` is auto.
    encoding: Option<&'static Encoding>,
}

/// The encodings offered by name, auto first.
static COMMON: [TextEncoding; 14] = [
    TextEncoding { encoding: None },
    TextEncoding::of(&encoding_rs::UTF_8_INIT),
    TextEncoding::of(&encoding_rs::UTF_16LE_INIT),
    TextEncoding::of(&encoding_rs::UTF_16BE_INIT),
    TextEncoding::of(&encoding_rs::WINDOWS_1250_INIT),
    TextEncoding::of(&encoding_rs::WINDOWS_1251_INIT),
    TextEncoding::of(&encoding_rs::WINDOWS_1252_INIT),
    TextEncoding::of(&encoding_rs::ISO_8859_2_INIT),
    TextEncoding::of(&encoding_rs::ISO_8859_15_INIT),
    TextEncoding::of(&encoding_rs::KOI8_R_INIT),
    TextEncoding::of(&encoding_rs::SHIFT_JIS_INIT),
    TextEncoding::of(&encoding_rs::GB18030_INIT),
    TextEncoding::of(&encoding_rs::EUC_KR_INIT),
    TextEncoding::of(&encoding_rs::BIG5_INIT),
];

impl TextEncoding {
    const fn of(encoding: &'static Encoding) -> Self {
        Self {
            encoding: Some(encoding),
        }
    }

    /// Detect a byte order mark, else read UTF-8.
    pub fn auto() -> Self {
        Self::default()
    }

    /// The encoding a WHATWG label names; `None` for an unknown label or the replacement
    /// encoding, which would decode every byte to U+FFFD.
    pub fn from_label(label: &str) -> Option<Self> {
        Encoding::for_label_no_replacement(label.as_bytes()).map(Self::of)
    }

    /// The name shown in the UI and in errors.
    pub fn name(&self) -> &'static str {
        self.encoding.map_or("Auto (BOM, else UTF-8)", shown)
    }

    /// Auto, then the encodings most import files use.
    pub fn common() -> &'static [TextEncoding] {
        &COMMON
    }
}

/// Dbento's name for an encoding: `encoding_rs` names a few in lower case.
fn shown(encoding: &'static Encoding) -> &'static str {
    match encoding.name() {
        "windows-1250" => "Windows-1250",
        "windows-1251" => "Windows-1251",
        "windows-1252" => "Windows-1252 (Latin-1)",
        "gb18030" => "GB18030",
        other => other,
    }
}

/// A file's text as UTF-8 and the file offset of its first byte, past any byte order mark.
pub(crate) struct Text {
    pub(crate) reader: Box<dyn Read + Send>,
    pub(crate) start: u64,
}

/// A malformed sequence, carried through `Read` as the source of an `InvalidData` error.
#[derive(Debug)]
struct Malformed {
    encoding: &'static str,
    offset: u64,
}

impl fmt::Display for Malformed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "the file is not valid {} at byte {}",
            self.encoding, self.offset
        )
    }
}

impl std::error::Error for Malformed {}

/// A read failure as a `ReadError`: the adapter's malformed sequence keeps its offset.
pub(crate) fn read_error(e: io::Error) -> ReadError {
    match e
        .get_ref()
        .and_then(|inner| inner.downcast_ref::<Malformed>())
    {
        Some(m) => ReadError::InvalidEncoding {
            encoding: m.encoding,
            offset: m.offset,
        },
        None => ReadError::Io(e.to_string()),
    }
}

/// The file or pipe at `path` as text in `encoding`; it may be a database a session has open.
pub(crate) fn open(path: &Path, encoding: TextEncoding) -> Result<Text, ReadError> {
    let file = Look::any(path).map_err(|e| ReadError::Io(e.to_string()))?;
    open_reader(file, encoding)
}

/// Up to the first three bytes, one read at a time, so a short read cannot hide a mark.
fn read_head(source: &mut impl Read) -> Result<Vec<u8>, ReadError> {
    let mut head = Vec::with_capacity(3);
    let mut byte = [0u8];
    while head.len() < 3 {
        match source.read(&mut byte) {
            Ok(0) => break,
            Ok(_) => head.push(byte[0]),
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Err(e) => return Err(read_error(e)),
        }
    }
    Ok(head)
}

/// `source` as text in `encoding`, after applying the byte order mark rules.
pub(crate) fn open_reader<R: Read + Send + 'static>(
    mut source: R,
    encoding: TextEncoding,
) -> Result<Text, ReadError> {
    let head = read_head(&mut source)?;
    let bom = Encoding::for_bom(&head);
    // A chosen encoding must agree with any mark; auto takes the mark's, else UTF-8.
    let chosen = match (encoding.encoding, bom) {
        (Some(chosen), Some((found, _))) if chosen != found => {
            return Err(ReadError::BomMismatch {
                bom: shown(found),
                chosen: shown(chosen),
            });
        }
        (_, Some((found, _))) => found,
        (Some(chosen), None) => chosen,
        (None, None) => encoding_rs::UTF_8,
    };
    let skip = bom.map_or(0, |(_, len)| len);
    let rest = Cursor::new(head[skip..].to_vec()).chain(source);
    let reader: Box<dyn Read + Send> = if chosen == encoding_rs::UTF_8 {
        Box::new(rest)
    } else {
        Box::new(Decoding::new(rest, chosen, skip as u64))
    };
    Ok(Text {
        reader,
        start: skip as u64,
    })
}

const CHUNK: usize = 8 << 10;

/// Decodes `source` to UTF-8 without replacement. A malformed sequence becomes an I/O error
/// carrying its file offset, raised only after the text decoded before it has been read.
struct Decoding<R> {
    source: R,
    decoder: Decoder,
    name: &'static str,
    input: Vec<u8>,
    at: usize,
    output: Vec<u8>,
    out_at: usize,
    out_len: usize,
    /// File offset just past the last byte the decoder took.
    consumed: u64,
    eof: bool,
    done: bool,
    malformed: Option<u64>,
}

impl<R: Read> Decoding<R> {
    fn new(source: R, encoding: &'static Encoding, start: u64) -> Self {
        Self {
            source,
            decoder: encoding.new_decoder_without_bom_handling(),
            name: shown(encoding),
            input: Vec::new(),
            at: 0,
            output: vec![0; CHUNK],
            out_at: 0,
            out_len: 0,
            consumed: start,
            eof: false,
            done: false,
            malformed: None,
        }
    }

    // Decodes the next stretch into `output`, reading more input once the decoder has taken it
    // all. The decoder buffers a split sequence itself, so `consumed - bad - extra` is the
    // sequence's first byte even when it began in an earlier read.
    fn fill(&mut self) -> io::Result<()> {
        if self.at == self.input.len() && !self.eof {
            self.input.resize(CHUNK, 0);
            let n = loop {
                match self.source.read(&mut self.input) {
                    Ok(n) => break n,
                    Err(e) if e.kind() == ErrorKind::Interrupted => {}
                    Err(e) => return Err(e),
                }
            };
            self.input.truncate(n);
            self.at = 0;
            self.eof = n == 0;
        }
        let (result, read, written) = self.decoder.decode_to_utf8_without_replacement(
            &self.input[self.at..],
            &mut self.output,
            self.eof,
        );
        self.at += read;
        self.consumed += read as u64;
        (self.out_at, self.out_len) = (0, written);
        match result {
            DecoderResult::Malformed(bad, extra) => {
                self.malformed = Some(self.consumed - u64::from(bad) - u64::from(extra));
            }
            DecoderResult::InputEmpty if self.eof => self.done = true,
            DecoderResult::InputEmpty | DecoderResult::OutputFull => {}
        }
        Ok(())
    }
}

impl<R: Read> Read for Decoding<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        while self.out_at == self.out_len {
            if let Some(offset) = self.malformed {
                return Err(io::Error::new(
                    ErrorKind::InvalidData,
                    Malformed {
                        encoding: self.name,
                        offset,
                    },
                ));
            }
            if self.done || buf.is_empty() {
                return Ok(0);
            }
            self.fill()?;
        }
        let n = buf.len().min(self.out_len - self.out_at);
        buf[..n].copy_from_slice(&self.output[self.out_at..self.out_at + n]);
        self.out_at += n;
        Ok(n)
    }
}
