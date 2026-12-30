//! The workspace explorer: a collapsible folder tree of connections, marked by colour tag,
//! with each expanded connection's schema tree loaded lazily below it.

use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::rc::Rc;
use std::sync::Arc;

use dbento_core::{
    AiColumnState, Color, ConnectionConfig, Databases, Definition, Engine, FolderPath,
    HiddenColumn, KeyKind, ObjectKey, ObjectRef, RelationKind, RelationRef, Workspace,
    WorkspaceItem, ai_column_state, ddl, login_reason, quote_ident, quote_literal,
};
use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{InputEvent, InputState};
use gpui_kit::component::menu::{ContextMenuExt as _, PopupMenu, PopupMenuItem, ShowContextMenu};
use gpui_kit::component::spinner::Spinner;
use gpui_kit::component::{ActiveTheme as _, Icon, Sizable as _, h_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, AppContext as _, ClickEvent, ClipboardItem, Context, DismissEvent, Entity,
    EventEmitter, FocusHandle, Hsla, InteractiveElement, IntoElement, MouseButton, ParentElement,
    Pixels, Render, Role, ScrollStrategy, SharedString, StatefulInteractiveElement, Styled,
    Subscription, Task, TestSupportExt, UniformListScrollHandle, WeakEntity, Window, div, hsla, px,
    relative, uniform_list,
};

use crate::app::Services;
use crate::catalog::{
    CatalogClosing, CatalogData, CatalogQuery, CatalogReply, CatalogRunner, spawn_catalog,
};
use crate::confirm::{TextAsk, ask_text};
use crate::explorer::{
    DraggedItem, ExplorerRow, connection_a11y_id, connection_id, drop_allowed, explorer_rows,
    folder_id, part_a11y_id, part_id, shown_depth,
};
use crate::keymap::{
    NewConnection, OpenSelected, ReloadWorkspace, TreeCollapse, TreeExpand, TreeSelectFirst,
    TreeSelectLast, TreeSelectNext, TreeSelectPrev, keys_for,
};
use crate::keys::{
    KeyFilter, display_key, filter_text, folder_count_text, parse_key_filter, ttl_text, type_name,
};
use crate::link::{LinkNews, LinkState, merged, shows_read_only};
use crate::login_block::LoginBlock;
use crate::new_index::NEW_INDEX_ENGINES;
use crate::objects::{s3_url, size_words};
use crate::row_color::{RowLook, drop_wash, guide_on, row_look, tag_mark, tint_on};
use crate::runner::RunnerSpec;
use crate::schema_tree::{
    CatalogRow, CatalogTree, INFERRED_COLUMN_TOOLTIP, LoadRequest, NodeKey, ObjectGroup,
    RevealStep, RowKind, ai_entry, catalog_entries, column_detail, count_text, db_index,
    group_title, index_select_sql, insert_sql, node_connection, object_group_title,
    offers_definition, qualified_name, select_text, takes_index,
};
use crate::scroll::scroll_list;
use crate::ui::{self, Icons, Notice, NoticeKind};
use crate::{settings, theme, tokio_bridge};

/// What the connection list asks its owner to do.
#[derive(Debug, Clone, PartialEq)]
pub enum SidebarEvent {
    /// Open a query tab on the connection at this index of `Workspace::connections`.
    Open(usize),
    /// Open a tab on connection `connection` on `rel`:
    /// a browse tab for a table, a `select_text` tab for any other kind.
    OpenRelation {
        /// The connection's name, declared or derived.
        connection: String,
        /// The relation to select from.
        rel: RelationRef,
        /// The relation's kind, which decides the tab it opens as.
        kind: RelationKind,
    },
    /// Re-read `dbento.toml` and install the result.
    Reload,
    /// Open the connection dialog for a new connection.
    NewConnection,
    /// Open the connection dialog on the named connection.
    Edit(String),
    /// A folder was collapsed or expanded.
    CollapseChanged,
    /// A connection or folder was dropped into folder `to` (None = top level).
    Move {
        /// The dragged connection or folder.
        item: WorkspaceItem,
        /// The folder it was dropped into.
        to: Option<FolderPath>,
    },
    /// Ask for a new folder's name under `parent` (None = top level).
    NewFolder {
        /// The folder the new one goes in.
        parent: Option<FolderPath>,
    },
    /// Ask for a new name for the item.
    Rename(WorkspaceItem),
    /// Set or clear the item's own colour.
    Recolor {
        /// The connection or folder to recolour.
        item: WorkspaceItem,
        /// The new colour; None clears it.
        color: Option<Color>,
    },
    /// Ask, then delete the item.
    Delete(WorkspaceItem),
    /// Open a new tab on the named connection holding `sql` (empty for a blank tab), unrun.
    NewQuery {
        /// The connection's name.
        connection: String,
        /// The tab's text.
        sql: String,
    },
    /// Show a toast; how a windowless catalog pump reports a result.
    Notice(Notice),
    /// Close the named connection's sessions, asking first when edits are staged.
    Disconnect(String),
    /// Open the connection dialog on a new connection copied from the named one.
    Duplicate(String),
    /// Open one AI session on the named connection and show what it found.
    CheckAi(String),
    /// Add `column` to the connection's `ai.hidden`, `columns` being the relation's columns in
    /// table order for the grants shown after.
    HideFromAi {
        /// The connection's name, declared or derived.
        connection: String,
        /// The column's relation.
        rel: RelationRef,
        /// The entry that names the column.
        column: HiddenColumn,
        /// The relation's loaded column names.
        columns: Vec<String>,
    },
    /// Remove the entries naming `column` from the connection's `ai.hidden`.
    UnhideFromAi {
        /// The connection's name, declared or derived.
        connection: String,
        /// The column's relation.
        rel: RelationRef,
        /// The entry that names the column.
        column: HiddenColumn,
        /// The relation's loaded column names.
        columns: Vec<String>,
    },
    /// Show the definition of `object` on the named connection.
    ViewDefinition {
        /// The connection's name.
        connection: String,
        /// The object to show.
        object: ObjectRef,
    },
    /// Open a new tab on the named connection holding `sql` and run it: a DynamoDB index or an
    /// S3 listing.
    OpenIndex {
        /// The connection's name.
        connection: String,
        /// The tab's text, run at once.
        sql: String,
    },
    /// Open Redis key `key` of DB `db` in its own value tab.
    OpenKey {
        /// The connection's name.
        connection: String,
        /// The DB index.
        db: u32,
        /// The key's name, which may not be UTF-8.
        key: Vec<u8>,
    },
    /// Open S3 object `key` of `bucket` in its own object tab.
    OpenObject {
        /// The connection's name.
        connection: String,
        /// The bucket.
        bucket: String,
        /// The object's raw key.
        key: String,
    },
    /// Pick a file and import its rows into table `rel` of the named connection.
    ImportData {
        /// The connection's name, declared or derived.
        connection: String,
        /// The table to fill.
        rel: RelationRef,
    },
    /// Open the New index dialog on `rel` of the named connection.
    NewIndex {
        /// The connection's name, declared or derived.
        connection: String,
        /// The table or materialized view to index.
        rel: RelationRef,
    },
    /// Ask where to save S3 object `key`, then download it.
    DownloadObject {
        /// The connection's name.
        connection: String,
        /// The object.
        key: ObjectKey,
    },
    /// A definition load's answer, or its error message.
    Definition {
        /// The connection's name.
        connection: String,
        /// The object asked for.
        object: ObjectRef,
        /// The definition, or the message to show.
        result: Result<Definition, String>,
    },
}

/// The context menu's swatches after "none" at index 0, in `("menu-color", i)` order.
pub const MENU_COLORS: [Color; 8] = [
    Color::Red,
    Color::Orange,
    Color::Yellow,
    Color::Green,
    Color::Teal,
    Color::Blue,
    Color::Purple,
    Color::Gray,
];

/// One row of the explorer list: a folder or connection, or a catalog row with its index
/// among the catalog rows (the `tree-row` id) and its connection, whose folder takes a drop on
/// it.
#[derive(Clone)]
enum SidebarRow {
    Explorer(ExplorerRow),
    Catalog(Box<CatalogRow>, usize, CatalogOwner),
}

/// The declared connection a catalog row sits under; a row's own connection, which may be a
/// derived child, comes from its key.
#[derive(Clone)]
struct CatalogOwner {
    folder: Option<FolderPath>,
    color: Option<Color>,
}

/// The colours one row draws with, from its [`RowLook`].
struct RowPaint {
    fill: Hsla,
    guide: Hsla,
    ring: Option<Hsla>,
}

/// The explorer's one selected row, keyed by identity so it survives rebuilds and filtering.
#[derive(Debug, Clone, PartialEq)]
enum Selection {
    Folder(FolderPath),
    Connection(String),
    Node(NodeKey),
    Object {
        conn: String,
        object: ObjectRef,
    },
    Key {
        conn: String,
        db: u32,
        key: Vec<u8>,
    },
    S3Object {
        conn: String,
        bucket: String,
        key: String,
    },
    /// A Load more or failed row, by the node it sits under and its own dotted path.
    Status {
        key: NodeKey,
        aria: String,
    },
}

/// What opens or closes a row: a folder's collapse flag or a node of the catalog tree.
enum RowToggle {
    Folder(FolderPath),
    Node(NodeKey),
}

// The selection a row takes from a click or a tree key; columns and passive status rows take
// none. An object row shares its group's key, so it selects by its object instead, and an
// actionable status row by its own path.
fn row_selection(row: &SidebarRow) -> Option<Selection> {
    match row {
        SidebarRow::Explorer(r) => match &r.item {
            WorkspaceItem::Folder(path) => Some(Selection::Folder(path.clone())),
            WorkspaceItem::Connection(name) => Some(Selection::Connection(name.clone())),
        },
        SidebarRow::Catalog(r, ..) => match &r.kind {
            RowKind::SchemaObject { object, .. } => Some(Selection::Object {
                conn: node_connection(&r.key).to_owned(),
                object: object.clone(),
            }),
            RowKind::Schema
            | RowKind::Kind(_)
            | RowKind::Relation(_)
            | RowKind::Group(_)
            | RowKind::KeyFolder { .. }
            | RowKind::Prefix { .. }
            | RowKind::Database { invalid: None } => Some(Selection::Node(r.key.clone())),
            // A key shares its parent's node, so it selects by its DB and name instead.
            RowKind::Key(item) => Some(Selection::Key {
                conn: node_connection(&r.key).to_owned(),
                db: node_db(&r.key)?,
                key: item.name.clone(),
            }),
            RowKind::Failed { .. } | RowKind::LoadMore => Some(Selection::Status {
                key: r.key.clone(),
                aria: r.aria.clone(),
            }),
            // An S3 object shares its level's node, so it selects by its bucket and key.
            RowKind::Object(item) => Some(Selection::S3Object {
                conn: node_connection(&r.key).to_owned(),
                bucket: node_bucket(&r.key)?.0.to_owned(),
                key: item.key.clone(),
            }),
            RowKind::Column { .. }
            | RowKind::Loading
            | RowKind::Truncated
            | RowKind::Empty
            | RowKind::Database { invalid: Some(_) } => None,
        },
    }
}

// The Redis DB a key-tree node sits in: a DB row's index or a folder's.
fn node_db(key: &NodeKey) -> Option<u32> {
    match key {
        NodeKey::Schema { schema, .. } => db_index(schema),
        NodeKey::KeyFolder { db, .. } => Some(*db),
        NodeKey::Connection(_)
        | NodeKey::Kind { .. }
        | NodeKey::Relation { .. }
        | NodeKey::RelationGroup { .. }
        | NodeKey::SchemaGroup { .. }
        | NodeKey::Objects(_)
        | NodeKey::Prefix { .. } => None,
    }
}

// The bucket and level prefix an S3 tree node lists: a bucket row's root or a prefix.
fn node_bucket(key: &NodeKey) -> Option<(&str, &str)> {
    match key {
        NodeKey::Schema { schema, .. } => Some((schema, "")),
        NodeKey::Prefix { bucket, prefix, .. } => Some((bucket, prefix)),
        NodeKey::Connection(_)
        | NodeKey::Kind { .. }
        | NodeKey::Relation { .. }
        | NodeKey::RelationGroup { .. }
        | NodeKey::SchemaGroup { .. }
        | NodeKey::Objects(_)
        | NodeKey::KeyFolder { .. } => None,
    }
}

// The `ls` text that lists one S3 level, the URL quoted as the store's literal.
fn listing_sql(bucket: &str, prefix: &str) -> String {
    let url = format!("s3://{bucket}/{prefix}");
    format!("ls {}", quote_literal(Engine::S3, &url))
}

// Marks every connection whose engine browses keys or objects, dropping marks the workspace
// no longer earns, so a renamed or re-engined connection does not keep its old tree.
fn mark_key_browsers(tree: &mut CatalogTree, ws: &Workspace) {
    tree.clear_key_browsers();
    tree.clear_object_browsers();
    for c in ws.connections() {
        let caps = c.engine().capabilities();
        if caps.key_browser {
            tree.set_key_browser(c.name());
        }
        if caps.object_browser {
            tree.set_object_browser(c.name());
        }
    }
}

/// A relation the explorer is opening its way down to; `shown` once every ancestor is open,
/// so the next rebuild scrolls its row into view.
struct PendingReveal {
    conn: String,
    rel: RelationRef,
    shown: bool,
}

/// The explorer over a workspace's folders, connections and their schema trees.
pub struct Sidebar {
    workspace: Arc<Workspace>,
    services: Services,
    selection: Option<Selection>,
    collapsed: HashSet<FolderPath>,
    tree: CatalogTree,
    // One runner per connection expanded so far, with the task that applies its replies.
    catalogs: HashMap<String, (CatalogRunner, Task<()>)>,
    // Set by `close_catalogs`: the window is going, so no new catalog session starts.
    closed: bool,
    catalogs_started: usize,
    filter: Entity<InputState>,
    rows: Rc<Vec<SidebarRow>>,
    scroll: UniformListScrollHandle,
    revealing: Option<PendingReveal>,
    // The row last right-clicked, for the context menu; None is the empty list space.
    menu_target: Option<ExplorerTarget>,
    // Taken on a row click, so Enter and the tree keys reach the "Explorer" context.
    focus: FocusHandle,
    // A Generate INSERT waiting for its relation's columns to load; the newest request wins.
    pending_insert: Option<(String, RelationRef, Engine)>,
    // The news of every tab session, per connection name; the shell keeps it current.
    session_links: HashMap<String, Vec<LinkNews>>,
    // The stamp of each connection's last successful connect, only ever raised, so an older
    // failure stays retired once the session that connected is gone.
    good: HashMap<String, u64>,
    // The connections with a tab session that reported read-only; the shell keeps it current.
    session_read_only: HashSet<String>,
    // Set while the context menu shows, so no row tooltip draws over it.
    menu_open: bool,
    // The connection row under the pointer, which shows its gear alongside the selected one.
    hovered: Option<String>,
    // Counts selection changes, so the shell can tell a selection made since a tab activation.
    selection_serial: u64,
    // The row last clicked, keyed by its node and whether it is a failed status row; it holds
    // back its tooltip until the pointer leaves it.
    quiet_tip: Option<(NodeKey, bool)>,
    // Connections whose lone schema has opened itself; a later collapse then sticks.
    auto_opened: HashSet<String>,
    // Set over a database file's session, which has no dbento.toml to edit: the explorer
    // then offers no way to add, change or remove a connection or folder.
    file_mode: bool,
    login_block: LoginBlock,
    // A file opened from outside: every catalog session distrusts its schema.
    untrusted_file: bool,
    _filter_changes: Subscription,
}

impl EventEmitter<SidebarEvent> for Sidebar {}

const INDENT: f32 = 14.;
const INSET: f32 = 10.;
pub(crate) const LEAD: f32 = 12.;
const GLYPH: f32 = 14.;

/// How long the pointer rests on a tree row before its tooltip shows.
pub const TREE_TOOLTIP_DELAY: std::time::Duration = std::time::Duration::from_millis(600);

