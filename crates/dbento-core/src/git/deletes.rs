//! Whether a sync may delete or empty files for the whole team without a word, and bringing them
//! back. A folder that was moved or unmounted by accident looks the same as one deleted on purpose,
//! and so does a file that a full disk or a broken tool left without a byte.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::fmt;
use std::io;
use std::path::Path;

use sha2::{Digest, Sha256};

use super::commit::{
    WORKSPACE_PATHS, ensure_on_branch, failed, is_synced, local, on_disk_now, rev, with_identity,
    with_paths,
};
use super::land::{
    Change, Entry, begin, changes, forget, nobody, recorded, steady, take_back, undo_landing,
};
use super::lock::repo_lock;
use super::private::{At, Stuck, back as note_back, read};
use super::push::Tips;
use super::rules::{GITIGNORE, OldRules, is_rules};
use super::scratch::private_folder;
use super::shape::{
    Held, Left, Spot, check_shapes, folders_of, held, is_empty_id, is_plain_file, left,
    pathspec_file, spot, under,
};
use super::way::{LOGS, NAMED, Spots, few, flags};
use super::{GitError, GitOptions, SAVE_MESSAGE, SyncError, run};
use crate::team::Binding;

/// The folders whose files are counted, `dbento.toml` besides.
const FOLDERS: [&str; 2] = ["queries", "snippets"];
const TOML: &[u8] = b"dbento.toml";

/// This many files ask, however many the folders hold.
const ALWAYS: usize = 5;
/// This many ask when they are at least half of a folder.
const FEW: usize = 2;

/// The question a sync asks before it deletes or empties many of the team's files, or takes its
/// `.gitignore` away. Handing it back with [`GitOptions::delete_for_everyone`] says yes to losing
/// exactly these files as the team has them now, and to sending no more of the user's own than it
/// names. Its text is the question.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct TeamDeletes {
    /// What the team would lose, sorted, each with the id of its content.
    deletes: Vec<(Vec<u8>, String)>,
    /// The files that are missing or empty here too but that the team changed or deleted since,
    /// sorted.
    others: Vec<Vec<u8>>,
    /// Those of both lists that are here, but empty.
    emptied: BTreeSet<Vec<u8>>,
    /// In a box, as every error of a sync has room for this.
    sends: Box<Sends>,
    /// Those of `deletes` that moved with their connection to where a rule keeps them here.
    stuck: Box<[Stuck]>,
}

/// The new files a sync would send for want of a `.gitignore`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Sends {
    /// The user's own files that only a lost `.gitignore` kept here, sorted.
    follows: Vec<Vec<u8>>,
    /// With any of those, every `.gitignore` that is lost, sorted.
    rules: Vec<Vec<u8>>,
}

impl TeamDeletes {
    /// The files the sync would delete or empty for the team, relative to the workspace,
    /// `/`-separated and sorted; none when the team changed or deleted all that are missing here.
    pub fn paths(&self) -> Vec<String> {
        self.deletes.iter().map(|(path, _)| lossy(path)).collect()
    }

    /// Whether any of them moved to where a rule keeps it here. Only the question asked anew tells
    /// whether that still holds.
    pub(crate) fn has_moved(&self) -> bool {
        !self.stuck.is_empty()
    }

    /// Those of [`paths`](TeamDeletes::paths) that did not move so.
    pub(crate) fn not_moved(&self) -> Vec<String> {
        let is_stuck = |path: &[u8]| self.stuck.iter().any(|s| s.from == path);
        let paths = self.deletes.iter().filter(|(path, _)| !is_stuck(path));
        paths.map(|(path, _)| lossy(path)).collect()
    }

    /// Those of [`paths`](TeamDeletes::paths) that the sync would empty rather than delete.
    pub fn emptied(&self) -> Vec<String> {
        let paths = self.deletes.iter().map(|(path, _)| path);
        paths
            .filter(|path| self.emptied.contains(*path))
            .map(|path| lossy(path))
            .collect()
    }

    /// The user's own files that a `.gitignore` kept on this machine and that the sync would send,
    /// as that is gone or empty; relative to the workspace, `/`-separated and sorted.
    pub fn follows(&self) -> Vec<String> {
        self.sends.follows.iter().map(|path| lossy(path)).collect()
    }

    /// With any of [`follows`](TeamDeletes::follows), every `.gitignore` that is gone or empty here,
    /// those the team does not have included; in the same form.
    pub fn lost_rules(&self) -> Vec<String> {
        self.sends.rules.iter().map(|path| lossy(path)).collect()
    }

    /// One line for each file a yes is about, as every place that asks lists them: what the team
    /// would lose, any other `.gitignore` that is lost, and all of the user's own files that would
    /// be sent.
    pub fn list(&self) -> Vec<String> {
        let line = |path: &[u8], what: &str| format!("{}{what}", crate::display_key(&lossy(path)));
        let deletes = self.deletes.iter().map(|(path, _)| {
            let empty = self.emptied.contains(path);
            line(path, if empty { " (empty)" } else { "" })
        });
        let deleted = |path: &&Vec<u8>| self.deletes.iter().any(|(deleted, _)| deleted == *path);
        let rules = self.sends.rules.iter().filter(|path| !deleted(path));
        let follows = self.sends.follows.iter();
        deletes
            .chain(rules.map(|path| line(path, " (gone or empty here)")))
            .chain(follows.map(|path| line(path, " (would be sent)")))
            .collect()
    }

    /// Whether the text of the question names only some of the files in
    /// [`list`](TeamDeletes::list).
    pub fn is_cut(&self) -> bool {
        self.deletes.len().max(self.sends.follows.len()) > NAMED
    }

    /// The same question without those of the user's own files that are no longer in the folder
    /// `dir`.
    pub(crate) fn without_moved(&self, dir: &Path) -> TeamDeletes {
        let mut now = self.clone();
        now.sends.follows.retain(|path| is_plain_file(dir, path));
        if now.sends.follows.is_empty() {
            // The other lost rules were named for those files alone.
            for path in std::mem::take(&mut now.sends.rules) {
                let deleted = now.deletes.iter().any(|(deleted, _)| *deleted == path);
                if !deleted && !now.others.contains(&path) {
                    now.emptied.remove(&path);
                }
            }
        }
        now
    }

    /// Whether a yes does nothing but delete files for the team. Otherwise it is to sync anyway.
    pub fn only_deletes(&self) -> bool {
        !self.deletes.is_empty()
            && self.sends.follows.is_empty()
            && !self.rules_alone()
            && self.emptied().is_empty()
    }

    /// How many files are missing or empty here in all, those the team changed or deleted since
    /// included, and with [`follows`](TeamDeletes::follows) a `.gitignore` the team does not have.
    pub fn missing(&self) -> usize {
        self.deletes.len() + self.others.len() + self.unlisted().len()
    }

    /// Every lost `.gitignore` that is neither the team's loss nor the team's own change.
    fn unlisted(&self) -> Vec<&[u8]> {
        let listed = |path: &Vec<u8>| {
            self.others.contains(path) || self.deletes.iter().any(|(deleted, _)| deleted == path)
        };
        let rules = self.sends.rules.iter().filter(|path| !listed(path));
        rules.map(Vec::as_slice).collect()
    }

    /// Whether the team would lose the rules of its `.gitignore`.
    fn loses_rules(&self) -> bool {
        let mut lost = self.deletes.iter();
        lost.any(|(path, id)| path == GITIGNORE.as_bytes() && !is_empty_id(id))
    }

    /// Whether it would lose those and nothing else is missing here.
    fn rules_alone(&self) -> bool {
        self.missing() == 1 && self.loses_rules()
    }

    /// Eight hex digits that stand for this very question, to answer it with later.
    pub fn code(&self) -> String {
        let mut all = Sha256::new();
        for (path, id) in &self.deletes {
            all.update(path);
            all.update(b"\0");
            all.update(id);
            all.update(b"\0");
        }
        // No path is empty, so this ends the first list.
        all.update(b"\0");
        for path in &self.others {
            all.update(path);
            all.update(b"\0");
        }
        // Without any the code stays the one older versions print.
        if !self.sends.follows.is_empty() {
            all.update(b"\0");
        }
        for path in &self.sends.follows {
            all.update(path);
            all.update(b"\0");
        }
        hex::encode(&all.finalize()[..4])
    }

    /// A question about `deletes`, with `others` missing besides.
    #[cfg(test)]
    pub(crate) fn for_tests(deletes: &[&str], others: &[&str]) -> TeamDeletes {
        let id = |path: &&str| (path.as_bytes().to_vec(), "1".to_owned());
        TeamDeletes {
            deletes: deletes.iter().map(id).collect(),
            others: others.iter().map(|p| p.as_bytes().to_vec()).collect(),
            emptied: BTreeSet::new(),
            sends: Box::default(),
            stuck: Box::default(),
        }
    }

