//! Settling one conflict. Nothing in the folder is replaced but the text the pull put there or one
//! the user agreed to by its code, and a call that stops anywhere loses no text.

use std::fs;
use std::io;
use std::path::{Component, Path};

use super::conflicts::{ConflictStore, Moving, Put, Saved, There, code_on_disk};
use super::flows::{Resolution, Settle, TeamResolveError};
use crate::git::{
    GitOptions, SyncError, folders_of, hold_on_disk, on_disk, repo_lock, stage, undo_landing,
};
use crate::paths::StatePaths;
use crate::{LandError, Landing, Over, refuse_database};

/// The files there can be only one of.
const ROOT_FILES: [&[u8]; 2] = [b"dbento.toml", b".gitignore"];

/// The moments of keeping mine at which another program may write or this one may stop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Step {
    /// The folder was looked at, and mine is written beside the file.
    Written,
    /// The file is out of the folder.
    Moved,
    /// The file that is out was still the one agreed to.
    Checked,
    /// Mine is in place.
    Landed,
    /// What was written to the old file since is saved.
    Looked,
    /// The old file is gone.
    Cleared,
}

/// Told each [`Step`]; an error stops the call there, as if the process had ended.
pub(super) type Steps<'a> = &'a mut dyn FnMut(Step) -> Result<(), TeamResolveError>;

/// Settles the version of `rel` in bound `folder` that `how` names, while holding the repository
/// lock, which is free again on return.
pub(crate) fn settle_path(
    paths: &StatePaths,
    folder: &Path,
    rel: &str,
    how: &Settle,
    opts: &GitOptions,
) -> Result<(), TeamResolveError> {
    settle_steps(paths, folder, rel, how, opts, &mut |_| Ok(()))
}

/// [`settle_path`], telling `steps` how far it is.
pub(super) fn settle_steps(
    paths: &StatePaths,
    folder: &Path,
    rel: &str,
    how: &Settle,
    opts: &GitOptions,
    steps: Steps<'_>,
) -> Result<(), TeamResolveError> {
    let rel = &as_git_spells(rel).ok_or_else(|| TeamResolveError::BadPath(rel.to_owned()))?;
    let git = |e: SyncError| TeamResolveError::Io(e.to_string());
    // Another sync may be rewriting this very file, so nothing is touched without the lock.
    let lock = match repo_lock(folder, opts) {
        Err(SyncError::Busy { .. }) => return Err(TeamResolveError::Busy),
        lock => lock.map_err(git)?,
    };
    let store = ConflictStore::at(paths, folder, lock.git_dir()).map_err(io_error)?;
    let saved = pick(&store, rel, how.copy.as_deref())?;
    // As a file, the commit id would only be sent to the team as one.
    if let Resolution::KeepMine | Resolution::KeepBoth = how.choice
        && let Some(moved) = store.submodule(&saved, opts).map_err(git)?
    {
        return Err(TeamResolveError::Submodule(moved));
    }
    let settling = Settling {
        store: &store,
        folder,
        rel,
        saved: &saved,
        opts,
    };
    let chosen = match how.choice {
        Resolution::TakeTheirs => None,
        Resolution::KeepMine => {
            // Half of a stopped pull is no text the user should be asked about.
            undo_landing(folder, opts).map_err(|e| {
                if let SyncError::PutBack { .. } = e {
                    TeamResolveError::PutBack(e.to_string())
                } else {
                    git(e)
                }
            })?;
            settling.keep_mine(how.replace.as_deref(), steps)?;
            (!saved.deleted).then(|| saved.path.clone())
        }
        Resolution::KeepBoth => Some(settling.keep_both()?),
    };
    // In a folder that was private it would pass for a file nobody has said anything about.
    if let Some(path) = chosen {
        stage(folder, &path, opts).map_err(git)?;
    }
    store.forget(&saved).map_err(io_error)
}