impl Sidebar {
    /// An explorer over `workspace` with every folder expanded, every connection collapsed
    /// and nothing selected; catalog sessions use `services` for their secrets.
    pub fn new(
        workspace: Arc<Workspace>,
        services: Services,
        untrusted_file: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let filter = cx.new(|cx| InputState::new(window, cx).placeholder("Filter loaded names"));
        // `rebuild` reads the filter's text, so a change only needs a render.
        let filter_changes = cx.subscribe_in(&filter, window, |_, _, e: &InputEvent, _, cx| {
            if matches!(e, InputEvent::Change) {
                cx.notify();
            }
        });
        let mut tree = CatalogTree::new();
        tree.set_workspace(Arc::clone(&workspace));
        mark_key_browsers(&mut tree, &workspace);
        Sidebar {
            login_block: LoginBlock::new(&workspace),
            workspace,
            services,
            selection: None,
            collapsed: HashSet::new(),
            tree,
            catalogs: HashMap::new(),
            closed: false,
            catalogs_started: 0,
            filter,
            rows: Rc::default(),
            scroll: UniformListScrollHandle::new(),
            revealing: None,
            menu_target: None,
            focus: cx.focus_handle(),
            pending_insert: None,
            session_links: HashMap::new(),
            good: HashMap::new(),
            session_read_only: HashSet::new(),
            menu_open: false,
            hovered: None,
            selection_serial: 0,
            quiet_tip: None,
            auto_opened: HashSet::new(),
            file_mode: false,
            untrusted_file,
            _filter_changes: filter_changes,
        }
    }

    /// The workspace index of the connection that owns the selection: a selected connection,
    /// or the connection of a selected catalog node. None for a folder or nothing.
    pub fn selected(&self) -> Option<usize> {
        let name = self.selected_name()?;
        self.workspace
            .connections()
            .iter()
            .position(|c| c.name() == name)
    }

    /// The table a New index would be for, from the selection, or why there is none.
    pub fn new_index_target(&self) -> Result<(String, RelationRef), String> {
        let nothing = || "Select a table in the explorer first".to_owned();
        let conn = self.selected_name().ok_or_else(nothing)?;
        let config = self.workspace.connection(&conn).ok_or_else(nothing)?;
        if ddl::support(config.engine()).is_none() {
            return Err(NEW_INDEX_ENGINES.to_owned());
        }
        if self.shows_lock(&config) {
            return Err(format!("{conn} is read-only"));
        }
        let Some(Selection::Node(key)) = &self.selection else {
            return Err(nothing());
        };
        // A filter or a closed parent may hide the selection, and nobody means a row unseen.
        self.selected_row().ok_or_else(nothing)?;
        let rel = index_relation(key).ok_or_else(nothing)?;
        match self.relation_kind(&conn, rel).is_some_and(takes_index) {
            true => Ok((conn, rel.clone())),
            false => Err(nothing()),
        }
    }

    // The kind of `rel` as the tree has it loaded.
    fn relation_kind(&self, conn: &str, rel: &RelationRef) -> Option<RelationKind> {
        let listed = self.tree.relations(conn, rel.schema())?.items();
        listed
            .iter()
            .find(|r| r.name() == rel.name())
            .map(|r| r.kind())
    }

    /// The name of the connection that owns the selection, a derived child too, while it
    /// resolves. None for a folder or nothing.
    pub fn selected_name(&self) -> Option<String> {
        let name = match self.selection.as_ref()? {
            Selection::Connection(name) => name,
            Selection::Node(key) | Selection::Status { key, .. } => node_connection(key),
            Selection::Object { conn, .. }
            | Selection::Key { conn, .. }
            | Selection::S3Object { conn, .. } => conn,
            Selection::Folder(_) => return None,
        };
        self.workspace.connection(name).map(|_| name.to_owned())
    }

    /// How many times the selection has been set; any `select`, `reveal` or row click moves it.
    pub fn selection_serial(&self) -> u64 {
        self.selection_serial
    }

    /// Replaces the tab sessions' news per connection name; absent names are Idle.
    pub fn set_session_links(
        &mut self,
        links: HashMap<String, Vec<LinkNews>>,
        cx: &mut Context<Self>,
    ) {
        for (conn, news) in &links {
            for at in news.iter().filter_map(|n| n.connected_at) {
                self.raise_good(conn, at);
            }
        }
        if self.session_links != links {
            self.session_links = links;
            cx.notify();
        }
    }

    /// Replaces the connections whose tab session reported read-only.
    pub fn set_session_read_only(&mut self, names: HashSet<String>, cx: &mut Context<Self>) {
        if self.session_read_only != names {
            self.session_read_only = names;
            cx.notify();
        }
    }

    /// Whether connection `c`'s row draws the lock: the badge's rule over its tab sessions.
    pub fn shows_lock(&self, c: &ConnectionConfig) -> bool {
        let session = self.session_read_only.contains(c.name()).then_some(true);
        shows_read_only(c, session)
    }

    fn raise_good(&mut self, conn: &str, at: u64) {
        let good = self.good.entry(conn.to_owned()).or_default();
        *good = at.max(*good);
    }

    /// The catalog's state merged with the sessions', without the failures a later connect
    /// retired.
    pub fn link(&self, conn: &str) -> LinkState {
        let sessions = self.session_links.get(conn).into_iter().flatten().cloned();
        let good = self.good.get(conn).copied().unwrap_or_default();
        merged(std::iter::once(self.tree.news(conn)).chain(sessions), good)
    }

    /// The selected catalog node, if the selection is one.
    pub fn selected_node(&self) -> Option<NodeKey> {
        match &self.selection {
            Some(Selection::Node(key)) => Some(key.clone()),
            _ => None,
        }
    }

    /// The selected object row's connection and object, if the selection is one.
    pub fn selected_object(&self) -> Option<(String, ObjectRef)> {
        match &self.selection {
            Some(Selection::Object { conn, object }) => Some((conn.clone(), object.clone())),
            _ => None,
        }
    }

    /// The selected Redis key's connection, DB and name, if the selection is one.
    pub fn selected_key(&self) -> Option<(String, u32, Vec<u8>)> {
        match &self.selection {
            Some(Selection::Key { conn, db, key }) => Some((conn.clone(), *db, key.clone())),
            _ => None,
        }
    }

    /// Selects Redis key `key` of DB `db` on `conn`, as a click on its row does.
    pub fn select_key(&mut self, conn: &str, db: u32, key: Vec<u8>, cx: &mut Context<Self>) {
        let conn = conn.to_owned();
        self.set_selection(Selection::Key { conn, db, key }, cx);
    }

    /// The selected folder, if the selection is one.
    pub fn selected_folder(&self) -> Option<FolderPath> {
        match &self.selection {
            Some(Selection::Folder(path)) => Some(path.clone()),
            _ => None,
        }
    }

    /// Selects connection `ix`; an index outside the workspace clears the selection.
    pub fn select(&mut self, ix: usize, cx: &mut Context<Self>) {
        self.revealing = None;
        self.selection = self
            .workspace
            .connections()
            .get(ix)
            .map(|c| Selection::Connection(c.name().to_owned()));
        self.selection_serial += 1;
        cx.notify();
    }

    fn set_selection(&mut self, selection: Selection, cx: &mut Context<Self>) {
        self.revealing = None;
        self.selection = Some(selection);
        self.selection_serial += 1;
        cx.notify();
    }

    /// Selects `key` at once and, for a relation, opens its ancestors through their lazy
    /// loads and scrolls its row into view. A newer reveal or select replaces it; a relation
    /// that is gone or a failed load leaves just the selection.
    pub fn reveal(&mut self, key: NodeKey, cx: &mut Context<Self>) {
        self.set_selection(Selection::Node(key.clone()), cx);
        self.expand_folders_of(node_connection(&key), cx);
        // After close no runner answers, so the reveal stops at the selection.
        if let NodeKey::Relation { conn, rel } = key
            && !self.closed
        {
            self.revealing = Some(PendingReveal {
                conn,
                rel,
                shown: false,
            });
            self.advance_reveal(cx);
            self.load_objects(cx);
        }
    }

    // Force-opens every folder above `conn`, so its rows can show; the session saves it.
    fn expand_folders_of(&mut self, conn: &str, cx: &mut Context<Self>) {
        let mut folder = self
            .workspace
            .connection(conn)
            .and_then(|c| c.folder().cloned());
        let mut changed = false;
        while let Some(path) = folder {
            changed |= self.collapsed.remove(&path);
            folder = path.parent();
        }
        if changed {
            cx.emit(SidebarEvent::CollapseChanged);
        }
    }

    // Opens what the loaded levels allow and sends the next load; each applied reply calls
    // this again until the path is open or turns out to be missing.
    fn advance_reveal(&mut self, cx: &mut Context<Self>) {
        let Some(p) = self.revealing.as_mut().filter(|p| !p.shown) else {
            return;
        };
        match self.tree.reveal(&p.conn, &p.rel) {
            RevealStep::Waiting(loads) => loads.into_iter().for_each(|r| self.send(r, cx)),
            RevealStep::Shown => p.shown = true,
            RevealStep::Missing => self.revealing = None,
        }
        cx.notify();
    }

    // Once the path is open, scrolls to the relation's row and ends the reveal; a filter or
    // a collapsed folder that hides the row ends it without scrolling.
    fn scroll_to_reveal(&mut self) {
        let Some(p) = self.revealing.take_if(|p| p.shown) else {
            return;
        };
        let found = self.rows.iter().position(|row| {
            matches!(row, SidebarRow::Catalog(r, ..)
                if matches!(r.kind, RowKind::Relation(_))
                    && matches!(&r.key, NodeKey::Relation { conn, rel }
                        if *conn == p.conn && *rel == p.rel))
        });
        if let Some(ix) = found {
            self.scroll.scroll_to_item(ix, ScrollStrategy::Center);
        }
    }

    /// The catalog cache, for completion (m3e) and tests.
    pub fn tree(&self) -> &CatalogTree {
        &self.tree
    }

    /// The filter input's state.
    pub fn filter_state(&self) -> &Entity<InputState> {
        &self.filter
    }

    /// Toggles `key`, starting the connection's catalog runner and its load when needed.
    /// A pending reveal stops, so its next load does not undo the user's collapse.
    pub fn toggle_node(&mut self, key: NodeKey, cx: &mut Context<Self>) {
        self.revealing = None;
        if let Some(request) = self.tree.toggle(&key) {
            self.send(request, cx);
        }
        self.load_objects(cx);
        cx.notify();
    }

    // Starts the objects level of every expanded relation and schema that has none yet.
    fn load_objects(&mut self, cx: &mut Context<Self>) {
        for request in self.tree.objects_to_load() {
            self.send(request, cx);
        }
    }

    /// Sends a definition load of `object` on `connection`'s catalog runner; its reply leaves
    /// as `SidebarEvent::Definition`, never reaching the tree.
    pub fn load_definition(
        &mut self,
        connection: &str,
        object: &ObjectRef,
        cx: &mut Context<Self>,
    ) {
        let request = LoadRequest {
            conn: connection.to_owned(),
            generation: self.tree.generation(),
            query: CatalogQuery::Definition {
                object: object.clone(),
            },
        };
        self.send(request, cx);
    }

    /// Applies `replies` as if `conn`'s catalog runner had sent them; a test seam.
    #[doc(hidden)]
    pub fn apply_replies(
        &mut self,
        conn: &str,
        replies: Vec<CatalogReply>,
        cx: &mut Context<Self>,
    ) {
        self.take_replies(conn, replies, cx);
    }

    /// Reloads the failed level under `key`.
    pub fn retry(&mut self, key: NodeKey, cx: &mut Context<Self>) {
        if let Some(request) = self.tree.retry(&key) {
            self.send(request, cx);
        }
        cx.notify();
    }

    /// Drops the cached levels of `conn` and its derived children and reloads the expanded
    /// ones; other connections keep theirs.
    pub fn refresh_connection(&mut self, conn: &str, cx: &mut Context<Self>) {
        let loads = self.tree.refresh_connection(conn);
        self.send_refresh(conn, loads, cx);
    }

    /// `CatalogTree::refresh_quietly`, with its loads sent.
    pub fn refresh_quietly(&mut self, conn: &str, cx: &mut Context<Self>) {
        let loads = self.tree.refresh_quietly(conn);
        self.send_refresh(conn, loads, cx);
    }

    // Sends the loads a refresh of `conn` asked for.
    fn send_refresh(&mut self, conn: &str, loads: Vec<LoadRequest>, cx: &mut Context<Self>) {
        for request in loads {
            self.send(request, cx);
        }
        // A waiting Generate INSERT under `conn` reloads its columns, as in `refresh`.
        if let Some((pending, rel, _)) = self.pending_insert.clone()
            && crate::schema_tree::runs_on(&pending, conn)
        {
            self.ensure_loaded(&pending, &[CatalogQuery::Columns { rel }], cx);
        }
        cx.notify();
    }

    /// Closes the catalog runners of `conn` and of the children it shares credentials with, and
    /// forgets their levels (collapsing them); one closing per runner that was open.
    pub fn disconnect(&mut self, conn: &str) -> Vec<CatalogClosing> {
        let ours = |c: &str| crate::schema_tree::runs_on(c, conn);
        let mut names: Vec<String> = self.catalogs.keys().filter(|c| ours(c)).cloned().collect();
        names.extend(
            self.tree
                .known_connections()
                .iter()
                .map(|c| c.name().to_owned()),
        );
        names.retain(|c| ours(c));
        names.push(conn.to_owned());
        names.sort();
        names.dedup();
        for name in &names {
            self.tree.forget(name);
            self.auto_opened.remove(name);
        }
        // A Generate INSERT waiting on one of these sessions would never hear back.
        if self.pending_insert.as_ref().is_some_and(|(c, ..)| ours(c)) {
            self.pending_insert = None;
        }
        (names.iter())
            .filter_map(|name| self.catalogs.remove(name))
            .map(|(runner, _pump)| runner.close())
            .collect()
    }

    /// Whether the explorer's context menu is open; row tooltips are off while it is.
    pub fn menu_open(&self) -> bool {
        self.menu_open
    }

    /// Whether connection `connection`'s row holds back its tooltip after a click on it,
    /// until the pointer leaves the row.
    pub fn tooltip_suppressed(&self, connection: &str) -> bool {
        self.tooltip_suppressed_at(&NodeKey::Connection(connection.to_owned()), false)
    }

    /// Whether the row of `key` (its failed status row when `failed`) holds back its tooltip.
    #[doc(hidden)]
    pub fn tooltip_suppressed_at(&self, key: &NodeKey, failed: bool) -> bool {
        self.quiet_tip
            .as_ref()
            .is_some_and(|(k, f)| k == key && *f == failed)
    }

    // Whether a row's tooltip may show: never while the context menu is open, nor on the row
    // clicked last while the pointer is still on it.
    fn tip_allowed(&self, key: &NodeKey, failed: bool) -> bool {
        !self.menu_open && !self.tooltip_suppressed_at(key, failed)
    }

    // A click quiets the clicked row's tooltip; entering any other row or leaving this one
    // lifts it.
    fn quiet_tip_on_click(&mut self, key: &NodeKey, failed: bool, cx: &mut Context<Self>) {
        self.quiet_tip = Some((key.clone(), failed));
        cx.notify();
    }

    fn quiet_tip_on_hover(
        &mut self,
        key: &NodeKey,
        failed: bool,
        over: bool,
        cx: &mut Context<Self>,
    ) {
        let own = self.quiet_tip.as_ref() == Some(&(key.clone(), failed));
        if self.quiet_tip.is_some() && own != over {
            self.quiet_tip = None;
            cx.notify();
        }
    }

