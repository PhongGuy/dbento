//! Planned edits to `dbento.toml` that keep the file's comments, order and line endings.
//!
//! An edit rewrites the loaded text with `toml_edit` and re-validates the result into a
//! `Workspace` before anything is written.

use crate::folder::{FolderPath, WorkspaceItem, visible};
use crate::workspace::{
    Color, Databases, Engine, HiddenColumn, OpenError, SecretSource, TlsMode, Workspace,
    color_word, valid_name,
};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use toml_edit::{Array, Decor, DocumentMut, InlineTable, Item, Key, Table, TableLike, Value};

pub use dbento_workspace::{ConnectionSpec, ProxySpec, SshSpec};

/// One change to `dbento.toml`.
// One edit is built per user action and consumed at once, so its size never matters and
// boxing the spec would only make every caller clumsier.
#[allow(clippy::large_enum_variant)]
#[non_exhaustive]
#[derive(Debug, Clone)]
pub enum Edit {
    /// Adds `name`, or rewrites `previous` (renamed when `previous != name`).
    PutConnection {
        /// The connection being edited; `None` adds a new one.
        previous: Option<String>,
        /// The name the connection has after the edit.
        name: String,
        /// Every key the entry should have.
        spec: ConnectionSpec,
    },
    /// Adds `name` as a copy of `from`'s entry with `spec` applied, so the keys the spec does
    /// not model (`ai`, `settings`, `ssh.jump`) carry over; no secret is copied.
    CopyConnection {
        /// The connection being copied.
        from: String,
        /// The new connection's name.
        name: String,
        /// Every key the copy should have.
        spec: ConnectionSpec,
    },
    /// Removes the connection's entry.
    DeleteConnection {
        /// The connection to remove.
        name: String,
    },
    /// Declares the folder, or sets or clears its own colour.
    PutFolder {
        /// The folder to declare or recolour.
        path: FolderPath,
        /// Its own colour; `None` clears it.
        color: Option<Color>,
    },
    /// Renames the folder and its whole subtree, connections included.
    RenameFolder {
        /// The folder being renamed.
        from: FolderPath,
        /// The path it has after the edit.
        to: FolderPath,
    },
    /// Removes the folder; its direct contents move up to its parent.
    DeleteFolder {
        /// The folder to remove.
        path: FolderPath,
    },
    /// Moves a connection or a folder into `to`.
    Move {
        /// The connection or folder to move.
        item: WorkspaceItem,
        /// The folder it lands in; `None` is the top level.
        to: Option<FolderPath>,
    },
    /// Appends `column` to the connection's `ai.hidden`, creating `[connections.<name>.ai]` if
    /// needed. `user` is written as `ai.user` only when the file has none.
    HideFromAi {
        /// The connection whose AI login loses the column.
        connection: String,
        /// The column to hide.
        column: HiddenColumn,
        /// The AI login to write when the file names none.
        user: Option<String>,
    },
    /// Removes every `ai.hidden` entry naming `column`.
    UnhideFromAi {
        /// The connection whose AI login gets the column back.
        connection: String,
        /// The column to unhide.
        column: HiddenColumn,
    },
}

/// Why an edit could not be planned. Nothing was written.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum EditError {
    /// Another connection already has the new name.
    #[error("a connection named `{name}` already exists")]
    NameTaken {
        /// The taken name.
        name: String,
    },
    /// The new name has characters outside `[A-Za-z0-9_-]`.
    #[error("connection name `{name}` must match [A-Za-z0-9_-]+")]
    InvalidName {
        /// The rejected name.
        name: String,
    },
    /// The connection to edit is not in the file.
    #[error("no connection named `{name}` in dbento.toml")]
    NotFound {
        /// The missing name.
        name: String,
    },
    /// The entry is an inline table, which cannot be edited without reformatting it.
    #[error("`{entry}` is written as an inline table in dbento.toml; edit it by hand")]
    Unmergeable {
        /// The connection name or folder path, or `connections` or `folders` for the
        /// whole table.
        entry: String,
    },
    /// The folder to edit is neither declared nor implied.
    #[error("no folder `{path}` in dbento.toml")]
    FolderNotFound {
        /// The missing folder.
        path: FolderPath,
    },
    /// The target folder is already declared or implied.
    #[error("a folder `{path}` already exists")]
    FolderExists {
        /// The existing folder.
        path: FolderPath,
    },
    /// The target path is the folder itself or sits below it.
    #[error("cannot move folder `{path}` into itself")]
    IntoItself {
        /// The folder being moved.
        path: FolderPath,
    },
    /// A new folder path holds a character that does not show on screen.
    #[error("folder path {:?} has an invisible character", path.as_str())]
    Invisible {
        /// The rejected path.
        path: FolderPath,
    },
    /// A rename would move saved queries onto an existing folder.
    #[error("{} already exists; move it before renaming", path.display())]
    QueriesExist {
        /// The existing `queries/<new>/` folder, relative to the workspace directory.
        path: PathBuf,
    },
    /// A Postgres column can be hidden only from a named AI login, and none is set or given.
    #[error(
        "connection `{connection}` needs an AI login (`ai.user`) before a column can be hidden"
    )]
    AiLoginNeeded {
        /// The connection without an AI login.
        connection: String,
    },
    /// The edited file fails the workspace rules.
    #[error("{message}")]
    Invalid {
        /// The validation error's text.
        message: String,
    },
}