    /// The same with files that moved, each from where to where, and what is there now.
    #[cfg(test)]
    fn moved(mut self, stuck: &[(&str, &str, At)]) -> TeamDeletes {
        let stuck = stuck.iter().map(|(from, to, at)| Stuck {
            from: from.as_bytes().to_vec(),
            to: to.as_bytes().to_vec(),
            at: *at,
        });
        self.stuck = stuck.collect();
        self
    }

    /// The same with `emptied` of its files empty rather than gone, and `follows` sent as well for
    /// want of the top `.gitignore`.
    #[cfg(test)]
    fn with(mut self, emptied: &[&str], follows: &[&str]) -> TeamDeletes {
        self.emptied = emptied.iter().map(|p| p.as_bytes().to_vec()).collect();
        self.sends.follows = follows.iter().map(|p| p.as_bytes().to_vec()).collect();
        if follows.is_empty() {
            self
        } else {
            self.losing(&[GITIGNORE])
        }
    }

    /// The same with `rules` as every lost `.gitignore`.
    #[cfg(test)]
    fn losing(mut self, rules: &[&str]) -> TeamDeletes {
        self.sends.rules = rules.iter().map(|p| p.as_bytes().to_vec()).collect();
        self
    }
}

impl fmt::Display for TeamDeletes {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let paths = self.paths();
        let (all, others) = (self.missing(), self.others.len());
        let empty = self.emptied().len();
        // With files among them that the team changed, all are told first.
        if others > 0 {
            let here = match self.emptied.len() {
                0 => "missing",
                n if n == all => "empty",
                _ => "missing or empty",
            };
            match (all, &self.others[..]) {
                (1, [only]) => write!(f, "{} is {here} here. ", few(&[lossy(only)]))?,
                _ => write!(f, "{all} files are {here} here. ")?,
            }
        }
        let unlisted = self.unlisted();
        if paths.is_empty() && others == 0 {
            let here = match self.emptied.len() {
                0 => "gone",
                n if n == all => "empty",
                _ => "gone or empty",
            };
            match unlisted[..] {
                [only] => write!(f, "{} is {here} here. ", few(&[lossy(only)]))?,
                _ => write!(f, "{all} {GITIGNORE} files are {here} here. ")?,
            }
        } else if paths.is_empty() && !unlisted.is_empty() {
            f.write_str("What the team changed or deleted since stays as the team has it. ")?;
        } else if paths.is_empty() {
            let (them, versions) = if others == 1 {
                ("it", "version")
            } else {
                ("them", "versions")
            };
            let does = if self.emptied.is_empty() {
                "deletes nothing"
            } else {
                "takes nothing from the team"
            };
            write!(
                f,
                "The team changed or deleted {them} since, so syncing {does} and keeps the team's \
                 {versions}. "
            )?;
        } else if self.rules_alone() {
            let gone = if empty > 0 { "empty" } else { "gone" };
            write!(
                f,
                "{GITIGNORE} is {gone} here, and syncing would remove its rules for the whole team. "
            )?;
        } else {
            self.fmt_losses(f, &paths, empty)?;
        }
        if self.deletes.iter().any(|(path, _)| path == TOML) {
            let without = self.without(TOML);
            write!(
                f,
                "{without} dbento.toml the team cannot open this workspace. "
            )?;
        }
        match others {
            _ if paths.is_empty() => {}
            0 => {}
            1 => f.write_str(
                "The other one was changed or deleted by the team and stays as the team has it. ",
            )?,
            n => write!(
                f,
                "The other {n} were changed or deleted by the team and stay as the team has them. "
            )?,
        }
        if self.loses_rules() && !self.rules_alone() {
            let without = self.without(GITIGNORE.as_bytes());
            write!(
                f,
                "{without} {GITIGNORE} its rules are gone for the whole team. "
            )?;
        }
        let follows = self.follows();
        let it = match &self.sends.rules[..] {
            [only] => {
                let alone = all == 1 && others == 0;
                let told = alone || (only == GITIGNORE.as_bytes() && self.loses_rules());
                if told {
                    "it".to_owned()
                } else {
                    few(&[lossy(only)])
                }
            }
            [first @ .., last] => {
                let first: Vec<String> = first.iter().map(|path| lossy(path)).collect();
                format!("{} and {}", first.join(", "), lossy(last))
            }
            [] => String::new(),
        };
        let too = if paths.is_empty() && others == 0 {
            ""
        } else {
            " too"
        };
        match follows.len() {
            0 => {}
            1 => write!(
                f,
                "{}, which {it} kept on this machine, would be sent{too}. ",
                few(&follows)
            )?,
            n => write!(
                f,
                "{n} files {it} kept on this machine would be sent{too}: {}. ",
                few(&follows)
            )?,
        }
        self.fmt_stuck(f)?;
        // The yes may be about fewer files than there are to bring back.
        let lost = if paths.len() == 1 { "it" } else { "them" };
        let yes = if self.only_deletes() {
            format!("Delete {lost} for everyone")
        } else if empty > 0 && empty == paths.len() && follows.is_empty() && !self.rules_alone() {
            format!("Empty {lost} for everyone")
        } else {
            "Sync anyway".to_owned()
        };
        let back = match (others, all) {
            (0, _) if self.rules_alone() => "it",
            (0, 1) if empty == 1 => "its text",
            (0, _) if empty == all => "their text",
            (0, 1) => "it",
            (0, _) => "them",
            (_, 1) => "the file",
            _ => "the files",
        };
        write!(f, "Nothing was sent. {yes}, or bring {back} back?")
    }
}

impl TeamDeletes {
    /// Says what the team would lose: the files `paths`, `empty` of them emptied.
    fn fmt_losses(
        &self,
        f: &mut fmt::Formatter<'_>,
        paths: &[String],
        empty: usize,
    ) -> fmt::Result {
        let named = few(paths);
        // Unless all that is wrong was told before this.
        let first = self.others.is_empty();
        match (paths.len() - empty, empty) {
            (1, 0) => return write!(f, "Syncing would delete {named} for the whole team. "),
            (n, 0) => write!(f, "Syncing would delete {n} files")?,
            (0, 1) if first => {
                return write!(
                    f,
                    "{named} is empty here, and syncing would empty it for the whole team. "
                );
            }
            (0, 1) => return write!(f, "Syncing would empty {named} for the whole team. "),
            (0, n) if first => {
                write!(f, "{n} files are empty here, and syncing would empty them")?;
            }
            (0, n) => write!(f, "Syncing would empty {n} files")?,
            (1, n) => write!(f, "Syncing would delete 1 file and empty {n}")?,
            (gone, n) => write!(f, "Syncing would delete {gone} files and empty {n}")?,
        }
        write!(f, " for the whole team: {named}. ")
    }

    /// Says where the files are that a rule keeps here under a new name, and how to share them there.
    fn fmt_stuck(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (here, gone): (Vec<&Stuck>, Vec<&Stuck>) =
            self.stuck.iter().partition(|stuck| stuck.at == At::Copy);
        // Beside other files the word would not say which.
        let it = |from: &[u8]| {
            if self.missing() == 1 {
                "It".to_owned()
            } else {
                few(&[lossy(from)])
            }
        };
        match here[..] {
            [] => {}
            [Stuck { from, to, .. }] => {
                let it = it(from);
                write!(
                    f,
                    "{it} is now {}, where a rule keeps it on this machine. To share it there, run \
                     git add -f on it, then sync. ",
                    few(&[lossy(to)])
                )?;
            }
            [first, ..] => write!(
                f,
                "{} of them moved to where a rule keeps them on this machine, such as {}. To share \
                 those there, run git add -f on each, then sync. ",
                here.len(),
                few(&[lossy(&first.to)])
            )?,
        }
        // Something else may have taken its place, so only an empty one is told.
        let nothing = gone.iter().all(|stuck| stuck.at == At::Nothing);
        match gone[..] {
            [] => Ok(()),
            [Stuck { from, to, .. }] => write!(
                f,
                "{} had moved to {}, where a rule kept it on this machine{}. ",
                it(from),
                few(&[lossy(to)]),
                if nothing {
                    ", and is no longer there"
                } else {
                    ""
                }
            ),
            [first, ..] => write!(
                f,
                "{} of them had moved to where a rule kept them on this machine, such as {}{}. ",
                gone.len(),
                few(&[lossy(&first.to)]),
                if nothing {
                    ", and are no longer there"
                } else {
                    ""
                }
            ),
        }
    }

    /// How a sentence on life without the file at `path` begins.
    fn without(&self, path: &[u8]) -> &'static str {
        if self.emptied.contains(path) {
            "With an empty"
        } else {
            "Without"
        }
    }
}