/// `rel` with one `/` between its names and no `.`; `None` when it does not lead to something
/// inside the folder.
pub(super) fn as_git_spells(rel: &str) -> Option<String> {
    let mut names = Vec::new();
    for part in Path::new(rel).components() {
        match part {
            Component::Normal(name) => names.push(name.to_str()?),
            Component::CurDir => {}
            Component::Prefix(_) | Component::RootDir | Component::ParentDir => return None,
        }
    }
    (!names.is_empty()).then(|| names.join("/"))
}

fn io_error(e: io::Error) -> TeamResolveError {
    TeamResolveError::Io(e.to_string())
}

/// The saved version of `rel` that `code` stands for, or the only one.
fn pick(store: &ConflictStore, rel: &str, code: Option<&str>) -> Result<Saved, TeamResolveError> {
    let (mut all, damaged) = store.saved().map_err(io_error)?;
    all.retain(|saved| String::from_utf8_lossy(&saved.path) == rel);
    let codes: Vec<String> = all.iter().map(Saved::code).collect();
    let at = match code {
        // It may be the one that cannot be read, so nobody can say that there is none.
        _ if all.is_empty() => {
            return Err(damaged.into_iter().next().map_or_else(
                || TeamResolveError::NoSavedCopy(rel.to_owned()),
                TeamResolveError::Io,
            ));
        }
        Some(code) => codes.iter().position(|c| c == code),
        None => (all.len() == 1).then_some(0),
    };
    match at {
        Some(at) => Ok(all.swap_remove(at)),
        None => Err(TeamResolveError::Several {
            path: rel.to_owned(),
            copies: all.iter().map(Saved::copy).collect(),
            codes,
        }),
    }
}

/// One conflict on its way to be settled.
struct Settling<'a> {
    store: &'a ConflictStore,
    folder: &'a Path,
    /// The path as shown.
    rel: &'a str,
    saved: &'a Saved,
    opts: &'a GitOptions,
}