/// Why an edit plan could not be written to `dbento.toml`.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum WriteError {
    /// The file no longer holds the text the plan was made from.
    #[error("dbento.toml changed since it was loaded; reload the workspace and redo the edit")]
    Changed,
    /// The file is a symbolic link, which an atomic replace would turn into a plain file.
    #[error("{} is a symbolic link; edit it by hand", path.display())]
    Symlink {
        /// The linked path; relative to the workspace directory for an `EditPlan`.
        path: PathBuf,
    },
    /// A filesystem operation failed.
    #[error("cannot write {}: {message}", path.display())]
    Io {
        /// The path being written; relative to the workspace directory for an `EditPlan`.
        path: PathBuf,
        /// The underlying error's text.
        message: String,
    },
}

impl WriteError {
    // An edit's messages name files below the workspace relative to it, so no local
    // absolute path reaches the user.
    fn relative_to(self, dir: &Path) -> Self {
        let strip = |path: PathBuf| {
            path.strip_prefix(dir)
                .map(Path::to_path_buf)
                .unwrap_or(path)
        };
        match self {
            WriteError::Symlink { path } => WriteError::Symlink { path: strip(path) },
            WriteError::Io { path, message } => WriteError::Io {
                path: strip(path),
                message,
            },
            other @ WriteError::Changed => other,
        }
    }
}

/// A validated edit: the new file text and the workspace it describes.
#[derive(Debug)]
pub struct EditPlan {
    base: String,
    new_text: String,
    workspace: Workspace,
    renamed: Option<(String, String)>,
    remap: Option<Remap>,
}

/// How a folder edit moves paths: the subtree at `from` goes under `to` (the top level
/// when `None`), and `from` itself is gone when `deleted`.
#[derive(Debug)]
struct Remap {
    from: FolderPath,
    to: Option<FolderPath>,
    deleted: bool,
}

impl EditPlan {
    /// The full text `dbento.toml` will have.
    pub fn new_text(&self) -> &str {
        &self.new_text
    }

    /// The workspace parsed from the new text.
    pub fn workspace(&self) -> &Workspace {
        &self.workspace
    }

    /// The workspace parsed from the new text, by value.
    pub fn into_workspace(self) -> Workspace {
        self.workspace
    }

    /// `(old, new)` when the edit renames a connection.
    pub fn renamed_connection(&self) -> Option<(&str, &str)> {
        self.renamed
            .as_ref()
            .map(|(old, new)| (old.as_str(), new.as_str()))
    }

    /// The path `old` has after this edit; `None` when the edit deletes that folder.
    pub fn folder_after(&self, old: &FolderPath) -> Option<FolderPath> {
        let Some(r) = &self.remap else {
            return Some(old.clone());
        };
        if r.deleted && old == &r.from {
            return None;
        }
        match shift(old.as_str(), &r.from, r.to.as_ref()) {
            Some(new) => new.parse().ok(),
            None => Some(old.clone()),
        }
    }

    /// Writes the new text over `dbento.toml` atomically, keeping its permissions.
    ///
    /// Fails with `Changed` when the file no longer holds the text the plan was made from,
    /// and with `Symlink` when it is a symbolic link.
    pub fn apply(&self) -> Result<(), WriteError> {
        let dir = self.workspace.dir();
        crate::write::replace_file(
            dir,
            &dir.join("dbento.toml"),
            Some(&self.base),
            &self.new_text,
            ".dbento.toml.edit.tmp",
        )
        .map_err(|e| e.relative_to(dir))
    }

    /// For a rename, moves `queries/<old>/` to `queries/<new>/` when the first exists. In a workspace
    /// that a team may sync, `team_carry_private` has to come first, before the plan is applied.
    pub fn move_queries(&self) -> Result<(), WriteError> {
        let Some((old, new)) = &self.renamed else {
            return Ok(());
        };
        let queries = self.workspace.dir().join("queries");
        let (from, to) = (queries.join(old), queries.join(new));
        match std::fs::rename(&from, &to) {
            Err(e) if e.kind() != ErrorKind::NotFound => Err(WriteError::Io {
                path: to,
                message: e.to_string(),
            }
            .relative_to(self.workspace.dir())),
            _ => Ok(()),
        }
    }
}

