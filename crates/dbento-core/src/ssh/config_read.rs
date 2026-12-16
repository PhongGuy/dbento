//! Reads `~/.ssh/config` for the built-in parser, which fails a whole file on any bad value.
//!
//! Any Match line, in the file or one it includes, refuses before parsing. Lines whose option
//! dbento never reads are blanked so a bad value there cannot fail the parse; a failure that
//! remains is traced to the file and line at fault. Included files are parsed as written.

use super::resolve::SshResolveError;
use ssh2_config::{ParseRule, SshConfig, SshParserError};
use std::collections::HashSet;
use std::fs::File;
use std::io::{BufRead, BufReader, ErrorKind};
use std::path::{Path, PathBuf};

/// The options the resolver reads (with the crate's aliases for them), plus the two that shape
/// blocks; every other line is blanked.
const KEPT: [&str; 13] = [
    "host",
    "include",
    "hostname",
    "user",
    "port",
    "identityfile",
    "identityfile2",
    "identityagent",
    "identitiesonly",
    "certificatefile",
    "proxycommand",
    "proxyjump",
    "connecttimeout",
];

/// `file` parsed for `alias` with `home` as `~`, or an empty config when it does not exist.
pub(super) fn read(file: &Path, home: &Path, alias: &str) -> Result<SshConfig, SshResolveError> {
    let refused = || SshResolveError::Unsupported {
        alias: alias.to_owned(),
        construct: "Match",
        file: file.to_owned(),
        by_ssh: false,
    };
    let Some(lines) = read_lines(file)? else {
        return Ok(SshConfig::default());
    };
    let mut seen = HashSet::from([canonical(file)]);
    if has_match(&lines, home, &mut seen) {
        return Err(refused());
    }
    let filtered: Vec<String> = lines
        .iter()
        .map(|line| match keyword(line) {
            Some(word) if !KEPT.contains(&word.to_ascii_lowercase().as_str()) => String::new(),
            _ => line.clone(),
        })
        .collect();
    let e = match parse(&filtered, home) {
        Ok(config) => return Ok(config),
        Err(e) => e,
    };
    // A Match line in an included file reaches the crate; its own errors still mean Match.
    if is_match_error(&e) {
        return Err(refused());
    }
    let message = format!("the built-in SSH config parser could not read it: {e}");
    let mut seen = HashSet::from([canonical(file)]);
    Err(locate(file, &filtered, home, &mut seen, &message)
        .unwrap_or_else(|| config_error(file, None, None, message)))
}

/// The file's lines, `None` when it does not exist; an unreadable line names its number.
fn read_lines(file: &Path) -> Result<Option<Vec<String>>, SshResolveError> {
    let opened = match File::open(file) {
        Ok(opened) => opened,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(config_error(file, None, None, e.to_string())),
    };
    let mut lines = Vec::new();
    for line in BufReader::new(opened).lines() {
        match line {
            Ok(line) => lines.push(line),
            Err(e) => {
                return Err(config_error(
                    file,
                    Some(lines.len() + 1),
                    None,
                    e.to_string(),
                ));
            }
        }
    }
    Ok(Some(lines))
}

fn config_error(
    path: &Path,
    line: Option<usize>,
    keyword: Option<String>,
    message: String,
) -> SshResolveError {
    SshResolveError::Config {
        path: path.to_owned(),
        line,
        keyword,
        message,
    }
}

fn parse(lines: &[String], home: &Path) -> Result<SshConfig, SshParserError> {
    SshConfig::default().home_dir(home).parse(
        &mut lines.join("\n").as_bytes(),
        ParseRule::ALLOW_UNKNOWN_FIELDS,
    )
}

fn is_match_error(e: &SshParserError) -> bool {
    matches!(
        e,
        SshParserError::MissingMatchArgument(_)
            | SshParserError::MatchAllNotAlone
            | SshParserError::UnsupportedMatchCriterion(_)
            | SshParserError::InvalidLocalNetwork(_)
    )
}

/// A line's option name when it is surely a plain word followed by a space or `=`; `None` when
/// unsure, so the line is kept.
fn keyword(line: &str) -> Option<&str> {
    let rest = line.trim_start_matches([' ', '\t', '\r', '\x0c']);
    let end = rest
        .find(|c: char| !c.is_ascii_alphanumeric())
        .unwrap_or(rest.len());
    let after = rest[end..].chars().next();
    (end > 0 && after.is_none_or(|c| c.is_whitespace() || c == '=')).then_some(&rest[..end])
}

/// Whether the line could be a Match to the crate, which also reads a quoted or `=`-led
/// keyword; it errs towards yes.
fn is_match_line(line: &str) -> bool {
    let rest = line.trim_start_matches([' ', '\t', '\r', '\n', '\x0c', '=']);
    let mut word = String::new();
    let mut quoted = false;
    for c in rest.chars() {
        match c {
            '"' => quoted = !quoted,
            c if !quoted && (c.is_whitespace() || c == '=') => break,
            c => word.push(c),
        }
    }
    word.eq_ignore_ascii_case("match")
}