    /// Drops every cached level and reloads what is expanded; late replies are ignored.
    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        let requests = self.tree.refresh();
        self.reload_levels(requests, cx);
    }

    // Sends the loads of a refresh or a workspace reload, which leave every older reply stale.
    fn reload_levels(&mut self, requests: Vec<LoadRequest>, cx: &mut Context<Self>) {
        for request in requests {
            self.send(request, cx);
        }
        // A waiting Generate INSERT reloads its columns, since its old reply is now stale.
        if let Some((conn, rel, _)) = self.pending_insert.clone() {
            self.ensure_loaded(&conn, &[CatalogQuery::Columns { rel }], cx);
        }
        cx.notify();
    }

    /// Starts each absent level of `queries` through `CatalogTree::ensure` and the runner.
    pub fn ensure_loaded(&mut self, conn: &str, queries: &[CatalogQuery], cx: &mut Context<Self>) {
        let requests: Vec<_> = queries
            .iter()
            .filter_map(|q| self.tree.ensure(conn, q))
            .collect();
        if requests.is_empty() {
            return;
        }
        requests.into_iter().for_each(|r| self.send(r, cx));
        cx.notify();
    }

    /// Closes every catalog runner; each closing resolves once its session has closed.
    /// No catalog runner starts afterwards, until `reopen_catalogs`.
    pub fn close_catalogs(&mut self) -> Vec<CatalogClosing> {
        self.closed = true;
        self.catalogs
            .drain()
            .map(|(_, (runner, _pump))| runner.close())
            .collect()
    }

    /// Lets catalog runners start again, with every connection as `disconnect` leaves it, since no
    /// load that was under way will be answered.
    pub fn reopen_catalogs(&mut self, cx: &mut Context<Self>) {
        self.closed = false;
        for c in Arc::clone(&self.workspace).connections() {
            drop(self.disconnect(c.name()));
        }
        cx.notify();
    }

    /// Whether a catalog session of exactly `conn` is open.
    pub fn has_catalog(&self, conn: &str) -> bool {
        self.catalogs.contains_key(conn)
    }

    /// How many catalog runners are open.
    pub fn catalog_sessions(&self) -> usize {
        self.catalogs.len()
    }

    /// Catalog runners started since this sidebar was made.
    pub fn catalogs_started(&self) -> usize {
        self.catalogs_started
    }

    /// Whether the folder at `path` is collapsed.
    pub fn is_collapsed(&self, path: &FolderPath) -> bool {
        self.collapsed.contains(path)
    }

    /// The collapsed folder paths, sorted.
    pub fn collapsed_paths(&self) -> Vec<String> {
        let mut paths: Vec<String> = self
            .collapsed
            .iter()
            .map(|p| p.as_str().to_owned())
            .collect();
        paths.sort();
        paths
    }

    /// Hides every affordance that edits the workspace (`on`), or shows them again.
    pub fn set_file_mode(&mut self, on: bool, cx: &mut Context<Self>) {
        self.file_mode = on;
        cx.notify();
    }

    pub(crate) fn login_block_mut(&mut self) -> &mut LoginBlock {
        &mut self.login_block
    }

    /// Whether this explorer shows a file opened from outside, so its catalogs distrust it.
    pub fn untrusted_file(&self) -> bool {
        self.untrusted_file
    }

    /// Collapses exactly `paths`, leaving out any that are not folders of the workspace.
    pub fn set_collapsed(
        &mut self,
        paths: impl IntoIterator<Item = FolderPath>,
        cx: &mut Context<Self>,
    ) {
        let folders = self.workspace.folders();
        self.collapsed = paths
            .into_iter()
            .filter(|path| folders.iter().any(|f| f.path() == path))
            .collect();
        cx.notify();
    }

    /// Moves each collapsed path to where `map` says it went; a path mapped to None expands.
    pub fn remap_folders(
        &mut self,
        map: impl Fn(&FolderPath) -> Option<FolderPath>,
        cx: &mut Context<Self>,
    ) {
        self.collapsed = self.collapsed.iter().filter_map(map).collect();
        cx.notify();
    }

    /// Swaps the workspace, keeping selection, collapse and expansion by name and path; closes the
    /// catalog sessions of connections whose session fields changed or that are gone.
    pub fn set_workspace(
        &mut self,
        ws: Arc<Workspace>,
        cx: &mut Context<Self>,
    ) -> Vec<CatalogClosing> {
        // Swap first, so every runner `send` starts from here on opens on the new settings.
        let old = std::mem::replace(&mut self.workspace, ws);
        self.tree.set_workspace(Arc::clone(&self.workspace));
        self.login_block.set_workspace(&self.workspace);
        mark_key_browsers(&mut self.tree, &self.workspace);
        // Gone: a declared connection dropped, or a runner's name (a child too) that no longer
        // resolves.
        let mut gone: Vec<String> = old
            .connections()
            .iter()
            .map(|c| c.name().to_owned())
            .chain(self.catalogs.keys().cloned())
            .filter(|name| self.workspace.connection(name).is_none())
            .collect();
        gone.sort();
        gone.dedup();
        let stale: Vec<String> = self
            .catalogs
            .keys()
            .filter(|name| {
                let (was, now) = (old.connection(name), self.workspace.connection(name));
                !matches!((was, now), (Some(a), Some(b)) if a.same_session(&b))
            })
            .cloned()
            .collect();
        let closings: Vec<CatalogClosing> = stale
            .iter()
            .filter_map(|name| self.catalogs.remove(name))
            .map(|(runner, _pump)| runner.close())
            .collect();
        for name in &gone {
            self.tree.forget(name);
            self.auto_opened.remove(name);
            // Keyed by name, so a later connection of that name starts clean.
            self.session_links.remove(name);
            self.good.remove(name);
            if self.hovered.as_ref() == Some(name) {
                self.hovered = None;
            }
        }
        if self
            .pending_insert
            .as_ref()
            .is_some_and(|(c, _, _)| gone.contains(c))
        {
            self.pending_insert = None;
            cx.emit(SidebarEvent::Notice(Notice {
                text: "Generate INSERT cancelled: the connection is gone".into(),
                kind: NoticeKind::Warning,
            }));
        }
        if self
            .revealing
            .as_ref()
            .is_some_and(|p| gone.contains(&p.conn))
        {
            self.revealing = None;
        }
        // A connection that became a parent, stopped being one or changed its list keeps its
        // session, but what expanding it shows changed, so its levels load again too.
        let reshaped = self.workspace.connections().iter().any(|c| {
            old.declared(c.name())
                .is_some_and(|was| was.databases() != c.databases())
        });
        // A changed connection's expanded levels reload through a fresh runner; unchanged ones
        // reload through their open sessions. Database lists stay unless their parent changed.
        if !stale.is_empty() || !gone.is_empty() || reshaped {
            let requests = self.tree.reload();
            self.reload_levels(requests, cx);
        }
        // The selection is keyed by name and path, so it carries over as is; `selected()`
        // resolves it against the new workspace.
        let folders = self.workspace.folders();
        self.collapsed
            .retain(|path| folders.iter().any(|f| f.path() == path));
        cx.notify();
        closings
    }

    // The runner starts on its connection's first load; the pump applies replies in batches
    // so a burst of loads renders once.
    fn send(&mut self, request: LoadRequest, cx: &mut Context<Self>) {
        if self.closed {
            return;
        }
        let LoadRequest {
            conn,
            generation,
            query,
        } = request;
        if !self.catalogs.contains_key(&conn) {
            let spec = RunnerSpec {
                workspace: Arc::clone(&self.workspace),
                connection: conn.clone(),
                store: Arc::clone(&self.services.store),
                env: Arc::clone(&self.services.env),
                ssh: self.services.ssh.clone(),
                untrusted_file: self.untrusted_file,
            };
            let runner = spawn_catalog(&tokio_bridge::handle(cx), spec);
            self.catalogs_started += 1;
            let replies = runner.replies();
            let name = conn.clone();
            let pump = cx.spawn(async move |this, cx| {
                while let Ok(first) = replies.recv().await {
                    let mut queued = vec![first];
                    while let Ok(next) = replies.try_recv() {
                        queued.push(next);
                    }
                    let alive = this.update(cx, |s, cx| s.take_replies(&name, queued, cx));
                    if alive.is_err() {
                        return;
                    }
                }
            });
            self.catalogs.insert(conn.clone(), (runner, pump));
        }
        if let Some((runner, _)) = self.catalogs.get(&conn) {
            runner.load(generation, query);
        }
    }

    // Counts leave the batch as notices and definitions as events, and neither reaches the
    // tree; the levels are applied, then a Generate INSERT waiting on one of them copies its
    // SQL or warns that it failed.
    fn take_replies(&mut self, conn: &str, replies: Vec<CatalogReply>, cx: &mut Context<Self>) {
        let mut failed_insert = None;
        let mut schemas_landed = false;
        for r in replies {
            schemas_landed |= matches!(r.query, CatalogQuery::Schemas);
            if let CatalogQuery::Count { rel } = &r.query {
                let notice = match &r.result {
                    Ok(CatalogData::Count(n)) => Notice {
                        text: count_text(&self.tree.shown_name(conn, rel), *n),
                        kind: NoticeKind::Info,
                    },
                    Ok(_) => Notice {
                        text: "Count failed: unexpected catalog reply".into(),
                        kind: NoticeKind::Warning,
                    },
                    Err(e) => Notice {
                        text: format!("Count failed: {e}"),
                        kind: NoticeKind::Warning,
                    },
                };
                cx.emit(SidebarEvent::Notice(notice));
                continue;
            }
            if let CatalogQuery::Definition { object } = &r.query {
                let result = match r.result {
                    Ok(CatalogData::Definition(d)) => Ok(d),
                    Ok(_) => Err("unexpected catalog reply".to_owned()),
                    Err(e) => Err(e),
                };
                cx.emit(SidebarEvent::Definition {
                    connection: conn.to_owned(),
                    object: object.clone(),
                    result,
                });
                continue;
            }
            if let (Some((c, rel, _)), CatalogQuery::Columns { rel: got }, Err(e)) =
                (&self.pending_insert, &r.query, &r.result)
                && c == conn
                && rel == got
                && self.tree.is_current(conn, r.generation)
            {
                failed_insert = Some(e.clone());
            }
            self.tree.apply(conn, r);
        }
        if let Some(at) = self.tree.news(conn).connected_at {
            self.raise_good(conn, at);
        }
        if let Some(e) = failed_insert {
            self.pending_insert = None;
            cx.emit(SidebarEvent::Notice(Notice {
                text: format!("Generate INSERT failed: {e}"),
                kind: NoticeKind::Warning,
            }));
        } else if self
            .pending_insert
            .as_ref()
            .is_some_and(|(c, _, _)| c == conn)
        {
            self.copy_insert_when_loaded(cx);
        }
        if schemas_landed {
            self.open_auto_schema(conn, cx);
        }
        self.advance_reveal(cx);
        self.load_objects(cx);
        cx.notify();
    }

    // A connection showing a single schema, or a MySQL one naming its database, opens that
    // schema once so its tables show straight away; a failed load is not an open, so Retry
    // still gets one.
    fn open_auto_schema(&mut self, conn: &str, cx: &mut Context<Self>) {
        if self.auto_opened.contains(conn)
            || !self.tree.is_expanded(&NodeKey::Connection(conn.to_owned()))
        {
            return;
        }
        let Some(schema) = self.tree.auto_open_schema(conn) else {
            return;
        };
        let key = NodeKey::Schema {
            conn: conn.to_owned(),
            schema: schema.to_owned(),
        };
        self.auto_opened.insert(conn.to_owned());
        if let Some(request) = self.tree.expand(&key) {
            self.send(request, cx);
        }
    }

    // Copies the pending INSERT once its columns are in the tree; until then it keeps waiting.
    fn copy_insert_when_loaded(&mut self, cx: &mut Context<Self>) {
        let Some((conn, rel, engine)) = &self.pending_insert else {
            return;
        };
        let Some(columns) = self.tree.columns(conn, rel) else {
            return;
        };
        let names: Vec<&str> = columns.iter().map(|c| c.name()).collect();
        let sql = insert_sql(*engine, rel, &names);
        cx.write_to_clipboard(ClipboardItem::new_string(sql));
        // A delayed copy can land long after the click, so every copy says what it wrote.
        let text = format!("INSERT for {} copied", self.tree.shown_name(conn, rel));
        self.pending_insert = None;
        cx.emit(SidebarEvent::Notice(Notice {
            text,
            kind: NoticeKind::Success,
        }));
    }

    // Generate INSERT: copies at once when the columns are loaded, else loads them without
    // expanding the row and copies when they land.
    fn generate_insert(
        &mut self,
        conn: &str,
        rel: &RelationRef,
        engine: Engine,
        cx: &mut Context<Self>,
    ) {
        self.pending_insert = Some((conn.to_owned(), rel.clone(), engine));
        self.copy_insert_when_loaded(cx);
        if self.pending_insert.is_some() {
            // An absent level loads; one that failed earlier is retried rather than awaited.
            let columns = CatalogQuery::Columns { rel: rel.clone() };
            self.ensure_loaded(conn, &[columns], cx);
            let node = NodeKey::Relation {
                conn: conn.to_owned(),
                rel: rel.clone(),
            };
            self.retry(node, cx);
        }
    }

    // Count rows rides the catalog runner; its reply comes back through `take_replies`.
    fn count_rows(&mut self, conn: &str, rel: &RelationRef, cx: &mut Context<Self>) {
        let request = LoadRequest {
            conn: conn.to_owned(),
            generation: self.tree.generation(),
            query: CatalogQuery::Count { rel: rel.clone() },
        };
        self.send(request, cx);
    }

    fn toggle(&mut self, path: &FolderPath, cx: &mut Context<Self>) {
        if !self.collapsed.remove(path) {
            self.collapsed.insert(path.clone());
        }
        cx.emit(SidebarEvent::CollapseChanged);
        cx.notify();
    }

    fn open_relation(
        &mut self,
        conn: &str,
        rel: &RelationRef,
        kind: RelationKind,
        cx: &mut Context<Self>,
    ) {
        // The owner selects the connection once the tab opens, which it may decline.
        cx.emit(SidebarEvent::OpenRelation {
            connection: conn.to_owned(),
            rel: rel.clone(),
            kind,
        });
        cx.notify();
    }

    fn open_key(&mut self, conn: &str, db: u32, key: Vec<u8>, cx: &mut Context<Self>) {
        cx.emit(SidebarEvent::OpenKey {
            connection: conn.to_owned(),
            db,
            key,
        });
    }

    fn open_s3_object(&mut self, conn: &str, bucket: String, key: String, cx: &mut Context<Self>) {
        cx.emit(SidebarEvent::OpenObject {
            connection: conn.to_owned(),
            bucket,
            key,
        });
    }

    // Asks the next page of the S3 level `key` lists, if it is one; false otherwise, so a
    // bucket named like a Redis DB never reaches the key pager.
    fn load_more_objects(&mut self, key: &NodeKey, cx: &mut Context<Self>) -> bool {
        let conn = node_connection(key);
        if !self.tree.is_object_browser(conn) {
            return false;
        }
        if let Some((bucket, prefix)) = node_bucket(key)
            && let Some(request) = self.tree.load_more_objects(conn, bucket, prefix)
        {
            self.send(request, cx);
        }
        cx.notify();
        true
    }

    // A DynamoDB index has no definition, so opening one runs its PartiQL SELECT instead;
    // any other object shows its definition where the engine keeps one.
    fn open_object(&mut self, connection: String, object: ObjectRef, cx: &mut Context<Self>) {
        let engine = self.workspace.connection(&connection).map(|c| c.engine());
        match (&object, engine) {
            (ObjectRef::Index { rel, name, .. }, Some(Engine::Dynamodb)) => {
                let sql = index_select_sql(Engine::Dynamodb, rel, name);
                cx.emit(SidebarEvent::OpenIndex { connection, sql });
            }
            (_, Some(engine)) if !offers_definition(engine, &object) => {}
            _ => cx.emit(SidebarEvent::ViewDefinition { connection, object }),
        }
    }

    /// Sets DB `db`'s key filter on `conn` and rescans it when open.
    pub fn filter_keys(&mut self, conn: &str, db: u32, filter: KeyFilter, cx: &mut Context<Self>) {
        if let Some(request) = self.tree.filter_keys(conn, db, filter) {
            self.send(request, cx);
        }
        cx.notify();
    }

    // Asks for DB `db`'s key filter as `<pattern> [type:<kind>]`, starting from the current one.
    fn ask_key_filter(
        &mut self,
        conn: String,
        db: u32,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let initial = filter_text(&self.tree.key_filter(&conn, db));
        let spec = TextAsk {
            title: "Filter keys".into(),
            hint: format!("A pattern such as user:*, and optionally type:hash, in db{db}").into(),
            ok: "Filter".into(),
            initial,
            check: Rc::new(|text| parse_key_filter(text).err().map(SharedString::from)),
        };
        let reply = ask_text(spec, window, cx);
        cx.spawn(async move |this, cx| {
            let Ok(text) = reply.recv().await else { return };
            let Ok(filter) = parse_key_filter(&text) else {
                return;
            };
            let _ = this.update(cx, |s, cx| s.filter_keys(&conn, db, filter, cx));
        })
        .detach();
    }

    // Enter opens a selected connection's or child connection's tab and a selected relation as
    // its double click does, and asks for a selected object's definition (a DynamoDB index runs
    // instead); on Load more or a failed row it does what a click on the row or its Retry does.
    // Any other selection lets the key go on.
    fn open_selected(&mut self, _: &OpenSelected, _: &mut Window, cx: &mut Context<Self>) {
        if let (Some(Selection::Connection(_)), Some(ix)) = (&self.selection, self.selected()) {
            self.open(ix, cx);
            return;
        }
        if let Some(Selection::Node(NodeKey::Connection(child))) = &self.selection {
            cx.emit(SidebarEvent::NewQuery {
                connection: child.clone(),
                sql: String::new(),
            });
            return;
        }
        if let Some(Selection::Status { key, aria }) = self.selection.clone() {
            self.activate_status(&key, &aria, cx);
            return;
        }
        if let Some((connection, object)) = self.selected_object() {
            self.open_object(connection, object, cx);
            return;
        }
        if let Some(Selection::Key { conn, db, key }) = self.selection.clone() {
            self.open_key(&conn, db, key, cx);
            return;
        }
        if let Some(Selection::S3Object { conn, bucket, key }) = self.selection.clone() {
            self.open_s3_object(&conn, bucket, key, cx);
            return;
        }
        if let Some(Selection::Node(key @ NodeKey::Prefix { .. })) = self.selection.clone() {
            self.toggle_node(key, cx);
            return;
        }
        let Some(Selection::Node(NodeKey::Relation { conn, rel })) = self.selection.clone() else {
            cx.propagate();
            return;
        };
        let kind = self.tree.relations(&conn, rel.schema()).and_then(|l| {
            l.items()
                .iter()
                .find(|r| r.name() == rel.name())
                .map(|r| r.kind())
        });
        match kind {
            Some(kind) => self.open_relation(&conn, &rel, kind, cx),
            None => cx.propagate(),
        }
    }

    // Load more fetches the next key page and a failed row retries its load; the row is
    // looked up again, since it may have changed kind since it was selected.
    fn activate_status(&mut self, key: &NodeKey, aria: &str, cx: &mut Context<Self>) {
        self.rebuild(cx);
        let kind = self.rows.iter().find_map(|row| match row {
            SidebarRow::Catalog(r, ..) if r.aria == aria => Some(r.kind.clone()),
            SidebarRow::Catalog(..) | SidebarRow::Explorer(_) => None,
        });
        match kind {
            Some(RowKind::LoadMore) if self.load_more_objects(key, cx) => {}
            Some(RowKind::LoadMore) => {
                if let Some(db) = node_db(key)
                    && let Some(request) = self.tree.load_more_keys(node_connection(key), db)
                {
                    self.send(request, cx);
                }
                cx.notify();
            }
            Some(RowKind::Failed { .. }) => self.retry(key.clone(), cx),
            _ => {}
        }
    }

    // The tree keys walk the rows a click can select or Enter can act on, so columns and
    // passive status rows are passed over. Each one rebuilds first, so a key pressed before the next frame sees fresh rows.
    fn select_prev(&mut self, _: &TreeSelectPrev, _: &mut Window, cx: &mut Context<Self>) {
        self.step(false, cx);
    }

    fn select_next(&mut self, _: &TreeSelectNext, _: &mut Window, cx: &mut Context<Self>) {
        self.step(true, cx);
    }

    fn select_first(&mut self, _: &TreeSelectFirst, _: &mut Window, cx: &mut Context<Self>) {
        self.rebuild(cx);
        if let Some(ix) = (0..self.rows.len()).find(|&i| row_selection(&self.rows[i]).is_some()) {
            self.move_to(ix, cx);
        }
    }

    fn select_last(&mut self, _: &TreeSelectLast, _: &mut Window, cx: &mut Context<Self>) {
        self.rebuild(cx);
        if let Some(ix) = (0..self.rows.len()).rfind(|&i| row_selection(&self.rows[i]).is_some()) {
            self.move_to(ix, cx);
        }
    }

    // One selectable row down or up, stopping at the ends; with no visible selection the walk
    // starts at the first row going down and the last going up.
    fn step(&mut self, down: bool, cx: &mut Context<Self>) {
        self.rebuild(cx);
        let nav: Vec<usize> = (0..self.rows.len())
            .filter(|&i| row_selection(&self.rows[i]).is_some())
            .collect();
        let at = self
            .selected_row()
            .and_then(|ix| nav.iter().position(|&i| i == ix));
        let next = match (at, down) {
            (Some(p), true) => nav.get(p + 1),
            (Some(p), false) => p.checked_sub(1).and_then(|p| nav.get(p)),
            (None, true) => nav.first(),
            (None, false) => nav.last(),
        };
        if let Some(&ix) = next {
            self.move_to(ix, cx);
        }
    }

    // Right opens a closed row through the same path as its chevron, lazy loads included; on
    // an open row it moves to the first child, and on a leaf it does nothing.
    fn expand_selected(&mut self, _: &TreeExpand, _: &mut Window, cx: &mut Context<Self>) {
        self.rebuild(cx);
        let Some(ix) = self.selected_row() else {
            return;
        };
        match self.row_toggle(ix) {
            Some((false, toggle)) => self.apply_toggle(toggle, cx),
            Some((true, _)) if self.child_of(ix) => self.move_to(ix + 1, cx),
            _ => {}
        }
    }

    // Left closes an open row; on a closed row or a leaf it moves to the parent.
    fn collapse_selected(&mut self, _: &TreeCollapse, _: &mut Window, cx: &mut Context<Self>) {
        self.rebuild(cx);
        let Some(ix) = self.selected_row() else {
            return;
        };
        match self.row_toggle(ix) {
            Some((true, toggle)) => self.apply_toggle(toggle, cx),
            _ => {
                if let Some(parent) = self.parent_row(ix) {
                    self.move_to(parent, cx);
                }
            }
        }
    }

    // The visible row holding the selection, if any.
    fn selected_row(&self) -> Option<usize> {
        let selection = self.selection.as_ref()?;
        self.rows
            .iter()
            .position(|row| row_selection(row).as_ref() == Some(selection))
    }

    fn move_to(&mut self, ix: usize, cx: &mut Context<Self>) {
        let Some(selection) = self.rows.get(ix).and_then(row_selection) else {
            return;
        };
        if self.selection.as_ref() != Some(&selection) {
            self.set_selection(selection, cx);
        }
        self.scroll.scroll_to_item(ix, ScrollStrategy::Nearest);
    }

    // Whether row `ix` is open, and what toggles it; None for a row that cannot open.
    fn row_toggle(&self, ix: usize) -> Option<(bool, RowToggle)> {
        match self.rows.get(ix)? {
            SidebarRow::Explorer(r) => match &r.item {
                WorkspaceItem::Folder(path) => Some((r.expanded, RowToggle::Folder(path.clone()))),
                WorkspaceItem::Connection(name) => {
                    let key = NodeKey::Connection(name.clone());
                    Some((self.tree.is_expanded(&key), RowToggle::Node(key)))
                }
            },
            // An object row is a leaf, though it carries its group's key.
            SidebarRow::Catalog(r, ..)
                if matches!(
                    r.kind,
                    RowKind::SchemaObject { .. } | RowKind::Key(_) | RowKind::Object(_)
                ) =>
            {
                None
            }
            SidebarRow::Catalog(r, ..) => {
                row_selection(&self.rows[ix]).map(|_| (r.expanded, RowToggle::Node(r.key.clone())))
            }
        }
    }

    fn apply_toggle(&mut self, toggle: RowToggle, cx: &mut Context<Self>) {
        match toggle {
            RowToggle::Folder(path) => self.toggle(&path, cx),
            RowToggle::Node(key) => self.toggle_node(key, cx),
        }
    }

    // Whether the row after `ix` is a selectable child of it. Folder and connection rows are
    // matched by path, since deep folders share one capped indent.
    fn child_of(&self, ix: usize) -> bool {
        let Some(next) = self.rows.get(ix + 1).filter(|r| row_selection(r).is_some()) else {
            return false;
        };
        match (&self.rows[ix], next) {
            (SidebarRow::Explorer(r), SidebarRow::Explorer(n)) => match (&r.item, &n.item) {
                (WorkspaceItem::Folder(p), WorkspaceItem::Folder(q)) => {
                    q.parent().as_ref() == Some(p)
                }
                (WorkspaceItem::Folder(p), WorkspaceItem::Connection(c)) => self
                    .workspace
                    .connection(c)
                    .is_some_and(|c| c.folder() == Some(p)),
                _ => false,
            },
            (SidebarRow::Explorer(r), SidebarRow::Catalog(..)) => {
                matches!(r.item, WorkspaceItem::Connection(_))
            }
            (SidebarRow::Catalog(r, ..), SidebarRow::Catalog(n, ..)) => n.depth > r.depth,
            _ => false,
        }
    }

    // The parent's visible row: a folder or connection's folder by path, a catalog row's
    // nearest shallower row above it.
    fn parent_row(&self, ix: usize) -> Option<usize> {
        let folder_row = |path: &FolderPath| {
            self.rows.iter().position(|r| {
                matches!(r, SidebarRow::Explorer(e)
                    if matches!(&e.item, WorkspaceItem::Folder(p) if p == path))
            })
        };
        match self.rows.get(ix)? {
            SidebarRow::Explorer(r) => match &r.item {
                WorkspaceItem::Folder(path) => folder_row(&path.parent()?),
                WorkspaceItem::Connection(name) => {
                    folder_row(self.workspace.connection(name)?.folder()?)
                }
            },
            SidebarRow::Catalog(r, ..) => (0..ix).rev().find(|&i| match &self.rows[i] {
                SidebarRow::Explorer(_) => true,
                SidebarRow::Catalog(p, ..) => p.depth < r.depth,
            }),
        }
    }

    fn open(&mut self, ix: usize, cx: &mut Context<Self>) {
        // The row click already selected; the owner focuses or opens the connection's tab.
        cx.emit(SidebarEvent::Open(ix));
        cx.notify();
    }

    // Each connection row is followed by its catalog rows, one level deeper.
    fn rebuild(&mut self, cx: &Context<Self>) {
        let filter = self.filter.read(cx).value();
        let mut rows = Vec::new();
        let mut visible = 0;
        for row in explorer_rows(&self.workspace, &self.collapsed) {
            let conn = match &row.item {
                WorkspaceItem::Connection(name) => self.workspace.connection(name),
                WorkspaceItem::Folder(_) => None,
            };
            // Deep folders stop indenting; catalog rows indent from the capped depth.
            let depth = shown_depth(row.depth);
            rows.push(SidebarRow::Explorer(ExplorerRow { depth, ..row }));
            let Some(conn) = conn else { continue };
            for c in self.tree.rows(conn.name(), depth + 1, &filter) {
                let owner = CatalogOwner {
                    folder: conn.folder().cloned(),
                    color: conn.effective_color(),
                };
                rows.push(SidebarRow::Catalog(Box::new(c), visible, owner));
                visible += 1;
            }
        }
        self.rows = Rc::new(rows);
    }

    /// The colour row `ix` shows: a folder's or connection's own, else the nearest folder's, and
    /// for a catalog row its connection's. `None` past the last row, `Some(None)` uncoloured.
    pub fn row_color(&self, ix: usize) -> Option<Option<Color>> {
        Some(match self.rows.get(ix)? {
            SidebarRow::Explorer(r) => match &r.item {
                WorkspaceItem::Folder(_) => self.workspace.folders()[r.index].effective_color(),
                WorkspaceItem::Connection(_) => {
                    self.workspace.connections()[r.index].effective_color()
                }
            },
            SidebarRow::Catalog(_, _, owner) => owner.color,
        })
    }

    fn row_paint(color: Option<Color>, selected: bool, cx: &App) -> RowPaint {
        let theme = cx.theme();
        let plain = RowPaint {
            fill: if selected {
                theme.list_active
            } else {
                theme.sidebar
            },
            guide: theme.border,
            ring: None,
        };
        match row_look(color, selected, settings::color_backgrounds(cx)) {
            RowLook::Plain => plain,
            RowLook::Ringed => RowPaint {
                ring: Some(theme.primary),
                ..plain
            },
            RowLook::Tinted(color) => {
                let fill = tint_on(theme.sidebar, color);
                RowPaint {
                    fill,
                    guide: guide_on(fill, cx),
                    ring: None,
                }
            }
        }
    }

    // The three edges beside the accent bar, which closes the ring on the left. Absolute, so a
    // selected row keeps its layout.
    fn ring(color: Hsla) -> gpui_kit::Div {
        div()
            .absolute()
            .inset_0()
            .border_t_1()
            .border_r_1()
            .border_b_1()
            .border_color(color)
    }

    fn render_rows(&mut self, range: Range<usize>, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let rows = Rc::clone(&self.rows);
        rows[range.start.min(rows.len())..range.end.min(rows.len())]
            .iter()
            .map(|row| match row {
                SidebarRow::Explorer(r) => self.explorer_row(r, cx),
                SidebarRow::Catalog(r, visible, owner) => self.catalog_row(r, *visible, owner, cx),
            })
            .collect()
    }

    // Every row reserves a 12 px lead slot (chevron or nothing) and the accent bar's 2 px,
    // so names line up per depth whether or not a row is tagged, expandable or selected.
    // Each ancestor depth draws a hairline guide centred under that ancestor's lead slot.
    pub(crate) fn row_base(depth: usize, guide: Hsla, height: Pixels) -> gpui_kit::Div {
        let guides = (0..depth).map(move |d| {
            div()
                .absolute()
                .top_0()
                .bottom_0()
                .left(px(INSET + INDENT * d as f32 + LEAD / 2. - 0.5))
                .w(px(1.))
                .bg(guide)
        });
        div()
            .relative()
            .children(guides)
            .w_full()
            .flex()
            .flex_none()
            .items_center()
            .gap_2()
            .h(height)
            .pl(px(INSET + INDENT * depth as f32))
            .pr_3()
            .min_w_0()
            .border_l_2()
            .overflow_hidden()
            .whitespace_nowrap()
    }

    // A row that takes a dragged item into `target`, highlighted while one hovers it. A refused
    // drop is still taken by the row, so it never falls through to the list body.
    fn drop_target<E: StatefulInteractiveElement>(
        row: E,
        target: Option<FolderPath>,
        cx: &mut Context<Self>,
    ) -> E {
        let (wash, bar) = (drop_wash(cx), cx.theme().primary);
        let allowed = target.clone();
        row.can_drop(move |d, _, _| {
            d.downcast_ref::<DraggedItem>()
                .is_some_and(|d| drop_allowed(&d.0, allowed.as_ref()))
        })
        .drag_over(move |style, _: &DraggedItem, _, _| style.bg(wash).border_color(bar))
        .on_drop(cx.listener(move |_, d: &DraggedItem, _, cx| {
            cx.emit(SidebarEvent::Move {
                item: d.0.clone(),
                to: target.clone(),
            });
        }))
    }

    // Folder and connection rows drag themselves, shown as a name chip under the pointer.
    fn draggable<E: StatefulInteractiveElement>(row: E, item: WorkspaceItem) -> E {
        row.on_drag(DraggedItem(item), |d, _, _, cx| {
            cx.new(|_| DragPreview(d.0.clone()))
        })
    }

    // A right-click records `item` for the context menu, which builds after the mouse down.
    fn menu_target<E: InteractiveElement>(row: E, item: ExplorerTarget, cx: &Context<Self>) -> E {
        row.on_mouse_down(
            MouseButton::Right,
            cx.listener(move |this, _, _, _| this.menu_target = Some(item.clone())),
        )
    }

    pub(crate) fn chevron(expanded: bool, color: Hsla) -> Icon {
        let name = if expanded {
            Icons::ChevronDown
        } else {
            Icons::ChevronRight
        };
        Icon::new(name).size_3().text_color(color)
    }

    // The 14 px node glyph after the lead slot; an empty slot keeps status text aligned.
    fn glyph(name: Option<IconName>, color: Hsla) -> gpui_kit::Div {
        let slot = div().size(px(GLYPH)).flex_none().flex().items_center();
        match name {
            Some(name) => slot.child(ui::icon(name, px(GLYPH), color)),
            None => slot,
        }
    }

    // Shift+F10 opens the menu on the selected row, whatever an earlier right-click landed on.
    fn target_selected(&mut self, _: &ShowContextMenu, _: &mut Window, _: &mut Context<Self>) {
        let row = self.selected_row().and_then(|ix| self.rows.get(ix));
        self.menu_target = row.map(ExplorerTarget::from);
    }

    fn explorer_row(&mut self, row: &ExplorerRow, cx: &mut Context<Self>) -> AnyElement {
        let dim = theme::dim(cx);
        let theme = cx.theme();
        let (muted, accent) = (theme.muted_foreground, theme.primary);
        let ws = Arc::clone(&self.workspace);
        let height = settings::active_metrics(cx).tree_row;
        let lead = || div().w(px(LEAD)).flex_none().flex().justify_center();
        match &row.item {
            WorkspaceItem::Folder(path) => {
                // A tagged folder marks itself with a square, a stripe and a tint in its colour.
                let color = ws.folders()[row.index].effective_color();
                let selected = self.selection.as_ref() == Some(&Selection::Folder(path.clone()));
                let paint = Self::row_paint(color, selected, cx);
                // The row selects; only the chevron collapses, keeping its click to itself.
                let toggle = lead()
                    .id(part_id("folder-toggle", path.as_str()))
                    .test_support()
                    .child(Self::chevron(row.expanded, muted))
                    .on_click(cx.listener({
                        let path = path.clone();
                        move |this, e: &ClickEvent, _, cx| {
                            cx.stop_propagation();
                            if e.click_count() == 1 {
                                this.toggle(&path, cx);
                            }
                        }
                    }));
                let row_el = Self::row_base(row.depth, paint.guide, height)
                    .cursor_pointer()
                    .id(folder_id(path))
                    .role(Role::TreeItem)
                    .aria_label(path.as_str().to_owned())
                    .aria_selected(selected)
                    .test_support()
                    .bg(paint.fill)
                    .border_color(if selected {
                        accent
                    } else {
                        color.map_or(paint.fill, tag_color)
                    })
                    .children(paint.ring.map(Self::ring))
                    .on_click(cx.listener({
                        let path = path.clone();
                        move |this, _, window, cx| {
                            window.focus(&this.focus, cx);
                            this.set_selection(Selection::Folder(path.clone()), cx)
                        }
                    }))
                    .child(toggle)
                    .child(Self::glyph(
                        Some(if row.expanded {
                            Icons::FolderOpen
                        } else {
                            Icons::Folder
                        }),
                        muted,
                    ))
                    // The mark's slot is always reserved, as on connection rows.
                    .child(
                        tag_mark(color)
                            .id(part_id("folder-dot", path.as_str()))
                            .aria_label(color.map_or("none", color_name))
                            .test_support(),
                    )
                    .child(div().min_w_0().truncate().child(path.name().to_owned()));
                let target = ExplorerTarget::from(row);
                let row_el = Self::menu_target(row_el, target, cx);
                let row_el = Self::draggable(row_el, row.item.clone());
                Self::drop_target(row_el, Some(path.clone()), cx).into_any_element()
            }
            WorkspaceItem::Connection(_) => {
                let (ix, c) = (row.index, &ws.connections()[row.index]);
                let key = NodeKey::Connection(c.name().to_owned());
                let expanded = self.tree.is_expanded(&key);
                // The chevron expands without opening a tab, so it keeps the click to itself.
                let toggle = lead()
                    .id(part_id("connection-toggle", c.name()))
                    .test_support()
                    .child(Self::chevron(expanded, muted))
                    .on_click(cx.listener(move |this, e: &ClickEvent, _, cx| {
                        cx.stop_propagation();
                        if e.click_count() == 1 {
                            this.toggle_node(key.clone(), cx);
                        }
                    }));
                // The mark's slot is always reserved, so tagged and untagged names line up.
                let mark = tag_mark(c.effective_color());
                let mark = match c.effective_color() {
                    Some(color) => mark
                        .id(part_id("connection-color", c.name()))
                        .aria_label(color_name(color))
                        .test_support()
                        .into_any_element(),
                    None => mark.into_any_element(),
                };
                let selected =
                    self.selection.as_ref() == Some(&Selection::Connection(c.name().to_owned()));
                let paint = Self::row_paint(c.effective_color(), selected, cx);
                // The edit button shows only on the hovered or selected row, and keeps its click
                // to itself so it never opens a tab. Its kinds start outside `connection-`, so
                // the pilot's `kind-name` spelling never matches a connection named `edit-x`.
                let name = c.name().to_owned();
                let hovered = self.hovered.as_deref() == Some(c.name());
                let gear = theme::affordance(cx);
                let edit = (!self.file_mode && (selected || hovered)).then(|| {
                    Button::new(part_id("edit-connection", c.name()))
                        .accessibility_id(part_a11y_id("edit-connection", c.name()))
                        .accessibility_label("Edit connection")
                        .ghost()
                        .xsmall()
                        .child(
                            div()
                                .id(part_id("edit-glyph", c.name()))
                                .test_support()
                                .size(px(GLYPH))
                                .child(ui::icon(Icons::Settings, px(GLYPH), gear)),
                        )
                        .tooltip("Edit connection")
                        .on_click(cx.listener(move |_, _, _, cx| {
                            cx.stop_propagation();
                            cx.emit(SidebarEvent::Edit(name.clone()));
                        }))
                });
                // The hovered or selected row offers a blank query tab on its connection, so the
                // keyboard's selection reaches it without a pointer.
                let query_name = c.name().to_owned();
                let new_query = (selected || hovered).then(|| {
                    Button::new(part_id("connection-new-query", c.name()))
                        .accessibility_id(part_a11y_id("connection-new-query", c.name()))
                        .accessibility_label("New query")
                        .ghost()
                        .xsmall()
                        .child(ui::icon(Icons::Plus, px(GLYPH), gear))
                        .tooltip("New query")
                        .on_click(cx.listener(move |_, _, _, cx| {
                            cx.stop_propagation();
                            cx.emit(SidebarEvent::NewQuery {
                                connection: query_name.clone(),
                                sql: String::new(),
                            });
                        }))
                });
                // Leaving a row clears the hover only if no other row has claimed it since.
                let hover_name = c.name().to_owned();
                let tip_key = NodeKey::Connection(c.name().to_owned());
                let click_key = tip_key.clone();
                let show_tip = self.tip_allowed(&tip_key, false);
                let link = self.link(c.name());
                let listed =
                    link == LinkState::Idle && matches!(c.databases(), Some(Databases::Listed(_)));
                let row_el = Self::row_base(row.depth, paint.guide, height)
                    .cursor_pointer()
                    .id(connection_id(c.name()))
                    .role(Role::TreeItem)
                    .accessibility_id(connection_a11y_id(c.name()))
                    .aria_label(c.name().to_owned())
                    .aria_selected(selected)
                    .test_support()
                    .bg(paint.fill)
                    .border_color(if selected { accent } else { paint.fill })
                    .children(paint.ring.map(Self::ring))
                    // Every click selects; the second click of a double click toggles, as the
                    // chevron does, so a triple click toggles once. Enter and + open a tab.
                    .on_click(cx.listener(move |this, e: &ClickEvent, window, cx| {
                        window.focus(&this.focus, cx);
                        this.quiet_tip_on_click(&click_key, false, cx);
                        this.select(ix, cx);
                        if e.click_count() == 2 {
                            this.toggle_node(click_key.clone(), cx);
                        }
                    }))
                    .on_hover(cx.listener(move |this, over: &bool, _, cx| {
                        if *over {
                            this.hovered = Some(hover_name.clone());
                        } else if this.hovered.as_deref() == Some(&hover_name) {
                            this.hovered = None;
                        }
                        this.quiet_tip_on_hover(&tip_key, false, *over, cx);
                        cx.notify();
                    }))
                    .tooltip_show_delay(TREE_TOOLTIP_DELAY)
                    .when(show_tip, |row| {
                        // Built when it opens: judging the fields for each row and frame is waste.
                        let (ws, name) = (Arc::clone(&self.workspace), c.name().to_owned());
                        row.tooltip(move |window, cx| {
                            let tip = ws.connection(&name).map(|c| connection_tooltip(&c));
                            theme::tooltip(tip.unwrap_or_else(|| name.clone()), window, cx)
                        })
                    })
                    .child(toggle)
                    .child(Self::glyph(Some(engine_icon(c.engine())), muted))
                    .child(mark)
                    .child(div().min_w_0().truncate().child(c.name().to_owned()))
                    .when_some(link_glyph(c.name(), &link, cx), |row, glyph| {
                        row.child(glyph)
                    })
                    // A parent with a written list has no session of its own, so while idle it
                    // says so instead of leaving the status slot empty.
                    .when(listed, |row| row.child(listed_marker(c.name(), cx)))
                    .child(div().flex_1())
                    .when(self.shows_lock(c), |row| {
                        row.child(
                            div()
                                .id(part_id("connection-lock", c.name()))
                                .aria_label("read-only")
                                .test_support()
                                .flex_none()
                                .child(ui::icon(Icons::Lock, px(GLYPH), dim)),
                        )
                    })
                    .children(new_query)
                    .children(edit);
                let target = ExplorerTarget::from(row);
                let row_el = Self::menu_target(row_el, target, cx);
                let row_el = Self::draggable(row_el, row.item.clone());
                Self::drop_target(row_el, c.folder().cloned(), cx).into_any_element()
            }
        }
    }

    // Whether connection `conn`'s `ai.hidden` hides column `column` of the relation `key` names;
    // the list is short and only visible rows ask, so a lookup per row stays cheap.
    fn ai_hides(&self, conn: &str, key: &NodeKey, column: &str) -> bool {
        let NodeKey::Relation { rel, .. } = key else {
            return false;
        };
        self.workspace.connection(conn).is_some_and(|c| {
            c.ai().is_some_and(|ai| {
                ai.hides(c.engine(), c.database(), rel.schema(), rel.name(), column)
            })
        })
    }

    // Schema, kind, relation and object group rows select on a click and expand only through
    // their chevron; a relation opens as a SELECT on the double click's second, an object asks
    // for its definition. Columns and status rows are inert, apart from a failed row's Retry.
    fn catalog_row(
        &mut self,
        row: &CatalogRow,
        visible: usize,
        owner: &CatalogOwner,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let dim = theme::dim(cx);
        let theme = cx.theme();
        let (muted, danger, accent) = (theme.muted_foreground, theme.danger, theme.primary);
        let (mono, mono_size) = (theme.mono_font_family.clone(), theme.mono_font_size);
        let mono_dim = |text: String| {
            div()
                .flex_none()
                .font_family(mono.clone())
                .text_size(mono_size)
                .text_color(dim)
                .child(text)
        };
        let expandable = matches!(
            row.kind,
            RowKind::Schema
                | RowKind::Kind(_)
                | RowKind::Relation(_)
                | RowKind::Group(_)
                | RowKind::KeyFolder { .. }
                | RowKind::Prefix { .. }
                | RowKind::Database { invalid: None }
        );
        // Under a parent the rows belong to a child connection, which only the key names.
        let conn_name = node_connection(&row.key).to_owned();
        let lead = div().w(px(LEAD)).flex_none().flex().justify_center();
        // The chevron keeps its click to itself, so a double click on it toggles once.
        let lead = if expandable {
            let key = row.key.clone();
            lead.id(("tree-toggle", visible))
                .test_support()
                .child(Self::chevron(row.expanded, muted))
                .on_click(cx.listener(move |this, e: &ClickEvent, _, cx| {
                    cx.stop_propagation();
                    if e.click_count() == 1 {
                        this.toggle_node(key.clone(), cx);
                    }
                }))
                .into_any_element()
        } else {
            lead.into_any_element()
        };
        let name = |text: String| div().min_w_0().truncate().child(text);
        let icon = node_icon(&row.kind);
        let tint = if matches!(
            row.kind,
            RowKind::Column {
                primary_key: true,
                ..
            }
        ) {
            accent
        } else {
            muted
        };
        let selected = match &row.kind {
            RowKind::SchemaObject { object, .. } => {
                self.selection.as_ref()
                    == Some(&Selection::Object {
                        conn: conn_name.clone(),
                        object: object.clone(),
                    })
            }
            RowKind::Key(item) => matches!(&self.selection,
                Some(Selection::Key { conn, db, key })
                    if *conn == conn_name && Some(*db) == node_db(&row.key) && *key == item.name),
            RowKind::Failed { .. } | RowKind::LoadMore => matches!(&self.selection,
                Some(Selection::Status { aria, .. }) if *aria == row.aria),
            RowKind::Object(item) => matches!(&self.selection,
                Some(Selection::S3Object { conn, bucket, key })
                    if *conn == conn_name
                        && Some(bucket.as_str()) == node_bucket(&row.key).map(|b| b.0)
                        && *key == item.key),
            RowKind::Schema
            | RowKind::Kind(_)
            | RowKind::Relation(_)
            | RowKind::Column { .. }
            | RowKind::Group(_)
            | RowKind::Loading
            | RowKind::Truncated
            | RowKind::Empty
            | RowKind::KeyFolder { .. }
            | RowKind::Prefix { .. }
            | RowKind::Database { .. } => {
                expandable && self.selection.as_ref() == Some(&Selection::Node(row.key.clone()))
            }
        };
        let paint = Self::row_paint(owner.color, selected, cx);
        let height = settings::active_metrics(cx).tree_row;
        let base = Self::row_base(row.depth, paint.guide, height)
            .id(("tree-row", visible))
            .role(Role::TreeItem)
            .aria_label(row.aria.clone())
            .aria_selected(selected)
            .test_support()
            .bg(paint.fill)
            .border_color(if selected { accent } else { paint.fill })
            .children(paint.ring.map(Self::ring))
            .child(lead)
            .child(Self::glyph(icon, tint));
        // A drop on a catalog row lands in its connection's folder; a right-click opens the
        // row's own menu, never the connection's.
        let base = Self::drop_target(base, owner.folder.clone(), cx);
        let target = ExplorerTarget::from(row);
        let base = Self::menu_target(base, target, cx);
        let base = if expandable {
            let key = row.key.clone();
            let kind = match row.kind {
                RowKind::Relation(kind) => Some(kind),
                RowKind::Schema
                | RowKind::Kind(_)
                | RowKind::Column { .. }
                | RowKind::Group(_)
                | RowKind::SchemaObject { .. }
                | RowKind::Loading
                | RowKind::Failed { .. }
                | RowKind::Truncated
                | RowKind::Empty
                | RowKind::KeyFolder { .. }
                | RowKind::Key(_)
                | RowKind::LoadMore
                | RowKind::Prefix { .. }
                | RowKind::Object(_)
                | RowKind::Database { .. } => None,
            };
            base.cursor_pointer()
                .on_click(cx.listener(move |this, e: &ClickEvent, window, cx| {
                    window.focus(&this.focus, cx);
                    this.quiet_tip_on_click(&key, false, cx);
                    this.set_selection(Selection::Node(key.clone()), cx);
                    match (&key, kind, e.click_count()) {
                        (NodeKey::Relation { conn, rel }, Some(kind), 2) => {
                            this.open_relation(conn, rel, kind, cx);
                        }
                        // A database row is a child connection, so its double click toggles it
                        // as on any connection row; Enter opens its query.
                        (NodeKey::Connection(_), None, 2) => this.toggle_node(key.clone(), cx),
                        // A prefix opens its level on a double click, as its chevron does.
                        (NodeKey::Prefix { .. }, None, 2) => this.toggle_node(key.clone(), cx),
                        _ => {}
                    }
                }))
        } else if let RowKind::SchemaObject { object, .. } = &row.kind {
            let (conn, object) = (conn_name.clone(), object.clone());
            base.cursor_pointer()
                .on_click(cx.listener(move |this, e: &ClickEvent, window, cx| {
                    window.focus(&this.focus, cx);
                    let selection = Selection::Object {
                        conn: conn.clone(),
                        object: object.clone(),
                    };
                    this.set_selection(selection, cx);
                    if e.click_count() == 2 {
                        this.open_object(conn.clone(), object.clone(), cx);
                    }
                }))
        } else if let (RowKind::Key(item), Some(db)) = (&row.kind, node_db(&row.key)) {
            // A key selects on a click and opens its value on the double click's second.
            let (conn, key) = (conn_name.clone(), item.name.clone());
            base.cursor_pointer()
                .on_click(cx.listener(move |this, e: &ClickEvent, window, cx| {
                    window.focus(&this.focus, cx);
                    let selection = Selection::Key {
                        conn: conn.clone(),
                        db,
                        key: key.clone(),
                    };
                    this.set_selection(selection, cx);
                    if e.click_count() == 2 {
                        this.open_key(&conn, db, key.clone(), cx);
                    }
                }))
        } else if let (RowKind::Object(item), Some((bucket, _))) =
            (&row.kind, node_bucket(&row.key))
        {
            // An object selects on a click and opens its tab on the double click's second.
            let (conn, bucket, key) = (conn_name.clone(), bucket.to_owned(), item.key.clone());
            base.cursor_pointer()
                .on_click(cx.listener(move |this, e: &ClickEvent, window, cx| {
                    window.focus(&this.focus, cx);
                    let selection = Selection::S3Object {
                        conn: conn.clone(),
                        bucket: bucket.clone(),
                        key: key.clone(),
                    };
                    this.set_selection(selection, cx);
                    if e.click_count() == 2 {
                        this.open_s3_object(&conn, bucket.clone(), key.clone(), cx);
                    }
                }))
        } else if row.kind == RowKind::LoadMore && self.tree.is_object_browser(&conn_name) {
            let key = row.key.clone();
            base.cursor_pointer()
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.load_more_objects(&key, cx);
                }))
        } else if let (RowKind::LoadMore, Some(db)) = (&row.kind, node_db(&row.key)) {
            let conn = conn_name.clone();
            base.cursor_pointer()
                .on_click(cx.listener(move |this, _, _, cx| {
                    if let Some(request) = this.tree.load_more_keys(&conn, db) {
                        this.send(request, cx);
                    }
                    cx.notify();
                }))
        } else {
            base
        };
        match &row.kind {
            // A Redis DB trails its key count, dimmed with the name when it holds none; a
            // MySQL connection's configured database trails a dim "default".
            RowKind::Schema => match &row.key {
                NodeKey::Schema { conn, schema }
                    if self.tree.default_schema(conn) == Some(schema.as_str()) =>
                {
                    base.child(name(row.label.clone()))
                        .child(div().flex_1())
                        .child(
                            mono_dim("default".to_owned())
                                .id(("tree-detail", visible))
                                .aria_label("default")
                                .test_support(),
                        )
                }
                NodeKey::Schema { conn, schema } => match self.tree.key_count(conn, schema) {
                    Some(keys) => base
                        .when(keys == 0, |row| row.text_color(dim))
                        .child(name(row.label.clone()))
                        .child(div().flex_1())
                        .child(mono_dim(keys.to_string())),
                    None => base.child(name(row.label.clone())),
                },
                NodeKey::Connection(_)
                | NodeKey::Kind { .. }
                | NodeKey::Relation { .. }
                | NodeKey::RelationGroup { .. }
                | NodeKey::SchemaGroup { .. }
                | NodeKey::Objects(_)
                | NodeKey::KeyFolder { .. }
                | NodeKey::Prefix { .. } => base.child(name(row.label.clone())),
            },
            RowKind::Key(item) => {
                let detail = format!("{} {}", type_name(&item.kind), ttl_text(&item.ttl))
                    .trim()
                    .to_owned();
                base.child(name(row.label.clone()))
                    .child(div().flex_1())
                    .child(
                        mono_dim(detail.clone())
                            .id(("tree-detail", visible))
                            .aria_label(detail)
                            .test_support(),
                    )
            }
            RowKind::KeyFolder { keys, complete, .. } => base
                .child(name(row.label.clone()))
                .child(div().flex_1())
                .child(mono_dim(folder_count_text(*keys, *complete))),
            RowKind::LoadMore => base.text_color(accent).child(name(row.label.clone())),
            RowKind::Prefix { .. } => base.child(name(row.label.clone())),
            RowKind::Object(o) => {
                let detail = size_words(o.size);
                base.child(name(row.label.clone()))
                    .child(div().flex_1())
                    .child(
                        mono_dim(detail.clone())
                            .id(("tree-detail", visible))
                            .aria_label(detail)
                            .test_support(),
                    )
            }
            RowKind::Relation(_) => {
                let tip: Option<SharedString> = match &row.key {
                    NodeKey::Relation { conn, rel } if self.tip_allowed(&row.key, false) => {
                        Some(relation_tooltip(&self.tree.shown_name(conn, rel)).into())
                    }
                    NodeKey::Connection(_)
                    | NodeKey::Schema { .. }
                    | NodeKey::Kind { .. }
                    | NodeKey::Relation { .. }
                    | NodeKey::RelationGroup { .. }
                    | NodeKey::SchemaGroup { .. }
                    | NodeKey::Objects(_)
                    | NodeKey::KeyFolder { .. }
                    | NodeKey::Prefix { .. } => None,
                };
                let key = row.key.clone();
                base.on_hover(cx.listener(move |this, over: &bool, _, cx| {
                    this.quiet_tip_on_hover(&key, false, *over, cx)
                }))
                .tooltip_show_delay(TREE_TOOLTIP_DELAY)
                .when_some(tip, |row, tip| {
                    row.tooltip(move |window, cx| theme::tooltip(tip.clone(), window, cx))
                })
                .child(name(row.label.clone()))
            }
            RowKind::Kind(kind) => {
                let count = match &row.key {
                    NodeKey::Kind { conn, schema, .. } => {
                        self.tree.relations(conn, schema).map_or(0, |l| {
                            l.items().iter().filter(|r| r.kind() == *kind).count()
                        })
                    }
                    NodeKey::Connection(_)
                    | NodeKey::Schema { .. }
                    | NodeKey::Relation { .. }
                    | NodeKey::RelationGroup { .. }
                    | NodeKey::SchemaGroup { .. }
                    | NodeKey::Objects(_)
                    | NodeKey::KeyFolder { .. }
                    | NodeKey::Prefix { .. } => 0,
                };
                base.text_color(muted)
                    .child(name(group_title(*kind).to_owned()))
                    .child(div().flex_1())
                    .child(mono_dim(count.to_string()))
            }
            RowKind::Group(group) => base
                .text_color(muted)
                .child(name(object_group_title(*group).to_owned()))
                .child(div().flex_1())
                .child(mono_dim(self.tree.group_count(&row.key).to_string())),
            RowKind::SchemaObject { detail, .. } => base
                .child(name(row.label.clone()))
                .child(mono_dim(detail.clone()).min_w_0().truncate()),
            RowKind::Column {
                type_name,
                inferred,
                ..
            } => base
                // A long type shrinks before the column name, which keeps most of the row.
                .child(
                    div()
                        .flex_none()
                        .max_w(relative(0.7))
                        .truncate()
                        .child(row.label.clone()),
                )
                .when(self.ai_hides(&conn_name, &row.key, &row.label), |r| {
                    r.child(ai_hidden_badge(visible, dim))
                })
                .child({
                    let detail = column_detail(type_name, *inferred);
                    mono_dim(detail.clone())
                        .flex_initial()
                        .min_w_0()
                        .truncate()
                        .id(("tree-detail", visible))
                        .aria_label(detail)
                        .when(*inferred, |d| {
                            d.tooltip(|window, cx| {
                                theme::tooltip(INFERRED_COLUMN_TOOLTIP, window, cx)
                            })
                        })
                        .test_support()
                }),
            RowKind::Failed { message } => {
                let key = row.key.clone();
                let message: SharedString = message.clone().into();
                let show_tip = self.tip_allowed(&key, true);
                let (click_key, hover_key) = (key.clone(), key.clone());
                base.text_color(danger)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.quiet_tip_on_click(&click_key, true, cx)
                    }))
                    .on_hover(cx.listener(move |this, over: &bool, _, cx| {
                        this.quiet_tip_on_hover(&hover_key, true, *over, cx)
                    }))
                    .tooltip_show_delay(TREE_TOOLTIP_DELAY)
                    .when(show_tip, |row| {
                        row.tooltip(move |window, cx| theme::tooltip(message.clone(), window, cx))
                    })
                    .child(name(row.label.clone()).flex_1())
                    .child(
                        Button::new(("tree-retry", visible))
                            .accessibility_id(format!("tree-retry-{visible}"))
                            .outline()
                            .xsmall()
                            .label("Retry")
                            .on_click(
                                cx.listener(move |this, _, _, cx| this.retry(key.clone(), cx)),
                            ),
                    )
            }
            RowKind::Truncated => base.text_color(muted).child(name(row.label.clone())),
            // A child is a connection of its own, so its row shows its own session's state.
            RowKind::Database { invalid: None } => {
                let glyph = match &row.key {
                    NodeKey::Connection(child) => link_glyph(child, &self.link(child), cx),
                    NodeKey::Schema { .. }
                    | NodeKey::Kind { .. }
                    | NodeKey::Relation { .. }
                    | NodeKey::RelationGroup { .. }
                    | NodeKey::SchemaGroup { .. }
                    | NodeKey::KeyFolder { .. }
                    | NodeKey::Objects(_)
                    | NodeKey::Prefix { .. } => None,
                };
                base.child(name(row.label.clone()))
                    .when_some(glyph, |row, glyph| row.child(glyph))
            }
            // A name that cannot be a child connection says why on hover.
            RowKind::Database { invalid: Some(why) } => {
                let tip: SharedString = why.clone().into();
                let show_tip = self.tip_allowed(&row.key, false);
                let key = row.key.clone();
                base.text_color(dim)
                    .on_hover(cx.listener(move |this, over: &bool, _, cx| {
                        this.quiet_tip_on_hover(&key, false, *over, cx)
                    }))
                    .tooltip_show_delay(TREE_TOOLTIP_DELAY)
                    .when(show_tip, |row| {
                        row.tooltip(move |window, cx| theme::tooltip(tip.clone(), window, cx))
                    })
                    .child(name(row.label.clone()))
            }
            RowKind::Loading | RowKind::Empty => {
                base.text_color(dim).child(name(row.label.clone()))
            }
        }
        .into_any_element()
    }
}