/// How many of `files` each of [`FOLDERS`] holds.
fn per_folder<'a>(files: impl IntoIterator<Item = &'a [u8]>) -> [usize; 2] {
    let mut count = [0; 2];
    for path in files {
        for (n, root) in count.iter_mut().zip(FOLDERS) {
            *n += usize::from(under(path, root.as_bytes()));
        }
    }
    count
}

/// Whether losing the files `gone` needs a yes, where the team's folders hold `holds` files.
fn is_much(gone: &[&[u8]], holds: [usize; 2]) -> bool {
    let count = per_folder(gone.iter().copied());
    gone.contains(&TOML)
        || gone.contains(&GITIGNORE.as_bytes())
        || count.iter().sum::<usize>() >= ALWAYS
        || count
            .iter()
            .zip(holds)
            .any(|(&n, all)| n >= FEW && 2 * n >= all)
}

fn is_file(entry: Option<&Entry>) -> bool {
    entry.is_some_and(|e| !e.repository)
}

/// The files `all` adds at synced paths, as far as `goes` says that a sync sends them, in order.
fn added(all: &[Change], goes: impl Fn(&[u8]) -> bool) -> Vec<&Change> {
    all.iter()
        .filter(|c| {
            c.old.is_none() && is_file(c.new.as_ref()) && is_synced(&c.path) && goes(&c.path)
        })
        .collect()
}

/// Whether `c` takes away what was there: nothing is left, or a file of 0 bytes or a repository in
/// place of a file.
fn is_gone(c: &Change) -> bool {
    let file = is_file(c.old.as_ref());
    c.old.is_some() && (c.new.is_none() || (file && !is_file(c.new.as_ref())) || c.is_emptied())
}

/// Whether losing the file at `path` counts, where the team has it `empty` or not: an empty
/// `.gitignore` has no rules to lose.
fn counts(path: &[u8], empty: bool) -> bool {
    path != GITIGNORE.as_bytes() || !empty
}

/// Those of `gone`, sorted by path, that did not just move. Each file of `added` stands for one
/// with its content, which goes by git's own rule for renames, or a pull could take it for another:
/// one of the same name, else the first. Those that stand for none are left in `added`. Nothing
/// stands in for `dbento.toml` and `.gitignore`, which work under that name only, nor for one that is
/// `stuck`: it is known to be elsewhere.
fn unmoved<'a>(
    mut gone: Vec<&'a Change>,
    added: &mut Vec<&Change>,
    stuck: &[Stuck],
) -> Vec<&'a Change> {
    gone.sort_unstable_by_key(|c| c.path.as_slice());
    let mut same: HashMap<&str, Vec<&Change>> = HashMap::new();
    let may_move = |c: &&Change| {
        c.path != TOML && c.path != GITIGNORE.as_bytes() && !stuck.iter().any(|s| s.from == c.path)
    };
    for c in gone.iter().copied().filter(may_move) {
        if let Some(old) = &c.old {
            same.entry(&old.id).or_default().push(c);
        }
    }
    let mut moved: HashSet<&[u8]> = HashSet::new();
    added.retain(|to| {
        let id = to.new.as_ref().map_or("", |new| &new.id);
        let Some(from) = same.get_mut(id).filter(|from| !from.is_empty()) else {
            return true;
        };
        let named = from.iter().position(|c| name(&c.path) == name(&to.path));
        moved.insert(&from.remove(named.unwrap_or(0)).path);
        false
    });
    gone.retain(|c| !moved.contains(c.path.as_slice()));
    gone
}

/// The last part of `path`.
fn name(path: &[u8]) -> &[u8] {
    path.rsplit(|&b| b == b'/').next().unwrap_or(path)
}

/// The files among `gone` that count, as paths.
fn counted<'a>(gone: impl IntoIterator<Item = &'a Change>) -> Vec<&'a [u8]> {
    gone.into_iter()
        .filter(|c| {
            let old = c.old.as_ref().filter(|old| !old.repository);
            old.is_some_and(|old| counts(&c.path, is_empty_id(&old.id)))
        })
        .map(|c| c.path.as_slice())
        .collect()
}

/// What happened since the branch and the team's, as last fetched, had the same files.
struct Since {
    /// The commit both hold.
    base: String,
    /// The team's tip.
    tip: String,
    /// What the unsent commits changed.
    unsent: Vec<Change>,
}

impl Since {
    /// `None` when nothing was fetched yet, or the two share no commit, which a pull tells.
    fn new(binding: &Binding, head: &str, opts: &GitOptions) -> Result<Option<Since>, SyncError> {
        let dir = binding.dir.as_path();
        let remote = format!("refs/remotes/origin/{}", binding.branch);
        let Some(tip) = rev(dir, &remote, opts)? else {
            return Ok(None);
        };
        let base = if tip == head {
            tip.clone()
        } else {
            let args = ["merge-base", head, &tip];
            let out = run::git(&args, dir, run::Reach::Local, opts)?;
            match out.status.code() {
                Some(0) => String::from_utf8_lossy(&out.stdout).trim().to_owned(),
                Some(1) => return Ok(None),
                _ => return Err(failed(&args, out.stderr)),
            }
        };
        let unsent = if base == head {
            Vec::new()
        } else {
            changes(dir, &base, head, opts)?
        };
        Ok(Some(Since { base, tip, unsent }))
    }

    /// What the team changed.
    fn theirs(&self, dir: &Path, opts: &GitOptions) -> Result<Theirs, SyncError> {
        if self.base == self.tip {
            return Ok(HashMap::new());
        }
        let theirs = changes(dir, &self.base, &self.tip, opts)?;
        let theirs = theirs.into_iter().map(|c| (c.path, c.new));
        Ok(theirs.collect())
    }

    /// How the folder, whose files make `tree`, differs from the branch's tip `head`, where `now` is
    /// how it differs from the base.
    fn unsaved(
        &self,
        dir: &Path,
        head: &str,
        tree: &str,
        now: &[Change],
        opts: &GitOptions,
    ) -> Result<Vec<Change>, SyncError> {
        if self.base == head {
            Ok(now.to_vec())
        } else {
            changes(dir, head, tree, opts)
        }
    }
}

/// Each path the team changed, with what it has there now.
type Theirs = HashMap<Vec<u8>, Option<Entry>>;

/// Whether the team changed `path` and has something there.
fn team_has(theirs: &Theirs, path: &[u8]) -> bool {
    matches!(theirs.get(path), Some(Some(_)))
}

/// Whether the team deleted `path`.
fn team_deleted(theirs: &Theirs, path: &[u8]) -> bool {
    matches!(theirs.get(path), Some(None))
}

/// The files the folder lacks or has empty against `since.base`, sorted, but for those the team has
/// emptied as well, and what of the added files stands for none of them. `now` is how the folder
/// differs from the base, and `theirs` what the team changed. A private file, one of `follows`,
/// stands for none, saved or not. The question and bringing back both go by this, or the one would
/// not settle the other.
fn missing<'a>(
    dir: &Path,
    since: &'a Since,
    now: &'a [Change],
    theirs: &Theirs,
    follows: &[Vec<u8>],
    stuck: &[Stuck],
) -> (Vec<&'a Change>, Vec<&'a Change>) {
    let sent: HashSet<&[u8]> = since.unsent.iter().map(|c| c.path.as_slice()).collect();
    // A file the team has at that path as well is none the push would add.
    let mut added = added(now, |path| {
        !has(follows, path)
            && !team_has(theirs, path)
            && (sent.contains(path) || is_plain_file(dir, path))
    });
    // What is staged outside the synced paths is not saved, but what is committed there is sent.
    let synced = now.iter().filter(|c| is_synced(&c.path));
    let by_hand = since.unsent.iter().filter(|c| !is_synced(&c.path));
    let same = |c: &Change| c.is_emptied() && theirs.get(&c.path) == Some(&c.new);
    let gone = synced.chain(by_hand).filter(|c| is_gone(c) && !same(c));
    (unmoved(gone.collect(), &mut added, stuck), added)
}

/// What the look before a save found.
#[derive(Default)]
pub(super) struct Looked {
    pub(super) agreed: Option<Agreed>,
    /// The files that a rule keeps here under a new name and that need no other question; `None`
    /// where there was no telling what the team has.
    pub(super) stuck: Option<Vec<Stuck>>,
}

/// What a save may send though the folder has lost rules.
pub(super) struct Agreed {
    /// The rules that are lost.
    pub(super) rules: OldRules,
    /// The files these kept here that may go.
    pub(super) follows: Vec<Vec<u8>>,
}

/// Whether `path` is one of `files`, which are sorted.
fn has(files: &[Vec<u8>], path: &[u8]) -> bool {
    files
        .binary_search_by(|file| file.as_slice().cmp(path))
        .is_ok()
}

