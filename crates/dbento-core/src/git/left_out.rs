//! Which files of the user's a sync leaves on this machine, and why. Only what Dbento itself uses
//! counts, and a rule the user made for this machine alone is their own choice, never news.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt;
use std::io::{Seek as _, Write as _};
use std::path::Path;

use super::ahead::not_ahead;
use super::commit::{ALWAYS_LOCAL, failed, local};
use super::rules::is_rules;
use super::shape::{found, is_plain_file, missing_or_readable, on_disk, paths};
use super::way::few;
use super::{Found, GitOptions, SyncError, run};
use crate::team::{Binding, Role};
use crate::{QueryLanguage, display_key, is_hidden_char};

const TOML: &str = "dbento.toml";
const QUERIES: &str = "queries";
const SNIPPETS: &str = "snippets";

/// The languages whose files count as saved queries.
const LANGUAGES: [QueryLanguage; 6] = [
    QueryLanguage::Sql,
    QueryLanguage::MongoShell,
    QueryLanguage::SurrealQl,
    QueryLanguage::RedisCommands,
    QueryLanguage::PartiQl,
    QueryLanguage::S3Cmd,
];

/// Two names nobody has a rule for. They share no letter, so a rule that hides both hides any.
const ORDINARY: [&str; 2] = ["q7f3a9", "zx41kd"];

/// Files that a sync leaves on this machine for one reason. Its text says what to do about it.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct LeftOut {
    /// The reason.
    pub why: LeftOutWhy,
    /// The files relative to the workspace, `/`-separated and sorted; the folder for
    /// [`LeftOutWhy::Root`], [`LeftOutWhy::Repository`] and [`LeftOutWhy::Behind`].
    pub paths: Vec<String>,
    /// The other files here that a rule which hides ordinary names hides too, sorted: the team gets
    /// them once it is gone.
    pub others: Vec<String>,
    /// Where git reads the rules of this machine alone, as a user in the workspace names it.
    pub exclude: String,
    /// What to add there: the rule itself, or the line that hides the first of `paths` alone.
    line: String,
}

/// Why files stay on this machine.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum LeftOutWhy {
    /// A rule the team shares.
    Rule {
        /// The `.gitignore`, relative to the workspace and `/`-separated.
        file: String,
        /// Its line, counted from 1.
        line: u32,
        /// The rule itself.
        pattern: String,
        /// Whether it leaves files with an ordinary name alone, so that it looks like a choice.
        narrow: bool,
    },
    /// They are links.
    Link,
    /// The folders are git repositories of their own.
    Repository,
    /// `queries` or `snippets` itself is this and not a readable folder.
    Root(Found),
    /// They are databases, keys or the like, which only go once they are added by hand.
    Local,
    /// Repositories the team holds, with a commit here that does not build on the team's.
    Behind,
}