/// Plans `edit` against the text `ws` was loaded from, without writing anything.
///
/// Fails with `EditError` when the name is bad or taken, the entry is missing or inline,
/// or the result breaks a workspace rule.
pub fn plan_edit(ws: &Workspace, edit: &Edit) -> Result<EditPlan, EditError> {
    let base = ws.source_text();
    let mut doc: DocumentMut =
        base.parse()
            .map_err(|e: toml_edit::TomlError| EditError::Invalid {
                // Its `Display` prints the line, which may hold a login.
                message: e.message().to_owned(),
            })?;
    let mut unchanged = false;
    let mut renamed = None;
    let mut remap = None;
    match edit {
        Edit::PutConnection {
            previous,
            name,
            spec,
        } => {
            if !valid_name(name) {
                return Err(EditError::InvalidName { name: name.clone() });
            }
            if let Some(prev) = previous
                && ws.declared(prev).is_none()
            {
                return Err(EditError::NotFound { name: prev.clone() });
            }
            if previous.as_deref() != Some(name) && ws.declared(name).is_some() {
                return Err(EditError::NameTaken { name: name.clone() });
            }
            match previous {
                None => add_entry(&mut doc, name, spec)?,
                Some(prev) if prev == name => {
                    let old = ws
                        .connection_spec(prev)
                        .ok_or_else(|| EditError::NotFound { name: prev.clone() })?;
                    update_entry(&mut doc, name, &old, spec)?;
                    unchanged = old == *spec;
                }
                Some(prev) => {
                    entry_table(&mut doc, prev)?;
                    let queries = ws.dir().join("queries").join(name);
                    if queries.symlink_metadata().is_ok() {
                        let path = queries.strip_prefix(ws.dir()).unwrap_or(&queries);
                        return Err(EditError::QueriesExist {
                            path: path.to_path_buf(),
                        });
                    }
                    let old = ws
                        .connection_spec(prev)
                        .ok_or_else(|| EditError::NotFound { name: prev.clone() })?;
                    rename_entry(&mut doc, prev, name)?;
                    update_entry(&mut doc, name, &old, spec)?;
                    renamed = Some((prev.clone(), name.clone()));
                }
            }
        }
        Edit::CopyConnection { from, name, spec } => {
            if !valid_name(name) {
                return Err(EditError::InvalidName { name: name.clone() });
            }
            if ws.declared(from).is_none() {
                return Err(EditError::NotFound { name: from.clone() });
            }
            if ws.declared(name).is_some() {
                return Err(EditError::NameTaken { name: name.clone() });
            }
            let source = ws
                .connection_spec(from)
                .ok_or_else(|| EditError::NotFound { name: from.clone() })?;
            // A copy is the source's entry cloned, then edited like any saved form.
            copy_entry(&mut doc, from, name)?;
            update_entry(&mut doc, name, &source, spec)?;
        }
        Edit::DeleteConnection { name } => {
            if ws.declared(name).is_none() {
                return Err(EditError::NotFound { name: name.clone() });
            }
            entry_table(&mut doc, name)?;
            // The entry's decor goes with it, so comment lines directly above a header go too.
            connections(&mut doc)?.remove(name);
        }
        Edit::PutFolder { path, color } => {
            match ws.folders().iter().find(|f| f.path() == path) {
                Some(f) if f.color() == *color => unchanged = true,
                Some(_) => {}
                None => refuse_invisible(path)?,
            }
            if !unchanged {
                put_folder(&mut doc, path, *color)?;
            }
        }
        Edit::RenameFolder { from, to } => {
            unchanged = rename_folder(ws, &mut doc, from, to)?;
            remap = Some(Remap {
                from: from.clone(),
                to: Some(to.clone()),
                deleted: false,
            });
        }
        Edit::DeleteFolder { path } => {
            if !has_folder(ws, path) {
                return Err(EditError::FolderNotFound { path: path.clone() });
            }
            // Each direct subfolder moves up one level and must not land on a folder there.
            let parent = path.parent();
            for f in ws.folders() {
                if f.path().parent().as_ref() == Some(path) {
                    let landing = child(parent.as_ref(), f.path().name())?;
                    if landing != *path && has_folder(ws, &landing) {
                        return Err(EditError::FolderExists { path: landing });
                    }
                }
            }
            if doc.contains_key("folders") {
                section(&mut doc, "folders")?.retain(|key, _| visible(key) != path.as_str());
            }
            relocate(ws, &mut doc, path, parent.as_ref())?;
            remap = Some(Remap {
                from: path.clone(),
                to: parent,
                deleted: true,
            });
        }
        Edit::Move {
            item: WorkspaceItem::Connection(name),
            to,
        } => {
            let conn = ws
                .declared(name)
                .ok_or_else(|| EditError::NotFound { name: name.clone() })?;
            if conn.folder() == to.as_ref() {
                unchanged = true;
            } else {
                if let Some(t) = to
                    && !has_folder(ws, t)
                {
                    refuse_invisible(t)?;
                }
                set_folder(ws, &mut doc, name, to.clone())?;
            }
        }
        Edit::Move {
            item: WorkspaceItem::Folder(from),
            to,
        } => {
            if !has_folder(ws, from) {
                return Err(EditError::FolderNotFound { path: from.clone() });
            }
            if let Some(t) = to
                && inside(t.as_str(), from)
            {
                return Err(EditError::IntoItself { path: from.clone() });
            }
            let target = child(to.as_ref(), from.name())?;
            unchanged = rename_folder(ws, &mut doc, from, &target)?;
            remap = Some(Remap {
                from: from.clone(),
                to: Some(target),
                deleted: false,
            });
        }
        Edit::HideFromAi {
            connection,
            column,
            user,
        } => unchanged = hide_from_ai(ws, &mut doc, connection, column, user.as_deref())?,
        Edit::UnhideFromAi { connection, column } => {
            unchanged = unhide_from_ai(ws, &mut doc, connection, column)?;
        }
    }

    // toml_edit always writes LF and ends with a newline, so a CRLF file is converted
    // back as a whole and a missing final newline stays missing.
    let mut new_text = doc.to_string();
    if unchanged {
        new_text = base.to_owned();
    } else {
        if base.contains("\r\n") {
            new_text = new_text.replace("\r\n", "\n").replace('\n', "\r\n");
        }
        if !base.is_empty() && !base.ends_with('\n') {
            let trimmed = new_text.trim_end_matches(['\r', '\n']).len();
            new_text.truncate(trimmed);
        }
    }
    let file = ws.dir().join("dbento.toml");
    let workspace = Workspace::from_text(ws.dir().to_path_buf(), &file, &new_text).map_err(
        |e: OpenError| EditError::Invalid {
            message: e.to_string(),
        },
    )?;
    // Open checks only what needs no driver, so a saved MongoDB uri also passes the driver's syntax.
    if let Edit::PutConnection { name, spec, .. } | Edit::CopyConnection { name, spec, .. } = edit
        && spec.engine == Engine::Mongodb
        && let Some(uri) = &spec.uri
    {
        crate::mongo::uri::driver_syntax(uri).map_err(|reason| EditError::Invalid {
            message: format!("connection `{name}`: {reason}"),
        })?;
    }
    Ok(EditPlan {
        new_text,
        workspace,
        base: base.to_owned(),
        renamed,
        remap,
    })
}

