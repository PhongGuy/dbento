//! The snippet files of a workspace: `snippets/<word>.sql`, or `snippets/<word>.<engine>.sql`
//! for one engine. What cannot be offered becomes a problem, and never hides another file.
use std::fmt;
use std::io::{self, ErrorKind, Read as _};
use std::path::Path;

use dbento_workspace::file_look::{Look, too_many_files};

use super::{SnippetBody, SnippetSet, SnippetSyntaxError, gets_built_ins, position, unix_lines};
use crate::s3::names::is_device_name;
use crate::{Engine, display_sql, is_hidden_sql_char};

/// The most `.sql` files the folder may hold. Each one read may keep a descriptor open.
const MAX_FILES: usize = 48;
/// The most entries of any kind the folder may hold.
const MAX_ENTRIES: usize = 1000;
/// The most bytes one file may hold.
const MAX_BYTES: u64 = 16 * 1024;
/// The most characters of a name that are shown.
const MAX_SHOWN: usize = 80;

/// The snippets of one workspace, built-ins included, and what kept its files from loading.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct WorkspaceSnippets {
    set: SnippetSet,
    problems: Vec<SnippetFileProblem>,
}

impl WorkspaceSnippets {
    /// Loads the files in the `snippets` folder of `workspace_dir`. Never fails: whatever cannot
    /// be offered is in [`problems`](Self::problems), and a missing folder is no problem. Reads
    /// the disk, so call it off the UI thread.
    pub fn load(workspace_dir: &Path) -> WorkspaceSnippets {
        let folder = workspace_dir.join("snippets");
        let mut files = Vec::new();
        let mut problems = Vec::new();
        match list(&folder) {
            Ok(names) => {
                for (name, judged) in judge_all(&names) {
                    let file = judged.and_then(|(word, engine)| {
                        let body = read(&folder.join(name))?;
                        Ok(body.map(|body| (word.to_owned(), engine, body)))
                    });
                    match file {
                        Ok(file) => files.extend(file),
                        // Every later file would fail the same way.
                        Err(error @ SnippetFileError::TooManyFiles) => {
                            problems.push(SnippetFileProblem { file: None, error });
                            break;
                        }
                        Err(error) => problems.push(SnippetFileProblem {
                            file: Some(shown(name)),
                            error,
                        }),
                    }
                }
            }
            Err(error) => problems.push(SnippetFileProblem { file: None, error }),
        }
        WorkspaceSnippets {
            set: SnippetSet::built_in().with_workspace(files),
            problems,
        }
    }

    /// The built-in snippets and those of every file that loaded.
    pub fn set(&self) -> &SnippetSet {
        &self.set
    }

    /// What was not loaded, by file name; [`SnippetFileError::TooManyFiles`] comes last.
    pub fn problems(&self) -> &[SnippetFileProblem] {
        &self.problems
    }
}

/// The `.sql` names in `folder`, sorted, so that problems come in the same order on every
/// system. A name that is not UTF-8 gets replacement characters, which no judged name may hold.
fn list(folder: &Path) -> Result<Vec<String>, SnippetFileError> {
    // The link itself is judged: a workspace must not offer files from outside it.
    let Some(meta) = if_there(folder.symlink_metadata())? else {
        return Ok(Vec::new());
    };
    if !meta.is_dir() {
        return Err(SnippetFileError::NotAFolder);
    }
    let Some(entries) = if_there(folder.read_dir())? else {
        return Ok(Vec::new());
    };
    let mut names = Vec::new();
    for (seen, entry) in entries.enumerate() {
        if seen == MAX_ENTRIES {
            return Err(SnippetFileError::TooMany);
        }
        let name = entry.map_err(unreadable)?.file_name();
        let name = name.to_string_lossy();
        let extension = name.rsplit_once('.').map(|(_, extension)| extension);
        if !name.starts_with('.') && extension.is_some_and(|e| e.eq_ignore_ascii_case("sql")) {
            names.push(name.into_owned());
        }
    }
    if names.len() > MAX_FILES {
        return Err(SnippetFileError::TooMany);
    }
    names.sort();
    Ok(names)
}

/// The word a file name offers and the one engine it is for.
type Judged<'a> = Result<(&'a str, Option<Engine>), SnippetFileError>;