/// The files `all` adds that a save takes, as far as `goes` says that they are sent.
fn new_paths(all: &[Change], goes: impl Fn(&[u8]) -> bool) -> Vec<&[u8]> {
    let new = added(all, goes).into_iter();
    new.map(|c| c.path.as_slice()).collect()
}

/// The new files, `now` being how the folder differs from the base, that go with the next push: what
/// an earlier yes saved already, or was added by hand, as well as what is new.
fn going<'a>(dir: &Path, since: &Since, now: &'a [Change], theirs: &Theirs) -> Vec<&'a [u8]> {
    let sent: HashSet<&[u8]> = since.unsent.iter().map(|c| c.path.as_slice()).collect();
    new_paths(now, |path| {
        !team_has(theirs, path) && (sent.contains(path) || is_plain_file(dir, path))
    })
}

/// What goes that `rules`, lost by the folder, kept here: the files `freed`, which are not in the
/// tree yet, and those that `now` adds. One added on purpose outside the synced paths never was
/// kept.
fn sends(
    dir: &Path,
    since: &Since,
    now: &[Change],
    theirs: &Theirs,
    (rules, freed): (&OldRules, Vec<Vec<u8>>),
    opts: &GitOptions,
) -> Result<Sends, SyncError> {
    let new = going(dir, since, now, theirs);
    let mut follows = rules.kept(dir, &new, |_| true, opts)?;
    follows.extend(freed);
    follows.sort_unstable();
    follows.dedup();
    let mut lost = Vec::new();
    if !follows.is_empty() {
        lost.extend(rules.lost.iter().map(|lost| lost.path.clone()));
    }
    Ok(Sends {
        follows,
        rules: lost,
    })
}

/// Drops the lost rules that git still goes by, as the index has them where a sparse checkout has no
/// file. `unsaved` is how the folder differs from the branch.
fn really_lost(rules: Option<OldRules>, unsaved: &[Change]) -> Option<OldRules> {
    let mut rules = rules?;
    let gone = |path: &Vec<u8>| unsaved.iter().any(|c| c.path == *path && is_gone(c));
    rules.lost.retain(|lost| lost.committed || gone(&lost.path));
    Some(rules).filter(|rules| !rules.lost.is_empty())
}

/// Fails with `FlaggedRules` when a lost `.gitignore` that git was told not to look at kept any of the
/// files `new` here. Git goes on without its rules, but would neither save its loss nor bring it
/// back, so neither answer could end a question. `unsaved` is how the folder differs from the
/// branch.
fn refuse_flagged(
    dir: &Path,
    rules: &OldRules,
    unsaved: &[Change],
    new: &[&[u8]],
    opts: &GitOptions,
) -> Result<(), SyncError> {
    let seen = |path: &[u8]| unsaved.iter().any(|c| c.path == path && is_gone(c));
    let unseen = |path: &[u8], committed| !committed && !seen(path);
    if new.is_empty() || !rules.lost.iter().any(|l| unseen(&l.path, l.committed)) {
        return Ok(());
    }
    let flags = flags(dir, opts)?;
    let mut stuck = Vec::new();
    for lost in rules.lost.iter().filter(|l| unseen(&l.path, l.committed)) {
        let (sparse, unwatched) = (
            flags.sparse.contains(&lost.path),
            flags.unwatched.contains(&lost.path),
        );
        // Git reads the rules of a file that a sparse checkout left out from the index.
        let still_works = sparse && spot(dir, &lost.path)? == Spot::Missing;
        if (sparse || unwatched) && !still_works {
            stuck.push((lost.path.as_slice(), unwatched, sparse));
        }
    }
    let is_stuck = |path: &[u8]| stuck.iter().any(|(stuck, ..)| *stuck == path);
    let mut follows = rules.kept(dir, new, |lost| is_stuck(&lost.path), opts)?;
    if follows.is_empty() {
        return Ok(());
    }
    follows.sort_unstable();
    let mut flags = Vec::new();
    let mut commands = Vec::new();
    for (name, has) in [
        (
            "assume-unchanged",
            stuck.iter().map(|s| s.1).collect::<Vec<_>>(),
        ),
        ("skip-worktree", stuck.iter().map(|s| s.2).collect()),
    ] {
        let flagged = stuck.iter().zip(has).filter(|(_, has)| *has);
        let before = commands.len();
        commands.extend(flagged.map(|((path, ..), _)| unflag(name, &lossy(path))));
        if commands.len() > before {
            flags.push(name);
        }
    }
    Err(SyncError::FlaggedRules {
        rules: stuck.iter().map(|(path, ..)| lossy(path)).collect(),
        flags,
        follows: follows.iter().map(|path| lossy(path)).collect(),
        // Half of the commands would not do.
        commands: commands
            .into_iter()
            .collect::<Option<_>>()
            .unwrap_or_default(),
    })
}

/// The command that takes `flag` off the file at `path`, `None` for a path that no quotes make safe
/// in every shell.
fn unflag(flag: &str, path: &str) -> Option<String> {
    let plain = |c: char| c.is_alphanumeric() || "_./-".contains(c);
    let name = if path.chars().all(plain) {
        path.to_owned()
    } else if path.chars().all(|c| c == ' ' || plain(c)) {
        format!("\"{path}\"")
    } else {
        return None;
    };
    Some(format!("git update-index --no-{flag} {name}"))
}

/// Fails with `Unconfirmed` when a save, together with the unsent commits, would leave many of the
/// team's files deleted or empty, or its `.gitignore`, or one that a rule keeps here under the new
/// name of its connection, or would send a file that a lost `.gitignore`
/// kept here, unless the options carry the yes, and with `FlaggedRules` where no answer could settle
/// that. `head` is the branch's tip and holds `held`. Touches neither the index nor the folder, and
/// stores nothing of a new file that rules hide. Returns the lost rules with what may go without them.
pub(super) fn before_save(
    binding: &Binding,
    head: &str,
    held: &[Held],
    opts: &GitOptions,
) -> Result<Looked, SyncError> {
    let dir = binding.dir.as_path();
    let Some(since) = Since::new(binding, head, opts)? else {
        return Ok(Looked::default());
    };
    // Counting a file too many is fine here: an ordinary sync has to get by without more calls.
    let files = || held.iter().filter(|h| !h.is_repository());
    let mut holds = per_folder(files().map(|h| h.path.as_slice()));
    let mut away: HashSet<&[u8]> = files()
        .filter(|h| counts(&h.path, h.empty))
        .filter(|h| match left(dir, &h.path) {
            Left::Nothing => true,
            Left::Empty => !h.empty,
            Left::Something => false,
        })
        .map(|h| h.path.as_slice())
        .collect();
    for c in &since.unsent {
        let count = per_folder([c.path.as_slice()]);
        for (all, n) in holds.iter_mut().zip(count) {
            match (is_file(c.old.as_ref()), is_file(c.new.as_ref())) {
                (true, false) => *all += n,
                (false, true) => *all = all.saturating_sub(n),
                _ => {}
            }
        }
        if is_file(c.old.as_ref()) && is_gone(c) {
            away.insert(&c.path);
        }
    }
    let away: Vec<&[u8]> = away.into_iter().collect();
    if !is_much(&away, holds) && !away.iter().any(|path| is_rules(path)) {
        let note = if away.is_empty() {
            None
        } else {
            Some(read(dir, opts)?)
        };
        if !note.is_some_and(|note| away.iter().any(|path| note.has_left(path))) {
            return Ok(Looked {
                agreed: None,
                stuck: Some(Vec::new()),
            });
        }
    }

    let rules = OldRules::lost(dir, head, &since.base, opts)?;
    let disk = on_disk_now(dir, head, rules.as_ref(), opts)?;
    let now = changes(dir, &since.base, &disk.tree, opts)?;
    let unsaved = since.unsaved(dir, head, &disk.tree, &now, opts)?;
    let theirs = since.theirs(dir, opts)?;
    if let Some(rules) = &rules {
        let mut new = going(dir, &since, &now, &theirs);
        new.extend(disk.freed.iter().map(Vec::as_slice));
        refuse_flagged(dir, rules, &unsaved, &new, opts)?;
    }
    let rules = really_lost(rules, &unsaved);
    let sends = match &rules {
        Some(rules) => sends(dir, &since, &now, &theirs, (rules, disk.freed), opts)?,
        None => Sends::default(),
    };
    let stuck = disk.stuck;
    let (gone, _) = missing(dir, &since, &now, &theirs, &sends.follows, &stuck);
    let loses = is_much(&counted(gone.iter().copied()), holds)
        && !gone.iter().all(|c| team_deleted(&theirs, &c.path));
    // However few they are: the user moved the file and never chose to delete it for the team.
    let hides = gone
        .iter()
        .any(|c| !theirs.contains_key(&c.path) && stuck.iter().any(|stuck| stuck.from == c.path));
    if loses || hides || !sends.follows.is_empty() {
        let (others, deletes): (Vec<&Change>, Vec<&Change>) =
            gone.into_iter().partition(|c| theirs.contains_key(&c.path));
        confirm(&deletes, &others, rules.as_ref(), &sends, &stuck, opts)?;
    }
    let follows = sends.follows;
    Ok(Looked {
        agreed: rules.map(|rules| Agreed { rules, follows }),
        stuck: Some(stuck),
    })
}