// A connection's link as a 12 px mark keyed `connection-status`, its aria the state's word or,
// once failed, the full error (also its tooltip). Idle draws nothing.
fn link_glyph(conn: &str, link: &LinkState, cx: &App) -> Option<AnyElement> {
    let theme = cx.theme();
    let (label, mark) = match link {
        LinkState::Idle => return None,
        LinkState::Connecting => (
            link.word().to_owned(),
            Spinner::new()
                .with_size(gpui_kit::component::Size::Size(px(12.)))
                .color(theme.muted_foreground)
                .into_any_element(),
        ),
        LinkState::Connected => (
            link.word().to_owned(),
            // Hollow and round, where a colour tag is a filled square.
            div()
                .size(px(8.))
                .rounded_full()
                .border_1()
                .border_color(theme.success)
                .into_any_element(),
        ),
        LinkState::Failed(e) => (
            e.clone(),
            ui::icon(Icons::CircleX, px(12.), theme.danger).into_any_element(),
        ),
    };
    let failed = matches!(link, LinkState::Failed(_)).then(|| SharedString::from(label.clone()));
    let glyph = div()
        .id(part_id("connection-status", conn))
        .aria_label(label)
        .test_support()
        .size(px(12.))
        .flex_none()
        .flex()
        .items_center()
        .justify_center()
        .child(mark)
        .when_some(failed, |g, tip| {
            g.tooltip(move |window, cx| theme::tooltip(tip.clone(), window, cx))
        });
    Some(glyph.into_any_element())
}

