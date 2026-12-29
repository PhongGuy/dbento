//! Which files of the user's a sync leaves on this machine, and why. Only what Dbento itself uses
//! counts, and a rule the user made for this machine alone is their own choice, never news.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt;
use std::io::{Seek as _, Write as _};
use std::path::Path;

use super::ahead::not_ahead;
use super::commit::{ALWAYS_LOCAL, failed, known, local};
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
    /// Where git reads the rules of this machine alone, as a user in the workspace names it.
    pub exclude: String,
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
        let one = self.paths.len() == 1;
        let (them, their) = if one {
            ("it", "its")
        } else {
            ("them", "their")
        };
        // The way to be rid of the note for somebody who wants it as it is.
        let silence = || match &self.paths[..] {
            [only] => format!("add the line \"{}\" to {exclude}", line_for(only)),
            all => format!(
                "add a line for each to {exclude}, such as \"{}\"",
                line_for(all.first().map_or("", String::as_str))
            ),
        };
        match &self.why {
            LeftOutWhy::Rule {
                file,
                line,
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
                write!(f, " (line {line}, \"{pattern}\")")
            }
            LeftOutWhy::Rule {
                file,
                line,
                pattern,
                narrow: false,
            } => {
                let (stay, like) = if one {
                    ("file stays", "this")
                } else {
                    ("files stay", "these")
                };
                let own = match own_rule(file, pattern) {
                    None => format!("move the line to {exclude}"),
                    Some(own) => {
                        format!(
                            "remove the line and add \"{}\" to {exclude}",
                            display_key(&own)
                        )
                    }
                };
                write!(
                    f,
                    "{} {stay} on this machine: {named}. Line {line} of {}, \"{}\", keeps new files \
                     like {like} from the team. To share {them}, remove that line and sync again. To \
                     keep {them} to yourself, {own}.",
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
fn line_for(path: &str) -> String {
    let mut line = String::new();
    if !path.contains('/') {
        line.push('/');
    }
    let last = path.len().saturating_sub(1);
    for (at, c) in path.char_indices() {
        match c {
            // What the name had there is not known.
            '\u{fffd}' => line.push('*'),
            '\\' | '*' | '?' | '[' => line.push('?'),
            ' ' if at == last => line.push('?'),
            c if is_hidden_char(c) => line.extend(std::iter::repeat_n('?', c.len_utf8())),
            c => line.push(c),
        }
    }
    line
}

/// `pattern` of the `.gitignore` at `file` as a rule that counts from the top folder; `None` when it
/// does already.
fn own_rule(file: &str, pattern: &str) -> Option<String> {
    let (folder, _) = file.rsplit_once('/')?;
    let folder = line_for(folder);
    let folder = folder.trim_start_matches('/');
    let anchored = pattern.trim_end_matches('/').contains('/');
    let deep = if anchored { "" } else { "**/" };
    let pattern = pattern.strip_prefix('/').unwrap_or(pattern);
    Some(format!("/{folder}/{deep}{pattern}"))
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

    // An ordinary name of each kind stands for all new files of that kind.
    let mut probes: Vec<(&str, Vec<u8>)> = vec![(TOML, TOML.into())];
    for name in ORDINARY {
        if roots.contains(&QUERIES) {
            let kinds = LANGUAGES.map(QueryLanguage::file_extension);
            probes.extend(kinds.map(|ext| (ext, format!("{QUERIES}/{name}.{ext}").into())));
        }
        if roots.contains(&SNIPPETS) {
            probes.push((SNIPPETS, format!("{SNIPPETS}/{name}.sql").into()));
        }
    }
    let asked = probes.iter().map(|(_, path)| path.as_slice());
    let rules = hidden(dir, asked.chain(odd.iter().map(|r| r.as_bytes())), opts)?;
    let mut broad: HashMap<&str, HashSet<Option<&Rule>>> = HashMap::new();
    for (kind, path) in &probes {
        let rule = rules.get(path).filter(|rule| rule.may_be_shared());
        broad.entry(*kind).or_default().insert(rule);
    }
    // One that hides only one of the two names is about names.
    let broad: HashSet<(&str, &Rule)> = broad
        .into_iter()
        .filter(|(_, rules)| rules.len() == 1)
        .filter_map(|(kind, rules)| Some((kind, rules.into_iter().next()??)))
        .collect();
    let odd: Vec<&str> = odd
        .into_iter()
        .filter(|root| rules.get(root.as_bytes()).is_none_or(Rule::may_be_shared))
        .collect();

    let mut by_rule: BTreeMap<(bool, Rule), Vec<Vec<u8>>> = BTreeMap::new();
    if all || !broad.is_empty() {
        let list = ["ls-files", "-z", "-o", "-i", "--exclude-standard", "--"];
        let ignored = local(&[&list, &roots[..]].concat(), dir, opts)?;
        let mine: Vec<(&str, &[u8])> = paths(&ignored)
            .filter_map(|path| Some((kind(path)?, path)))
            .filter(|(_, path)| is_plain_file(dir, path))
            .collect();
        let mut rules = hidden(dir, mine.iter().map(|(_, path)| *path), opts)?;
        for (kind, path) in mine {
            let Some(rule) = rules.remove(path).filter(Rule::may_be_shared) else {
                continue;
            };
            let narrow = !broad.contains(&(kind, &rule));
            if all || !narrow {
                by_rule.entry((narrow, rule)).or_default().push(path.into());
            }
        }
    }
    let files = by_rule.keys().map(|(_, rule)| rule.file.as_slice());
    let shared = in_head(dir, files.chain(odd.iter().map(|r| r.as_bytes())), opts)?;

    let mut left: Vec<(LeftOutWhy, Vec<Vec<u8>>)> = Vec::new();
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
            left.push((LeftOutWhy::Root(there), vec![root.into()]));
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
            left.push((why, files));
        }
    }
    let list = ["ls-files", "-z", "-o", "--exclude-standard", "--"];
    let visible = local(&[&list, &roots[..]].concat(), dir, opts)?;
    let is_link = |path: &[u8]| {
        let meta = on_disk(dir, path).symlink_metadata();
        kind(path).is_some() && meta.is_ok_and(|meta| meta.is_symlink())
    };
    let links = paths(&visible).filter(|path| is_link(path));
    left.push((LeftOutWhy::Link, links.map(<[u8]>::to_vec).collect()));
    // Git lists a repository as a folder and looks no further. Dbento reads no snippet in one,
    // unless it is the folder of snippets itself.
    let nested = paths(&visible)
        .filter_map(|path| path.strip_suffix(b"/"))
        .filter(|path| path.starts_with(QUERIES.as_bytes()) || *path == SNIPPETS.as_bytes());
    let nested = nested.map(<[u8]>::to_vec).collect();
    left.push((LeftOutWhy::Repository, nested));
    if all {
        left.push((
            LeftOutWhy::Local,
            always_local(dir, &roots, &visible, opts)?,
        ));
        let (_, repositories) = known(dir, &roots, opts)?;
        left.push((LeftOutWhy::Behind, not_ahead(dir, repositories, opts)?));
    }

    left.retain(|(_, files)| !files.is_empty());
    if left.is_empty() {
        return Ok(Vec::new());
    }
    let exclude = exclude_file(dir, opts)?;
    let left = left.into_iter().map(|(why, files)| {
        let mut paths: Vec<String> = files.iter().map(|path| text(path)).collect();
        paths.sort();
        LeftOut {
            why,
            paths,
            exclude: exclude.clone(),
        }
    });
    Ok(left.collect())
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

/// The files of `visible`, which git would take, that a save leaves out all the same.
fn always_local(
    dir: &Path,
    roots: &[&str],
    visible: &[u8],
    opts: &GitOptions,
) -> Result<Vec<Vec<u8>>, SyncError> {
    let mut list = vec!["ls-files", "-z", "-o", "-i"];
    list.extend(ALWAYS_LOCAL.iter().flat_map(|pattern| ["-x", *pattern]));
    list.push("--");
    list.extend(roots);
    let kept = local(&list, dir, opts)?;
    let visible: HashSet<&[u8]> = paths(visible).collect();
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
fn exclude_file(dir: &Path, opts: &GitOptions) -> Result<String, SyncError> {
    if dir.join(".git").is_dir() {
        return Ok(".git/info/exclude".to_owned());
    }
    let ask = ["rev-parse", "--git-path", "info/exclude"];
    Ok(text(local(&ask, dir, opts)?.trim_ascii_end()))
}

fn text(path: &[u8]) -> String {
    String::from_utf8_lossy(path).into_owned()
}