/// The question the next save would ask, without the repository lock: `None` when it would ask
/// nothing. Adds at most loose objects to git's folder. Fails with `UnderWay` when a sync has the
/// folder in its hands, and as a save would where that refuses before it asks.
pub(crate) fn open_question(
    binding: &Binding,
    opts: &GitOptions,
) -> Result<Option<TeamDeletes>, SyncError> {
    let dir = binding.dir.as_path();
    let at_rest = || match recorded(dir, opts)? {
        Some(_) => Err(SyncError::UnderWay),
        None => rev(dir, "HEAD", opts),
    };
    let Some(head) = at_rest()? else {
        return Ok(None);
    };
    let asked = ensure_on_branch(binding, opts)
        .and_then(|()| held(dir, &head, &WORKSPACE_PATHS, opts))
        .and_then(|held| {
            check_shapes(dir, &held)?;
            before_save(binding, &head, &held, opts)
        });
    // Whatever was found in a folder that changed meanwhile says nothing.
    if at_rest()?.as_ref() != Some(&head) {
        return Err(SyncError::UnderWay);
    }
    match asked {
        Ok(_) => Ok(None),
        Err(SyncError::Unconfirmed { deletes, .. }) => Ok(Some(deletes)),
        Err(e) => Err(e),
    }
}

/// The same question right before commit `commit` is sent to the team, whose tip is `tips.onto`:
/// files may have vanished while the save ran, or the team may have changed some of those confirmed.
pub(crate) fn before_push(
    binding: &Binding,
    tips: &Tips,
    commit: &str,
    opts: &GitOptions,
) -> Result<(), SyncError> {
    let (dir, onto) = (binding.dir.as_path(), tips.onto.as_str());
    let all = changes(dir, onto, commit, opts)?;
    let lost = all.iter().filter_map(|c| {
        let old = c.old.as_ref().filter(|old| !old.repository)?;
        let rules = is_synced(&c.path) && is_rules(&c.path) && !is_empty_id(&old.id);
        (rules && is_gone(c)).then(|| (c.path.as_slice(), old.id.as_str(), c.is_emptied()))
    });
    let lost: Vec<_> = lost.collect();
    let rules = if lost.is_empty() {
        None
    } else {
        Some(OldRules::of(dir, lost, opts)?)
    };
    let mut sends = Sends::default();
    if let Some(rules) = &rules {
        let new = new_paths(&all, |_| true);
        sends.follows = rules.kept(dir, &new, |_| true, opts)?;
        sends.follows.sort_unstable();
        if !sends.follows.is_empty() {
            sends.rules = rules.lost.iter().map(|lost| lost.path.clone()).collect();
        }
    }
    // As in the question before the save, a private file stands for none that is missing, or a yes to
    // that would be none to this. Only the yes knows of those that rules kept here which the team
    // never had.
    let agreed = opts.delete.as_ref().map(|yes| &yes.sends.follows[..]);
    let private = |path: &[u8]| has(&sends.follows, path) || has(agreed.unwrap_or_default(), path);
    let gone = all.iter().filter(|c| is_gone(c)).collect();
    let stuck = opts.delete.as_ref().map(|yes| &yes.stuck[..]);
    let added = &mut added(&all, |path| !private(path));
    let gone = unmoved(gone, added, stuck.unwrap_or_default());
    let files = counted(gone.iter().copied());
    // An empty folder is the easiest to delete much of.
    let mut loses = is_much(&files, [0; 2]);
    if loses {
        let held = held(dir, onto, &FOLDERS, opts)?;
        let held = held.iter().filter(|h| !h.is_repository());
        loses = is_much(&files, per_folder(held.map(|h| h.path.as_slice())));
    }
    if !loses && sends.follows.is_empty() {
        return Ok(());
    }
    confirm(&gone, &[], rules.as_ref(), &sends, &[], opts)
}

/// Fails with the question unless the options answer it with yes. That covers the files it named, as
/// the team had them, whether they are gone or empty by now, and no more of `follows` than it named.
fn confirm(
    deletes: &[&Change],
    others: &[&Change],
    rules: Option<&OldRules>,
    sends: &Sends,
    stuck: &[Stuck],
    opts: &GitOptions,
) -> Result<(), SyncError> {
    let lost = |stuck: &&Stuck| deletes.iter().any(|c| c.path == stuck.from);
    let stuck = stuck.iter().filter(lost).cloned().collect();
    let id = |c: &Change| {
        c.old
            .as_ref()
            .map_or_else(String::new, |old| old.id.clone())
    };
    let emptied = deletes.iter().chain(others).filter(|c| c.is_emptied());
    let mut emptied: BTreeSet<Vec<u8>> = emptied.map(|c| c.path.clone()).collect();
    if let Some(rules) = rules.filter(|_| !sends.follows.is_empty()) {
        let empty = rules.lost.iter().filter(|lost| lost.empty);
        emptied.extend(empty.map(|lost| lost.path.clone()));
    }
    let deletes = TeamDeletes {
        deletes: deletes.iter().map(|c| (c.path.clone(), id(c))).collect(),
        others: others.iter().map(|c| c.path.clone()).collect(),
        emptied,
        sends: Box::new(sends.clone()),
        stuck,
    };
    if let Some(yes) = &opts.delete
        && yes.deletes == deletes.deletes
        && sends
            .follows
            .iter()
            .all(|path| yes.sends.follows.contains(path))
    {
        return Ok(());
    }
    Err(SyncError::Unconfirmed {
        deletes,
        conflicts: Vec::new(),
    })
}

/// What [`team_bring_back`](crate::team_bring_back) did.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct BroughtBack {
    /// The files that are back, relative to the workspace, `/`-separated and sorted.
    pub paths: Vec<String>,
    /// The user's own files that were saved for the team but not sent yet, and that stay on this
    /// machine after all, as the `.gitignore` that hides them is back. In the same form.
    pub kept_here: Vec<String>,
}

impl BroughtBack {
    /// What to tell of [`kept_here`](BroughtBack::kept_here), if there are any.
    pub(crate) fn note(&self) -> Option<String> {
        let named = few(&self.kept_here);
        match self.kept_here.len() {
            0 => None,
            1 => Some(format!(
                "{named} was saved for the team but not sent. It stays on this machine, as \
                 {GITIGNORE} is back."
            )),
            n => Some(format!(
                "{n} files were saved for the team but not sent: {named}. They stay on this \
                 machine, as {GITIGNORE} is back."
            )),
        }
    }
}