// The eye-off mark after a column the connection's `ai.hidden` hides, keyed by its row.
fn ai_hidden_badge(visible: usize, color: Hsla) -> AnyElement {
    div()
        .id(("tree-ai-hidden", visible))
        .aria_label("Hidden from the AI")
        .test_support()
        .size(px(12.))
        .flex_none()
        .flex()
        .items_center()
        .justify_center()
        .child(ui::icon(Icons::EyeOff, px(12.), color))
        .tooltip(|window, cx| theme::tooltip("Hidden from the AI", window, cx))
        .into_any_element()
}

// A parent with a written `databases` list as a muted 12 px mark keyed `connection-listed`,
// apart from the `connection-status` namespace since it is not a session state.
fn listed_marker(conn: &str, cx: &App) -> AnyElement {
    let tip = SharedString::from("Databases listed in dbento.toml. Each connects when opened.");
    div()
        .id(part_id("connection-listed", conn))
        .aria_label("lists its databases")
        .test_support()
        .size(px(12.))
        .flex_none()
        .flex()
        .items_center()
        .justify_center()
        .child(ui::icon(Icons::ListTree, px(12.), theme::dim(cx)))
        .tooltip(move |window, cx| theme::tooltip(tip.clone(), window, cx))
        .into_any_element()
}