/// The `connections` table, created implicit when absent; an inline one cannot be edited.
fn connections(doc: &mut DocumentMut) -> Result<&mut Table, EditError> {
    section(doc, "connections")
}

/// The top-level table `name`, created implicit when absent; an inline one cannot be edited.
fn section<'a>(doc: &'a mut DocumentMut, name: &str) -> Result<&'a mut Table, EditError> {
    let item = doc.entry(name).or_insert_with(|| {
        let mut t = Table::new();
        t.set_implicit(true);
        Item::Table(t)
    });
    item.as_table_mut()
        .ok_or_else(|| EditError::Unmergeable { entry: name.into() })
}

/// Refuses a path with a character that renders as nothing, so two folders that look
/// alike are never created by an edit.
fn refuse_invisible(path: &FolderPath) -> Result<(), EditError> {
    let invisible = |c: char| {
        matches!(c, '\u{AD}' | '\u{200B}'..='\u{200F}' | '\u{202A}'..='\u{202E}'
            | '\u{2060}'..='\u{206F}' | '\u{061C}' | '\u{180E}' | '\u{FEFF}')
    };
    if path.as_str().chars().any(invisible) {
        return Err(EditError::Invisible { path: path.clone() });
    }
    Ok(())
}

/// Whether the folder is declared or implied.
fn has_folder(ws: &Workspace, path: &FolderPath) -> bool {
    ws.folders().iter().any(|f| f.path() == path)
}

/// Whether `p` is `from` or sits below it.
fn inside(p: &str, from: &FolderPath) -> bool {
    shift(p, from, None).is_some()
}

/// The path `p` has once the subtree at `from` moves under `to` (the top level when
/// `None`), or `None` when `p` is outside it. An empty result is `from` moved to the top.
fn shift(p: &str, from: &FolderPath, to: Option<&FolderPath>) -> Option<String> {
    let tail = p
        .strip_prefix(from.as_str())
        .filter(|rest| rest.is_empty() || rest.starts_with('/'))?;
    Some(match to {
        Some(to) => format!("{to}{tail}"),
        None => tail.trim_start_matches('/').to_owned(),
    })
}

/// The folder `name` inside `parent`, or at the top level.
fn child(parent: Option<&FolderPath>, name: &str) -> Result<FolderPath, EditError> {
    let text = match parent {
        Some(p) => format!("{p}/{name}"),
        None => name.to_owned(),
    };
    parse_path(&text)
}

/// Parses a folder path an edit computed.
fn parse_path(text: &str) -> Result<FolderPath, EditError> {
    text.parse()
        .map_err(|e: crate::folder::FolderPathError| EditError::Invalid {
            message: e.to_string(),
        })
}

/// Renames the folder's subtree to `to`; returns true when nothing changes.
fn rename_folder(
    ws: &Workspace,
    doc: &mut DocumentMut,
    from: &FolderPath,
    to: &FolderPath,
) -> Result<bool, EditError> {
    if from == to {
        return Ok(true);
    }
    if !has_folder(ws, from) {
        return Err(EditError::FolderNotFound { path: from.clone() });
    }
    if inside(to.as_str(), from) {
        return Err(EditError::IntoItself { path: from.clone() });
    }
    if has_folder(ws, to) {
        return Err(EditError::FolderExists { path: to.clone() });
    }
    refuse_invisible(to)?;
    relocate(ws, doc, from, Some(to))?;
    Ok(false)
}

/// Moves every folder key and connection folder at or below `from` under `to` (the top
/// level when `None`). A key that maps to `from` itself at the top level is left alone,
/// since only a delete does that and it has removed the key first.
fn relocate(
    ws: &Workspace,
    doc: &mut DocumentMut,
    from: &FolderPath,
    to: Option<&FolderPath>,
) -> Result<(), EditError> {
    if doc.contains_key("folders") {
        rename_keys(section(doc, "folders")?, |p| {
            shift(&visible(p), from, to).filter(|new| !new.is_empty())
        })?;
    }
    for conn in ws.connections() {
        let Some(new) = conn.folder().and_then(|f| shift(f.as_str(), from, to)) else {
            continue;
        };
        let folder = if new.is_empty() {
            None
        } else {
            Some(parse_path(&new)?)
        };
        set_folder(ws, doc, conn.name(), folder)?;
    }
    Ok(())
}