/// Whether these lines, or any file their Includes reach, hold a Match line. A file that
/// cannot be read is left for the parser to report.
fn has_match(lines: &[String], home: &Path, seen: &mut HashSet<PathBuf>) -> bool {
    lines.iter().any(|line| is_match_line(line))
        || lines.iter().any(|line| {
            included(line, home).into_iter().any(|path| {
                seen.insert(canonical(&path))
                    && matches!(read_lines(&path), Ok(Some(sub)) if has_match(&sub, home, seen))
            })
        })
}

/// The first line of `lines` (read from `file`) the parser fails on, followed into the file an
/// Include names when the fault is there. The parser stops at its first error, so prefix
/// failure is monotone and a binary search finds the line.
fn locate(
    file: &Path,
    lines: &[String],
    home: &Path,
    seen: &mut HashSet<PathBuf>,
    message: &str,
) -> Option<SshResolveError> {
    let (mut good, mut bad) = (0, lines.len());
    if parse(lines, home).is_ok() {
        return None;
    }
    while bad - good > 1 {
        let mid = good + (bad - good) / 2;
        if parse(&lines[..mid], home).is_ok() {
            good = mid;
        } else {
            bad = mid;
        }
    }
    let line = &lines[bad - 1];
    for path in included(line, home) {
        if !seen.insert(canonical(&path)) {
            continue;
        }
        let found = match read_lines(&path) {
            Ok(Some(sub)) => locate(&path, &sub, home, seen, message),
            Ok(None) => None,
            Err(e) => Some(e),
        };
        if found.is_some() {
            return found;
        }
    }
    Some(config_error(
        file,
        Some(bad),
        keyword(line).map(str::to_owned),
        message.to_owned(),
    ))
}

/// The files an Include line names, found as the crate finds them: `~` is the home, a relative
/// path is under `~/.ssh`, and globs expand. Empty for any other line.
fn included(line: &str, home: &Path) -> Vec<PathBuf> {
    let Some(word) = keyword(line).filter(|w| w.eq_ignore_ascii_case("include")) else {
        return Vec::new();
    };
    let rest = line.trim_start_matches([' ', '\t', '\r', '\x0c'])[word.len()..]
        .trim_start()
        .trim_start_matches('=');
    let escaped = PathBuf::from(glob::Pattern::escape(&home.display().to_string()));
    arguments(rest)
        .iter()
        .map(String::as_str)
        .map(|arg| {
            if arg.starts_with(std::path::MAIN_SEPARATOR) {
                PathBuf::from(arg)
            } else if arg == "~" {
                escaped.clone()
            } else if let Some(rest) = arg.strip_prefix("~/") {
                escaped.join(rest)
            } else if arg.starts_with('~') {
                PathBuf::from(arg)
            } else {
                escaped.join(".ssh").join(arg)
            }
        })
        .filter_map(|pattern| glob::glob(&pattern.to_string_lossy()).ok())
        .flat_map(|paths| paths.filter_map(Result::ok))
        .collect()
}

/// An option's arguments split as the crate splits them: whitespace inside double quotes stays,
/// `#` outside them ends the line, and a fully quoted argument loses its quotes and escapes.
fn arguments(rest: &str) -> Vec<String> {
    let mut raw: Vec<String> = Vec::new();
    let mut current: Option<String> = None;
    let mut quoted = false;
    let mut chars = rest.chars();
    while let Some(c) = chars.next() {
        if quoted {
            let token = current.get_or_insert_with(String::new);
            token.push(c);
            match c {
                '\\' => token.extend(chars.next()),
                '"' => quoted = false,
                _ => {}
            }
        } else if c == '#' {
            break;
        } else if c.is_whitespace() {
            raw.extend(current.take());
        } else {
            quoted = c == '"';
            current.get_or_insert_with(String::new).push(c);
        }
    }
    raw.extend(current);
    raw.into_iter()
        .map(|arg| {
            let unquoted = arg
                .strip_prefix('"')
                .and_then(|a| a.strip_suffix('"'))
                .map(unescape);
            unquoted.unwrap_or(arg)
        })
        .collect()
}

/// The crate's unescaping inside quotes: `\"`, `\\` and `\'` lose their backslash.
fn unescape(inner: &str) -> String {
    let mut out = String::with_capacity(inner.len());
    let mut chars = inner.chars().peekable();
    while let Some(c) = chars.next() {
        match (c, chars.peek()) {
            ('\\', Some(&next @ ('"' | '\\' | '\''))) => {
                out.push(next);
                chars.next();
            }
            _ => out.push(c),
        }
    }
    out
}

fn canonical(path: &Path) -> PathBuf {
    path.canonicalize().unwrap_or_else(|_| path.to_owned())
}