/// The color of a tag's mark: one fixed hue per color, readable on both themes.
pub fn tag_color(color: Color) -> Hsla {
    let (hue, sat, light) = match color {
        Color::Red => (0., 0.80, 0.55),
        Color::Orange => (28., 0.90, 0.55),
        Color::Yellow => (48., 0.90, 0.50),
        Color::Green => (142., 0.65, 0.42),
        Color::Teal => (174., 0.70, 0.40),
        Color::Blue => (217., 0.85, 0.58),
        Color::Purple => (270., 0.65, 0.62),
        Color::Gray => (220., 0.08, 0.55),
    };
    hsla(hue / 360., sat, light, 1.)
}

/// The tag's name as written in `dbento.toml`.
pub fn color_name(color: Color) -> &'static str {
    match color {
        Color::Red => "red",
        Color::Orange => "orange",
        Color::Yellow => "yellow",
        Color::Green => "green",
        Color::Teal => "teal",
        Color::Blue => "blue",
        Color::Purple => "purple",
        Color::Gray => "gray",
    }
}

/// The glyph a catalog row leads with: Layers for a schema, Eye for views, Table2 for other
/// relation kinds, KeyRound or Columns3 for a column, an object group's glyph for the group
/// and its objects alike, and none for a status row.
pub fn node_icon(kind: &RowKind) -> Option<IconName> {
    let relation = |k: &RelationKind| match k {
        RelationKind::View | RelationKind::MaterializedView => Icons::Eye,
        RelationKind::Table | RelationKind::ForeignTable | RelationKind::Other | _ => Icons::Table2,
    };
    match kind {
        RowKind::Schema => Some(Icons::Layers),
        RowKind::Database { .. } => Some(Icons::Database),
        RowKind::KeyFolder { .. } | RowKind::Prefix { .. } => Some(Icons::Folder),
        RowKind::Object(_) => Some(Icons::FileText),
        RowKind::Key(item) => Some(match &item.kind {
            KeyKind::String => Icons::FileText,
            KeyKind::Hash => Icons::Hash,
            KeyKind::List => Icons::Rows3,
            KeyKind::Set => Icons::Shapes,
            KeyKind::SortedSet => Icons::ArrowUp,
            KeyKind::Stream => Icons::FastForward,
            KeyKind::Other(_) | _ => Icons::Key,
        }),
        RowKind::Kind(k) | RowKind::Relation(k) => Some(relation(k)),
        RowKind::Column {
            primary_key: true, ..
        } => Some(Icons::KeyRound),
        RowKind::Column { .. } => Some(Icons::Columns3),
        RowKind::Group(g) | RowKind::SchemaObject { group: g, .. } => Some(match g {
            ObjectGroup::Keys => Icons::Key,
            ObjectGroup::Indexes => Icons::Hash,
            ObjectGroup::Checks => Icons::ShieldCheck,
            ObjectGroup::Triggers => Icons::Zap,
            ObjectGroup::Types => Icons::Shapes,
            ObjectGroup::Routines => Icons::SquareFunction,
        }),
        RowKind::Loading
        | RowKind::Failed { .. }
        | RowKind::Truncated
        | RowKind::Empty
        | RowKind::LoadMore => None,
    }
}

/// A connection's glyph by engine: generic shapes, never vendor logos.
pub fn engine_icon(engine: Engine) -> IconName {
    match engine {
        Engine::Postgres => Icons::Server,
        Engine::Sqlite => Icons::FileBox,
        Engine::Mysql => Icons::Database,
        Engine::Duckdb => Icons::FileBox,
        Engine::Mssql => Icons::Server,
        Engine::Surrealdb => Icons::Layers,
        Engine::Mongodb => Icons::FileCode,
        Engine::Redis => Icons::Zap,
        Engine::Dynamodb => Icons::Shapes,
        Engine::S3 => Icons::Archive,
        Engine::Libsql => Icons::Cloud,
    }
}