/// Sets or removes one connection's `folder` key, leaving its other keys untouched.
fn set_folder(
    ws: &Workspace,
    doc: &mut DocumentMut,
    name: &str,
    folder: Option<FolderPath>,
) -> Result<(), EditError> {
    let old = ws
        .connection_spec(name)
        .ok_or_else(|| EditError::NotFound { name: name.into() })?;
    let mut spec = old.clone();
    spec.folder = folder;
    update_entry(doc, name, &old, &spec)
}

/// Sets or clears the folder's `color` in place, or appends a new `[folders.<path>]`
/// after the last table when the folder is not declared yet.
fn put_folder(
    doc: &mut DocumentMut,
    path: &FolderPath,
    color: Option<Color>,
) -> Result<(), EditError> {
    let last = last_position(doc.as_table()).unwrap_or(0);
    let folders = section(doc, "folders")?;
    // A hand-written key may differ from the path by zero-width characters only.
    let written = folders
        .iter()
        .map(|(key, _)| key)
        .find(|key| visible(key) == path.as_str())
        .map(str::to_owned);
    let key = written.as_deref().unwrap_or(path.as_str());
    let color = color.map(|c| Value::from(color_word(c)));
    match folders.get_mut(key) {
        Some(item) => {
            let entry = item
                .as_table_mut()
                .ok_or_else(|| EditError::Unmergeable { entry: key.into() })?;
            match color {
                None => {
                    entry.remove("color");
                }
                Some(mut value) => {
                    if let Some(Item::Value(previous)) = entry.get("color") {
                        *value.decor_mut() = previous.decor().clone();
                    }
                    entry.insert("color", Item::Value(value));
                }
            }
        }
        None => {
            let mut table = Table::new();
            table.set_position(Some(last + 1));
            table.decor_mut().set_prefix("\n");
            if let Some(value) = color {
                table.insert("color", Item::Value(value));
            }
            folders.insert(key, Item::Table(table));
        }
    }
    Ok(())
}

/// Appends `[connections.<name>]` after the last table, so it never lands inside a
/// later `[folders]` section, with the keys in the spec's order, then its `ssh` and `proxy` tables.
fn add_entry(doc: &mut DocumentMut, name: &str, spec: &ConnectionSpec) -> Result<(), EditError> {
    let last = last_position(doc.as_table()).unwrap_or(0);
    let mut table = new_table(values(spec));
    table.set_position(Some(last + 1));
    table.decor_mut().set_prefix("\n");
    if let Some(ssh) = &spec.ssh {
        table.insert("ssh", Item::Table(ssh_table(ssh)));
    }
    if let Some(proxy) = &spec.proxy {
        table.insert("proxy", Item::Table(proxy_table(proxy)));
    }
    connections(doc)?.insert(name, Item::Table(table));
    Ok(())
}

/// Clones `from`'s entry as `[connections.<name>]` after the last table, a header table even
/// when the source is inline or dotted. The source's header comment stays with the source, and
/// each cloned sub-table moves after the copy's header so it never renders beside the source.
fn copy_entry(doc: &mut DocumentMut, from: &str, name: &str) -> Result<(), EditError> {
    let mut next = last_position(doc.as_table()).unwrap_or(0) + 1;
    let conns = connections(doc)?;
    let mut table = match conns.get(from) {
        Some(Item::Table(t)) => t.clone(),
        Some(Item::Value(Value::InlineTable(t))) => t.clone().into_table(),
        Some(Item::None | Item::Value(_) | Item::ArrayOfTables(_)) | None => {
            return Err(EditError::NotFound { name: from.into() });
        }
    };
    table.set_dotted(false);
    table.set_implicit(false);
    *table.decor_mut() = Decor::new("\n", "");
    reposition(&mut table, &mut next);
    conns.insert(name, Item::Table(table));
    Ok(())
}

/// Gives `table` position `next` and its sub-tables the following ones, keeping their order.
fn reposition(table: &mut Table, next: &mut isize) {
    table.set_position(Some(*next));
    *next += 1;
    let mut subs: Vec<&mut Table> = table
        .iter_mut()
        .filter_map(|(_, item)| item.as_table_mut())
        .collect();
    subs.sort_by_key(|t| t.position());
    for sub in subs {
        reposition(sub, next);
    }
}

/// A table holding the present values, in order.
fn new_table<const N: usize>(values: [(&'static str, Option<Value>); N]) -> Table {
    let mut table = Table::new();
    for (key, value) in values {
        if let Some(value) = value {
            table.insert(key, Item::Value(value));
        }
    }
    table
}

/// The `ssh` sub-table; with no position it renders right after the entry visited before it.
fn ssh_table(ssh: &SshSpec) -> Table {
    let mut table = new_table(ssh_values(ssh));
    table.set_position(None);
    table.decor_mut().set_prefix("");
    table
}

/// The `proxy` sub-table, placed like the `ssh` one.
fn proxy_table(proxy: &ProxySpec) -> Table {
    let mut table = new_table(proxy_values(proxy));
    table.set_position(None);
    table.decor_mut().set_prefix("");
    table
}

/// The highest document position of any table at or below `table`.
fn last_position(table: &Table) -> Option<isize> {
    let nested = table.iter().flat_map(|(_, item)| match item {
        Item::Table(t) => vec![last_position(t)],
        Item::ArrayOfTables(a) => a.iter().map(last_position).collect(),
        Item::None | Item::Value(_) => Vec::new(),
    });
    nested.chain([table.position()]).flatten().max()
}

/// The connection's own table; an inline one cannot be edited without reformatting it.
fn entry_table<'a>(doc: &'a mut DocumentMut, name: &str) -> Result<&'a mut Table, EditError> {
    connections(doc)?
        .get_mut(name)
        .and_then(Item::as_table_mut)
        .ok_or_else(|| EditError::Unmergeable { entry: name.into() })
}