impl fmt::Display for LeftOut {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let named = few(&self.paths);
        let exclude = display_key(&self.exclude);
        let line = display_key(&self.line);
        let one = self.paths.len() == 1;
        let (them, their) = if one {
            ("it", "its")
        } else {
            ("them", "their")
        };
        // The way to be rid of the note for somebody who wants it as it is.
        let silence = || {
            if one {
                format!("add the line \"{line}\" to {exclude}")
            } else {
                format!("add a line for each to {exclude}, such as \"{line}\"")
            }
        };
        match &self.why {
            LeftOutWhy::Rule {
                file,
                line: line_no,
                pattern,
                narrow: true,
            } => {
                let (file, pattern) = (display_key(file), display_key(pattern));
                write!(f, "kept here by {file}: ")?;
                match &self.paths[..] {
                    [first, _, ..] => write!(
                        f,
                        "{} files, such as {}",
                        self.paths.len(),
                        display_key(first)
                    )?,
                    _ => f.write_str(&named)?,
                }
                write!(f, " (line {line_no}, \"{pattern}\")")
            }
            LeftOutWhy::Rule {
                file,
                line: line_no,
                pattern,
                narrow: false,
            } => {
                let (stay, like, each) = if one {
                    ("file stays", "it", "it")
                } else {
                    ("files stay", "these", "each")
                };
                let others = match &self.others[..] {
                    [] => String::new(),
                    [a, b] => format!("{} and {} from here, and ", display_key(a), display_key(b)),
                    all => format!("{} from here, and ", few(all)),
                };
                write!(
                    f,
                    "{} {stay} on this machine: {named}. Line {line_no} of {}, \"{}\", hides new files \
                     like {like}. To share {them}, run git add -f on {each}, then sync. To share all \
                     such files, remove the line; that can also send {others}files it hides for \
                     teammates. To keep such files to yourself, add \"{line}\" to {exclude}.",
                    self.paths.len(),
                    display_key(file),
                    display_key(pattern),
                )
            }
            LeftOutWhy::Link => {
                let (are, copies) = if one {
                    ("is a link, so it stays", "a copy of the file in its place")
                } else {
                    (
                        "are links, so they stay",
                        "copies of the files in their place",
                    )
                };
                write!(
                    f,
                    "{named} {are} on this machine. To share {them}, put {copies}. To keep {them} \
                     here without this note, {}.",
                    silence()
                )
            }
            LeftOutWhy::Repository => {
                let are = if one {
                    "is a git repository of its own"
                } else {
                    "are git repositories of their own"
                };
                write!(
                    f,
                    "{named} {are}, so {their} files stay on this machine. To share them, move them \
                     out of {them}. To keep them here without this note, {}.",
                    silence()
                )
            }
            LeftOutWhy::Root(Found::Unreadable) => write!(
                f,
                "{named} cannot be read, so nothing in it is synced. Allow access to it, then sync \
                 again."
            ),
            LeftOutWhy::Root(there) => {
                let is = match there {
                    Found::Link => "a link, so nothing in it is synced",
                    Found::File => "a file, so nothing is synced there",
                    Found::Folder | Found::Unreadable | Found::Other => {
                        "not a folder, so nothing is synced there"
                    }
                };
                write!(
                    f,
                    "{named} is {is}. To share its files, put a real folder there. To keep it as it \
                     is without this note, {}.",
                    silence()
                )
            }
            LeftOutWhy::Local => {
                let (go, share) = ("never go by themselves", "\"git add -f\" shares");
                write!(
                    f,
                    "kept here by Dbento: {named}, as databases and keys {go}. {share} {them}."
                )
            }
            LeftOutWhy::Behind => {
                let (commit, do_) = if one {
                    ("commit", "it does")
                } else {
                    ("commits", "they do")
                };
                write!(
                    f,
                    "kept here: the {commit} checked out in {named}, as {do_} not build on the one \
                     the team has"
                )
            }
        }
    }
}

/// The line of an exclude file that hides `path` alone. `?` stands for each byte that a rule or a
/// terminal would take for something else.
fn line_for(path: &[u8]) -> String {
    let mut line = String::new();
    if !path.contains(&b'/') {
        line.push('/');
    }
    line.push_str(&legible(path, |c| matches!(c, '\\' | '*' | '?' | '[')));
    if line.ends_with(' ') {
        line.pop();
        line.push('?');
    }
    line
}

/// `bytes` with a `?` for each byte of a hidden character, of what is no text and of what `odd` says.
fn legible(bytes: &[u8], odd: impl Fn(char) -> bool) -> String {
    let mut out = String::new();
    for chunk in bytes.utf8_chunks() {
        for c in chunk.valid().chars() {
            if is_hidden_char(c) || odd(c) {
                out.extend(std::iter::repeat_n('?', c.len_utf8()));
            } else {
                out.push(c);
            }
        }
        out.extend(chunk.invalid().iter().map(|_| '?'));
    }
    out
}

/// `rule` as it reads in the exclude file, whose rules count from the top folder.
fn own_rule(rule: &Rule) -> String {
    let pattern = legible(&rule.pattern, |_| false);
    let Some(at) = rule.file.iter().rposition(|&b| b == b'/') else {
        return pattern;
    };
    let folder = line_for(&rule.file[..at]);
    let folder = folder.trim_start_matches('/');
    let anchored = pattern.trim_end_matches('/').contains('/');
    let deep = if anchored { "" } else { "**/" };
    let pattern = pattern.strip_prefix('/').unwrap_or(&pattern);
    format!("/{folder}/{deep}{pattern}")
}