/// A connection row's tooltip: the engine, where it points and how to open it,
/// "postgres · host:5432/db · Enter to open a query tab", then a line for each field that may
/// hold a password. The explorer's block tells those that surely do.
pub fn connection_tooltip(c: &ConnectionConfig) -> String {
    let mut tip = format!(
        "{} \u{b7} {} \u{b7} Enter to open a query tab",
        c.engine_label(),
        c.display_target()
    );
    for field in c.login_fields().into_iter().filter(|f| !f.is_sure()) {
        let key = field.key();
        // Core's words are for a terminal; here a backtick reads as a stray mark.
        let why = login_reason(field).map_or_else(String::new, |reason| {
            format!(", because of {}", reason.replace('`', "\""))
        });
        tip.push_str(&format!(
            "\n{key} may hold a password{why}. If it does, take it out and change it."
        ));
    }
    tip
}

/// A relation row's tooltip: its name as the explorer shows it and how to open it.
pub fn relation_tooltip(name: &str) -> String {
    format!("{name} \u{b7} Double-click or Enter to open")
}

/// The driver name a connection's tooltip leads with.
pub fn engine_label(engine: Engine) -> &'static str {
    engine.name()
}

/// `c`'s engine as prose names it, MariaDB kept apart from the MySQL driver it runs on.
pub fn engine_title(c: &ConnectionConfig) -> &'static str {
    match (c.engine_label(), c.engine()) {
        ("mariadb", _) => "MariaDB",
        (_, Engine::Postgres) => "PostgreSQL",
        (_, Engine::Sqlite) => "SQLite",
        (_, Engine::Mysql) => "MySQL",
        (_, Engine::Mssql) => "SQL Server",
        (_, Engine::Duckdb) => "DuckDB",
        (_, Engine::Mongodb) => "MongoDB",
        (_, Engine::Surrealdb) => "SurrealDB",
        (_, Engine::Redis) => "Redis",
        (_, Engine::Dynamodb) => "DynamoDB",
        (_, Engine::S3) => "S3",
        (_, Engine::Libsql) => "libSQL",
    }
}

impl Render for Sidebar {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.rebuild(cx);
        self.scroll_to_reveal();
        let theme = cx.theme();
        let (fg, chrome) = (theme.sidebar_foreground, theme.sidebar);
        let header = ui::panel_header("Explorer", cx)
            .when(!self.file_mode, |header| {
                header.child(
                    Button::new("connection-new")
                        .accessibility_id("connection-new")
                        .accessibility_label("New connection")
                        .ghost()
                        .with_size(px(24.))
                        .icon(Icons::Plus)
                        .tooltip_with_action("New connection", &NewConnection, None)
                        .on_click(cx.listener(|_, _, _, cx| cx.emit(SidebarEvent::NewConnection))),
                )
            })
            .child(
                Button::new("schema-refresh")
                    .accessibility_id("schema-refresh")
                    .accessibility_label("Refresh")
                    .ghost()
                    .with_size(px(24.))
                    .icon(Icons::RotateCw)
                    .tooltip("Refresh")
                    .on_click(cx.listener(|this, _, _, cx| this.refresh(cx))),
            );
        let filter = ui::search_input("schema-filter", &self.filter, cx);
        // A database file has no dbento.toml to correct.
        let login_block = (!self.file_mode)
            .then(|| self.login_block.view(cx))
            .flatten();
        // Only the visible rows lay out, so a schema of 10,000 relations stays cheap.
        let list = uniform_list(
            "connection-list",
            self.rows.len(),
            cx.processor(|this, range: Range<usize>, _, cx| this.render_rows(range, cx)),
        )
        .size_full();
        let list = scroll_list(list, &self.scroll);
        // Rows take a drag first, so the body only sees drops in gaps and below the rows.
        let body = div()
            .id("explorer-body")
            .test_support()
            // Focus sits here rather than on the whole panel, so Shift+F10 reaches this menu.
            .track_focus(&self.focus)
            .flex_1()
            .min_h_0()
            .on_drop(cx.listener(|_, d: &DraggedItem, _, cx| {
                cx.emit(SidebarEvent::Move {
                    item: d.0.clone(),
                    to: None,
                });
            }))
            // GPUI ends a refused drop without redrawing, which leaves the name chip painted
            // where the pointer let go; any release during a drag asks for a fresh frame.
            .capture_any_mouse_up(|_, window, cx| {
                if cx.has_active_drag() {
                    window.refresh();
                }
            })
            // The menu does not stop propagation, so it is one menu on the body: capture clears
            // the target, a row's bubble handler sets it, and the deferred builder reads it.
            .capture_any_mouse_down(cx.listener(|this, _, _, _| this.menu_target = None))
            .child(list)
            .context_menu({
                let weak = cx.entity().downgrade();
                move |menu, _, cx| {
                    // The menu counts as open from its build until it is dismissed.
                    let _ = weak.update(cx, |s, cx| {
                        s.menu_open = true;
                        cx.notify();
                    });
                    let closed = weak.clone();
                    cx.subscribe_self(move |_, _: &DismissEvent, cx| {
                        let _ = closed.update(cx, |s, cx| {
                            s.menu_open = false;
                            cx.notify();
                        });
                    })
                    .detach();
                    explorer_menu(menu, &weak, cx)
                }
            });
        div()
            .id("schema-tree")
            .test_support()
            .key_context("Explorer")
            // Captured, so the target is set before the body's menu builds.
            .capture_action(cx.listener(Self::target_selected))
            .on_action(cx.listener(Self::open_selected))
            .on_action(cx.listener(Self::select_prev))
            .on_action(cx.listener(Self::select_next))
            .on_action(cx.listener(Self::select_first))
            .on_action(cx.listener(Self::select_last))
            .on_action(cx.listener(Self::expand_selected))
            .on_action(cx.listener(Self::collapse_selected))
            .size_full()
            .flex()
            .flex_col()
            .bg(chrome)
            .text_color(fg)
            .child(header)
            .child(filter)
            .children(login_block)
            .child(body)
    }
}

/// The chip under the pointer while a folder or connection is dragged, named like its row.
struct DragPreview(WorkspaceItem);

impl Render for DragPreview {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let name = match &self.0 {
            WorkspaceItem::Folder(path) => path.name().to_owned(),
            WorkspaceItem::Connection(name) => name.clone(),
        };
        let theme = cx.theme();
        div()
            .id("drag-preview")
            .aria_label(name.clone())
            .test_support()
            .h(settings::active_metrics(cx).tree_row)
            .px_2()
            .flex()
            .items_center()
            .max_w(px(240.))
            .truncate()
            .text_size(px(12.))
            .bg(theme.popover)
            .text_color(theme.popover_foreground)
            .border_1()
            .border_color(theme.drag_border)
            .rounded(theme.radius)
            .shadow_md()
            .opacity(0.9)
            .child(name)
    }
}

/// The glyph an explorer menu item leads with, by its id; items without one give `None`.
pub fn menu_icon(id: &str) -> Option<IconName> {
    Some(match id {
        "menu-new-connection" | "tree-menu-new-index" => Icons::Plus,
        "menu-new-folder" => Icons::FolderPlus,
        "menu-reload" => Icons::FolderSync,
        "menu-rename" => Icons::Pencil,
        "menu-edit" => Icons::Settings,
        "menu-new-query" => Icons::FileCode,
        "menu-refresh-schema" => Icons::RotateCw,
        "menu-disconnect" => Icons::CircleStop,
        "menu-duplicate" => Icons::CopyPlus,
        "menu-delete" => Icons::Trash,
        "menu-check-ai" | "tree-menu-hide-ai" | "tree-menu-unhide-ai" => Icons::EyeOff,
        "tree-menu-open" => Icons::Table2,
        "tree-menu-new-query" | "tree-menu-generate-select" | "tree-menu-generate-insert" => {
            Icons::FileCode
        }
        "tree-menu-count" => Icons::Rows3,
        "tree-menu-copy-name" | "tree-menu-copy-qualified" | "tree-menu-copy-error" => Icons::Copy,
        "tree-menu-refresh" | "tree-menu-retry" => Icons::RotateCw,
        "tree-menu-view-definition" => Icons::FileText,
        "tree-menu-open-key" => Icons::FileText,
        "tree-menu-filter-keys" => Icons::Search,
        "tree-menu-clear-key-filter" => Icons::X,
        "tree-menu-open-listing" => Icons::Table2,
        "tree-menu-preview" => Icons::FileText,
        "tree-menu-download" => Icons::Download,
        "tree-menu-copy-key" | "tree-menu-copy-url" => Icons::Copy,
        _ => return None,
    })
}

// The explorer's context menu for the right-clicked row, or for the empty space below the rows.
fn explorer_menu(menu: PopupMenu, weak: &WeakEntity<Sidebar>, cx: &mut App) -> PopupMenu {
    let Some(sidebar) = weak.upgrade() else {
        return menu;
    };
    let (target, ws, file_mode) = {
        let s = sidebar.read(cx);
        (s.menu_target.clone(), Arc::clone(&s.workspace), s.file_mode)
    };
    let emit = |event: SidebarEvent| {
        let weak = weak.clone();
        move |_: &ClickEvent, _: &mut Window, cx: &mut App| {
            let _ = weak.update(cx, |_, cx| cx.emit(event.clone()));
        }
    };
    // Every row leads with its glyph; only New connection and Reload carry a key chip.
    let label =
        |id: &'static str, text: &'static str| ui::menu_item(id, menu_icon(id), text, None, cx);
    if let Some(ExplorerTarget::Catalog(t)) = target {
        // A database row is a child connection: it leads with the connection menu's session
        // items. One whose name cannot be a connection quotes as its parent, to copy its name.
        let database = matches!(t.kind, RowKind::Database { .. });
        let parent = || {
            t.connection
                .split_once('/')
                .and_then(|(p, _)| ws.connection(p))
        };
        let Some(conn) = (ws.connection(&t.connection)).or_else(|| parent().filter(|_| database))
        else {
            return menu;
        };
        let child = t.kind == (RowKind::Database { invalid: None });
        let menu = if child {
            session_items(menu, &t.connection, conn.ai().is_some(), weak, label).separator()
        } else {
            menu
        };
        return catalog_menu(menu, *t, &conn, weak, cx);
    }
    // A file session keeps only its connection's session items, nothing that edits the file;
    // anywhere else in the list they stand for that one connection, so no menu opens empty.
    if file_mode {
        let named = match target {
            Some(ExplorerTarget::Workspace(WorkspaceItem::Connection(name))) => Some(name),
            Some(
                ExplorerTarget::Workspace(WorkspaceItem::Folder(_)) | ExplorerTarget::Catalog(_),
            )
            | None => ws.connections().first().map(|c| c.name().to_owned()),
        };
        return match named {
            Some(name) => {
                let ai = ws.connection(&name).is_some_and(|c| c.ai().is_some());
                session_items(menu.min_w(px(180.)), &name, ai, weak, label)
            }
            None => menu,
        };
    }
    let new_connection = ui::menu_item(
        "menu-new-connection",
        menu_icon("menu-new-connection"),
        "New connection",
        keys_for(&NewConnection, cx),
        cx,
    )
    .on_click(emit(SidebarEvent::NewConnection));
    let menu = menu.min_w(px(180.));
    // A connection's own actions lead its menu, so New connection moves to the end there.
    if let Some(ExplorerTarget::Workspace(WorkspaceItem::Connection(name))) = target {
        let Some(conn) = ws.connection(&name) else {
            return menu.item(new_connection);
        };
        let item = WorkspaceItem::Connection(name.clone());
        let parent = conn.folder().cloned();
        return session_items(menu, &name, conn.ai().is_some(), weak, label)
            .separator()
            .item(
                label("menu-edit", "Edit connection")
                    .on_click(emit(SidebarEvent::Edit(name.clone()))),
            )
            .item(
                label("menu-duplicate", "Duplicate")
                    .on_click(emit(SidebarEvent::Duplicate(name.clone()))),
            )
            .item(label("menu-rename", "Rename").on_click(emit(SidebarEvent::Rename(item.clone()))))
            .item(swatches(item.clone(), conn.color(), weak.clone()))
            .separator()
            .item(label("menu-delete", "Delete").on_click(emit(SidebarEvent::Delete(item))))
            .separator()
            .item(new_connection)
            .item(
                label("menu-new-folder", "New folder")
                    .on_click(emit(SidebarEvent::NewFolder { parent })),
            );
    }
    let menu = menu.item(new_connection);
    match target {
        Some(ExplorerTarget::Workspace(WorkspaceItem::Folder(path))) => {
            let item = WorkspaceItem::Folder(path.clone());
            let own = ws
                .folders()
                .iter()
                .find(|f| f.path() == &path)
                .and_then(|f| f.color());
            menu.item(label("menu-new-folder", "New folder").on_click(emit(
                SidebarEvent::NewFolder {
                    parent: Some(path.clone()),
                },
            )))
            .separator()
            .item(label("menu-rename", "Rename").on_click(emit(SidebarEvent::Rename(item.clone()))))
            .item(swatches(item.clone(), own, weak.clone()))
            .separator()
            .item(label("menu-delete", "Delete").on_click(emit(SidebarEvent::Delete(item))))
        }
        _ => menu
            .item(
                label("menu-new-folder", "New folder")
                    .on_click(emit(SidebarEvent::NewFolder { parent: None })),
            )
            .separator()
            .item(
                ui::menu_item(
                    "menu-reload",
                    menu_icon("menu-reload"),
                    "Reload dbento.toml",
                    keys_for(&ReloadWorkspace, cx),
                    cx,
                )
                .on_click(emit(SidebarEvent::Reload)),
            ),
    }
}

// The session items a connection's menu leads with, a declared or a child connection's:
// New query, Refresh schema and Disconnect on `name`, then Check AI access when `ai` says the
// connection hides columns from the AI.
fn session_items(
    menu: PopupMenu,
    name: &str,
    ai: bool,
    weak: &WeakEntity<Sidebar>,
    label: impl Fn(&'static str, &'static str) -> PopupMenuItem,
) -> PopupMenu {
    let emit = |event: SidebarEvent| {
        let weak = weak.clone();
        move |_: &ClickEvent, _: &mut Window, cx: &mut App| {
            let _ = weak.update(cx, |_, cx| cx.emit(event.clone()));
        }
    };
    let new_query = SidebarEvent::NewQuery {
        connection: name.to_owned(),
        sql: String::new(),
    };
    let refresh = name.to_owned();
    let menu = menu
        .item(label("menu-new-query", "New query").on_click(emit(new_query)))
        .item(
            label("menu-refresh-schema", "Refresh schema")
                .on_click(on_sidebar(weak, move |s, cx| {
                    s.refresh_connection(&refresh, cx)
                })),
        )
        .item(
            label("menu-disconnect", "Disconnect")
                .on_click(emit(SidebarEvent::Disconnect(name.to_owned()))),
        );
    if !ai {
        return menu;
    }
    menu.item(
        label("menu-check-ai", "Check AI access")
            .on_click(emit(SidebarEvent::CheckAi(name.to_owned()))),
    )
}

// The relation an index would be made on from this node: its own, or its Indexes folder's.
fn index_relation(key: &NodeKey) -> Option<&RelationRef> {
    match key {
        NodeKey::Relation { rel, .. }
        | NodeKey::RelationGroup {
            rel,
            group: ObjectGroup::Indexes,
            ..
        } => Some(rel),
        NodeKey::Connection(_)
        | NodeKey::Schema { .. }
        | NodeKey::Kind { .. }
        | NodeKey::RelationGroup { .. }
        | NodeKey::SchemaGroup { .. }
        | NodeKey::Objects(_)
        | NodeKey::KeyFolder { .. }
        | NodeKey::Prefix { .. } => None,
    }
}

/// What the menu opens on, by a right-click or Shift+F10: a workspace row, or a catalog row
/// with what its menu needs.
#[derive(Debug, Clone)]
enum ExplorerTarget {
    Workspace(WorkspaceItem),
    Catalog(Box<CatalogTarget>),
}

impl From<&ExplorerRow> for ExplorerTarget {
    fn from(row: &ExplorerRow) -> Self {
        Self::Workspace(row.item.clone())
    }
}

impl From<&CatalogRow> for ExplorerTarget {
    fn from(row: &CatalogRow) -> Self {
        Self::Catalog(Box::new(CatalogTarget {
            connection: node_connection(&row.key).to_owned(),
            node: row.key.clone(),
            kind: row.kind.clone(),
            label: row.label.clone(),
        }))
    }
}