/// Adds `column` to the entry's `ai.hidden`, in whichever form the file writes `ai`. Returns
/// true when an entry already hides it, so nothing changes.
fn hide_from_ai(
    ws: &Workspace,
    doc: &mut DocumentMut,
    name: &str,
    column: &HiddenColumn,
    user: Option<&str>,
) -> Result<bool, EditError> {
    let conn = ws
        .declared(name)
        .ok_or_else(|| EditError::NotFound { name: name.into() })?;
    let (engine, own_db) = (conn.engine(), conn.database());
    let ai = conn.ai();
    if ai.is_some_and(|ai| {
        ai.hidden()
            .iter()
            .any(|h| hides_target(engine, own_db, h, column))
    }) {
        return Ok(true);
    }
    // Only a login the file lacks is written; one already there stays as it is.
    let has_user = ai.and_then(|ai| ai.user()).is_some();
    if matches!(engine, Engine::Postgres | Engine::Mysql | Engine::Mssql)
        && !has_user
        && user.is_none()
    {
        return Err(EditError::AiLoginNeeded {
            connection: name.into(),
        });
    }
    let new_user = user.filter(|_| !has_user);
    let entry = entry_table(doc, name)?;
    let Some(item) = entry.get_mut("ai") else {
        let mut table = new_table([
            ("user", new_user.map(Value::from)),
            (
                "hidden",
                Some(Value::Array(Array::from_iter([column.to_string()]))),
            ),
        ]);
        table.set_position(None);
        table.decor_mut().set_prefix("");
        entry.insert("ai", Item::Table(table));
        return Ok(false);
    };
    let table = ai_table(item, name)?;
    if let Some(u) = new_user {
        table.insert("user", Item::Value(Value::from(u)));
    }
    match table.get_mut("hidden") {
        None => {
            let hidden = Array::from_iter([column.to_string()]);
            table.insert("hidden", Item::Value(Value::Array(hidden)));
        }
        Some(item) => {
            let hidden = hidden_array(item, name)?;
            // A list of two or more keeps its layout: the new name copies the last one's
            // leading whitespace, so a one-per-line list stays one per line.
            let prefix = (hidden.len() >= 2)
                .then(|| hidden.get(hidden.len() - 1))
                .flatten()
                .and_then(|v| v.decor().prefix().cloned());
            hidden.push(column.to_string());
            if let Some(prefix) = prefix
                && let Some(last) = hidden.get_mut(hidden.len() - 1)
            {
                last.decor_mut().set_prefix(prefix);
            }
        }
    }
    Ok(false)
}

/// Removes every `ai.hidden` entry that hides `column`, then a `hidden` left empty, then an
/// `ai` table left empty. Returns true when no entry hid it, so nothing changes.
fn unhide_from_ai(
    ws: &Workspace,
    doc: &mut DocumentMut,
    name: &str,
    column: &HiddenColumn,
) -> Result<bool, EditError> {
    let conn = ws
        .declared(name)
        .ok_or_else(|| EditError::NotFound { name: name.into() })?;
    let (engine, own_db) = (conn.engine(), conn.database());
    let entry = entry_table(doc, name)?;
    let Some(item) = entry.get_mut("ai") else {
        return Ok(true);
    };
    let table = ai_table(item, name)?;
    let Some(item) = table.get_mut("hidden") else {
        return Ok(true);
    };
    let hidden = hidden_array(item, name)?;
    // Entries are matched by the engine's name rule, never by text, since the target is built
    // from the schema tree and may differ in case or database part from what the file holds.
    let doomed: Vec<usize> = hidden
        .iter()
        .enumerate()
        .filter(|(_, v)| {
            v.as_str()
                .and_then(|text| HiddenColumn::parse(text, engine).ok())
                .is_some_and(|h| hides_target(engine, own_db, &h, column))
        })
        .map(|(i, _)| i)
        .collect();
    if doomed.is_empty() {
        return Ok(true);
    }
    // The new first element takes over the removed first one's leading whitespace, so a
    // one-line list never opens with a space and a one-per-line list keeps its indent.
    let first_prefix = hidden.get(0).and_then(|v| v.decor().prefix().cloned());
    for &i in doomed.iter().rev() {
        hidden.remove(i);
    }
    if doomed.first() == Some(&0)
        && let Some(prefix) = first_prefix
        && let Some(first) = hidden.get_mut(0)
    {
        first.decor_mut().set_prefix(prefix);
    }
    if hidden.is_empty() {
        table.remove("hidden");
    }
    if table.is_empty() {
        entry.remove("ai");
    }
    Ok(false)
}

/// The entry's `ai`, written as a header table, dotted keys or an inline table alike.
fn ai_table<'a>(item: &'a mut Item, name: &str) -> Result<&'a mut dyn TableLike, EditError> {
    item.as_table_like_mut()
        .ok_or_else(|| EditError::Unmergeable {
            entry: format!("{name}.ai"),
        })
}