/// A rule by which git ignores a path.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct Rule {
    /// The file it is in, as git names it: from the workspace on, or an absolute path.
    file: Vec<u8>,
    line: u32,
    pattern: Vec<u8>,
}

impl Rule {
    /// Whether the team may have it: only a `.gitignore` inside the workspace is ever synced.
    fn may_be_shared(&self) -> bool {
        is_rules(&self.file) && !Path::new(&*String::from_utf8_lossy(&self.file)).is_absolute()
    }
}

/// What the files of `binding` that a sync leaves here are, by reason; with `all`, those that look
/// like a choice too. Nothing for a reader. It writes nothing, takes no lock, and asks git twice
/// while no rule of the team hides an ordinary name.
pub(crate) fn left_out(
    binding: &Binding,
    opts: &GitOptions,
    all: bool,
) -> Result<Vec<LeftOut>, SyncError> {
    match binding.role {
        Role::Read => return Ok(Vec::new()),
        Role::Write => {}
    }
    let dir = binding.dir.as_path();
    let (roots, odd): (Vec<&str>, Vec<&str>) = [TOML, QUERIES, SNIPPETS]
        .into_iter()
        .partition(|root| *root == TOML || missing_or_readable(&dir.join(root)));

    // Two ordinary names of each kind stand for all new files of that kind. Queries are kept in a
    // folder for each connection too.
    let mut probes: Vec<(&str, [Vec<u8>; 2])> = vec![(TOML, [TOML, TOML].map(Into::into))];
    if roots.contains(&QUERIES) {
        for ext in LANGUAGES.map(QueryLanguage::file_extension) {
            let flat = ORDINARY.map(|name| format!("{QUERIES}/{name}.{ext}").into());
            let deep = ORDINARY.map(|name| format!("{QUERIES}/{name}/{name}.{ext}").into());
            probes.extend([(ext, flat), (ext, deep)]);
        }
    }
    if roots.contains(&SNIPPETS) {
        let names = ORDINARY.map(|name| format!("{SNIPPETS}/{name}.sql").into());
        probes.push((SNIPPETS, names));
    }
    let asked = probes.iter().flat_map(|(_, pair)| pair).map(Vec::as_slice);
    let rules = hidden(dir, asked.chain(odd.iter().map(|r| r.as_bytes())), opts)?;
    // One that hides only one of the two names is about names.
    let broad: HashSet<(&str, &Rule)> = probes
        .iter()
        .filter_map(|(kind, [one, other])| {
            let rule = rules.get(one).filter(|rule| rule.may_be_shared())?;
            (rules.get(other) == Some(rule)).then_some((*kind, rule))
        })
        .collect();
    let is_loud = |rule: &Rule| broad.iter().any(|(_, loud)| *loud == rule);
    let odd: Vec<&str> = odd
        .into_iter()
        .filter(|root| rules.get(root.as_bytes()).is_none_or(Rule::may_be_shared))
        .collect();

    let mut by_rule: BTreeMap<(bool, Rule), Vec<Vec<u8>>> = BTreeMap::new();
    let mut others: HashMap<Rule, Vec<Vec<u8>>> = HashMap::new();
    if all || !broad.is_empty() {
        let list = ["ls-files", "-z", "-o", "-i", "--exclude-standard", "--"];
        let ignored = local(&[&list, &roots[..]].concat(), dir, opts)?;
        let mine: Vec<&[u8]> = paths(&ignored)
            .filter(|path| kind(path).is_some() || !(broad.is_empty() || is_no_other(path)))
            .filter(|path| is_plain_file(dir, path))
            .collect();
        let mut rules = hidden(dir, mine.iter().copied(), opts)?;
        for path in mine {
            let Some(rule) = rules.remove(path).filter(Rule::may_be_shared) else {
                continue;
            };
            let kind = kind(path);
            let is_news = kind.is_some_and(|kind| broad.contains(&(kind, &rule)));
            if !is_news && is_loud(&rule) {
                others.entry(rule.clone()).or_default().push(path.into());
            }
            if is_news || (all && kind.is_some()) {
                by_rule
                    .entry((!is_news, rule))
                    .or_default()
                    .push(path.into());
            }
        }
    }

    // What git holds comes with its mode, as a link or a repository staged by hand is no new file
    // to git, and yet no save takes it.
    let list = ["ls-files", "-z", "-s", "-o", "--exclude-standard", "--"];
    let listed = local(&[&list, &roots[..]].concat(), dir, opts)?;
    let (mut visible, mut staged) = (Vec::new(), Vec::new());
    for entry in paths(&listed) {
        // `<mode> <id> <stage>`, a tab and the path; a new file is its path alone.
        match entry.iter().position(|&b| b == b'\t') {
            Some(at) if entry.starts_with(b"120000 ") || entry.starts_with(b"160000 ") => {
                staged.push(&entry[at + 1..]);
            }
            _ if entry.first().is_some_and(u8::is_ascii_digit) => {}
            _ => visible.push(entry),
        }
    }

    let files = by_rule.keys().map(|(_, rule)| rule.file.as_slice());
    let asked = files.chain(odd.iter().map(|r| r.as_bytes()));
    let shared = in_head(dir, asked.chain(staged.iter().copied()), opts)?;
    staged.retain(|path| !shared.contains(*path));

    let mut left: Vec<Kept> = Vec::new();
    for root in odd {
        // Where the team has something there, the sync itself stops or takes it as it is.
        let at = dir.join(root);
        let is_theirs = |path: &Vec<u8>| path.split(|&b| b == b'/').next() == Some(root.as_bytes());
        if !shared.iter().any(is_theirs)
            && let Ok(meta) = at.symlink_metadata()
        {
            let there = match found(meta) {
                Found::Folder => Found::Unreadable,
                other @ (Found::Link | Found::File | Found::Unreadable | Found::Other) => other,
            };
            left.push(Kept::new(LeftOutWhy::Root(there), vec![root.into()]));
        }
    }
    for ((narrow, rule), files) in by_rule {
        if shared.contains(&rule.file) {
            let why = LeftOutWhy::Rule {
                file: text(&rule.file),
                line: rule.line,
                pattern: text(&rule.pattern),
                narrow,
            };
            left.push(Kept {
                others: others.remove(&rule).filter(|_| !narrow).unwrap_or_default(),
                line: Some(own_rule(&rule)),
                ..Kept::new(why, files)
            });
        }
    }
    let is = |path: &[u8], what: fn(&std::fs::Metadata) -> bool| {
        let meta = on_disk(dir, path).symlink_metadata();
        meta.is_ok_and(|meta| what(&meta))
    };
    let new = visible.iter().chain(&staged).copied();
    let links = new.filter(|path| kind(path).is_some() && is(path, std::fs::Metadata::is_symlink));
    left.push(Kept::new(
        LeftOutWhy::Link,
        links.map(<[u8]>::to_vec).collect(),
    ));
    // Git lists a repository as a folder and looks no further. Dbento reads no snippet in one,
    // unless it is the folder of snippets itself.
    let nested = visible.iter().filter_map(|path| path.strip_suffix(b"/"));
    let held = staged.iter().copied();
    let nested = nested
        .chain(held.filter(|path| is(path, std::fs::Metadata::is_dir)))
        .filter(|path| path.starts_with(b"queries") || *path == SNIPPETS.as_bytes());
    left.push(Kept::new(
        LeftOutWhy::Repository,
        nested.map(<[u8]>::to_vec).collect(),
    ));
    if all {
        let kept = always_local(dir, &roots, &visible, opts)?;
        left.push(Kept::new(LeftOutWhy::Local, kept));
        let behind = not_ahead(dir, &roots, opts)?;
        left.push(Kept::new(LeftOutWhy::Behind, behind));
    }

    left.retain(|found| !found.paths.is_empty());
    if left.is_empty() {
        return Ok(Vec::new());
    }
    let exclude = exclude_file(dir, opts)?;
    let silent = silent(dir, &exclude, opts)?;
    for found in &mut left {
        found.paths.retain(|path| !silent.contains(path));
        found.others.retain(|path| !silent.contains(path));
    }
    left.retain(|found| !found.paths.is_empty());
    let exclude = text(&exclude);
    Ok(left.into_iter().map(|found| found.told(&exclude)).collect())
}