impl Settling<'_> {
    /// Puts mine in the file's place, or deletes the file when mine is a delete.
    fn keep_mine(&self, replace: Option<&str>, steps: Steps<'_>) -> Result<(), TeamResolveError> {
        let target = on_disk(self.folder, &self.saved.path);
        self.real_folders()?;
        let there = self.look(&target)?;
        match &there {
            There::Nothing | There::Folder if self.saved.deleted => return Ok(()),
            There::Folder => return Err(self.folder_there()),
            There::File(sum) if !self.saved.deleted && *sum == self.saved.sum => return Ok(()),
            There::Nothing | There::File(_) | There::Link(_) => {}
            There::Other => {
                return Err(TeamResolveError::Io(format!(
                    "{} is not a regular file",
                    self.rel
                )));
            }
        }
        if let There::File(_) = there {
            refuse_database(&target).map_err(|e| self.kept(e))?;
        }
        let known = self.is_what_the_pull_put(&there)?;
        let agreed = |code: &str| replace == Some(code);
        if let Some(sum) = there.sum()
            && !known
            && !agreed(&code_on_disk(&self.saved.path, sum))
        {
            return Err(self.changed(sum));
        }
        // From here on only a text with this sum may go.
        let landing = if self.saved.deleted {
            None
        } else {
            Some(self.write_beside(&target, &there)?)
        };
        steps(Step::Written)?;
        self.real_folders()?;
        match there.sum() {
            Some(sum) => self.replace(&target, landing, sum, known, steps),
            None => match landing.map(Landing::land) {
                Some(Err(LandError::Exists { .. })) => Err(self.changed_now(&target, "")?),
                Some(landed) => landed.map_err(|e| self.kept(e)),
                None => Ok(()),
            },
        }
    }

    /// Takes the file at `target` out of the folder, sees that it still has the text `agreed`,
    /// puts mine there and only then deletes it.
    fn replace(
        &self,
        target: &Path,
        mut landing: Option<Landing>,
        agreed: &str,
        known: bool,
        steps: Steps<'_>,
    ) -> Result<(), TeamResolveError> {
        let mine = landing.is_some().then_some(self.saved.sum.as_str());
        let path = &self.saved.path;
        let moving = self.store.begin_move(path, agreed, known, mine);
        let moving = moving.map_err(io_error)?;
        let moved = match &mut landing {
            Some(landing) => landing.move_aside(&moving.file),
            None => self.move_deleted(target, &moving),
        };
        // Without one, somebody deleted it meanwhile, and there is nothing to look after.
        let gone = match moved {
            Ok(moved) => !moved,
            Err(e) => {
                moving.delete().map_err(io_error)?;
                return Err(self.kept(e));
            }
        };
        steps(Step::Moved)?;
        let is_agreed = || -> Result<bool, TeamResolveError> {
            let there = There::at(&moving.file).map_err(io_error)?;
            Ok(gone || there.sum() == Some(agreed))
        };
        if !is_agreed()? {
            self.store.end_move(&moving).map_err(io_error)?;
            return Err(self.changed_now(target, agreed)?);
        }
        steps(Step::Checked)?;
        let landed = match landing {
            Some(landing) => self.real_folders().and_then(|()| match landing.land() {
                Err(LandError::Exists { .. }) => Err(self.changed_now(target, agreed)?),
                landed => landed.map_err(|e| self.kept(e)),
            }),
            None => match self.look(target)? {
                There::Nothing => Ok(()),
                There::Folder | There::File(_) | There::Link(_) | There::Other => {
                    Err(self.changed_now(target, agreed)?)
                }
            },
        };
        if let Err(e) = landed {
            self.store.end_move(&moving).map_err(io_error)?;
            return Err(e);
        }
        steps(Step::Landed)?;
        // A program that still had the old file open may have written to it.
        if !is_agreed()? {
            let saved = self.store.add_moved(path, &moving.file);
            saved.map_err(io_error)?;
        }
        steps(Step::Looked)?;
        // Mine is safe only in the folder or in the store, so it stays there if a program has just
        // written over it.
        let there = self.look(target)?;
        if there.sum() != mine {
            self.store.end_move(&moving).map_err(io_error)?;
            return Err(self.changed_now(target, agreed)?);
        }
        moving.delete().map_err(io_error)?;
        steps(Step::Cleared)
    }

    /// [`Landing::move_aside`] for a delete, where nothing is to land.
    fn move_deleted(&self, target: &Path, moving: &Moving) -> Result<bool, LandError> {
        if !target.is_symlink() {
            refuse_database(target)?;
        }
        match fs::rename(target, &moving.file) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
            moved => moved.map(|()| true).map_err(|source| LandError::Io {
                path: target.to_owned(),
                source,
            }),
        }
    }

    /// Writes mine to a temporary file beside `target`, where `there` stands.
    fn write_beside(&self, target: &Path, there: &There) -> Result<Landing, TeamResolveError> {
        if let Some(folder) = target.parent() {
            fs::create_dir_all(folder).map_err(io_error)?;
        }
        let over = if *there == There::Nothing {
            Over::Nothing
        } else {
            Over::Writable
        };
        let landing = Landing::begin_unfollowed(target, over).map_err(|e| self.kept(e))?;
        self.write_mine(&landing)?;
        Ok(landing)
    }

    fn write_mine(&self, landing: &Landing) -> Result<(), TeamResolveError> {
        let mut mine = fs::File::open(&self.saved.file).map_err(io_error)?;
        io::copy(&mut mine, &mut landing.file())
            .map(drop)
            .map_err(|e| TeamResolveError::Io(format!("cannot write {}: {e}", self.rel)))
    }

    /// Saves mine under the first free name beside the file, or beside the first folder above it
    /// that is none any more. Returns the new path.
    fn keep_both(&self) -> Result<Vec<u8>, TeamResolveError> {
        let path = self.saved.path.as_slice();
        if self.saved.deleted || ROOT_FILES.contains(&path) {
            return Err(TeamResolveError::OnlyOne(self.rel.to_owned()));
        }
        let below = match self.no_folder()? {
            Some(no_folder) => {
                let above = parent(&no_folder);
                // Beside the workspace's own folders nothing is synced.
                if above.is_empty() {
                    return Err(self.not_a_folder(&no_folder));
                }
                above.to_vec()
            }
            None => parent(path).to_vec(),
        };
        for n in 1.. {
            let name = beside(path, &below, n);
            let target = on_disk(self.folder, &name);
            if target.symlink_metadata().is_ok() {
                continue;
            }
            let landing = self.write_beside(&target, &There::Nothing)?;
            self.real_folder(&below)?;
            match landing.land() {
                Err(LandError::Exists { .. }) => {}
                landed => return landed.map(|()| name).map_err(|e| self.kept(e)),
            }
        }
        Err(TeamResolveError::OnlyOne(self.rel.to_owned()))
    }

    /// Whether `there` is what the pull put at the path.
    fn is_what_the_pull_put(&self, there: &There) -> Result<bool, TeamResolveError> {
        let (Put::Id(put), There::File(_)) = (&self.saved.put, there) else {
            return Ok(false);
        };
        let file = (self.saved.path.as_slice(), put.as_str());
        let holds = hold_on_disk(self.folder, &[file], self.opts);
        Ok(holds.map_err(|e| TeamResolveError::Io(e.to_string()))? == [true])
    }

    fn look(&self, target: &Path) -> Result<There, TeamResolveError> {
        There::at(target).map_err(|source| {
            let path = target.to_owned();
            self.kept(LandError::Unchecked { path, source })
        })
    }

    /// The refusal over the text with `sum` in the folder.
    fn changed(&self, sum: &str) -> TeamResolveError {
        TeamResolveError::Changed {
            path: self.rel.to_owned(),
            code: code_on_disk(&self.saved.path, sum),
            copy: self.saved.copy(),
        }
    }

    /// The refusal over whatever is at `target` by now; `last` is the sum of the text that was
    /// there before, for when nothing is.
    fn changed_now(&self, target: &Path, last: &str) -> Result<TeamResolveError, TeamResolveError> {
        let there = self.look(target)?;
        Ok(if there == There::Folder && !self.saved.deleted {
            self.folder_there()
        } else {
            self.changed(there.sum().unwrap_or(last))
        })
    }

    fn folder_there(&self) -> TeamResolveError {
        TeamResolveError::FolderThere {
            path: self.rel.to_owned(),
        }
    }

    /// The first folder above the path that is something else by now.
    fn no_folder(&self) -> Result<Option<Vec<u8>>, TeamResolveError> {
        for (_, folder) in folders_of(&self.saved.path) {
            match on_disk(self.folder, folder).symlink_metadata() {
                Ok(meta) if !meta.is_dir() => return Ok(Some(folder.to_vec())),
                Ok(_) => {}
                // Nothing below a missing folder can be anything.
                Err(e) if e.kind() == io::ErrorKind::NotFound => break,
                Err(e) => return Err(io_error(e)),
            }
        }
        Ok(None)
    }

    /// Refuses when a folder above the path is a link, which may lead outside, or a file, which
    /// for a delete means that it is done.
    fn real_folders(&self) -> Result<(), TeamResolveError> {
        match self.no_folder()? {
            None => Ok(()),
            Some(folder) => {
                let linked = on_disk(self.folder, &folder).is_symlink();
                if self.saved.deleted && !linked {
                    return Ok(());
                }
                Err(self.not_a_folder(&folder))
            }
        }
    }

    /// Refuses when `folder`, which was one, or one above it is a link by now.
    fn real_folder(&self, folder: &[u8]) -> Result<(), TeamResolveError> {
        match self.no_folder()? {
            Some(no_folder) if folder.starts_with(&no_folder) => Err(self.not_a_folder(&no_folder)),
            _ => Ok(()),
        }
    }

    fn not_a_folder(&self, at: &[u8]) -> TeamResolveError {
        let shown = String::from_utf8_lossy(at).into_owned();
        if on_disk(self.folder, at).is_symlink() {
            return TeamResolveError::LinkedFolder(shown);
        }
        let above = parent(at);
        TeamResolveError::FileThere {
            both: (!above.is_empty()).then(|| lossy(&beside(&self.saved.path, above, 1))),
            path: self.rel.to_owned(),
            folder: shown,
        }
    }

    /// Why the file at the path was left alone. The name is git's, so "choose another" is no
    /// advice here.
    fn kept(&self, e: LandError) -> TeamResolveError {
        if let LandError::NotAFile { path } = &e
            && path.is_dir()
        {
            return self.folder_there();
        }
        if let LandError::Io { source, .. } = &e
            && source.kind() == io::ErrorKind::CrossesDevices
        {
            return TeamResolveError::Io(self.other_disk());
        }
        kept(e, self.rel)
    }

    fn other_disk(&self) -> String {
        let way = if self.saved.deleted {
            "Delete it yourself, then use theirs to close this conflict.".to_owned()
        } else {
            match second_name(self.rel) {
                Some(name) => format!("Use Keep both to save yours as {name}."),
                None => format!(
                    "Copy yours over it from {}, then use theirs to close this conflict.",
                    self.saved.file.display()
                ),
            }
        };
        format!(
            "{} cannot be replaced, as this folder's git data is on another disk. Nothing was \
             changed. {way}",
            self.rel
        )
    }
}