/// Judges every name on its own, then refuses those that differ only in case: some systems keep
/// both files and others only one, so neither may win.
fn judge_all(names: &[String]) -> Vec<(&str, Judged<'_>)> {
    let judged: Vec<(&str, Judged)> = names.iter().map(|n| (n.as_str(), judge(n))).collect();
    let twin_of = |(name, judged_name): &(&str, Judged)| {
        let (word, engine) = judged_name.as_ref().ok()?;
        judged.iter().find_map(|(other, judged)| {
            let (other_word, other_engine) = judged.as_ref().ok()?;
            let same = other_word.eq_ignore_ascii_case(word) && other_engine == engine;
            (same && other != name).then(|| shown(other))
        })
    };
    let twins: Vec<Option<String>> = judged.iter().map(twin_of).collect();
    judged
        .into_iter()
        .zip(twins)
        .map(|((name, judged), twin)| match twin {
            Some(other) => (name, Err(SnippetFileError::SameName { other })),
            None => (name, judged),
        })
        .collect()
}

/// Judges one `.sql` name without looking at the file.
fn judge(name: &str) -> Judged<'_> {
    let stem = name.rsplit_once('.').map_or(name, |(stem, _)| stem);
    let (word, engine) = match stem.split_once('.') {
        Some((word, engine)) => (word, Some(engine)),
        None => (stem, None),
    };
    let word_ok = (2..=32).contains(&word.len())
        && word.starts_with(|c: char| c.is_ascii_alphabetic())
        && word.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
    if !word_ok || engine == Some("") {
        return Err(SnippetFileError::BadName);
    }
    if is_device_name(word) {
        return Err(SnippetFileError::DeviceName);
    }
    Ok((word, engine.map(judge_engine).transpose()?))
}

/// The engine a file name's engine part names. Only an engine's own name will do, so that two
/// files never mean the same engine.
fn judge_engine(written: &str) -> Result<Engine, SnippetFileError> {
    let name = written.to_ascii_lowercase();
    let unknown = |suggestion| SnippetFileError::UnknownEngine {
        engine: shown(written),
        suggestion,
    };
    let engine = Engine::parse(&name).ok_or_else(|| unknown(None))?;
    if !gets_built_ins(engine) {
        return Err(SnippetFileError::NotSqlEngine { engine });
    }
    if engine.name() != name {
        return Err(unknown(Some(engine.name())));
    }
    Ok(engine)
}

/// Reads and parses one file; `None` when it is gone since the folder was listed.
fn read(path: &Path) -> Result<Option<SnippetBody>, SnippetFileError> {
    // `Look` follows links, and on Windows it opens anything, so the entry is judged first.
    let Some(meta) = if_there(path.symlink_metadata())? else {
        return Ok(None);
    };
    if !meta.is_file() {
        return Err(SnippetFileError::NotAFile);
    }
    if meta.len() > MAX_BYTES {
        return Err(SnippetFileError::TooBig);
    }
    // `Look` keeps the descriptor when the file is a database a session has open; closing it
    // would drop that session's locks.
    let Some(file) = if_there(Look::regular(path))? else {
        return Ok(None);
    };
    // It may have grown since it was judged.
    let bytes = read_capped(file)?;
    let source = String::from_utf8(bytes).map_err(|_| SnippetFileError::NotUtf8)?;
    // Line ends first: a CR counts as hidden, and CRLF files are fine.
    let source = unix_lines(source.strip_prefix('\u{feff}').unwrap_or(&source));
    let hidden = |&(_, ch): &(usize, char)| is_hidden_sql_char(ch);
    if let Some((offset, ch)) = source.char_indices().find(hidden) {
        let (line, column) = position(&source, offset);
        return Err(SnippetFileError::Hidden { ch, line, column });
    }
    SnippetBody::parse(&source)
        .map(Some)
        .map_err(SnippetFileError::Syntax)
}

/// All of `file`, refused when it is over [`MAX_BYTES`], of which at most one byte more is read.
fn read_capped(file: impl io::Read) -> Result<Vec<u8>, SnippetFileError> {
    let mut bytes = Vec::new();
    file.take(MAX_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(unreadable)?;
    if bytes.len() as u64 > MAX_BYTES {
        return Err(SnippetFileError::TooBig);
    }
    Ok(bytes)
}

/// What the system answered, or `None` when nothing is at the path.
fn if_there<T>(answer: io::Result<T>) -> Result<Option<T>, SnippetFileError> {
    match answer {
        Ok(found) => Ok(Some(found)),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) if too_many_files(&e) => Err(SnippetFileError::TooManyFiles),
        Err(e) => Err(unreadable(e)),
    }
}