/// [`LeftOut`] with the names as git has them.
struct Kept {
    why: LeftOutWhy,
    paths: Vec<Vec<u8>>,
    others: Vec<Vec<u8>>,
    /// What hides all of `paths`, if one line does.
    line: Option<String>,
}

impl Kept {
    fn new(why: LeftOutWhy, paths: Vec<Vec<u8>>) -> Kept {
        Kept {
            why,
            paths,
            others: Vec::new(),
            line: None,
        }
    }

    fn told(mut self, exclude: &str) -> LeftOut {
        self.paths.sort();
        self.others.sort();
        let first = self.paths.first().map(|path| line_for(path));
        LeftOut {
            why: self.why,
            paths: self.paths.iter().map(|path| text(path)).collect(),
            others: self.others.iter().map(|path| text(path)).collect(),
            exclude: exclude.to_owned(),
            line: self.line.or(first).unwrap_or_default(),
        }
    }
}

/// What the file `exclude` hides by itself, whatever the team's rules let through again: the user
/// put it there to hear no more of it.
fn silent(dir: &Path, exclude: &[u8], opts: &GitOptions) -> Result<HashSet<Vec<u8>>, SyncError> {
    // Git refuses a file that is not there, and a clone need not have one.
    if std::fs::File::open(on_disk(dir, exclude)).is_err() {
        return Ok(HashSet::new());
    }
    let mut from = std::ffi::OsString::from("--exclude-from=");
    from.push(on_disk(Path::new(""), exclude));
    // With `-c` for what was staged by hand.
    let mut list: Vec<std::ffi::OsString> = ["ls-files", "-z", "-c", "-o", "-i"]
        .map(Into::into)
        .to_vec();
    list.push(from);
    list.extend(["--", TOML, QUERIES, SNIPPETS].map(Into::into));
    let hidden = local(&list, dir, opts)?;
    let hidden = paths(&hidden).map(|path| path.strip_suffix(b"/").unwrap_or(path));
    Ok(hidden.map(<[u8]>::to_vec).collect())
}