/// The folder `path` is in, empty for the workspace itself.
fn parent(path: &[u8]) -> &[u8] {
    let slash = path.iter().rposition(|&b| b == b'/');
    slash.map_or(&[], |at| &path[..at])
}

/// The `n`th name for a second version of `path` in the folder `below`, one above it:
/// `queries/d/m.sql` is `queries/d/m_mine.sql` in its own and `queries/d_m_mine_2.sql` in
/// `queries`.
fn beside(path: &[u8], below: &[u8], n: usize) -> Vec<u8> {
    let start = if below.is_empty() { 0 } else { below.len() + 1 };
    let name = if parent(path).is_empty() {
        0
    } else {
        parent(path).len() + 1
    };
    // A name that starts with a dot has its ending after the next one.
    let dot = path.iter().skip(name + 1).position(|&b| b == b'.');
    let end = dot.map_or(path.len(), |at| name + 1 + at);
    let mut made = path[..start].to_vec();
    made.extend(
        path[start..end]
            .iter()
            .map(|&b| if b == b'/' { b'_' } else { b }),
    );
    made.extend_from_slice(b"_mine");
    if n > 1 {
        made.extend(format!("_{n}").into_bytes());
    }
    made.extend_from_slice(&path[end..]);
    made
}

fn lossy(path: &[u8]) -> String {
    String::from_utf8_lossy(path).into_owned()
}