/// The `ai.hidden` list; anything but an array cannot be edited.
fn hidden_array<'a>(item: &'a mut Item, name: &str) -> Result<&'a mut Array, EditError> {
    item.as_array_mut().ok_or_else(|| EditError::Unmergeable {
        entry: format!("{name}.ai"),
    })
}

/// Whether the entry `h` hides `target` on a connection whose own database is `own_db`, by
/// the rule `AiConfig::hides` applies: a 3-part target names the connection's own database.
fn hides_target(
    engine: Engine,
    own_db: Option<&str>,
    h: &HiddenColumn,
    target: &HiddenColumn,
) -> bool {
    match engine {
        Engine::Postgres => {
            h.schema() == target.schema()
                && h.table() == target.table()
                && h.column() == target.column()
                && match target.database().or(own_db) {
                    Some(d) => h.applies_to(d),
                    None => h.database().is_none(),
                }
        }
        Engine::Sqlite => {
            h.table().eq_ignore_ascii_case(target.table())
                && h.column().eq_ignore_ascii_case(target.column())
        }
        Engine::Mysql => {
            h.schema() == target.schema()
                && h.table() == target.table()
                && h.column().eq_ignore_ascii_case(target.column())
        }
        Engine::Mssql => {
            let same = |a: Option<&str>, b: Option<&str>| match (a, b) {
                (Some(a), Some(b)) => a.eq_ignore_ascii_case(b),
                (a, b) => a == b,
            };
            same(h.schema(), target.schema())
                && h.table().eq_ignore_ascii_case(target.table())
                && h.column().eq_ignore_ascii_case(target.column())
                && match target.database().or(own_db) {
                    Some(d) => h.applies_on(engine, d),
                    None => h.database().is_none(),
                }
        }
        Engine::Duckdb
        | Engine::Mongodb
        | Engine::Surrealdb
        | Engine::Redis
        | Engine::Dynamodb
        | Engine::S3
        | Engine::Libsql => false,
    }
}

/// Renames the connection's entry in place.
fn rename_entry(doc: &mut DocumentMut, old: &str, new: &str) -> Result<(), EditError> {
    rename_keys(connections(doc)?, |name| {
        (name == old).then(|| new.to_owned())
    })
}

/// Renames every key `rename` maps: each entry is taken out and put back in order, a renamed
/// key carrying the old key's decor, so a dotted entry and a header keep their place.
/// A renamed entry must be a table; an inline one is refused.
fn rename_keys(
    table: &mut Table,
    rename: impl Fn(&str) -> Option<String>,
) -> Result<(), EditError> {
    let names: Vec<String> = table.iter().map(|(k, _)| k.to_owned()).collect();
    for name in names {
        let Some((mut key, item)) = table.remove_entry(&name) else {
            continue;
        };
        if let Some(new) = rename(&name) {
            if !item.is_table() {
                return Err(EditError::Unmergeable { entry: name });
            }
            let mut renamed = Key::new(new);
            *renamed.leaf_decor_mut() = key.leaf_decor().clone();
            *renamed.dotted_decor_mut() = key.dotted_decor().clone();
            key = renamed;
        }
        table.insert_formatted(&key, item);
    }
    Ok(())
}

/// Touches only the keys whose value changed: a changed value keeps its comment and
/// place, a cleared key goes, and a new key ends the entry.
fn update_entry(
    doc: &mut DocumentMut,
    name: &str,
    old: &ConnectionSpec,
    new: &ConnectionSpec,
) -> Result<(), EditError> {
    let entry = entry_table(doc, name)?;
    update_keys(entry, values(old), values(new));
    update_ssh(entry, name, old.ssh.as_ref(), new.ssh.as_ref())?;
    update_proxy(entry, name, old.proxy.as_ref(), new.proxy.as_ref())?;
    // Session settings are Postgres-only; inline, sub-table and dotted forms are all one key here.
    if new.engine != Engine::Postgres {
        entry.remove("settings");
    }
    if !matches!(new.engine, Engine::Postgres | Engine::Mssql) {
        entry.remove("databases");
    }
    // A hand-written Manual default goes once the form makes it invalid, so the save is not refused.
    if !new.engine.capabilities().manual_transactions || new.read_only == Some(true) {
        entry.remove("transaction_mode");
    }
    Ok(())
}