/// What `path` is to Dbento: the workspace file, a snippet, or a query by its extension. `None` for a
/// file it does not use.
fn kind(path: &[u8]) -> Option<&'static str> {
    if path == TOML.as_bytes() {
        return Some(TOML);
    }
    let name = path.rsplit(|&b| b == b'/').next()?;
    let dot = name.iter().rposition(|&b| b == b'.').filter(|&at| at > 0)?;
    let ext = &name[dot + 1..];
    let is = |other: &&str| ext.eq_ignore_ascii_case(other.as_bytes());
    if path.strip_prefix(b"queries/").is_some() {
        let all = LANGUAGES.map(QueryLanguage::file_extension);
        return all.into_iter().find(is).filter(|_| !is_temporary(name));
    }
    let flat = path.strip_prefix(b"snippets/")? == name;
    (flat && !name.starts_with(b".") && is(&"sql")).then_some(SNIPPETS)
}

/// Whether Dbento writes such a file beside one it replaces.
fn is_temporary(name: &[u8]) -> bool {
    name.starts_with(b".dbento-export-")
}

/// Whether nobody needs to hear that a new file at `path` may go to the team: a save leaves it out,
/// or an editor or Dbento writes it beside an open file and takes it away again.
pub(super) fn is_no_other(path: &[u8]) -> bool {
    let name = path.rsplit(|&b| b == b'/').next().unwrap_or(path);
    let ends = |all: &[&str]| all.iter().any(|end| name.ends_with(end.as_bytes()));
    let is_swap = name.starts_with(b".") && ends(&[".swp", ".swo", ".swx"]);
    let is_ours = name.starts_with(b".dbento-") || name.starts_with(b".dbento.") && ends(&[".tmp"]);
    stays_anyway(path) || is_swap || is_ours || ends(&["~"])
}

/// Whether a save leaves out a new file at `path` whatever the rules say, as [`ALWAYS_LOCAL`] has it.
pub(super) fn stays_anyway(path: &[u8]) -> bool {
    let matches = |name: &[u8]| {
        ALWAYS_LOCAL.iter().any(|pattern| {
            pattern.strip_prefix('*').map_or_else(
                || name.starts_with(pattern.trim_end_matches('*').as_bytes()),
                |end| name.ends_with(end.as_bytes()),
            )
        })
    };
    path.split(|&b| b == b'/').any(matches)
}