/// The first name Keep both tries for `rel`; `None` for a file there can be only one of.
pub(super) fn second_name(rel: &str) -> Option<String> {
    let path = rel.as_bytes();
    (!ROOT_FILES.contains(&path)).then(|| lossy(&beside(path, parent(path), 1)))
}

/// Why a landing left `rel` alone, in the words of a conflict.
fn kept(e: LandError, rel: &str) -> TeamResolveError {
    use TeamResolveError::{Database, Io};
    match e {
        LandError::Database { .. } => Database(format!("{rel} is a database file")),
        LandError::EmptyDatabase { .. } => {
            Database(format!("{rel} is empty and may be a new database"))
        }
        LandError::DatabasePart { database, .. } => {
            Database(format!("{rel} belongs to the database {database}"))
        }
        LandError::InUse { sidecar, .. } => Database(format!(
            "{rel} has a database's working file beside it ({sidecar}) and may be in use"
        )),
        LandError::Unchecked { source, .. } => {
            Database(format!("{rel} cannot be checked: {source}"))
        }
        LandError::NotAFile { .. } => Io(format!("{rel} is not a regular file")),
        LandError::ReadOnly { .. } => Io(format!(
            "{rel} is read-only; make it writable, then try again"
        )),
        LandError::Folder { source, .. } => {
            let advice = if source.kind() == io::ErrorKind::PermissionDenied {
                "; make it writable, then try again"
            } else {
                ""
            };
            Io(format!(
                "no file can be created in the folder of {rel}: {source}{advice}"
            ))
        }
        LandError::Io { source, .. } => Io(format!("cannot write {rel}: {source}")),
        e @ (LandError::Exists { .. }
        | LandError::BrokenLink { .. }
        | LandError::FolderName { .. }
        | LandError::NoFolder { .. }
        | _) => Io(e.to_string()),
    }
}

#[cfg(test)]
mod tests;