fn unreadable(e: io::Error) -> SnippetFileError {
    SnippetFileError::Unreadable {
        message: e.to_string(),
    }
}

/// `name` safe to show on one line: hidden characters, tabs and line ends escaped, and at most
/// [`MAX_SHOWN`] characters, the last an ellipsis when it was cut.
fn shown(name: &str) -> String {
    // `display_sql` keeps the white space SQL is laid out with, which a name must not have.
    let line = display_sql(name)
        .replace('\t', r"\u{9}")
        .replace('\n', r"\u{a}")
        .replace('\r', r"\u{d}");
    if line.chars().count() <= MAX_SHOWN {
        return line;
    }
    let mut cut: String = line.chars().take(MAX_SHOWN - 1).collect();
    cut.push('\u{2026}');
    cut
}

/// Why one snippet file, or the whole folder, was not loaded. Its text is one line for a person.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct SnippetFileProblem {
    file: Option<String>,
    error: SnippetFileError,
}

impl SnippetFileProblem {
    /// The file's name, escaped and at most 80 characters; `None` for a problem of the folder.
    pub fn file(&self) -> Option<&str> {
        self.file.as_deref()
    }

    /// What is wrong.
    pub fn error(&self) -> &SnippetFileError {
        &self.error
    }
}

impl fmt::Display for SnippetFileProblem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match (&self.file, &self.error) {
            (Some(file), error) => write!(f, "snippets/{file} is not offered: {error}"),
            // The files read before the table was full stay.
            (None, error @ SnippetFileError::TooManyFiles) => {
                write!(f, "snippets/ was not fully loaded: {error}")
            }
            (None, error) => write!(f, "snippets/ was not loaded: {error}"),
        }
    }
}

/// What keeps a snippet file, or the whole folder, from loading. No text quotes a file's
/// contents.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum SnippetFileError {
    /// `snippets` is a link or not a folder.
    #[error("it is a link or not a folder")]
    NotAFolder,
    /// The folder is over a count, so none of its files load.
    #[error("it holds more than {} snippets or {} entries", MAX_FILES, MAX_ENTRIES)]
    TooMany,
    /// No more files can be read safely; those read before stay.
    #[error(
        "too many database files are in use to read every snippet; close some file connections, then reload"
    )]
    TooManyFiles,
    /// The name's word cannot be a trigger, or its engine part is empty.
    #[error("its name needs 2 to 32 letters, digits or _, starting with a letter")]
    BadName,
    /// Windows cannot hold a file of this name.
    #[error("Windows reserves its name")]
    DeviceName,
    /// The engine part is not an engine's own name.
    #[error(
        "`{engine}` is not an engine snippets can name{}",
        .suggestion.map(|name| format!("; write `{name}`")).unwrap_or_default()
    )]
    UnknownEngine {
        /// The engine part, shown like a file name.
        engine: String,
        /// The name to write, when the part is another spelling of an engine.
        suggestion: Option<&'static str>,
    },
    /// The engine takes no snippets.
    #[error("there are no snippets for {}", .engine.name())]
    NotSqlEngine {
        /// The engine named.
        engine: Engine,
    },
    /// Another file has the same name but for case; neither loads.
    #[error("its name differs from {other} only in case")]
    SameName {
        /// The other file, shown like a file name.
        other: String,
    },
    /// The entry is a link, a folder or a device.
    #[error("it is a link or not a regular file")]
    NotAFile,
    /// The file is over the size limit.
    #[error("it is larger than 16 KiB")]
    TooBig,
    /// The file is not UTF-8.
    #[error("it is not UTF-8 text")]
    NotUtf8,
    /// The text holds a character that does not show.
    #[error("line {line}, column {column}: hidden character U+{:04X}", u32::from(*.ch))]
    Hidden {
        /// The character.
        ch: char,
        /// Its line, from 1.
        line: usize,
        /// Its column in characters, from 1.
        column: usize,
    },
    /// The body does not parse.
    #[error(transparent)]
    Syntax(SnippetSyntaxError),
    /// The system could not read the file or the folder.
    #[error("{message}")]
    Unreadable {
        /// The system's reason.
        message: String,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    // The size is judged before the file is opened, so only the read sees one that grew since.
    #[test]
    fn a_file_that_grew_past_the_limit_is_refused() {
        assert_eq!(read_capped(&[b'x'; 16384][..]).unwrap().len(), 16384);
        let grown = read_capped(&[b'x'; 16385][..]);
        assert_eq!(grown, Err(SnippetFileError::TooBig));
    }
}
