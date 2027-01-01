//! Which files of the user's a sync leaves on this machine, and why. Only what Dbento itself uses
//! counts, and a rule the user made for this machine alone is their own choice, never news.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::OsString;
use std::fmt;
use std::fs;
use std::io::{Seek as _, Write as _};
use std::path::{Path, PathBuf};

use super::ahead::not_ahead;
use super::commit::{ALWAYS_LOCAL, failed, local, sendable};
use super::private::read;
use super::rules::{GITIGNORE, has_rules, in_commit, is_rules, plant, text as blob};
use super::scratch::private_folder;
use super::shape::{folders_of, found, is_plain_file, missing_or_readable, on_disk, paths, under};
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
    /// The files relative to the workspace, `/`-separated and sorted; the folders for the reasons
    /// that are about folders.
    pub paths: Vec<String>,
    /// Where git reads the rules of this machine alone, as a user in the workspace names it.
    exclude: String,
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
    /// `queries` or `snippets` itself is a git repository.
    RootRepository {
        /// Those that are staged as one, which keeps their files out until they are unstaged.
        staged: Vec<String>,
    },
    /// `queries` or `snippets` itself is this and not a folder.
    Root(Found),
    /// The folders cannot be read.
    Unreadable,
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
                write!(
                    f,
                    "{} {stay} on this machine: {named}. Line {line_no} of {}, \"{}\", hides new files \
                     like {like}. To share {them}, run git add -f on {each}, then sync. To share all \
                     such files, remove the line. Dbento then asks about the ones here, but it can \
                     also send files it hides for teammates with an older Dbento. To keep such files \
                     to yourself, add \"{line}\" to {exclude}.",
                    self.paths.len(),
                    display_key(file),
                    display_key(pattern),
                )
            }
            LeftOutWhy::Link => {
                let (are, copies) = if one {
                    (
                        "is a link, so it stays",
                        "a copy of what it points to in its place",
                    )
                } else {
                    (
                        "are links, so they stay",
                        "copies of what they point to in their place",
                    )
                };
                write!(
                    f,
                    "{named} {are} on this machine. To share {them}, put {copies}. To keep {them} \
                     here without this note, {}.",
                    silence()
                )
            }
            LeftOutWhy::Repository | LeftOutWhy::RootRepository { .. } => {
                let are = if one {
                    "is a git repository of its own"
                } else {
                    "are git repositories of their own"
                };
                let how = if let LeftOutWhy::RootRepository { staged } = &self.why {
                    let folders = if one {
                        "its .git folder"
                    } else {
                        "their .git folders"
                    };
                    let reset = if staged.is_empty() {
                        String::new()
                    } else {
                        format!(" and run git reset -- {}", staged.join(" "))
                    };
                    format!("move {folders} out of the workspace{reset}")
                } else {
                    format!("move the files to share out of {them}")
                };
                write!(
                    f,
                    "{named} {are}, so {their} files stay on this machine. To share them, {how}. To \
                     keep them here without this note, {}.",
                    silence()
                )
            }
            LeftOutWhy::Unreadable => write!(
                f,
                "{named} cannot be read, so nothing in {them} is synced. Allow access to {them}, \
                 then sync again."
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
            LeftOutWhy::Local => write!(
                f,
                "kept here by Dbento: {named}, as databases and keys never go by themselves. \"git \
                 add -f\" shares {them}."
            ),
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
pub(super) struct Rule {
    /// The file it is in, as git names it: from the workspace on, or an absolute path.
    file: Vec<u8>,
    line: u32,
    pattern: Vec<u8>,
}

impl Rule {
    /// Whether this is one of Dbento's own patterns.
    fn is_ours(&self) -> bool {
        let is = |pattern: &&str| pattern.as_bytes() == self.pattern;
        ALWAYS_LOCAL.iter().any(is)
    }

    /// Whether it is that wherever in the workspace: a join writes them, so nobody chose it.
    fn is_ours_and_shared(&self) -> bool {
        self.is_ours() && self.may_be_shared()
    }

    /// Whether a join wrote it: one of Dbento's own patterns in the `.gitignore` of the workspace, or
    /// for a reader in the file `exclude`.
    fn is_of_a_join(&self, exclude: &[u8]) -> bool {
        self.is_ours() && (self.file == GITIGNORE.as_bytes() || self.file == exclude)
    }

    /// Whether this is the rule `old`, on whatever line, once the folder `from` with all that is in it
    /// is at `to`.
    pub(super) fn is_after_move(&self, old: &Rule, from: &[u8], to: &[u8]) -> bool {
        let rest = old.file.strip_prefix(from).filter(|r| r.starts_with(b"/"));
        let is_there = match rest {
            Some(rest) => self.file.strip_prefix(to) == Some(rest),
            None => self.file == old.file,
        };
        is_there && self.pattern == old.pattern
    }

    /// Whether the team may have it: only a `.gitignore` inside the workspace is ever synced.
    fn may_be_shared(&self) -> bool {
        is_rules(&self.file) && !Path::new(&*String::from_utf8_lossy(&self.file)).is_absolute()
    }
}

/// What the files of `binding` that a sync leaves here are, by reason; with `all`, those that look
/// like a choice too. Nothing for a reader. It writes nothing, takes no lock, and asks git twice
/// while nothing hides an ordinary name.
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
    let mut below = Below::default();
    if roots.contains(&QUERIES) {
        below.look(dir, QUERIES.into());
    }
    let asked = probes.iter().flat_map(|(_, pair)| pair).map(Vec::as_slice);
    let asked = asked.chain(odd.iter().map(|r| r.as_bytes()));
    let asked = asked.chain(below.unreadable.iter().map(Vec::as_slice));
    let rules = hidden(dir, asked, opts)?;
    // One that hides only one of the two names is about names.
    let broad: HashSet<(&str, &Rule)> = probes
        .iter()
        .filter_map(|(kind, [one, other])| {
            let rule = rules.get(one).filter(|rule| rule.may_be_shared())?;
            (rules.get(other) == Some(rule)).then_some((*kind, rule))
        })
        .collect();
    // For what is of no kind: whether the rule hides an ordinary name of any.
    let is_loud = |rule: &Rule| broad.iter().any(|(_, loud)| *loud == rule);
    let odd: Vec<&str> = odd
        .into_iter()
        .filter(|root| rules.get(root.as_bytes()).is_none_or(Rule::may_be_shared))
        .collect();
    below
        .unreadable
        .retain(|path| rules.get(path).is_none_or(is_loud));

    let mut by_rule: BTreeMap<(bool, Rule), Vec<Vec<u8>>> = BTreeMap::new();
    // Links and repositories, each with the rule that hides it.
    let mut odd_ones: Vec<(LeftOutWhy, &[u8], Option<Rule>)> = Vec::new();
    let ignored = if all || below.has_our_name || !broad.is_empty() {
        let list = ["ls-files", "-z", "-o", "-i", "--exclude-standard", "--"];
        local(&[&list, &roots[..]].concat(), dir, opts)?
    } else {
        Vec::new()
    };
    let mut hiding = hidden(dir, paths(&ignored).map(bare), opts)?;
    for path in paths(&ignored) {
        let Some(rule) = hiding.remove(bare(path)) else {
            continue;
        };
        if !rule.may_be_shared() {
            continue;
        }
        let kind = kind(path);
        let is_news = kind.is_some_and(|kind| broad.contains(&(kind, &rule)));
        if let Some(why) = odd_one(dir, path) {
            if is_news || rule.is_ours_and_shared() || (kind.is_none() && is_loud(&rule)) {
                odd_ones.push((why, bare(path), Some(rule)));
            }
            continue;
        }
        if !is_plain_file(dir, path) {
            continue;
        }
        // The question of a sync tells of these.
        let is_asked_about = kind.is_some() && rule.is_of_a_join(b"");
        if !is_asked_about && (is_news || (all && kind.is_some())) {
            by_rule
                .entry((!is_news, rule))
                .or_default()
                .push(path.into());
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

    // What the branch holds matters only to these.
    let is_asked = !(by_rule.is_empty()
        && odd_ones.is_empty()
        && staged.is_empty()
        && odd.is_empty()
        && below.unreadable.is_empty());
    let shared = if is_asked {
        in_head(dir, opts)?
    } else {
        HashSet::new()
    };
    staged.retain(|path| !shared.contains(*path));
    odd_ones.retain(|(_, _, rule)| {
        let rule = rule.as_ref();
        rule.is_none_or(|rule| rule.is_ours_and_shared() || shared.contains(&rule.file))
    });

    let mut left: Vec<Kept> = Vec::new();
    // Where the team has something there, the sync itself stops or takes it as it is.
    let is_theirs = |at: &[u8]| shared.iter().any(|path| path == at || under(path, at));
    let mut unreadable: Vec<Vec<u8>> = below.unreadable;
    for root in odd {
        let Ok(meta) = dir.join(root).symlink_metadata() else {
            continue;
        };
        match found(meta) {
            Found::Folder | Found::Unreadable => unreadable.push(root.into()),
            there @ (Found::Link | Found::File | Found::Other) => {
                if !is_theirs(root.as_bytes()) {
                    left.push(Kept::new(LeftOutWhy::Root(there), vec![root.into()]));
                }
            }
        }
    }
    unreadable.retain(|path| !is_theirs(path));
    left.push(Kept::new(LeftOutWhy::Unreadable, unreadable));
    for ((narrow, rule), files) in by_rule {
        if shared.contains(&rule.file) {
            let why = LeftOutWhy::Rule {
                file: text(&rule.file),
                line: rule.line,
                pattern: text(&rule.pattern),
                narrow,
            };
            left.push(Kept {
                line: Some(own_rule(&rule)),
                ..Kept::new(why, files)
            });
        }
    }
    for path in visible.iter().chain(&staged) {
        if let Some(why) = odd_one(dir, path) {
            odd_ones.push((why, bare(path), None));
        }
    }
    for reason in [
        LeftOutWhy::Link,
        LeftOutWhy::Repository,
        LeftOutWhy::RootRepository { staged: Vec::new() },
    ] {
        let of_it = odd_ones.iter().filter(|(why, ..)| *why == reason);
        let paths = of_it.map(|(_, path, _)| path.to_vec()).collect();
        let mut why = reason;
        if let LeftOutWhy::RootRepository { staged: roots } = &mut why {
            let is_root =
                |path: &&&[u8]| [QUERIES, SNIPPETS].iter().any(|r| r.as_bytes() == **path);
            roots.extend(staged.iter().filter(is_root).map(|path| text(path)));
        }
        left.push(Kept::new(why, paths));
    }
    if all {
        let mut kept = always_local(dir, &roots, &visible, opts)?;
        kept.retain(|path| kind(path).is_none());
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
    // What the user keeps here is no news. A note that cannot be read stops the next sync, which tells.
    let note = read(dir, opts).unwrap_or_default();
    for found in &mut left {
        found
            .paths
            .retain(|path| !silent.contains(path) && !note.is_kept(path));
    }
    left.retain(|found| !found.paths.is_empty());
    let exclude = text(&exclude);
    Ok(left.into_iter().map(|found| found.told(&exclude)).collect())
}

/// The saved queries that git does not hold and that stay here by nothing but the name of a folder,
/// which one of Dbento's own patterns matches. What a rule of the user's own hides, in any
/// `.gitignore` or elsewhere, is not among them. Asks git nothing while there is no such folder.
pub(crate) fn by_name(dir: &Path, opts: &GitOptions) -> Result<Vec<Vec<u8>>, SyncError> {
    let mut below = Below::default();
    if missing_or_readable(&dir.join(QUERIES)) {
        below.look(dir, QUERIES.into());
    }
    if !below.has_our_name {
        return Ok(Vec::new());
    }
    let new = local(&["ls-files", "-z", "-o", "--", QUERIES], dir, opts)?;
    let is_one = |path: &&[u8]| {
        named_folder(path).is_some() && kind(path).is_some() && is_plain_file(dir, path)
    };
    let mut found: Vec<&[u8]> = paths(&new).filter(is_one).collect();
    if found.is_empty() {
        return Ok(Vec::new());
    }
    // Where the user's rules cannot be told, the files are asked about.
    let own = own_rules(dir, By::Folder, &found, opts)?.unwrap_or_default();
    found.retain(|path| !own.contains_key(*path));
    if !found.is_empty() {
        // The user's lines there count whatever the team's rules let through again.
        let silent = hidden_by_own_lines(dir, &[&exclude_file(dir, opts)?], opts)?;
        found.retain(|path| !silent.contains(*path));
    }
    // A save goes by the case of a name, so one that only looks like Dbento's may go with it.
    if found.iter().any(|path| our_name(path).is_none()) {
        let free: HashSet<Vec<u8>> = sendable(dir, opts)?.into_iter().collect();
        found.retain(|path| !free.contains(*path));
    }
    Ok(found.into_iter().map(<[u8]>::to_vec).collect())
}

/// Which rules [`own_rules`] goes by.
#[derive(Clone, Copy)]
pub(super) enum By<'a> {
    /// Those that count in the folder now.
    Folder,
    /// The same with every `.gitignore` as a commit has it.
    Commit(&'a str),
    /// Those of [`By::Folder`] but for this one that it told. No line that lets files through counts,
    /// so none covers up another rule.
    Others(Option<&'a Rule>),
}

/// The rule of the user's own that hides each of `files`, by the rules `by`. What a join wrote counts
/// for nothing, so it covers up no other rule. The files need not be there: git looks at empty ones in
/// a folder of their own. `None` where git does not tell which rules those are.
pub(super) fn own_rules(
    dir: &Path,
    by: By<'_>,
    files: &[&[u8]],
    opts: &GitOptions,
) -> Result<Option<HashMap<Vec<u8>, Rule>>, SyncError> {
    if files.is_empty() {
        return Ok(Some(HashMap::new()));
    }
    let exclude = on_disk(dir, &exclude_file(dir, opts)?);
    // A file of rules that cannot be read has none, to git too.
    let joined = fs::read(&exclude).ok();
    let joined = joined.filter(|text| lines(text).any(is_line_of_a_join));
    let (saved, others) = match by {
        By::Folder => (None, None),
        By::Commit(commit) => (Some(in_commit(dir, commit, opts)?), None),
        By::Others(but) => (None, Some(but)),
    };
    // Git would read a relative path from elsewhere here, so it is told the whole one.
    let mut global = match setting(dir, "path", "core.excludesFile", opts)? {
        Setting::Unknown => return Ok(None),
        Setting::Unset => None,
        Setting::Is(path) if path.is_empty() => Some(PathBuf::new()),
        Setting::Is(path) => Some(std::path::absolute(on_disk(dir, &path))?),
    };
    // The rules outside the workspace, where some lines of them do not count.
    let mut outside = Vec::new();
    if let Some(but) = others {
        let but = but.filter(|rule| !rule.may_be_shared());
        let of = but.map(|rule| on_disk(dir, &rule.file));
        let real = |path: &Path| fs::canonicalize(path).ok();
        let is_there =
            |file: &Path| real(file).is_some_and(|at| of.as_deref().and_then(real) == Some(at));
        if global.is_none() && !is_there(&exclude) {
            // The one git reads where nothing names another.
            global.clone_from(&of);
        }
        let exclude = joined.is_none().then_some(&exclude);
        for file in exclude.into_iter().chain(&global) {
            let line = but.filter(|_| is_there(file)).map(|rule| rule.line);
            outside.extend(fs::read(file).ok().map(|text| hiding(&text, line)));
        }
        global = global.map(|_| PathBuf::new());
    }
    let mut at = Vec::new();
    if let Some(global) = &global {
        at.extend(["-c".into(), option("core.excludesFile=", global)]);
    }
    let scratch = private_folder()?;
    let tree = scratch.path().join("tree");
    plant(&tree, files, |path| {
        let text = match &saved {
            Some(saved) => match saved.get(path) {
                Some(id) => Some(blob(dir, id, opts)?),
                None => None,
            },
            None if has_rules(dir, path) => fs::read(on_disk(dir, path)).ok(),
            None => None,
        };
        let is_top = path == GITIGNORE.as_bytes();
        let text = if is_top {
            // The later line wins, and in git the exclude file comes first.
            let own = joined.iter().chain(&text).flat_map(|text| own_lines(text));
            Some(own.collect::<Vec<_>>().join(&b'\n'))
        } else {
            text
        };
        let (Some(but), Some(text)) = (others, &text) else {
            return Ok(text);
        };
        let line = but.filter(|rule| rule.file == path).map(|rule| rule.line);
        let mut texts = vec![hiding(text, line)];
        if is_top {
            texts.extend_from_slice(&outside);
        }
        Ok(Some(texts.join(&b'\n')))
    })?;
    at.push(option("--work-tree=", &tree));
    if joined.is_some() || others.is_some() {
        // Git cannot be told to leave out an exclude file, so it gets a repository without one. Of the
        // config it is told only what counts here: the rest may hold secrets.
        match setting(dir, "bool", "core.ignoreCase", opts)? {
            Setting::Unknown => return Ok(None),
            Setting::Unset => {}
            Setting::Is(yes) => {
                at.extend([
                    "-c".into(),
                    format!("core.ignoreCase={}", text(&yes)).into(),
                ]);
            }
        }
        let git = scratch.path().join("git");
        for folder in ["objects", "refs"] {
            fs::create_dir_all(git.join(folder))?;
        }
        fs::write(git.join("HEAD"), "ref: refs/heads/none\n")?;
        at.push(option("--git-dir=", &git));
    }
    hidden_at(dir, at, files.iter().copied(), opts).map(Some)
}

/// `name` with `path` right behind it, as one argument.
fn option(name: &str, path: &Path) -> OsString {
    let mut option = OsString::from(name);
    option.push(path);
    option
}

/// What git's config says of one key.
enum Setting {
    Is(Vec<u8>),
    Unset,
    /// Git did not tell.
    Unknown,
}

/// The value of `key` that counts in the repository at `dir`, written as git writes one of `kind`.
fn setting(dir: &Path, kind: &str, key: &str, opts: &GitOptions) -> Result<Setting, SyncError> {
    let ask = ["config", "-z", "--type", kind, "--get", key];
    let out = run::git(&ask, dir, run::Reach::Local, opts)?;
    Ok(match (out.status.code(), out.stdout.strip_suffix(b"\0")) {
        (Some(0), Some(value)) => Setting::Is(value.to_vec()),
        (Some(1), None) => Setting::Unset,
        _ => Setting::Unknown,
    })
}

/// The outermost folder of `path` whose own name matches one of Dbento's patterns, in any case, as
/// git may ignore that.
pub(super) fn named_folder(path: &[u8]) -> Option<&[u8]> {
    let mut folders = folders_of(path).map(|(_, folder)| folder);
    folders.find(|folder| {
        let name = folder.rsplit(|&b| b == b'/').next();
        name.is_some_and(is_our_name)
    })
}

/// Whether one of Dbento's patterns matches a name on the path `name`, in any case.
pub(super) fn is_our_name(name: &[u8]) -> bool {
    our_name(&name.to_ascii_lowercase()).is_some()
}

/// What a walk below `queries` finds that git tells nothing of.
#[derive(Default)]
struct Below {
    /// Whether a folder has a name that Dbento keeps here, in any case.
    has_our_name: bool,
    unreadable: Vec<Vec<u8>>,
}

impl Below {
    /// Looks into the folder `at` and those below it, but into no other repository and behind no
    /// link.
    fn look(&mut self, dir: &Path, at: Vec<u8>) {
        let mut due = vec![at];
        while let Some(at) = due.pop() {
            let folder = on_disk(dir, &at);
            if !missing_or_readable(&folder) {
                self.unreadable.push(at);
                continue;
            }
            // One that went meanwhile holds nothing.
            let Ok(entries) = folder.read_dir() else {
                continue;
            };
            for entry in entries.flatten() {
                if !entry.file_type().is_ok_and(|is| is.is_dir()) {
                    continue;
                }
                let name = entry.file_name();
                self.has_our_name |= is_our_name(name.as_encoded_bytes());
                if entry.path().join(".git").symlink_metadata().is_err() {
                    due.push([&at, b"/".as_slice(), name.as_encoded_bytes()].concat());
                }
            }
        }
    }
}

/// The name of `path`, which git lists with a `/` at its end when it is a repository.
fn bare(path: &[u8]) -> &[u8] {
    path.strip_suffix(b"/").unwrap_or(path)
}

/// Which of the things that a save never takes and that hold saved queries is at `path`, as git
/// lists it.
fn odd_one(dir: &Path, path: &[u8]) -> Option<LeftOutWhy> {
    let path = bare(path);
    let at = on_disk(dir, path);
    let meta = at.symlink_metadata().ok()?;
    let in_queries = under(path, QUERIES.as_bytes());
    if meta.is_symlink() {
        // A folder of queries for a connection may be a link too.
        let is_used = kind(path).is_some() || (in_queries && at.is_dir());
        return is_used.then_some(LeftOutWhy::Link);
    }
    if !meta.is_dir() {
        return None;
    }
    // Dbento reads no snippet in a folder, unless it is the folder of snippets itself.
    if path == QUERIES.as_bytes() || path == SNIPPETS.as_bytes() {
        return Some(LeftOutWhy::RootRepository { staged: Vec::new() });
    }
    in_queries.then_some(LeftOutWhy::Repository)
}

/// [`LeftOut`] with the names as git has them.
struct Kept {
    why: LeftOutWhy,
    paths: Vec<Vec<u8>>,
    /// What hides all of `paths`, if one line does.
    line: Option<String>,
}

impl Kept {
    fn new(why: LeftOutWhy, paths: Vec<Vec<u8>>) -> Kept {
        Kept {
            why,
            paths,
            line: None,
        }
    }

    fn told(mut self, exclude: &str) -> LeftOut {
        self.paths.sort();
        let first = self.paths.first().map(|path| line_for(path));
        LeftOut {
            why: self.why,
            paths: self.paths.iter().map(|path| text(path)).collect(),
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
    hidden_by(dir, &on_disk(Path::new(""), exclude), opts)
}

/// What the user's own lines in the rules `files` hide by themselves: what a join wrote there is no
/// choice of theirs.
fn hidden_by_own_lines(
    dir: &Path,
    files: &[&[u8]],
    opts: &GitOptions,
) -> Result<HashSet<Vec<u8>>, SyncError> {
    // As for `silent`, a file that cannot be read has no lines, to git too.
    let texts = files
        .iter()
        .filter_map(|at| std::fs::read(on_disk(dir, at)).ok());
    let texts: Vec<Vec<u8>> = texts.collect();
    let own: Vec<&[u8]> = texts.iter().flat_map(|text| own_lines(text)).collect();
    if own
        .iter()
        .all(|line| line.is_empty() || line.starts_with(b"#"))
    {
        return Ok(HashSet::new());
    }
    let mut copy = tempfile::NamedTempFile::new()?;
    copy.write_all(&own.join(&b'\n'))?;
    copy.flush()?;
    hidden_by(dir, copy.path(), opts)
}

/// The lines of the rules `text`.
fn lines(text: &[u8]) -> impl Iterator<Item = &[u8]> {
    let text = text.strip_prefix(b"\xef\xbb\xbf").unwrap_or(text);
    text.split(|&b| b == b'\n')
}

/// The rules `text` without the line numbered `but` and those that let files through.
fn hiding(text: &[u8], but: Option<u32>) -> Vec<u8> {
    let counts = |(at, line): &(u32, &[u8])| Some(*at) != but && !line.starts_with(b"!");
    let left = (1..).zip(lines(text)).filter(counts).map(|(_, line)| line);
    left.collect::<Vec<_>>().join(&b'\n')
}

/// Those that no join wrote.
fn own_lines(text: &[u8]) -> impl Iterator<Item = &[u8]> {
    lines(text).filter(|line| !is_line_of_a_join(line))
}

/// Whether any rule but those of a join may hide something in `folder`, which is right below
/// `queries`. A `.gitignore` anywhere on the way counts as one that does.
pub(super) fn has_own_rules(
    dir: &Path,
    folder: &[u8],
    opts: &GitOptions,
) -> Result<bool, SyncError> {
    if dir.join(QUERIES).join(GITIGNORE).symlink_metadata().is_ok() {
        return Ok(true);
    }
    let folder_name = String::from_utf8_lossy(folder);
    let list = ["ls-files", "-z", "-c", "-o", "--", &folder_name];
    if paths(&local(&list, dir, opts)?).any(is_rules) {
        return Ok(true);
    }
    let exclude = exclude_file(dir, opts)?;
    // The later file wins, as it does in git.
    let files = [exclude.as_slice(), GITIGNORE.as_bytes()];
    let hidden = hidden_by_own_lines(dir, &files, opts)?;
    Ok(hidden.iter().any(|path| under(path, folder)))
}

/// Whether git reads `line` as one of [`ALWAYS_LOCAL`]: without the end of a Windows line, and then
/// without spaces at its end.
fn is_line_of_a_join(line: &[u8]) -> bool {
    let mut line = line.strip_suffix(b"\r").unwrap_or(line);
    while let Some(rest) = line.strip_suffix(b" ") {
        line = rest;
    }
    ALWAYS_LOCAL
        .iter()
        .any(|pattern| pattern.as_bytes() == line)
}

/// What the rules in the file `rules` hide by themselves.
fn hidden_by(dir: &Path, rules: &Path, opts: &GitOptions) -> Result<HashSet<Vec<u8>>, SyncError> {
    let mut from = std::ffi::OsString::from("--exclude-from=");
    from.push(rules);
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
    our_name(path).is_some() || is_swap || is_ours || ends(&["~"])
}

/// The pattern of [`ALWAYS_LOCAL`] by which a save leaves out a new file at `path` whatever the rules
/// say: one that a name on the path matches.
pub(super) fn our_name(path: &[u8]) -> Option<&'static str> {
    let matches = |name: &[u8], pattern: &str| {
        pattern.strip_prefix('*').map_or_else(
            || name.starts_with(pattern.trim_end_matches('*').as_bytes()),
            |end| name.ends_with(end.as_bytes()),
        )
    };
    path.split(|&b| b == b'/')
        .find_map(|name| ALWAYS_LOCAL.into_iter().find(|p| matches(name, p)))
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
pub(super) fn hidden<'a>(
    dir: &Path,
    asked: impl Iterator<Item = &'a [u8]>,
    opts: &GitOptions,
) -> Result<HashMap<Vec<u8>, Rule>, SyncError> {
    hidden_at(dir, Vec::new(), asked, opts)
}

/// [`hidden`], where the options `at` name another folder or repository to git.
fn hidden_at<'a>(
    dir: &Path,
    at: Vec<OsString>,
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
    let check = check.map(OsString::from);
    let check: Vec<OsString> = at.into_iter().chain(check).collect();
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

/// What the branch holds.
fn in_head(dir: &Path, opts: &GitOptions) -> Result<HashSet<Vec<u8>>, SyncError> {
    let list = ["ls-tree", "-r", "-z", "--name-only", "HEAD"];
    let all = local(&list, dir, opts)?;
    Ok(paths(&all).map(<[u8]>::to_vec).collect())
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