impl From<&SidebarRow> for ExplorerTarget {
    fn from(row: &SidebarRow) -> Self {
        match row {
            SidebarRow::Explorer(r) => r.into(),
            SidebarRow::Catalog(r, ..) => r.as_ref().into(),
        }
    }
}

// A catalog row as it was right-clicked, so a rebuild before the menu opens cannot retarget it.
#[derive(Debug, Clone)]
struct CatalogTarget {
    connection: String,
    node: NodeKey,
    kind: RowKind,
    label: String,
}

// A catalog row's menu: only the items `catalog_entries` lists for its kind, each wired to the
// sidebar or the clipboard. A column's relation is its node; its name is its label. `config`
// is the row's connection, for quoting and the select text.
fn catalog_menu(
    menu: PopupMenu,
    t: CatalogTarget,
    config: &ConnectionConfig,
    weak: &WeakEntity<Sidebar>,
    cx: &mut App,
) -> PopupMenu {
    let engine = config.engine();
    let rel = match &t.node {
        NodeKey::Relation { rel, .. } => Some(rel.clone()),
        NodeKey::Connection(_)
        | NodeKey::Schema { .. }
        | NodeKey::Kind { .. }
        | NodeKey::RelationGroup { .. }
        | NodeKey::SchemaGroup { .. }
        | NodeKey::Objects(_)
        | NodeKey::KeyFolder { .. }
        | NodeKey::Prefix { .. } => None,
    };
    let qualified = rel.as_ref().map(|rel| match t.kind {
        RowKind::Column { .. } => format!(
            "{}.{}",
            qualified_name(engine, rel),
            quote_ident(engine, &t.label)
        ),
        RowKind::Schema
        | RowKind::Kind(_)
        | RowKind::Relation(_)
        | RowKind::Group(_)
        | RowKind::SchemaObject { .. }
        | RowKind::Loading
        | RowKind::Failed { .. }
        | RowKind::Truncated
        | RowKind::Empty
        | RowKind::KeyFolder { .. }
        | RowKind::Key(_)
        | RowKind::LoadMore
        | RowKind::Prefix { .. }
        | RowKind::Object(_)
        | RowKind::Database { .. } => qualified_name(engine, rel),
    });
    let copy = |text: String| {
        move |_: &ClickEvent, _: &mut Window, cx: &mut App| {
            cx.write_to_clipboard(ClipboardItem::new_string(text.clone()));
        }
    };
    let filtered = |conn: &str, db: u32, cx: &App| {
        weak.upgrade()
            .is_some_and(|s| s.read(cx).tree.key_filter(conn, db) != KeyFilter::default())
    };
    let mut menu = menu.min_w(px(180.));
    for entry in catalog_entries(&t.kind, engine, cx) {
        let item = ui::menu_item(
            entry.id,
            menu_icon(entry.id),
            entry.label,
            entry.keys.clone(),
            cx,
        );
        let (conn, node) = (t.connection.clone(), t.node.clone());
        let item = match entry.id {
            // A relation opens its rows; only a DynamoDB index row offers Open among objects.
            "tree-menu-open" => match (&t.kind, rel.clone()) {
                (RowKind::Relation(kind), Some(rel)) => {
                    let kind = *kind;
                    item.on_click(on_sidebar(weak, move |s, cx| {
                        s.open_relation(&conn, &rel, kind, cx)
                    }))
                }
                (RowKind::SchemaObject { object, .. }, _) => {
                    let object = object.clone();
                    item.on_click(on_sidebar(weak, move |s, cx| {
                        s.open_object(conn.clone(), object.clone(), cx)
                    }))
                }
                _ => continue,
            },
            "tree-menu-new-query" => {
                let sql = rel
                    .as_ref()
                    .map_or_else(String::new, |rel| select_text(config, rel));
                item.on_click(on_sidebar(weak, move |_, cx| {
                    cx.emit(SidebarEvent::NewQuery {
                        connection: conn.clone(),
                        sql: sql.clone(),
                    })
                }))
            }
            "tree-menu-view-definition" => {
                let object = match (&t.kind, &rel) {
                    (RowKind::SchemaObject { object, .. }, _) => object.clone(),
                    (RowKind::Relation(_), Some(rel)) => ObjectRef::relation(rel.clone()),
                    _ => continue,
                };
                item.on_click(on_sidebar(weak, move |_, cx| {
                    cx.emit(SidebarEvent::ViewDefinition {
                        connection: conn.clone(),
                        object: object.clone(),
                    })
                }))
            }
            // A key copies its full name, a folder its prefix as a pattern, and a schema its
            // name without the key filter its label may carry.
            "tree-menu-copy-name" => item.on_click(copy(match (&t.kind, &t.node) {
                (RowKind::Key(k), _) => display_key(&k.name),
                (RowKind::KeyFolder { prefix, .. }, _) => format!("{}*", display_key(prefix)),
                // A bucket name is the store's text, so it copies as its row shows it.
                (RowKind::Schema, NodeKey::Schema { schema, .. })
                    if engine.capabilities().object_browser =>
                {
                    dbento_core::display_key(schema)
                }
                (RowKind::Schema, NodeKey::Schema { schema, .. }) => schema.clone(),
                (
                    RowKind::Schema
                    | RowKind::Kind(_)
                    | RowKind::Relation(_)
                    | RowKind::Column { .. }
                    | RowKind::Group(_)
                    | RowKind::SchemaObject { .. }
                    | RowKind::Loading
                    | RowKind::Failed { .. }
                    | RowKind::Truncated
                    | RowKind::Empty
                    | RowKind::LoadMore
                    | RowKind::Prefix { .. }
                    | RowKind::Object(_)
                    | RowKind::Database { .. },
                    _,
                ) => t.label.clone(),
            })),
            "tree-menu-open-key" => match (&t.kind, node_db(&t.node)) {
                (RowKind::Key(k), Some(db)) => {
                    let key = k.name.clone();
                    item.on_click(on_sidebar(weak, move |s, cx| {
                        s.open_key(&conn, db, key.clone(), cx)
                    }))
                }
                _ => continue,
            },
            "tree-menu-filter-keys" => match node_db(&t.node) {
                Some(db) => {
                    let weak = weak.clone();
                    item.on_click(move |_, window, cx| {
                        let conn = conn.clone();
                        let _ = weak.update(cx, |s, cx| s.ask_key_filter(conn, db, window, cx));
                    })
                }
                None => continue,
            },
            // Offered only while a filter hides keys; clearing reuses the filter path.
            "tree-menu-clear-key-filter" => match node_db(&t.node) {
                Some(db) if filtered(&conn, db, cx) => item
                    .on_click(on_sidebar(weak, move |s, cx| {
                        s.filter_keys(&conn, db, KeyFilter::default(), cx)
                    })),
                _ => continue,
            },
            "tree-menu-copy-qualified" => match &qualified {
                Some(q) => item.on_click(copy(q.clone())),
                None => continue,
            },
            "tree-menu-generate-select" => match &rel {
                Some(rel) => item.on_click(copy(select_text(config, rel))),
                None => continue,
            },
            "tree-menu-generate-insert" => match rel.clone() {
                Some(rel) => item.on_click(on_sidebar(weak, move |s, cx| {
                    s.generate_insert(&conn, &rel, engine, cx)
                })),
                None => continue,
            },
            // Greyed out where the explorer shows the connection as read-only.
            "tree-menu-import" => {
                let Some(rel) = rel.clone() else { continue };
                let locked = weak
                    .upgrade()
                    .is_some_and(|s| s.read(cx).shows_lock(config));
                ui::menu_item_if(
                    entry.id,
                    menu_icon(entry.id),
                    entry.label,
                    None,
                    !locked,
                    cx,
                )
                .on_click(on_sidebar(weak, move |_, cx| {
                    cx.emit(SidebarEvent::ImportData {
                        connection: conn.clone(),
                        rel: rel.clone(),
                    })
                }))
            }
            // The Indexes folder stands for its relation. One listed as neither a table nor a
            // materialized view takes no index; read-only greys the item out.
            "tree-menu-new-index" => {
                let Some(rel) = index_relation(&t.node).cloned() else {
                    continue;
                };
                let Some(sidebar) = weak.upgrade() else {
                    continue;
                };
                let s = sidebar.read(cx);
                if s.relation_kind(&conn, &rel)
                    .is_some_and(|k| !takes_index(k))
                {
                    continue;
                }
                let locked = s.shows_lock(config);
                ui::menu_item_if(
                    entry.id,
                    menu_icon(entry.id),
                    entry.label,
                    None,
                    !locked,
                    cx,
                )
                .on_click(on_sidebar(weak, move |_, cx| {
                    cx.emit(SidebarEvent::NewIndex {
                        connection: conn.clone(),
                        rel: rel.clone(),
                    })
                }))
            }
            "tree-menu-count" => match rel.clone() {
                Some(rel) => {
                    item.on_click(on_sidebar(weak, move |s, cx| s.count_rows(&conn, &rel, cx)))
                }
                None => continue,
            },
            // A row reloads its own connection; the header's button reloads them all.
            "tree-menu-refresh" => item.on_click(on_sidebar(weak, move |s, cx| {
                s.refresh_connection(&conn, cx)
            })),
            "tree-menu-retry" => {
                item.on_click(on_sidebar(weak, move |s, cx| s.retry(node.clone(), cx)))
            }
            "tree-menu-open-listing" => match node_bucket(&t.node) {
                Some((bucket, prefix)) => {
                    let sql = listing_sql(bucket, prefix);
                    item.on_click(on_sidebar(weak, move |_, cx| {
                        cx.emit(SidebarEvent::OpenIndex {
                            connection: conn.clone(),
                            sql: sql.clone(),
                        })
                    }))
                }
                None => continue,
            },
            // Both copy the escaped text the row shows, never the raw key.
            "tree-menu-copy-key" | "tree-menu-copy-url" => {
                let (Some((bucket, _)), Some(key)) = (node_bucket(&t.node), s3_row_key(&t.kind))
                else {
                    continue;
                };
                item.on_click(copy(if entry.id == "tree-menu-copy-key" {
                    dbento_core::display_key(key)
                } else {
                    s3_url(bucket, key)
                }))
            }
            "tree-menu-preview" => match (&t.kind, node_bucket(&t.node)) {
                (RowKind::Object(o), Some((bucket, _))) => {
                    let (bucket, key) = (bucket.to_owned(), o.key.clone());
                    item.on_click(on_sidebar(weak, move |s, cx| {
                        s.open_s3_object(&conn, bucket.clone(), key.clone(), cx)
                    }))
                }
                _ => continue,
            },
            "tree-menu-download" => match (&t.kind, node_bucket(&t.node)) {
                (RowKind::Object(o), Some((bucket, _))) => {
                    let key = ObjectKey::new(bucket, &o.key);
                    item.on_click(on_sidebar(weak, move |_, cx| {
                        cx.emit(SidebarEvent::DownloadObject {
                            connection: conn.clone(),
                            key: key.clone(),
                        })
                    }))
                }
                _ => continue,
            },
            "tree-menu-copy-error" => match &t.kind {
                RowKind::Failed { message } => item.on_click(copy(message.clone())),
                RowKind::Schema
                | RowKind::Kind(_)
                | RowKind::Relation(_)
                | RowKind::Column { .. }
                | RowKind::Group(_)
                | RowKind::SchemaObject { .. }
                | RowKind::Loading
                | RowKind::Truncated
                | RowKind::Empty
                | RowKind::KeyFolder { .. }
                | RowKind::Key(_)
                | RowKind::LoadMore
                | RowKind::Prefix { .. }
                | RowKind::Object(_)
                | RowKind::Database { .. } => continue,
            },
            _ => item,
        };
        menu = menu.item(item);
    }
    match ai_menu_item(&t, rel.as_ref(), weak, cx) {
        Some(item) => menu.item(item),
        None => menu,
    }
}

// A table column outside a file session can be hidden from the AI, or unhidden once hidden.
// The relation's kind and columns come from the loaded tree; a relation not listed there is
// not offered, nor is any column `ai_column_state` refuses.
fn ai_menu_item(
    t: &CatalogTarget,
    rel: Option<&RelationRef>,
    weak: &WeakEntity<Sidebar>,
    cx: &mut App,
) -> Option<PopupMenuItem> {
    let (RowKind::Column { .. }, Some(rel)) = (&t.kind, rel) else {
        return None;
    };
    let (state, columns) = {
        let s = weak.upgrade()?;
        let s = s.read(cx);
        if s.file_mode {
            return None;
        }
        let kind = s.relation_kind(&t.connection, rel)?;
        let columns: Vec<String> = s
            .tree
            .columns(&t.connection, rel)?
            .iter()
            .map(|c| c.name().to_owned())
            .collect();
        let state = ai_column_state(&s.workspace, &t.connection, rel, kind, &t.label);
        (state, columns)
    };
    let entry = ai_entry(&state)?;
    let item = ui::menu_item(entry.id, menu_icon(entry.id), entry.label, None, cx);
    let (connection, rel) = (t.connection.clone(), rel.clone());
    Some(item.on_click(on_sidebar(weak, move |_, cx| {
        let (connection, rel, columns) = (connection.clone(), rel.clone(), columns.clone());
        let event = if let AiColumnState::Hideable(column) = &state {
            SidebarEvent::HideFromAi {
                connection,
                rel,
                column: column.clone(),
                columns,
            }
        } else if let AiColumnState::Hidden(column) = &state {
            SidebarEvent::UnhideFromAi {
                connection,
                rel,
                column: column.clone(),
                columns,
            }
        } else {
            return;
        };
        cx.emit(event);
    })))
}

// The raw key an S3 prefix or object row stands for.
fn s3_row_key(kind: &RowKind) -> Option<&str> {
    match kind {
        RowKind::Prefix { prefix } => Some(prefix),
        RowKind::Object(o) => Some(&o.key),
        RowKind::Schema
        | RowKind::Kind(_)
        | RowKind::Relation(_)
        | RowKind::Column { .. }
        | RowKind::Group(_)
        | RowKind::SchemaObject { .. }
        | RowKind::Loading
        | RowKind::Failed { .. }
        | RowKind::Truncated
        | RowKind::Empty
        | RowKind::KeyFolder { .. }
        | RowKind::Key(_)
        | RowKind::LoadMore
        | RowKind::Database { .. } => None,
    }
}

// A menu click handler that runs `f` on the sidebar, if it still exists.
fn on_sidebar(
    weak: &WeakEntity<Sidebar>,
    f: impl Fn(&mut Sidebar, &mut Context<Sidebar>) + 'static,
) -> impl Fn(&ClickEvent, &mut Window, &mut App) + 'static {
    let weak = weak.clone();
    move |_, _, cx| {
        let _ = weak.update(cx, |s, cx| f(s, cx));
    }
}

// One menu row of colour dots: "none" then each tag colour, with `own` ringed. A dot emits on
// its own click; the click then reaches the row, which has no handler and only dismisses.
fn swatches(item: WorkspaceItem, own: Option<Color>, weak: WeakEntity<Sidebar>) -> PopupMenuItem {
    PopupMenuItem::element(move |_, cx| {
        let theme = cx.theme();
        let (ring, muted) = (theme.foreground, theme.muted_foreground);
        let choices = std::iter::once(None).chain(MENU_COLORS.into_iter().map(Some));
        let dots = choices.enumerate().map(|(i, color)| {
            let (item, weak) = (item.clone(), weak.clone());
            let dot = div()
                .id(("menu-color", i))
                .aria_label(color.map_or("none", color_name))
                .test_support()
                .size(px(14.))
                .flex_none()
                .rounded_full()
                .border_2()
                .border_color(if color == own {
                    ring
                } else {
                    hsla(0., 0., 0., 0.)
                })
                .on_click(move |_, _, cx| {
                    let event = SidebarEvent::Recolor {
                        item: item.clone(),
                        color,
                    };
                    let _ = weak.update(cx, |_, cx| cx.emit(event));
                });
            match color {
                Some(c) => dot.bg(tag_color(c)),
                // "None" is a hollow dot with a muted edge.
                None => dot.child(
                    div()
                        .size_full()
                        .rounded_full()
                        .border_1()
                        .border_color(muted),
                ),
            }
        });
        h_flex().gap_1p5().py_0p5().children(dots)
    })
}