/// The files of `visible`, which git would take, that a save leaves out all the same.
fn always_local(
    dir: &Path,
    roots: &[&str],
    visible: &[&[u8]],
    opts: &GitOptions,
) -> Result<Vec<Vec<u8>>, SyncError> {
    let mut list = vec!["ls-files", "-z", "-o", "-i"];
    list.extend(ALWAYS_LOCAL.iter().flat_map(|pattern| ["-x", *pattern]));
    list.push("--");
    list.extend(roots);
    let kept = local(&list, dir, opts)?;
    let visible: HashSet<&[u8]> = visible.iter().copied().collect();
    let kept = paths(&kept).filter(|path| {
        let mut names = path.split(|&b| b == b'/');
        visible.contains(path) && !names.any(is_temporary) && is_plain_file(dir, path)
    });
    Ok(kept.map(<[u8]>::to_vec).collect())
}

/// Those of `asked` that git ignores, each with the rule that decides. The index has no say, and a
/// path need not be there.
fn hidden<'a>(
    dir: &Path,
    asked: impl Iterator<Item = &'a [u8]>,
    opts: &GitOptions,
) -> Result<HashMap<Vec<u8>, Rule>, SyncError> {
    let mut input = tempfile::tempfile()?;
    let mut any = false;
    for path in asked {
        any = true;
        input.write_all(path)?;
        input.write_all(b"\0")?;
    }
    if !any {
        return Ok(HashMap::new());
    }
    input.rewind()?;
    // It refuses to run with literal pathspecs, and takes these for names anyway.
    let check = [
        "--no-literal-pathspecs",
        "check-ignore",
        "-v",
        "-z",
        "--no-index",
        "--stdin",
    ];
    let out = run::git_reading(&check, dir, input, opts)?;
    // 1 tells that no rule is about any of them.
    if !matches!(out.status.code(), Some(0 | 1)) {
        return Err(failed(&check, out.stderr));
    }
    // Four fields each: the file with the rule, its line, the rule, the path. A rule that lets a
    // path through is told as well.
    let fields: Vec<&[u8]> = out.stdout.split(|&b| b == 0).collect();
    let told = fields.as_chunks().0.iter().filter_map(|told| {
        let [file, line, pattern, path] = told;
        let rule = Rule {
            file: file.to_vec(),
            line: std::str::from_utf8(line).ok()?.parse().ok()?,
            pattern: pattern.to_vec(),
        };
        (!pattern.starts_with(b"!")).then(|| (path.to_vec(), rule))
    });
    Ok(told.collect())
}

/// What the branch holds at or below `asked`.
fn in_head<'a>(
    dir: &Path,
    asked: impl Iterator<Item = &'a [u8]>,
    opts: &GitOptions,
) -> Result<HashSet<Vec<u8>>, SyncError> {
    let asked: BTreeSet<&[u8]> = asked.collect();
    if asked.is_empty() {
        return Ok(HashSet::new());
    }
    // One list of the whole tree, as the names may be too many for a command line.
    let list = ["ls-tree", "-r", "-z", "--name-only", "HEAD"];
    let all = local(&list, dir, opts)?;
    let below = |path: &[u8]| {
        asked.contains(path)
            || path
                .split(|&b| b == b'/')
                .next()
                .is_some_and(|r| asked.contains(r))
    };
    Ok(paths(&all)
        .filter(|p| below(p))
        .map(<[u8]>::to_vec)
        .collect())
}

/// The file with the rules of this machine alone: in a linked work tree it is elsewhere.
fn exclude_file(dir: &Path, opts: &GitOptions) -> Result<Vec<u8>, SyncError> {
    if dir.join(".git").is_dir() {
        return Ok(b".git/info/exclude".to_vec());
    }
    let ask = ["rev-parse", "--git-path", "info/exclude"];
    Ok(local(&ask, dir, opts)?.trim_ascii_end().to_vec())
}

fn text(path: &[u8]) -> String {
    String::from_utf8_lossy(path).into_owned()
}