/// Puts every missing file back, and the text of every one that is empty here, under the repository
/// lock: as the branch holds it, or, when an unsent commit took it away, as it and the team last
/// both had it, so that a pull still merges what the team did since. Such a file stays gone when the
/// team, as last fetched, deleted it too, but for a `.gitignore` that kept files here: those would go
/// otherwise. Where an unsent commit took a `.gitignore` away, the new files it hides leave the
/// unsent commits as well and stay in the folder, or come back there first.
///
/// With anything in the way it refuses with `BackBlocked` and changes nothing, but for two cases.
/// Where the branch has a folder in place of a missing file, or the other way round, and that is
/// missing too, everything else comes back first and is then in the way itself. A file written to
/// while this runs stays, and is named once the others are back. Edits elsewhere stay unsaved.
/// Stopped halfway, it is as if never begun, or the next sync finishes it.
pub(crate) fn bring_back(binding: &Binding, opts: &GitOptions) -> Result<BroughtBack, SyncError> {
    let nothing = BroughtBack {
        paths: Vec::new(),
        kept_here: Vec::new(),
    };
    let dir = binding.dir.as_path();
    let _lock = repo_lock(dir, opts)?;
    ensure_on_branch(binding, opts)?;
    undo_landing(dir, opts)?;
    let Some(head) = rev(dir, "HEAD", opts)? else {
        return Ok(nothing);
    };
    let since = Since::new(binding, &head, opts)?.unwrap_or_else(|| Since {
        base: head.clone(),
        tip: head.clone(),
        unsent: Vec::new(),
    });
    let rules = OldRules::lost(dir, &head, &since.base, opts)?;
    let disk = on_disk_now(dir, &head, rules.as_ref(), opts)?;
    let tree = disk.tree;
    let now = changes(dir, &since.base, &tree, opts)?;
    let theirs = since.theirs(dir, opts)?;
    let unsaved = since.unsaved(dir, &head, &tree, &now, opts)?;
    let rules = really_lost(rules, &unsaved);
    let (mut private, mut follows) = (Vec::new(), Vec::new());
    if let Some(rules) = &rules {
        // A save after a yes took these into the branch, and with the rules back they are to stay
        // here again.
        let unsent = new_paths(&since.unsent, |_| true);
        private = rules.kept(dir, &unsent, |lost| lost.committed, opts)?;
        follows = sends(dir, &since, &now, &theirs, (rules, disk.freed), opts)?.follows;
    }
    let (gone, added) = missing(dir, &since, &now, &theirs, &follows, &disk.stuck);
    // Those the branch lacks as well come from the base.
    let lacks = since.unsent.iter().filter(|c| is_gone(c));
    let lacks: HashSet<&[u8]> = lacks.map(|c| c.path.as_slice()).collect();
    let (mut team, mut mine): (Vec<&[u8]>, Vec<&[u8]>) = gone
        .iter()
        .map(|c| c.path.as_slice())
        .partition(|path| lacks.contains(path));
    team.retain(|path| !team_deleted(&theirs, path));
    // Even the rules the team has no more: without them the question would not end.
    let all = !follows.is_empty() || !private.is_empty();
    for lost in rules.iter().filter(|_| all).flat_map(|rules| &rules.lost) {
        let side = if lost.committed { &mut team } else { &mut mine };
        if !side.contains(&lost.path.as_slice()) {
            side.push(&lost.path);
        }
    }
    let private: Vec<&[u8]> = private.iter().map(Vec::as_slice).collect();
    if since.base != head {
        let known: HashSet<&[u8]> = mine.iter().chain(&private).copied().collect();
        let more = only_mine(&unsaved, &now, &gone, added).into_iter();
        mine.extend(more.filter(|path| !known.contains(path)));
    }
    // Of the private ones only the branch has the text of those that are gone or empty by now.
    let mut texts: Vec<&[u8]> = unsaved
        .iter()
        .filter(|c| is_gone(c) && left(dir, &c.path) != Left::Something)
        .map(|c| c.path.as_slice())
        .collect();
    texts.retain(|path| private.contains(path));
    let mut back = [mine.as_slice(), team.as_slice()].concat();
    if back.is_empty() {
        return Ok(nothing);
    }
    back.sort_unstable();
    // Only what the tree has empty: by that the record tells such a file from the user's.
    let emptied = now.iter().chain(&unsaved).filter(|c| c.is_emptied());
    let emptied: HashSet<&[u8]> = emptied.map(|c| c.path.as_slice()).collect();
    blocked(
        dir,
        &[back.as_slice(), &texts].concat(),
        &emptied,
        Vec::new(),
    )?;
    let held = Spots::new(mine.iter().copied());
    let (crossed, team): (Vec<&[u8]>, Vec<&[u8]>) =
        team.into_iter().partition(|path| held.cross(path));
    back.retain(|path| !crossed.contains(path));

    // From here on this goes as a landing that was cut off while it deleted the files: undoing one
    // of those writes what is missing, never over anything, and can be taken up again.
    let opts = &steady(opts);
    let scratch = private_folder()?;
    let aside = &opts.aside(&scratch);
    let commit = |parent: &str, opts: &GitOptions| -> Result<String, SyncError> {
        let tree = local(&["write-tree"], dir, aside)?;
        let tree = String::from_utf8_lossy(&tree);
        let commit = ["commit-tree", tree.trim(), "-p", parent, "-m", SAVE_MESSAGE];
        let made = local(&commit, dir, opts)?;
        Ok(String::from_utf8_lossy(&made).trim().to_owned())
    };
    let take = |from: &str, paths: &[&[u8]]| -> Result<(), SyncError> {
        let list = pathspec_file(paths.iter().copied())?;
        local(&with_paths(&["reset", "-q", from], &list), dir, aside).map(drop)
    };
    local(&["read-tree", &head], dir, aside)?;
    if !texts.is_empty() {
        // First of all and on its own: the branch lets go of these texts only once they are here.
        take(&tree, &texts)?;
        let without = commit(&head, &nobody(opts))?;
        begin(binding, &head, &without, opts)?;
        let stayed = take_back(dir, opts)?;
        let stayed = stayed.iter().map(|path| lossy(path)).collect();
        blocked(dir, &[], &HashSet::new(), stayed)?;
        take(&head, &texts)?;
    }
    let from_base = [team.as_slice(), private.as_slice()].concat();
    let whole = if from_base.is_empty() {
        head.clone()
    } else {
        take(&since.base, &from_base)?;
        commit(&head, &with_identity(binding, opts)?)?
    };
    if !private.is_empty() {
        // Before the branch moves: left in the index, they would count as added by hand.
        let list = pathspec_file(private.iter().copied())?;
        let reset = with_paths(&["reset", "-q", &since.base], &list);
        local(&reset, dir, opts)?;
    }
    // What is on disk now has none of them.
    take(&tree, &back)?;
    let without = commit(&whole, &nobody(opts))?;
    let record = begin(binding, &whole, &without, opts)?;
    if whole != head {
        let branch = format!("refs/heads/{}", binding.branch);
        let why = "dbento: bring files back";
        let step = ["update-ref", "-m", why, &branch, &whole, &head];
        if let Err(e) = local(&step, dir, opts) {
            let _ = forget(dir, &record, opts);
            let refused = matches!(e, SyncError::Git(GitError::Failed { .. }));
            let moved = refused && rev(dir, &branch, opts)?.as_ref() != Some(&head);
            return Err(if moved { SyncError::Moving } else { e });
        }
    }
    let stayed = take_back(dir, opts)?;
    let stayed = stayed.iter().map(|path| lossy(path)).collect();
    // Their moves have ended, or deleting one of them now would ask again.
    note_back(dir, opts);
    blocked(dir, &crossed, &HashSet::new(), stayed)?;
    back.extend(texts);
    back.sort_unstable();
    Ok(BroughtBack {
        paths: back.into_iter().map(lossy).collect(),
        kept_here: private.into_iter().map(lossy).collect(),
    })
}

/// The missing files of which only the branch has this version. `unsaved` is how the folder differs
/// from the branch and `now` how from the base, against which it lacks `gone`; `added` is what stands
/// for none of those.
fn only_mine<'a>(
    unsaved: &'a [Change],
    now: &[Change],
    gone: &[&Change],
    mut added: Vec<&Change>,
) -> Vec<&'a [u8]> {
    let gone: HashSet<&[u8]> = gone.iter().map(|c| c.path.as_slice()).collect();
    let now: HashMap<&[u8], &Change> = now.iter().map(|c| (c.path.as_slice(), c)).collect();
    let mine = unsaved.iter().filter(|c| {
        let path = c.path.as_slice();
        // One that moved as the base has it is there under its new name.
        let moved = now.get(path).is_some_and(|b| b.old == c.old);
        is_synced(path) && is_gone(c) && !gone.contains(path) && !moved
    });
    let mine = unmoved(mine.collect(), &mut added, &[]);
    mine.into_iter().map(|c| c.path.as_slice()).collect()
}

/// Fails with `BackBlocked` when anything stands where the files `back` are to be written, naming
/// `paths` as well. A file of 0 bytes at one of `emptied` is not in the way.
fn blocked(
    dir: &Path,
    back: &[&[u8]],
    emptied: &HashSet<&[u8]>,
    mut paths: Vec<String>,
) -> Result<(), SyncError> {
    for path in back {
        paths.extend(in_the_way(dir, path, emptied.contains(path))?);
    }
    if paths.is_empty() {
        return Ok(());
    }
    paths.sort_unstable();
    paths.dedup();
    Err(SyncError::BackBlocked { paths })
}

/// What stands where a file is to be written at `path`: something there, something other than a
/// folder above it, or a log that would be taken for that of a database there. When it is `emptied`,
/// a file of 0 bytes there is what gets replaced.
fn in_the_way(dir: &Path, path: &[u8], emptied: bool) -> io::Result<Vec<String>> {
    for (_, folder) in folders_of(path) {
        match spot(dir, folder)? {
            Spot::Folder => {}
            Spot::Missing => return Ok(Vec::new()),
            Spot::File | Spot::Other => return Ok(vec![lossy(folder)]),
        }
    }
    let mut found = Vec::new();
    let logs = LOGS.map(|ending| [path, ending].concat());
    let replaced = emptied && left(dir, path) == Left::Empty;
    let file = (!replaced).then_some(path);
    for path in file.into_iter().chain(logs.iter().map(Vec::as_slice)) {
        if spot(dir, path)? != Spot::Missing {
            found.push(lossy(path));
        }
    }
    Ok(found)
}