/// Rewrites each key whose value differs between `before` and `after`, keeping its decor.
fn update_keys<const N: usize>(
    table: &mut Table,
    before: [(&'static str, Option<Value>); N],
    after: [(&'static str, Option<Value>); N],
) {
    for ((key, before), (_, after)) in before.into_iter().zip(after) {
        if before.as_ref().map(ToString::to_string) == after.as_ref().map(ToString::to_string) {
            continue;
        }
        match after {
            None => {
                table.remove(key);
            }
            Some(mut value) => {
                if let Some(Item::Value(previous)) = table.get(key) {
                    *value.decor_mut() = previous.decor().clone();
                }
                table.insert(key, Item::Value(value));
            }
        }
    }
}

/// Brings the entry's `ssh` table in line with the new spec: an unchanged one is left alone,
/// a written one gets the same per-key update the entry gets, and an inline one is refused.
fn update_ssh(
    entry: &mut Table,
    name: &str,
    old: Option<&SshSpec>,
    new: Option<&SshSpec>,
) -> Result<(), EditError> {
    if old == new {
        return Ok(());
    }
    let Some(new) = new else {
        entry.remove("ssh");
        return Ok(());
    };
    match (old, entry.get_mut("ssh")) {
        (Some(old), Some(Item::Table(table))) => {
            update_keys(table, ssh_values(old), ssh_values(new));
        }
        (_, None) => {
            entry.insert("ssh", Item::Table(ssh_table(new)));
        }
        (_, Some(_)) => {
            return Err(EditError::Unmergeable {
                entry: format!("{name}.ssh"),
            });
        }
    }
    Ok(())
}

/// The `ssh` table's keys in the order a new table writes them.
fn ssh_values(ssh: &SshSpec) -> [(&'static str, Option<Value>); 6] {
    [
        ("host", Some(Value::from(ssh.host.as_str()))),
        ("port", ssh.port.map(|p| Value::from(i64::from(p)))),
        ("user", ssh.user.as_deref().map(Value::from)),
        ("auth", ssh.auth.map(|a| Value::from(a.name()))),
        (
            "identity_file",
            ssh.identity_file.as_deref().map(Value::from),
        ),
        ("keepalive", ssh.keepalive.map(Value::from)),
    ]
}

/// Brings the entry's `proxy` table in line with the new spec, as `update_ssh` does for `ssh`.
fn update_proxy(
    entry: &mut Table,
    name: &str,
    old: Option<&ProxySpec>,
    new: Option<&ProxySpec>,
) -> Result<(), EditError> {
    if old == new {
        return Ok(());
    }
    let Some(new) = new else {
        entry.remove("proxy");
        return Ok(());
    };
    match (old, entry.get_mut("proxy")) {
        (Some(old), Some(Item::Table(table))) => {
            update_keys(table, proxy_values(old), proxy_values(new));
        }
        (_, None) => {
            entry.insert("proxy", Item::Table(proxy_table(new)));
        }
        (_, Some(_)) => {
            return Err(EditError::Unmergeable {
                entry: format!("{name}.proxy"),
            });
        }
    }
    Ok(())
}

/// The `proxy` table's keys in the order a new table writes them.
fn proxy_values(proxy: &ProxySpec) -> [(&'static str, Option<Value>); 4] {
    [
        ("type", Some(Value::from(proxy.kind.name()))),
        ("host", Some(Value::from(proxy.host.as_str()))),
        ("port", Some(Value::from(i64::from(proxy.port)))),
        ("user", proxy.user.as_deref().map(Value::from)),
    ]
}

/// Every key in the order a new entry writes them, with its TOML value when present.
fn values(spec: &ConnectionSpec) -> [(&'static str, Option<Value>); 29] {
    let engine = spec.engine.name();
    let tls = |t: &TlsMode| match t {
        TlsMode::Verify => "verify",
        TlsMode::Off => "off",
    };
    let secret = |s: &SecretSource| match s {
        SecretSource::Keychain => Value::from("keychain"),
        SecretSource::None => Value::from("none"),
        SecretSource::Env(name) => {
            let mut env = InlineTable::new();
            env.insert("env", Value::from(name.as_str()));
            Value::InlineTable(env)
        }
    };
    let text = |s: &Option<String>| s.as_deref().map(Value::from);
    let databases = |d: &Databases| match d {
        Databases::All => Value::from("all"),
        Databases::Listed(names) => Value::Array(names.iter().map(String::as_str).collect()),
    };
    [
        ("engine", Some(Value::from(engine))),
        ("uri", text(&spec.uri)),
        ("url", text(&spec.url)),
        ("path", text(&spec.path)),
        ("host", text(&spec.host)),
        ("port", spec.port.map(|p| Value::from(i64::from(p)))),
        ("database", text(&spec.database)),
        ("databases", spec.databases.as_ref().map(databases)),
        ("namespace", text(&spec.namespace)),
        ("user", text(&spec.user)),
        ("auth_level", spec.auth_level.map(|l| Value::from(l.name()))),
        ("region", text(&spec.region)),
        ("endpoint", text(&spec.endpoint)),
        ("virtual_hosted", spec.virtual_hosted.map(Value::from)),
        ("access_key_id", text(&spec.access_key_id)),
        ("profile", text(&spec.profile)),
        ("secret", spec.secret.as_ref().map(secret)),
        ("tls", spec.tls.as_ref().map(|t| Value::from(tls(t)))),
        ("tls_ca", text(&spec.tls_ca)),
        ("tls_cert", text(&spec.tls_cert)),
        ("tls_key", text(&spec.tls_key)),
        ("read_only_user", text(&spec.read_only_user)),
        ("consistent_read", spec.consistent_read.map(Value::from)),
        (
            "buckets",
            spec.buckets
                .as_ref()
                .map(|names| Value::Array(names.iter().map(String::as_str).collect())),
        ),
        ("read_only", spec.read_only.map(Value::from)),
        ("confirm_writes", spec.confirm_writes.map(Value::from)),
        ("color", spec.color.map(|c| Value::from(color_word(c)))),
        (
            "folder",
            spec.folder.as_ref().map(|f| Value::from(f.as_str())),
        ),
        ("statement_timeout", text(&spec.statement_timeout)),
    ]
}