fn lossy(path: &[u8]) -> String {
    String::from_utf8_lossy(path).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn how_many_files_ask_depends_on_how_many_the_folder_holds() {
        for (holds, silent) in [
            (1, 1),
            (2, 1),
            (3, 1),
            (4, 1),
            (5, 2),
            (7, 3),
            (8, 3),
            (9, 4),
            (10, 4),
            (100, 4),
        ] {
            for root in FOLDERS {
                let all: Vec<String> = (0..holds).map(|n| format!("{root}/{n}.sql")).collect();
                let all: Vec<&[u8]> = all.iter().map(String::as_bytes).collect();
                let count = per_folder(all.iter().copied());
                assert!(!is_much(&all[..silent], count), "{silent} of {holds}");
                if let Some(more) = all.get(..=silent) {
                    assert!(is_much(more, count), "{} of {holds}", silent + 1);
                }
            }
        }
        assert!(is_much(&[TOML], [100, 100]));
        let both: [&[u8]; 5] = [
            b"queries/1",
            b"queries/2",
            b"queries/3",
            b"snippets/1",
            b"snippets/2",
        ];
        assert!(!is_much(&both[..4], [100, 100]));
        assert!(is_much(&both, [100, 100]), "both folders add up");
        assert!(!is_much(&[b"notes/1", b"notes/2"], [0, 0]));
        assert!(is_much(&[b".gitignore"], [100, 100]));
        assert!(!counts(b".gitignore", true), "without rules none are lost");
    }

    #[test]
    fn the_question_reads_well_whatever_is_lost() {
        const RULES: &str = ".gitignore";
        const SQL: [&str; 5] = ["q/a", "q/b", "q/c", "q/d", "q/e"];
        const OWN: [&str; 4] = ["p/1", "p/2", "p/3", "p/4"];
        // What is lost, what the team changed since, which of both are empty, what follows, and the
        // text.
        type Case<'a> = (
            &'a [&'a str],
            &'a [&'a str],
            &'a [&'a str],
            &'a [&'a str],
            &'a str,
        );
        let toml = "dbento.toml";
        let cases: [Case<'_>; 26] = [
            (
                &[SQL[0]],
                &[],
                &[],
                &[],
                "Syncing would delete q/a for the whole team. Nothing was sent. Delete it for \
                 everyone, or bring it back?",
            ),
            (
                &SQL[..3],
                &[],
                &[],
                &[],
                "Syncing would delete 3 files for the whole team: q/a, q/b, q/c. Nothing was \
                 sent. Delete them for everyone, or bring them back?",
            ),
            (
                &[toml],
                &[],
                &[],
                &[],
                "Syncing would delete dbento.toml for the whole team. Without dbento.toml the \
                 team cannot open this workspace. Nothing was sent. Delete it for everyone, or \
                 bring it back?",
            ),
            (
                &[toml],
                &[],
                &[toml],
                &[],
                "dbento.toml is empty here, and syncing would empty it for the whole team. With \
                 an empty dbento.toml the team cannot open this workspace. Nothing was sent. \
                 Empty it for everyone, or bring its text back?",
            ),
            (
                &SQL,
                &[],
                &SQL,
                &[],
                "5 files are empty here, and syncing would empty them for the whole team: q/a, \
                 q/b, q/c and 2 more. Nothing was sent. Empty them for everyone, or bring their \
                 text back?",
            ),
            (
                &SQL,
                &[],
                &SQL[3..],
                &[],
                "Syncing would delete 3 files and empty 2 for the whole team: q/a, q/b, q/c and \
                 2 more. Nothing was sent. Sync anyway, or bring them back?",
            ),
            (
                &SQL[..2],
                &[],
                &SQL[..1],
                &[],
                "Syncing would delete 1 file and empty 1 for the whole team: q/a, q/b. Nothing \
                 was sent. Sync anyway, or bring them back?",
            ),
            (
                &[toml, SQL[0]],
                &[],
                &[toml],
                &[],
                "Syncing would delete 1 file and empty 1 for the whole team: dbento.toml, q/a. \
                 With an empty dbento.toml the team cannot open this workspace. Nothing was \
                 sent. Sync anyway, or bring them back?",
            ),
            (
                &[RULES],
                &[],
                &[],
                &[],
                ".gitignore is gone here, and syncing would remove its rules for the whole \
                 team. Nothing was sent. Sync anyway, or bring it back?",
            ),
            (
                &[RULES],
                &[],
                &[RULES],
                &[],
                ".gitignore is empty here, and syncing would remove its rules for the whole \
                 team. Nothing was sent. Sync anyway, or bring it back?",
            ),
            (
                &[RULES],
                &[],
                &[],
                &OWN[..1],
                ".gitignore is gone here, and syncing would remove its rules for the whole \
                 team. p/1, which it kept on this machine, would be sent too. Nothing was sent. \
                 Sync anyway, or bring it back?",
            ),
            (
                &[RULES],
                &[],
                &[RULES],
                &OWN,
                ".gitignore is empty here, and syncing would remove its rules for the whole \
                 team. 4 files it kept on this machine would be sent too: p/1, p/2, p/3 and 1 \
                 more. Nothing was sent. Sync anyway, or bring it back?",
            ),
            (
                &[RULES, SQL[0]],
                &[],
                &[],
                &[],
                "Syncing would delete 2 files for the whole team: .gitignore, q/a. Without \
                 .gitignore its rules are gone for the whole team. Nothing was sent. Delete \
                 them for everyone, or bring them back?",
            ),
            (
                &[RULES, SQL[0]],
                &[],
                &[],
                &OWN[..2],
                "Syncing would delete 2 files for the whole team: .gitignore, q/a. Without \
                 .gitignore its rules are gone for the whole team. 2 files it kept on this \
                 machine would be sent too: p/1, p/2. Nothing was sent. Sync anyway, or bring \
                 them back?",
            ),
            (
                &[RULES, SQL[0]],
                &[],
                &[RULES, SQL[0]],
                &[],
                "2 files are empty here, and syncing would empty them for the whole team: \
                 .gitignore, q/a. With an empty .gitignore its rules are gone for the whole \
                 team. Nothing was sent. Empty them for everyone, or bring their text back?",
            ),
            (
                &[RULES, SQL[0]],
                &[],
                &[RULES, SQL[0]],
                &OWN[..1],
                "2 files are empty here, and syncing would empty them for the whole team: \
                 .gitignore, q/a. With an empty .gitignore its rules are gone for the whole \
                 team. p/1, which it kept on this machine, would be sent too. Nothing was sent. \
                 Sync anyway, or bring their text back?",
            ),
            (
                &[RULES, toml],
                &[],
                &[RULES],
                &[],
                "Syncing would delete 1 file and empty 1 for the whole team: .gitignore, \
                 dbento.toml. Without dbento.toml the team cannot open this workspace. With an \
                 empty .gitignore its rules are gone for the whole team. Nothing was sent. Sync \
                 anyway, or bring them back?",
            ),
            (
                &[],
                &SQL[..1],
                &[],
                &[],
                "q/a is missing here. The team changed or deleted it since, so syncing deletes \
                 nothing and keeps the team's version. Nothing was sent. Sync anyway, or bring \
                 the file back?",
            ),
            (
                &[],
                &SQL[..1],
                &SQL[..1],
                &[],
                "q/a is empty here. The team changed or deleted it since, so syncing takes \
                 nothing from the team and keeps the team's version. Nothing was sent. Sync \
                 anyway, or bring the file back?",
            ),
            (
                &[],
                &SQL[..3],
                &SQL[..1],
                &[],
                "3 files are missing or empty here. The team changed or deleted them since, so \
                 syncing takes nothing from the team and keeps the team's versions. Nothing was \
                 sent. Sync anyway, or bring the files back?",
            ),
            (
                &[],
                &[RULES],
                &[],
                &OWN[..2],
                ".gitignore is missing here. The team changed or deleted it since, so syncing \
                 deletes nothing and keeps the team's version. 2 files .gitignore kept on this \
                 machine would be sent too: p/1, p/2. Nothing was sent. Sync anyway, or bring \
                 the file back?",
            ),
            (
                &SQL[..1],
                &SQL[1..3],
                &[],
                &[],
                "3 files are missing here. Syncing would delete q/a for the whole team. The \
                 other 2 were changed or deleted by the team and stay as the team has them. \
                 Nothing was sent. Delete it for everyone, or bring the files back?",
            ),
            (
                &SQL[..1],
                &SQL[1..2],
                &SQL[..2],
                &[],
                "2 files are empty here. Syncing would empty q/a for the whole team. The other \
                 one was changed or deleted by the team and stays as the team has it. Nothing \
                 was sent. Empty it for everyone, or bring the files back?",
            ),
            (
                &SQL[..3],
                &SQL[3..],
                &SQL[1..],
                &[],
                "5 files are missing or empty here. Syncing would delete 1 file and empty 2 for \
                 the whole team: q/a, q/b, q/c. The other 2 were changed or deleted by the team \
                 and stay as the team has them. Nothing was sent. Sync anyway, or bring the \
                 files back?",
            ),
            (
                &[RULES],
                &SQL[..2],
                &[],
                &OWN[..1],
                "3 files are missing here. Syncing would delete .gitignore for the whole team. \
                 The other 2 were changed or deleted by the team and stay as the team has them. \
                 Without .gitignore its rules are gone for the whole team. p/1, which it kept \
                 on this machine, would be sent too. Nothing was sent. Sync anyway, or bring \
                 the files back?",
            ),
            (
                &[RULES, toml],
                &SQL[..1],
                &[RULES, toml],
                &[],
                "3 files are missing or empty here. Syncing would empty 2 files for the whole \
                 team: .gitignore, dbento.toml. With an empty dbento.toml the team cannot open \
                 this workspace. The other one was changed or deleted by the team and stays as \
                 the team has it. With an empty .gitignore its rules are gone for the whole \
                 team. Nothing was sent. Empty them for everyone, or bring the files back?",
            ),
        ];
        for (deletes, others, emptied, follows, says) in cases {
            let asked = TeamDeletes::for_tests(deletes, others).with(emptied, follows);
            assert_eq!(asked.to_string(), says);
            let yes = says.contains("Delete it for everyone") || says.contains("Delete them for");
            assert_eq!(asked.only_deletes(), yes, "{says}");
        }
    }

    #[test]
    fn the_question_names_the_lost_rules_whoever_had_them() {
        let asked = |deletes, others, rules: &[&str]| {
            TeamDeletes::for_tests(deletes, others)
                .with(&["q/.gitignore"], &["p/1"])
                .losing(rules)
        };
        for (asked, missing, says) in [
            (
                asked(&[], &[], &["q/.gitignore"]),
                1,
                "q/.gitignore is empty here. p/1, which it kept on this machine, would be sent. \
                 Nothing was sent. Sync anyway, or bring it back?",
            ),
            (
                asked(&[], &[], &[".gitignore", "q/.gitignore"]),
                2,
                "2 .gitignore files are gone or empty here. p/1, which .gitignore and \
                 q/.gitignore kept on this machine, would be sent. Nothing was sent. Sync anyway, \
                 or bring them back?",
            ),
            (
                asked(
                    &[".gitignore"],
                    &[],
                    &[".gitignore", "q/.gitignore", "s/.gitignore"],
                ),
                3,
                "Syncing would delete .gitignore for the whole team. Without .gitignore its rules \
                 are gone for the whole team. p/1, which .gitignore, q/.gitignore and s/.gitignore \
                 kept on this machine, would be sent too. Nothing was sent. Sync anyway, or bring \
                 them back?",
            ),
            (
                asked(&["q/a"], &[], &["q/.gitignore"]),
                2,
                "Syncing would delete q/a for the whole team. p/1, which q/.gitignore kept on this \
                 machine, would be sent too. Nothing was sent. Sync anyway, or bring them back?",
            ),
            (
                asked(&[], &["q/a"], &["q/.gitignore"]),
                2,
                "2 files are missing or empty here. What the team changed or deleted since stays as \
                 the team has it. p/1, which q/.gitignore kept on this machine, would be sent too. \
                 Nothing was sent. Sync anyway, or bring the files back?",
            ),
        ] {
            assert_eq!(asked.to_string(), says);
            assert_eq!(asked.missing(), missing, "{says}");
            assert!(!asked.only_deletes(), "{says}");
        }
    }

    #[test]
    fn the_question_says_where_files_are_that_a_rule_keeps_here_and_its_code_does_not() {
        use At::{Copy, Nothing, Other};
        let to = ["queries/scratch/a.sql", "queries/scratch/b.sql"];
        for (deletes, others, moved, says) in [
            (
                &["q/a"][..],
                &[][..],
                &[("q/a", to[0], Copy)][..],
                "Syncing would delete q/a for the whole team. It is now queries/scratch/a.sql, where \
                 a rule keeps it on this machine. To share it there, run git add -f on it, then \
                 sync. Nothing was sent. Delete it for everyone, or bring it back?",
            ),
            (
                &["q/a", "q/b"],
                &[],
                &[("q/a", to[0], Copy), ("q/b", to[1], Copy)],
                "Syncing would delete 2 files for the whole team: q/a, q/b. 2 of them moved to where \
                 a rule keeps them on this machine, such as queries/scratch/a.sql. To share those \
                 there, run git add -f on each, then sync. Nothing was sent. Delete them for \
                 everyone, or bring them back?",
            ),
            (
                &["q/a", "q/b"],
                &[],
                &[("q/b", to[1], Copy)],
                "Syncing would delete 2 files for the whole team: q/a, q/b. q/b is now \
                 queries/scratch/b.sql, where a rule keeps it on this machine. To share it there, \
                 run git add -f on it, then sync. Nothing was sent. Delete them for everyone, or \
                 bring them back?",
            ),
            (
                &["q/a"],
                &["q/c"],
                &[("q/a", to[0], Copy)],
                "2 files are missing here. Syncing would delete q/a for the whole team. The other \
                 one was changed or deleted by the team and stays as the team has it. q/a is now \
                 queries/scratch/a.sql, where a rule keeps it on this machine. To share it there, \
                 run git add -f on it, then sync. Nothing was sent. Delete it for everyone, or bring \
                 the files back?",
            ),
            (
                &["q/a"],
                &[],
                &[("q/a", to[0], Nothing)],
                "Syncing would delete q/a for the whole team. It had moved to \
                 queries/scratch/a.sql, where a rule kept it on this machine, and is no longer \
                 there. Nothing was sent. Delete it for everyone, or bring it back?",
            ),
            (
                &["q/a"],
                &[],
                &[("q/a", to[0], Other)],
                "Syncing would delete q/a for the whole team. It had moved to \
                 queries/scratch/a.sql, where a rule kept it on this machine. Nothing was sent. \
                 Delete it for everyone, or bring it back?",
            ),
            (
                &["q/a", "q/b"],
                &[],
                &[("q/a", to[0], Nothing), ("q/b", to[1], Nothing)],
                "Syncing would delete 2 files for the whole team: q/a, q/b. 2 of them had moved to \
                 where a rule kept them on this machine, such as queries/scratch/a.sql, and are no \
                 longer there. Nothing was sent. Delete them for everyone, or bring them back?",
            ),
            (
                &["q/a", "q/b"],
                &[],
                &[("q/a", to[0], Nothing), ("q/b", to[1], Other)],
                "Syncing would delete 2 files for the whole team: q/a, q/b. 2 of them had moved to \
                 where a rule kept them on this machine, such as queries/scratch/a.sql. Nothing was \
                 sent. Delete them for everyone, or bring them back?",
            ),
            (
                &["q/a", "q/b"],
                &[],
                &[("q/a", to[0], Copy), ("q/b", to[1], Nothing)],
                "Syncing would delete 2 files for the whole team: q/a, q/b. q/a is now \
                 queries/scratch/a.sql, where a rule keeps it on this machine. To share it there, \
                 run git add -f on it, then sync. q/b had moved to queries/scratch/b.sql, where a \
                 rule kept it on this machine, and is no longer there. Nothing was sent. Delete \
                 them for everyone, or bring them back?",
            ),
        ] {
            let plain = TeamDeletes::for_tests(deletes, others);
            let asked = plain.clone().moved(moved);
            assert_eq!(asked.to_string(), says);
            assert_eq!(asked.code(), plain.code());
            assert!(asked.only_deletes());
        }
    }

    #[test]
    fn the_code_stands_for_what_follows_too_and_not_for_how_a_file_was_lost() {
        let asked = || TeamDeletes::for_tests(&["q/a", "q/b"], &["q/c"]);
        let code = asked().code();
        assert_eq!(asked().with(&["q/a", "q/c"], &[]).code(), code);
        let one = asked().with(&[], &["p/1"]).code();
        let two = asked().with(&[], &["p/1", "p/2"]).code();
        assert!(code != one && one != two);
        let other = TeamDeletes::for_tests(&["q/a", "q/b"], &["q/c", "p/1"]).code();
        assert_ne!(one, other);
    }
    /// A command printed by an older version, or kept in a script, must still mean the same files.
    #[test]
    fn the_code_of_pure_deletes_is_pinned() {
        let code = |deletes, others| TeamDeletes::for_tests(deletes, others).code();
        assert_eq!(code(&["queries/a.sql", "queries/b.sql"], &[]), "175f0c3e");
        assert_eq!(code(&["queries/a.sql"], &["queries/c.sql"]), "4937de0e");
    }
}
