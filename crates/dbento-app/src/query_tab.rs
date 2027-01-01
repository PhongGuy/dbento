//! A query tab: the SQL editor over the results pane, Run and Cancel, the production chip,
//! the read-only badge and the confirmation for unguarded writes.

use std::borrow::Cow;
use std::cell::Cell;
use std::hash::{DefaultHasher, Hash as _, Hasher as _};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use dbento_core::{
    ConnectionConfig, Engine, EnvUse, ExplainError, ExplainMode, LoginFieldKind, ObjectKey,
    ParamValues, QueryLanguage, ReadOnlyEnforcement, RelationRef, TransactionMode, TxnState,
    Unguarded, Workspace, WriteQuestion, display_key, explain_request, explainable_list,
    placeholders, read_only_residual, shown_field,
};
use gpui_kit::base::ElementExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{
    Editor, EditorState, Enter, Escape, IndentInline, InputEvent, MoveDown, MoveUp, OutdentInline,
};
use gpui_kit::component::menu::{
    ContextMenuExt as _, DropdownMenu as _, PopupMenu, PopupMenuItem, ShowContextMenu,
};
use gpui_kit::component::scroll::ScrollbarAxis;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, ResizableState, Sizable as _, h_flex, resizable_panel,
    v_resizable,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, AppContext as _, ClipboardItem, Context, Entity, EntityId, EventEmitter,
    Focusable as _, Hsla, InteractiveElement, IntoElement, ParentElement, Pixels, Render, Role,
    SharedString, StatefulInteractiveElement, Styled, Subscription, Task, TestSupportExt,
    UniformListScrollHandle, WeakEntity, Window, div, px, uniform_list,
};

use crate::browse::{BrowseEvent, unavailable_text};
use crate::carriage_return::{Code, ReturnMarks};
use crate::comment::toggle_line_comments;
use crate::completion_popup::{CompletionPopup, ExpandSnippet};
use crate::confirm::{Ask, Choice, ask_closable, ask_on};
use crate::crash::writes::InFlight;
use crate::ddl_handover::HandOver;
use crate::drafts::{DRAFT_DEBOUNCE, Draft, DraftOp, DraftSlot, Moved, OpQueue};
use crate::editor_completion::SqlCompletionProvider;
use crate::editor_snippets::EditorSnippets;
use crate::format::format_edit;
use crate::grid_menu::MenuEntry;
use crate::key_view::KeyView;
use crate::keymap::{
    CancelQuery, CountRows, Explain, ExplainAnalyze, FormatSql, RunAll, RunStatement, SaveEdits,
    SaveQuery, ToggleComment, all_keys_for, chip_keys, chord_list, keys_for, plus_keys,
};
use crate::message_view::{Follow, GroupRow, MessageView, Panel, dropped_text};
use crate::nav::NavHistory;
use crate::object_view::{ObjectView, PreviewMode};
use crate::objects::s3_url;
use crate::open_work::DialogSlot;
use crate::param_memory::{MemoryKey, ParamMemory};
use crate::params_dialog::{ParamRow, ask_params};
use crate::pick_row::{ConnectionPick, pick_row, pickable_connections};
use crate::quit_save::report;
use crate::record_form::{ROWS_CHANGED, say_dropped};
use crate::results_pane::{
    AddToQuery, CloseResults, EditConnection, OpenTable, ResultsPane, RetargetEnv, RetryConnect,
    ShownChanged, clock_hm, format_rows, skip_notice,
};
use crate::row_color::tag_mark;
use crate::run_target::run_range;
use crate::scroll::{ScrollArea as _, scroll_list};
use crate::sidebar::{Sidebar, color_name};
use crate::snippet_store::SnippetStore;
use crate::status_bar::run_elapsed;
use crate::tab_model::{
    CountState, CountTool, Discard, DraftsLost, Fence, ParamAsk, ROW_LIMITS, TabModel, fence_text,
};
use crate::txn::{TxnReport, indicator_text, mode_tip};
use crate::value_panel::ValuePanel;
use crate::workspace_reload::DiskBanner;
use crate::{staged, theme, ui, update_banner};

// A restored editor height leaves this much of the window for the results and the chrome
// around them, so a height saved on a taller screen never squeezes the results shut.
const RESULTS_ROOM: Pixels = px(316.);
const EDITOR_MIN: Pixels = px(100.);
// The narrowest a toolbar chip truncates to, which still shows the start of its text.
const CHIP_MIN: Pixels = px(64.);
/// The height of a tab's toolbar above its query split.
pub(crate) const TOOLBAR_HEIGHT: Pixels = px(40.);

/// How far the toolbar has collapsed to fit: the run summary goes first, then the Run key
/// hint, then the All label, then the read-only label; at the last level the chips truncate.
/// Run, the tab's main action, keeps its label at every level.
pub const TOOLBAR_LEVELS: usize = 5;

/// A staged collapse's level after a frame at `level` whose row measured `row` wide in a
/// container `width` wide, out of `N` levels. `needed[l]` is the width level `l` overflowed
/// at, so a level comes back only once the container is at least that wide.
pub fn toolbar_level<const N: usize>(
    level: usize,
    needed: &mut [Option<Pixels>; N],
    row: Pixels,
    width: Pixels,
) -> usize {
    if level < N && row > width + px(0.5) {
        needed[level] = Some(row);
        return level + 1;
    }
    let mut level = level;
    while let Some(Some(need)) = level.checked_sub(1).map(|l| needed[l])
        && need <= width
    {
        level -= 1;
    }
    level
}

/// Re-renders `entity` once the frame being drawn is done. A notify from prepaint marks no
/// window dirty, so a level decided there would otherwise wait for the next input.
pub(crate) fn notify_after_frame<T: 'static>(entity: WeakEntity<T>, cx: &mut App) {
    cx.defer(move |cx| {
        let _ = entity.update(cx, |_, cx| cx.notify());
    });
}

/// The `row-limit` button's text for `cap`.
pub fn row_limit_label(cap: Option<u64>) -> String {
    match cap {
        None => "no limit".into(),
        Some(n) if n >= 1_000_000 && n % 1_000_000 == 0 => format!("{}M rows", n / 1_000_000),
        Some(n) if n >= 1_000 && n % 1_000 == 0 => format!("{}k rows", n / 1_000),
        Some(n) => format!("{n} rows"),
    }
}

/// The limit after `cap` in `ROW_LIMITS`, wrapping; a cap outside the list restarts at 1k.
pub fn next_row_limit(cap: Option<u64>) -> Option<u64> {
    let at = ROW_LIMITS.iter().position(|&l| l == cap);
    ROW_LIMITS[at.map_or(0, |i| (i + 1) % ROW_LIMITS.len())]
}

/// The toolbar Count's tooltip: what a click does. `results` names a result only when the run
/// has several; `clock` words when an earlier total was taken.
pub fn count_tool_tip(
    tool: &CountTool,
    results: usize,
    elapsed: Duration,
    clock: impl Fn(SystemTime) -> String,
) -> String {
    let named = |ix: usize| (results > 1).then(|| format!("Result {}", ix + 1));
    match tool {
        CountTool::Ready { ix, closes, done } => {
            let mut tip = match done {
                Some(e) => {
                    let before = if e.stale { ", before your commit" } else { "" };
                    format!(
                        "Count again ({} at {}{before})",
                        format_rows(e.rows),
                        clock(e.at)
                    )
                }
                None => match named(*ix) {
                    Some(name) => format!("Count every row of {name}, read-only"),
                    None => "Count every row, read-only".to_owned(),
                },
            };
            match closes {
                Some(c) if c == ix => tip.push_str("; closes this result's open stream"),
                Some(c) => tip.push_str(&format!("; closes the open stream of Result {}", c + 1)),
                None => {}
            }
            tip
        }
        CountTool::Counting { ix } => {
            let secs = elapsed.as_secs();
            match named(*ix) {
                Some(name) => format!("Counting {name} \u{b7} {secs} s \u{b7} click to cancel"),
                None => format!("Counting \u{b7} {secs} s \u{b7} click to cancel"),
            }
        }
        CountTool::Off(reason) => format!("Count rows: {reason}"),
    }
}

/// The read-only badge's tooltip on a Postgres connection.
pub const READ_ONLY_PG_TOOLTIP: &str = "Read-only: each statement runs in its own read-only transaction, so a SET lasts one statement. To keep a setting, add it to the connection's settings table in dbento.toml.";
/// The read-only badge's tooltip on a SQLite connection.
pub const READ_ONLY_SQLITE_TOOLTIP: &str =
    "Read-only: SQLite refuses every write on this connection.";
/// The MySQL or MariaDB badge before the session has reported its level.
pub const READ_ONLY_MYSQL_TOOLTIP: &str = "Read-only: the level follows the server and shows once connected. For production, use an account with only SELECT.";
/// The MySQL or MariaDB badge when the server holds each statement in an XA transaction.
pub const READ_ONLY_MYSQL_DATABASE_TOOLTIP: &str = "Read-only: each statement runs in an XA transaction it cannot end, so the server refuses writes to tables. INTO OUTFILE, SET GLOBAL and GET_LOCK are not blocked. For production, use an account with only SELECT.";
/// The MySQL or MariaDB badge when the server offers no such transaction, as on Galera.
pub const READ_ONLY_MYSQL_BEST_EFFORT_TOOLTIP: &str = "Read-only is best effort: this server offers no XA transactions to hold a statement in, so each runs in a read-only transaction that some statements can get past. For production, use an account with only SELECT.";
/// The read-only badge's tooltip on a DuckDB connection.
pub const READ_ONLY_DUCKDB_TOOLTIP: &str = "Read-only: DuckDB opens the file read-only with file access off, so writes, COPY TO, ATTACH and read_csv or parquet of local files are refused.";
/// The read-only badge's tooltip on a SQL Server connection with a read_only_user.
pub const READ_ONLY_MSSQL_READER_TOOLTIP: &str = "Read-only: runs as the read_only_user principal, so SQL Server refuses writes. Procedures granted to public can still write.";
/// The read-only badge's tooltip on a SQL Server connection without a read_only_user.
pub const READ_ONLY_MSSQL_BEST_EFFORT_TOOLTIP: &str = "Read-only is best effort: each batch is fenced in a rolled-back transaction and parseable writes are refused, but a hidden commit can get past it. Set read_only_user for enforcement.";
/// The SurrealDB badge's head when the session runs as a VIEWER.
pub const READ_ONLY_SURREAL_VIEWER_TOOLTIP: &str = "Read-only: this VIEWER login cannot write, and Dbento runs each statement in a transaction it cancels.";
/// The SurrealDB badge's head when the login could write and only the fence holds.
pub const READ_ONLY_SURREAL_BEST_EFFORT_TOOLTIP: &str = "Read-only is best effort: Dbento runs each statement in a transaction it cancels and refuses the writes it can see. Use a VIEWER login for enforcement.";
/// The SurrealDB badge's head before the session has reported its level.
pub const READ_ONLY_SURREAL_UNCONNECTED_TOOLTIP: &str = "Read-only: Dbento runs each statement in a transaction it cancels; the level shows once connected.";
/// The MongoDB badge when the URI user holds only read privileges.
pub const READ_ONLY_MONGO_READER_TOOLTIP: &str = "Read-only: this user holds only read privileges, so MongoDB refuses writes, and Dbento refuses the writes it can see before sending them.";
/// The MongoDB badge when the URI user can write and only Dbento's own refusal holds.
pub const READ_ONLY_MONGO_BEST_EFFORT_TOOLTIP: &str = "Read-only is best effort: this user can write, so Dbento refuses every statement it reads as a write or cannot classify before sending it. Use a user with only the read role for enforcement.";
/// The MongoDB badge before the session has reported its level.
pub const READ_ONLY_MONGO_UNCONNECTED_TOOLTIP: &str =
    "Read-only: the level follows the privileges of the user in the URI and shows once connected.";
/// The libSQL badge when the token's scope is read-only, so the server refuses writes.
pub const READ_ONLY_LIBSQL_SERVER_TOOLTIP: &str =
    "Read-only, enforced by the server: this connection's token may only read.";
/// The libSQL badge when the token may write and only Dbento's own refusal holds.
pub const READ_ONLY_LIBSQL_BEST_EFFORT_TOOLTIP: &str = "Read-only is best effort: libSQL's token may write, so Dbento refuses ATTACH, DETACH, PRAGMA and statements the server describes as writes. For production, use a read-only token (turso db tokens create --read-only).";
/// The libSQL badge before the session has read the token's scope.
pub const READ_ONLY_LIBSQL_UNCONNECTED_TOOLTIP: &str = "Read-only follows the token: with a read-only token the server refuses writes; with any other, Dbento refuses them itself.";
/// The Redis badge's head when the user's ACL refused every probed write.
pub const READ_ONLY_REDIS_ACL_TOOLTIP: &str = "Read-only: this user's ACL refused every write Dbento probed at connect, so Redis refuses writes.";
/// The Redis badge's head when the ACL allows writes and only Dbento's own refusal holds.
pub const READ_ONLY_REDIS_BEST_EFFORT_TOOLTIP: &str = "Read-only is best effort: this user's ACL allows writes, so Dbento refuses every command it reads as a write or cannot classify before sending it. Use a reader ACL user like dbento_ro for enforcement.";
/// The Redis badge's head before the session has reported its level.
pub const READ_ONLY_REDIS_UNCONNECTED_TOOLTIP: &str =
    "Read-only: the level follows the user's ACL and shows once connected.";
/// The DynamoDB badge's head; its level is always best effort, since no session is read-only.
pub const READ_ONLY_DYNAMODB_TOOLTIP: &str = "Read-only is best effort: DynamoDB statements that Dbento reads as a write or cannot classify are refused.";

/// The Save button's tooltip: with `staged` edits, which effective keys save them and which
/// the query. A clause whose action is unbound is left out.
pub fn save_tooltip(staged: usize, cx: &App) -> String {
    let s = if staged == 1 { "" } else { "s" };
    let clauses: Vec<String> = [
        keys_for(&SaveEdits, cx)
            .map(|k| format!("{} saves {staged} staged edit{s}", plus_keys(&k))),
        keys_for(&SaveQuery, cx).map(|k| format!("{} saves the query", plus_keys(&k))),
    ]
    .into_iter()
    .flatten()
    .collect();
    if staged == 0 || clauses.is_empty() {
        return "Save query".to_owned();
    }
    clauses.join("; ")
}

/// The key the Save button's tooltip boxes: the save-edits keys, since the button saves
/// staged edits first and only then the query.
pub fn save_button_keys(cx: &App) -> Option<SharedString> {
    keys_for(&SaveEdits, cx)
}

/// The Format button's tooltip, naming the alias keys beside the boxed main one: every
/// effective key of FormatSql except the one the tooltip boxes.
pub fn format_tooltip(cx: &App) -> String {
    let main = keys_for(&FormatSql, cx);
    let aliases: Vec<String> = all_keys_for(&FormatSql, cx)
        .into_iter()
        .filter(|k| Some(k) != main.as_ref())
        .map(|k| plus_keys(&k))
        .collect();
    if aliases.is_empty() {
        return "Format SQL".to_owned();
    }
    format!("Format SQL (also {})", chord_list(&aliases))
}

/// The read-only badge's tooltip for `engine`.
pub fn read_only_tooltip(engine: Engine) -> &'static str {
    match engine {
        Engine::Postgres => READ_ONLY_PG_TOOLTIP,
        Engine::Sqlite => READ_ONLY_SQLITE_TOOLTIP,
        Engine::Mysql => READ_ONLY_MYSQL_TOOLTIP,
        Engine::Duckdb => READ_ONLY_DUCKDB_TOOLTIP,
        Engine::Dynamodb => READ_ONLY_DYNAMODB_TOOLTIP,
        Engine::Mssql
        | Engine::Mongodb
        | Engine::Surrealdb
        | Engine::Redis
        | Engine::S3
        | Engine::Libsql => "Read-only connection.",
    }
}

/// The badge text for `c`: SQL Server by `c.read_only_enforcement()`, every other engine as
/// `read_only_tooltip`.
pub fn read_only_tooltip_of(c: &ConnectionConfig) -> &'static str {
    match (c.engine(), c.read_only_enforcement()) {
        (Engine::Mssql, ReadOnlyEnforcement::Database) => READ_ONLY_MSSQL_READER_TOOLTIP,
        (Engine::Mssql, ReadOnlyEnforcement::BestEffort) => READ_ONLY_MSSQL_BEST_EFFORT_TOOLTIP,
        _ => read_only_tooltip(c.engine()),
    }
}

/// The badge text for `c` with the session's `level`: on SurrealDB and Redis the level's head, a
/// space and the residual; on DynamoDB its fixed head and the residual at every level; on
/// MongoDB, libSQL and MySQL the level's text alone; on every other engine
/// `read_only_tooltip_of(c)`.
pub fn read_only_badge_text(c: &ConnectionConfig, level: Option<ReadOnlyEnforcement>) -> String {
    match c.engine() {
        // MongoDB's level follows the URI user's privileges, which only the session knows.
        Engine::Mongodb => {
            return match level {
                Some(ReadOnlyEnforcement::Database) => READ_ONLY_MONGO_READER_TOOLTIP,
                Some(ReadOnlyEnforcement::BestEffort) => READ_ONLY_MONGO_BEST_EFFORT_TOOLTIP,
                _ => READ_ONLY_MONGO_UNCONNECTED_TOOLTIP,
            }
            .to_owned();
        }
        // libSQL's level follows the token's scope, which only the session reads at connect.
        Engine::Libsql => {
            return match level {
                Some(ReadOnlyEnforcement::Database) => READ_ONLY_LIBSQL_SERVER_TOOLTIP,
                Some(ReadOnlyEnforcement::BestEffort) => READ_ONLY_LIBSQL_BEST_EFFORT_TOOLTIP,
                _ => READ_ONLY_LIBSQL_UNCONNECTED_TOOLTIP,
            }
            .to_owned();
        }
        // MySQL's level follows what the server offers, which the session finds out at connect.
        Engine::Mysql => {
            return match level {
                Some(ReadOnlyEnforcement::Database) => READ_ONLY_MYSQL_DATABASE_TOOLTIP,
                Some(ReadOnlyEnforcement::BestEffort) => READ_ONLY_MYSQL_BEST_EFFORT_TOOLTIP,
                _ => READ_ONLY_MYSQL_TOOLTIP,
            }
            .to_owned();
        }
        Engine::Dynamodb => {
            let residual = read_only_residual(Engine::Dynamodb).unwrap_or_default();
            return format!("{READ_ONLY_DYNAMODB_TOOLTIP} {residual}");
        }
        Engine::S3 => {
            return read_only_residual(Engine::S3)
                .unwrap_or_default()
                .to_owned();
        }
        Engine::Surrealdb | Engine::Redis => {}
        Engine::Postgres | Engine::Sqlite | Engine::Mssql | Engine::Duckdb => {
            return read_only_tooltip_of(c).to_owned();
        }
    }
    // SurrealDB's level comes from the login's role and Redis's from the user's ACL, which only
    // the session knows.
    let head = match (c.engine(), level) {
        (Engine::Redis, Some(ReadOnlyEnforcement::Database)) => READ_ONLY_REDIS_ACL_TOOLTIP,
        (Engine::Redis, Some(ReadOnlyEnforcement::BestEffort)) => {
            READ_ONLY_REDIS_BEST_EFFORT_TOOLTIP
        }
        (Engine::Redis, _) => READ_ONLY_REDIS_UNCONNECTED_TOOLTIP,
        (_, Some(ReadOnlyEnforcement::Database)) => READ_ONLY_SURREAL_VIEWER_TOOLTIP,
        (_, Some(ReadOnlyEnforcement::BestEffort)) => READ_ONLY_SURREAL_BEST_EFFORT_TOOLTIP,
        _ => READ_ONLY_SURREAL_UNCONNECTED_TOOLTIP,
    };
    match read_only_residual(c.engine()) {
        Some(residual) => format!("{head} {residual}"),
        None => head.to_owned(),
    }
}

/// The confirmation's title: the kind of unguarded statement and where it would run.
pub fn confirm_title(kind: Unguarded, connection: &str) -> String {
    format!("{} on '{connection}'", kind.label())
}

/// The Redis flush `sql` runs, "FLUSHALL" or else "FLUSHDB", read from its first word.
fn flush_command(sql: &str) -> &'static str {
    let first = sql.split_whitespace().next().unwrap_or_default();
    match first
        .trim_matches(['"', '\''])
        .eq_ignore_ascii_case("FLUSHALL")
    {
        true => "FLUSHALL",
        false => "FLUSHDB",
    }
}

/// What the explain shortcut says when `err` refuses the statement on the engine prose calls
/// `title`: a sentence listing only the statements that engine has, taken from the error.
pub fn explain_warning(err: &ExplainError, _engine: Engine, title: &str) -> String {
    match err {
        ExplainError::UnsupportedEngine => format!("EXPLAIN is not available for {title} yet."),
        ExplainError::NotOneStatement => "Select one statement to explain.".to_owned(),
        ExplainError::AlreadyExplain => {
            "This is already an EXPLAIN. Run it to see its plan.".to_owned()
        }
        ExplainError::NotExplainable { engine: refused } => format!(
            "Only {} can be explained on {title}, and not after a block comment.",
            explainable_list(*refused)
        ),
        ExplainError::Unchecked | _ => format!("{err}."),
    }
}

/// The confirmation's one-line explanation of what the statement would do.
pub fn confirm_explanation(kind: Option<Unguarded>) -> &'static str {
    match kind {
        Some(Unguarded::UpdateWithoutWhere) => "It has no WHERE clause, so it changes every row.",
        Some(Unguarded::DeleteWithoutWhere) => "It has no WHERE clause, so it deletes every row.",
        Some(Unguarded::Drop) => "It removes the object and everything in it.",
        Some(Unguarded::Truncate) => "It removes every row of the table.",
        Some(Unguarded::UpdateAllDocuments) => {
            "Its filter is empty, so it changes every document in the collection."
        }
        Some(Unguarded::DeleteAllDocuments) => {
            "Its filter is empty, so it deletes every document in the collection."
        }
        Some(Unguarded::FlushKeys) => {
            "It deletes every key in the database, or with FLUSHALL in every database."
        }
        Some(Unguarded::MergeWithoutCondition) => {
            "Nothing limits which rows it changes, so it may change or delete every row of the \
             target."
        }
        _ => "It may change rows.",
    }
}

/// The sentence a question on a production connection ends with.
const ON_PRODUCTION: &str = " This runs on production.";

/// The question asked before a guarded statement, or a `write` on a connection that confirms
/// writes, runs: Cancel (Enter and Escape), a destructive "Run anyway" (or "Run" for a write
/// alone), and "Run all" when `write` is set, with the statement boxed under the explanation
/// and highlighted in `engine`'s prompt language. A flush names the one command it runs,
/// SurrealDB's explanations speak of records, and `production` only changes the wording.
pub fn unguarded_ask(
    kind: Option<Unguarded>,
    write: Option<&WriteQuestion>,
    production: bool,
    engine: Engine,
    connection: &str,
    sql: &str,
) -> Ask {
    let flush = (kind == Some(Unguarded::FlushKeys)).then(|| flush_command(sql));
    // A write alone is its own question; an unguarded one keeps its title and gains a sentence.
    let alone = write.filter(|_| kind.is_none());
    let title = match (kind, flush, alone) {
        (_, Some(command), _) => format!("{command} on '{connection}'"),
        (Some(kind), None, _) => confirm_title(kind, connection),
        (None, None, Some(_)) if production => format!("This runs on production: '{connection}'"),
        (None, None, Some(_)) => format!("Confirm write on '{connection}'"),
        (None, None, None) => format!("Run this statement on '{connection}'?"),
    };
    let mut detail = match alone {
        Some(q) => write_detail(q),
        None => unguarded_detail(kind, flush, engine).to_owned(),
    };
    if production && alone.is_none() {
        detail.push_str(ON_PRODUCTION);
    }
    let mut choices = vec![
        Choice {
            id: "confirm-skip",
            label: "Cancel".into(),
            danger: false,
        },
        Choice {
            id: "confirm-run",
            label: if alone.is_some() { "Run" } else { "Run anyway" }.into(),
            danger: true,
        },
    ];
    if write.is_some() {
        choices.push(Choice {
            id: "confirm-run-all",
            label: "Run all".into(),
            danger: false,
        });
    }
    Ask {
        title: title.into(),
        detail: Some(detail.into()),
        sql: Some(sql.to_owned().into()),
        language: prompt_language(engine),
        choices,
        default: 0,
        cancel: 0,
    }
}

/// A write question's explanation: what runs, or that Dbento cannot read it.
fn write_detail(q: &WriteQuestion) -> String {
    match (q.unreadable, q.label.as_str()) {
        (true, _) => "Dbento cannot read this statement, so it may write. Run it?".to_owned(),
        (false, "statement") => "This statement may change data. Run it?".to_owned(),
        (false, label) => format!("{label} may change data. Run it?"),
    }
}

/// An unguarded statement's explanation on `engine`, naming a flush's one command.
fn unguarded_detail(
    kind: Option<Unguarded>,
    flush: Option<&'static str>,
    engine: Engine,
) -> &'static str {
    match (kind, flush, engine) {
        (_, Some("FLUSHALL"), _) => "It deletes every key in every database on the server.",
        (_, Some(_), _) => "It deletes every key in this database.",
        // SurrealDB stores records, not rows.
        (Some(Unguarded::UpdateWithoutWhere), _, Engine::Surrealdb) => {
            "It has no WHERE clause, so it changes every record."
        }
        (Some(Unguarded::DeleteWithoutWhere), _, Engine::Surrealdb) => {
            "It has no WHERE clause, so it deletes every record."
        }
        _ => confirm_explanation(kind),
    }
}

/// Asked before a statement that commits the open transaction: Cancel (Enter and Escape)
/// or a destructive "Run anyway"; `production` adds the production sentence.
pub fn commit_ask(
    statements: u64,
    kind: Option<Unguarded>,
    production: bool,
    engine: Engine,
    connection: &str,
    sql: &str,
) -> Ask {
    // An unguarded statement keeps its own title, and its explanation follows the commit one.
    let mut detail = crate::txn::commits_text(statements);
    let title = match kind {
        Some(kind) => {
            detail.push(' ');
            detail.push_str(confirm_explanation(Some(kind)));
            confirm_title(kind, connection)
        }
        None => format!("This commits the open transaction on '{connection}'"),
    };
    if production {
        detail.push_str(ON_PRODUCTION);
    }
    Ask {
        title: title.into(),
        detail: Some(detail.into()),
        sql: Some(sql.to_owned().into()),
        language: prompt_language(engine),
        choices: vec![
            Choice {
                id: "confirm-skip",
                label: "Cancel".into(),
                danger: false,
            },
            Choice {
                id: "confirm-run",
                label: "Run anyway".into(),
                danger: true,
            },
        ],
        default: 0,
        cancel: 0,
    }
}

/// The question asked before an explain's ANALYZE runs `sql`: Cancel (Enter and Escape) or
/// a destructive "Run ANALYZE", naming any unguarded `kinds` the statement also is and, when
/// `production`, that it runs on production.
pub fn analyze_ask(kinds: &[Unguarded], production: bool, connection: &str, sql: &str) -> Ask {
    let mut detail = "ANALYZE executes the statement to time it. Its changes are rolled back, \
        but sequence values it takes and effects outside the transaction are kept."
        .to_owned();
    // Each unguarded kind adds the sentence its own confirmation would show, once.
    let mut said = Vec::new();
    for &kind in kinds {
        let sentence = confirm_explanation(Some(kind));
        if !said.contains(&sentence) {
            said.push(sentence);
            detail.push(' ');
            detail.push_str(sentence);
        }
    }
    if production {
        detail.push_str(ON_PRODUCTION);
    }
    Ask {
        title: format!("EXPLAIN ANALYZE runs this statement on '{connection}'").into(),
        detail: Some(detail.into()),
        sql: Some(sql.to_owned().into()),
        language: "sql",
        choices: vec![
            Choice {
                id: "confirm-skip",
                label: "Cancel".into(),
                danger: false,
            },
            Choice {
                id: "confirm-run",
                label: "Run ANALYZE".into(),
                danger: true,
            },
        ],
        default: 0,
        cancel: 0,
    }
}

/// The connection chip's text, "name · engine · target": the Postgres database, the MySQL or
/// SQL Server database when set, SurrealDB's "namespace/database", or else the target as
/// written in dbento.toml. A name that may hold a login is withheld.
pub fn connection_chip_text(c: &ConnectionConfig) -> String {
    let shown = |name: &str| shown_field(LoginFieldKind::Name, name).into_owned();
    let target = match c.engine() {
        Engine::Postgres => shown(c.database().unwrap_or_default()),
        Engine::Mysql | Engine::Mssql => c.database().map_or_else(|| c.display_target(), shown),
        Engine::Surrealdb => format!(
            "{}/{}",
            shown(c.namespace().unwrap_or_default()),
            shown(c.database().unwrap_or_default())
        ),
        Engine::Sqlite
        | Engine::Duckdb
        | Engine::Mongodb
        | Engine::Redis
        | Engine::Dynamodb
        | Engine::S3
        | Engine::Libsql => c.display_target(),
    };
    format!("{} \u{b7} {} \u{b7} {target}", c.name(), c.engine_label())
}

/// The grammar the run-confirmation prompt highlights `engine`'s statement with: the editor's,
/// so the same text never colours two ways.
pub fn prompt_language(engine: Engine) -> &'static str {
    editor_language(engine)
}

/// Whether Format SQL applies to `engine`: only SQL engines, since the formatter knows no
/// other language.
pub fn formats(engine: Engine) -> bool {
    engine.capabilities().language == QueryLanguage::Sql
}

/// The highlighter language for `engine`'s query editor: "sql" for an SQL engine and PartiQL,
/// "javascript" for the MongoDB shell, "bash" for Redis and S3 command lines (close enough to colour
/// words and quotes), "text" (plain, no highlighting) for SurrealQL.
pub fn editor_language(engine: Engine) -> &'static str {
    match engine.capabilities().language {
        // PartiQL's `<<`, `>>` and `{}` fall outside the SQL grammar; its keywords still colour.
        QueryLanguage::Sql | QueryLanguage::PartiQl => "sql",
        QueryLanguage::MongoShell => "javascript",
        QueryLanguage::RedisCommands | QueryLanguage::S3Cmd => "bash",
        QueryLanguage::SurrealQl => "text",
    }
}

/// The editor's right-click menu in order: Run, Format, Explain, Toggle comment and Save with
/// their effective key chips, then the clipboard items, whose keys the kit binds and the menu
/// does not repeat.
/// Cut and Copy are enabled only when `selected` (the editor holds a non-empty selection);
/// both explain entries appear only when `explain` (the engine's `capabilities().explain`),
/// and Format only when `format` (the engine's query language is SQL).
pub fn editor_menu_entries(
    selected: bool,
    explain: bool,
    format: bool,
    cx: &App,
) -> Vec<MenuEntry> {
    let entry = |id, label, keys| MenuEntry {
        id,
        label,
        enabled: selected || !matches!(id, "editor-menu-cut" | "editor-menu-copy"),
        keys,
    };
    let mut entries = vec![entry(
        "editor-menu-run",
        "Run statement",
        keys_for(&RunStatement, cx),
    )];
    if format {
        entries.push(entry(
            "editor-menu-format",
            "Format SQL",
            keys_for(&FormatSql, cx),
        ));
    }
    if explain {
        entries.push(entry(
            "editor-menu-explain",
            "Explain plan",
            keys_for(&Explain, cx),
        ));
        entries.push(entry(
            "editor-menu-explain-analyze",
            "Explain analyze",
            keys_for(&ExplainAnalyze, cx),
        ));
    }
    // Save shows the key the keymap binds first, the one the toolbar's Save tooltip names.
    let save = all_keys_for(&SaveQuery, cx).into_iter().next();
    entries.extend([
        entry(
            "editor-menu-toggle-comment",
            "Toggle comment",
            keys_for(&ToggleComment, cx),
        ),
        entry("editor-menu-save", "Save query", save),
        entry("editor-menu-cut", "Cut", None),
        entry("editor-menu-copy", "Copy", None),
        entry("editor-menu-paste", "Paste", None),
        entry("editor-menu-select-all", "Select all", None),
    ]);
    entries
}

/// How the workspace's config for a tab's connection compares with the one its session uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnState {
    /// The session runs on the current settings.
    Current,
    /// Session fields differ from the ones the tab's runner uses.
    Changed {
        /// `read_only` went from false to true, so the session still allows writes.
        still_read_write: bool,
    },
    /// The connection is no longer in dbento.toml.
    Gone,
}

impl ConnState {
    // The fence the tab model holds for this state; a current session runs unfenced.
    fn fence(self) -> Option<Fence> {
        match self {
            ConnState::Current => None,
            ConnState::Changed { still_read_write } => Some(Fence::Changed {
                now_read_only: still_read_write,
            }),
            ConnState::Gone => Some(Fence::Gone),
        }
    }
}

/// What a query tab asks of the shell.
pub enum QueryTabEvent {
    /// The user asked to reconnect on the workspace's current settings.
    Reconnect,
    /// The read-only note asked to open this table, on the tab's connection, to edit it.
    OpenTable(RelationRef),
    /// The connection picker chose this connection for the tab.
    SwitchConnection(String),
    /// The connect error asked to open the session again, on the current dbento.toml.
    Retry,
    /// The connect error asked to edit the tab's connection.
    EditConnection,
    /// The connect error asked to allow these refused environment secrets their new targets.
    Retarget(Vec<EnvUse>),
    /// The disk banner asked to take the file's text.
    DiskReload,
    /// The disk banner asked to keep the tab's text.
    DiskKeep,
    /// The disk banner asked to compare the tab's text with the file's.
    DiskCompare,
    /// The disk banner asked to close the tab whose file is gone.
    DiskClose,
    /// The results pane asked to close these results, by index.
    CloseResults(Vec<usize>),
    /// The results pane asked to open a result's query with its column filters in a new tab.
    AddToQuery(Box<HandOver>),
    /// The object tab asked to download its object to a file the user picks.
    DownloadObject(ObjectKey),
    /// The tab's discard question left the screen.
    DiscardSettled,
    /// The tab's text went to a new draft, since its own had to be left alone.
    DraftMoved,
}

/// The file a query tab edits and saves to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileBinding {
    /// A saved query, relative to the workspace.
    Saved(PathBuf),
    /// A script outside the workspace, canonical.
    Outside(PathBuf),
}

/// One query tab over a connection.
pub struct QueryTab {
    model: Entity<TabModel>,
    // The workspace's config, for what the tab shows; the session's, for what it does.
    conn: ConnectionConfig,
    session_conn: ConnectionConfig,
    state: ConnState,
    // The current dbento.toml, which the connection picker lists.
    workspace: Arc<Workspace>,
    // The explorer whose catalog feeds completion and the read-only note, by connection name.
    sidebar: Option<WeakEntity<Sidebar>>,
    editor: Entity<EditorState>,
    // The editor's labels and colours for lone carriage returns, read as the session's engine.
    returns: ReturnMarks,
    // The completion list the editor's provider fills and the tab draws over the editor.
    completion: Entity<CompletionPopup>,
    // The snippet being filled in, if any.
    snippets: Entity<EditorSnippets>,
    // The snippets completion offers, kept for the provider a moved tab gets.
    snippet_store: Entity<SnippetStore>,
    results: Entity<ResultsPane>,
    /// The `(run_id, stmt)` whose dialog is on screen, so a re-render never asks twice.
    asking: Option<(u64, usize)>,
    asking_dialog: DialogSlot,
    /// The ranges the last of those dialogs coloured as code behind a carriage return.
    question_code: Vec<Range<usize>>,
    /// The id of the apply prompt whose dialog is on screen.
    prompting: Option<u64>,
    prompting_dialog: DialogSlot,
    /// The id of the discard question whose dialog is on screen.
    discarding: Option<u64>,
    discarding_dialog: DialogSlot,
    // The value panel that follows or followed this tab, which holds its unapplied drafts.
    value_panel: Option<WeakEntity<ValuePanel>>,
    /// The parameter question whose dialog is on screen.
    asking_params: Option<ParamAsk>,
    params_dialog: DialogSlot,
    /// Why the last run's placeholders could not be asked for, shown once and cleared.
    param_warning: Option<String>,
    // The text this tab last matched on disk or was generated with; empty for a fresh tab.
    baseline: String,
    // The file this tab edits; None until first saved.
    file: Option<FileBinding>,
    // The file's text when this tab last read or wrote it, so a save can see an outside change.
    disk: Option<String>,
    // What an outside change to the file asks of the user, and the banner they last kept, which
    // stays hidden while reads keep finding it.
    disk_banner: Option<DiskBanner>,
    dismissed: Option<DiskBanner>,
    // Where this tab's edited text is kept; None for a tab that never writes a draft.
    draft: Option<DraftSlot>,
    // The pending debounce; replacing or dropping it cancels the write it would make.
    draft_task: Option<Task<()>>,
    // The draft operations whose pause is over.
    draft_ops: Arc<OpQueue>,
    // The editor-over-results split, and the editor height it starts at when set.
    split: Entity<ResizableState>,
    start_height: Option<Pixels>,
    // The editor's height when the last close hid the results, since the split then stretches the
    // editor. It counts until the results are drawn again.
    shown_height: Option<f32>,
    // Whether `sync_pane` last saw the results hidden.
    pane_hidden: bool,
    // The "Query N" an untitled tab is named by, and the relation a table tab was opened on.
    number: Option<usize>,
    origin: Option<RelationRef>,
    // The user's name for the tab, which replaces "Query N" or "schema.name".
    label: Option<String>,
    // A Redis value tab's title, `<key> · db N`; set, the tab shows the value, not the editor.
    key_title: Option<String>,
    // The object preview's read-only editor and the mode whose text it holds.
    object_editor: Option<(PreviewMode, Entity<EditorState>)>,
    object_hex_scroll: UniformListScrollHandle,
    // The toolbar's collapse level, the widths each lower level needed, and the contents
    // they were measured with: new contents measure again from the top.
    toolbar_level: usize,
    toolbar_needed: [Option<Pixels>; TOOLBAR_LEVELS],
    toolbar_contents: u64,
    // The tab a reference was followed from while this tab is its preview.
    preview_of: Option<EntityId>,
    // The reference hops this tab walked, for Back and Forward.
    nav: NavHistory,
    // The last format or comment toggle, so undoing it can put back the caret it replaced.
    replace_undo: Option<ReplaceUndo>,
    _observe: Subscription,
    _editor_changes: Subscription,
    _browse: Subscription,
    _open_table: Subscription,
    _drafts_lost: Subscription,
    _catalog: Option<Subscription>,
    _results_events: [Subscription; 6],
    _expand_snippet: Subscription,
}

// What one Format SQL or comment toggle replaced: the text and selection before it, and the
// range it selected for the replace.
struct ReplaceUndo {
    pre_text: String,
    pre_selection: Range<usize>,
    range: Range<usize>,
}

impl QueryTab {
    /// A tab over `model` for `conn`, with the editor focused. With `sidebar`, the editor
    /// completes from its catalog cache and offers the snippets in `snippet_store`; with
    /// `draft`, edited text is kept as that draft.
    pub fn new(
        model: Entity<TabModel>,
        conn: ConnectionConfig,
        sidebar: Option<WeakEntity<Sidebar>>,
        draft: Option<DraftSlot>,
        snippet_store: Entity<SnippetStore>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let editor =
            cx.new(|cx| EditorState::new(window, cx).language(editor_language(conn.engine())));
        let completion = cx.new(|cx| CompletionPopup::new(&editor, cx));
        let snippets = cx.new(|cx| EditorSnippets::new(&editor, cx));
        let expand_snippet = cx.subscribe_in(
            &completion,
            window,
            |this, _, e: &ExpandSnippet, window, cx| {
                this.snippets.update(cx, |s, cx| {
                    s.expand(e.range.clone(), e.snippet.body(), window, cx);
                });
            },
        );
        if let Some(sidebar) = sidebar.clone() {
            let store = snippet_store.clone();
            Self::complete_from(&editor, &completion, sidebar, &conn, store, cx);
        }
        editor.update(cx, |e, cx| e.focus(window, cx));
        let returns = ReturnMarks::attach(&editor, Code::On(Some(conn.engine())), cx);
        let results = cx.new(|cx| {
            let mut pane = ResultsPane::new(model.clone(), window, cx);
            pane.attach_editor(&editor, cx);
            if let Some(sidebar) = sidebar.clone() {
                pane.set_catalog(sidebar, conn.name().to_owned());
            }
            pane
        });
        let observe = cx.observe_in(&model, window, |this, _, window, cx| {
            this.sync_confirm(window, cx);
            this.sync_apply(window, cx);
            this.sync_discard(window, cx);
            this.sync_params(window, cx);
            this.sync_pane(window, cx);
        });
        // Any user edit leaves the browse SQL behind, so the tab stops browsing for good,
        // once staged edits are discarded.
        let editor_changes = cx.subscribe(&editor, |this, editor, e: &InputEvent, cx| {
            if matches!(e, InputEvent::Change) {
                this.restore_replace_caret(&editor, cx);
                this.returns.refresh(cx);
                this.model.update(cx, |m, cx| m.request_clear_browse(cx));
                this.schedule_draft(cx);
            }
        });
        // The editor shows exactly what a browse run executes; `set_sql` emits no Change, so
        // writing it keeps the state. A table that cannot be described runs its plain SQL and
        // says why on a toast, unless its engine's lasting chip already does.
        let browse = cx.subscribe_in(
            &model,
            window,
            |this, _, e: &BrowseEvent, window, cx| match e {
                BrowseEvent::Run(sql) => {
                    this.set_sql(sql, window, cx);
                    this.mark_saved(cx);
                    this.run_all(cx);
                }
                BrowseEvent::Unavailable(reason) => {
                    if this.model.read(cx).not_editable().is_none() {
                        let text = unavailable_text(reason);
                        let kind = ui::NoticeKind::Warning;
                        ui::notice(window, cx, ui::Notice { text, kind });
                    }
                    this.run_all(cx);
                }
                BrowseEvent::Committed { changes, relation } => {
                    let text = staged::committed_text(*changes, relation);
                    let kind = ui::NoticeKind::Success;
                    ui::notice(window, cx, ui::Notice { text, kind });
                }
                BrowseEvent::Skipped { rows } => {
                    let text = skip_notice(*rows);
                    let kind = ui::NoticeKind::Info;
                    ui::notice(window, cx, ui::Notice { text, kind });
                }
                // The hop had already named the tab after the other table and shown its select.
                BrowseEvent::Stayed => {
                    let at = this.model.read(cx).browse().map(|b| {
                        let rel = b.target().relation().clone();
                        (rel, b.sql().to_owned())
                    });
                    if let Some((rel, sql)) = at {
                        this.set_origin(rel);
                        this.set_sql(&sql, window, cx);
                        this.mark_saved(cx);
                    }
                }
                BrowseEvent::Cleared | BrowseEvent::Refused(_) => {}
            },
        );
        // Nobody was asked about these, as before a commit's own run.
        let drafts_lost = cx.subscribe_in(&model, window, |this, _, e: &DraftsLost, window, cx| {
            let id = cx.entity_id();
            if let Some(panel) = this.value_panel.as_ref().and_then(WeakEntity::upgrade) {
                panel.update(cx, |p, _| p.lose_parked(id));
            }
            for column in &e.0 {
                say_dropped(column, ROWS_CHANGED, window, cx);
            }
        });
        let open_table = cx.subscribe(&results, |_, _, e: &OpenTable, cx| {
            cx.emit(QueryTabEvent::OpenTable(e.0.clone()));
        });
        // A load the open answer asked for re-asks at the same caret, so the first keystroke's
        // answer fills in without waiting for the next one.
        let catalog = sidebar
            .as_ref()
            .and_then(WeakEntity::upgrade)
            .map(|sidebar| {
                cx.observe_in(&sidebar, window, |this, _, window, cx| {
                    if this.completion.read(cx).awaits_catalog(window, cx) {
                        this.editor
                            .update(cx, |e, cx| e.show_completions(window, cx));
                    }
                })
            });
        let results_events = [
            cx.subscribe(&results, |_, _, _: &RetryConnect, cx| {
                cx.emit(QueryTabEvent::Retry)
            }),
            cx.subscribe(&results, |_, _, _: &EditConnection, cx| {
                cx.emit(QueryTabEvent::EditConnection)
            }),
            cx.subscribe(&results, |_, _, e: &RetargetEnv, cx| {
                cx.emit(QueryTabEvent::Retarget(e.0.clone()))
            }),
            cx.subscribe(&results, |_, _, e: &CloseResults, cx| {
                cx.emit(QueryTabEvent::CloseResults(e.0.clone()))
            }),
            cx.subscribe(&results, |_, _, e: &AddToQuery, cx| {
                cx.emit(QueryTabEvent::AddToQuery(Box::new(e.0.clone())))
            }),
            // The model does not notify when another result is picked; Count follows the pick.
            cx.subscribe(&results, |_, _, _: &ShownChanged, cx| cx.notify()),
        ];
        let workspace = Arc::clone(&model.read(cx).spec().workspace);
        QueryTab {
            workspace,
            completion,
            snippets,
            snippet_store,
            model,
            session_conn: conn.clone(),
            conn,
            state: ConnState::Current,
            sidebar,
            editor,
            returns,
            results,
            asking: None,
            asking_dialog: DialogSlot::default(),
            question_code: Vec::new(),
            prompting: None,
            prompting_dialog: DialogSlot::default(),
            discarding: None,
            discarding_dialog: DialogSlot::default(),
            value_panel: None,
            asking_params: None,
            params_dialog: DialogSlot::default(),
            param_warning: None,
            baseline: String::new(),
            file: None,
            disk: None,
            disk_banner: None,
            dismissed: None,
            draft,
            draft_task: None,
            draft_ops: Arc::default(),
            split: cx.new(|_| ResizableState::default()),
            start_height: None,
            shown_height: None,
            pane_hidden: false,
            number: None,
            origin: None,
            label: None,
            key_title: None,
            object_editor: None,
            object_hex_scroll: UniformListScrollHandle::new(),
            toolbar_level: 0,
            toolbar_needed: [None; TOOLBAR_LEVELS],
            toolbar_contents: 0,
            preview_of: None,
            replace_undo: None,
            nav: NavHistory::default(),
            _observe: observe,
            _editor_changes: editor_changes,
            _browse: browse,
            _open_table: open_table,
            _drafts_lost: drafts_lost,
            _catalog: catalog,
            _results_events: results_events,
            _expand_snippet: expand_snippet,
        }
    }

    // Points the editor's completion at `conn`'s catalog in the explorer and at `snippets`, and
    // its highlighter at `conn`'s language, so a tab moved to another engine stops or starts
    // reading SQL.
    fn complete_from(
        editor: &Entity<EditorState>,
        popup: &Entity<CompletionPopup>,
        sidebar: WeakEntity<Sidebar>,
        conn: &ConnectionConfig,
        snippets: Entity<SnippetStore>,
        cx: &mut gpui_kit::App,
    ) {
        let (name, engine) = (conn.name().to_owned(), conn.engine());
        let default = dbento_core::default_schema(engine, conn);
        let provider =
            SqlCompletionProvider::new(sidebar, popup.downgrade(), name, engine, default, snippets);
        let lang = editor_language(engine);
        editor.update(cx, |e, cx| {
            e.lsp_mut().completion_provider = Some(std::rc::Rc::new(provider));
            if e.language_name() != lang {
                e.set_highlighter(lang, cx);
            }
        });
    }

    /// Re-reads the model's connection: `conn`, `session_conn`, the confirm flags, state Current,
    /// the completion provider, then schedules the draft (its connection changed).
    pub fn follow_connection(&mut self, cx: &mut Context<Self>) {
        let spec = self.model.read(cx).spec();
        let Some(c) = spec
            .workspace
            .connection(&spec.connection)
            .map(Cow::into_owned)
        else {
            return;
        };
        if let Some(sidebar) = self.sidebar.clone() {
            let (editor, store) = (&self.editor, self.snippet_store.clone());
            Self::complete_from(editor, &self.completion, sidebar.clone(), &c, store, cx);
            let name = c.name().to_owned();
            self.results.update(cx, |p, _| p.set_catalog(sidebar, name));
        }
        // The old connection's confirm and production flags must not ask on the new one.
        let (on, prod) = (c.confirms_writes(), c.is_production());
        self.model.update(cx, |m, _| m.set_display(on, prod));
        self.conn = c.clone();
        self.returns.set_engine(c.engine(), cx);
        self.session_conn = c;
        self.state = ConnState::Current;
        self.schedule_draft(cx);
        cx.notify();
    }

    /// Replaces the editor's text.
    pub fn set_sql(&mut self, sql: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.editor
            .update(cx, |e, cx| e.set_value(sql.to_owned(), window, cx));
        // set_value emits no Change event, so what follows one is done here.
        self.returns.refresh(cx);
        self.snippets.update(cx, |s, _| s.end());
        self.schedule_draft(cx);
    }

    /// Puts the caret at the end of the text, which brings its last line into view.
    pub fn caret_to_end(&mut self, cx: &mut Context<Self>) {
        self.editor.update(cx, |e, cx| {
            let end = e.value().len();
            e.set_selected_range(end..end, cx);
        });
    }

    /// Whether Run and Run all are live: the tab is open and its session is not fenced.
    pub fn runnable(&self, cx: &gpui_kit::App) -> bool {
        let m = self.model.read(cx);
        !m.closed() && m.fence().is_none()
    }

    /// The ranges the last run question coloured as code in the SQL it showed.
    pub fn question_code(&self) -> &[Range<usize>] {
        &self.question_code
    }

    /// The editor's ranges coloured as code behind a comment that ended at a lone carriage return,
    /// in pieces of one style each.
    pub fn recoloured(&self, cx: &gpui_kit::App) -> Vec<Range<usize>> {
        self.returns.ranges(cx)
    }

    /// The editor's text.
    pub fn sql(&self, cx: &gpui_kit::App) -> String {
        self.editor.read(cx).value().to_string()
    }

    /// Whether the editor holds SQL that closing the tab would lose: its trimmed text is
    /// non-empty and differs from the baseline.
    pub fn edited(&self, cx: &gpui_kit::App) -> bool {
        let sql = self.sql(cx);
        let sql = sql.trim();
        !sql.is_empty() && sql != self.baseline.trim()
    }

    // The text of the table this tab ends up showing: its browse SQL, also while it is on
    // its way in another's place.
    fn browse_text(&self, cx: &gpui_kit::App) -> Option<String> {
        let m = self.model.read(cx);
        if m.leaves_browse() {
            return m.heads_for()?.sql;
        }
        m.browse().map(|b| b.sql().to_owned())
    }

    /// Takes the current text as the baseline, so the tab reads as unedited.
    pub fn mark_saved(&mut self, cx: &mut Context<Self>) {
        self.baseline = self.sql(cx);
        self.schedule_draft(cx);
    }

    /// The saved query this tab edits, relative to the workspace.
    pub fn file(&self) -> Option<&Path> {
        match &self.file {
            Some(FileBinding::Saved(rel)) => Some(rel),
            Some(FileBinding::Outside(_)) | None => None,
        }
    }

    /// The script outside the workspace this tab edits, canonical.
    pub fn outside_file(&self) -> Option<&Path> {
        match &self.file {
            Some(FileBinding::Outside(path)) => Some(path),
            Some(FileBinding::Saved(_)) | None => None,
        }
    }

    /// Ties the tab to the saved query `rel`, whose file now holds `disk`, and takes the
    /// current text as saved; any disk banner and its dismissal are cleared.
    pub fn set_file(&mut self, rel: PathBuf, disk: String, cx: &mut Context<Self>) {
        self.bind(FileBinding::Saved(rel), Some(disk), cx);
    }

    /// Binds the tab to the outside script `path`, whose disk text is `disk` (None: missing),
    /// takes the current text as saved and clears any banner.
    pub fn set_outside_file(
        &mut self,
        path: PathBuf,
        disk: Option<String>,
        cx: &mut Context<Self>,
    ) {
        self.bind(FileBinding::Outside(path), disk, cx);
    }

    // Either binding replaces the other and starts from the file's text with no banner.
    fn bind(&mut self, binding: FileBinding, disk: Option<String>, cx: &mut Context<Self>) {
        self.file = Some(binding);
        self.disk = disk;
        self.clear_disk_banner();
        self.mark_saved(cx);
        cx.notify();
    }

    // A fresh file binding leaves no outside change to report and no kept one to hide.
    fn clear_disk_banner(&mut self) {
        self.disk_banner = None;
        self.dismissed = None;
    }

    /// The file's text when this tab last read or wrote it.
    pub fn disk(&self) -> Option<&str> {
        self.disk.as_deref()
    }

    /// Whether the editor's text differs from the baseline at all, whitespace included.
    pub fn has_local_edits(&self, cx: &App) -> bool {
        self.sql(cx) != self.baseline
    }

    /// The banner an outside change to the file shows, if any.
    pub fn disk_banner(&self) -> Option<&DiskBanner> {
        self.disk_banner.as_ref()
    }

    /// Shows `banner`, unless it is the one the user last kept; None hides the banner and
    /// forgets that dismissal, as does any other banner.
    pub fn set_disk_banner(&mut self, banner: Option<DiskBanner>, cx: &mut Context<Self>) {
        if banner.is_some() && banner == self.dismissed {
            self.disk_banner = None;
        } else {
            self.dismissed = None;
            self.disk_banner = banner;
        }
        cx.notify();
    }

    /// Keeps the tab's text over the banner's news: a changed file's text becomes the known
    /// one, a deleted file is forgotten, and a read failure is hidden until another read.
    pub fn keep_mine(&mut self, cx: &mut Context<Self>) {
        match self.disk_banner.take() {
            Some(DiskBanner::Changed { disk }) => self.disk = Some(disk),
            Some(DiskBanner::Deleted) => self.disk = None,
            failed @ Some(DiskBanner::Unreadable { .. }) => self.dismissed = failed,
            None => {}
        }
        cx.notify();
    }

    /// Moves the tab's file from under folder `from` to under `to`; false, and nothing
    /// changes, when the file is not under `from`.
    pub fn rebase_file(&mut self, from: &Path, to: &Path, cx: &mut Context<Self>) -> bool {
        let Some(rest) = self.file().and_then(|f| f.strip_prefix(from).ok()) else {
            return false;
        };
        self.file = Some(FileBinding::Saved(to.join(rest)));
        self.schedule_draft(cx);
        cx.notify();
        true
    }

    /// Unties the tab from its saved query or outside script, which another tab now owns: it
    /// keeps its text as an edited tab with an empty baseline, and its draft follows.
    pub fn unbind_file(&mut self, cx: &mut Context<Self>) {
        self.file = None;
        self.disk = None;
        self.clear_disk_banner();
        self.baseline.clear();
        self.schedule_draft(cx);
        cx.notify();
    }

    /// The id of this tab's draft, when it keeps one.
    pub fn draft_id(&self) -> Option<&str> {
        self.draft.as_ref().map(DraftSlot::id)
    }

    /// Whether the draft has something to keep, so bringing it in line with the tab writes it.
    pub(crate) fn keeps_text(&self, cx: &gpui_kit::App) -> bool {
        self.edited(cx) || self.label.is_some()
    }

    /// Writes the draft now when edited or labelled, else removes it; Err only when such a
    /// tab's draft could not be written. Cancels any pending debounce.
    pub fn flush_draft(&mut self, cx: &mut Context<Self>) -> std::io::Result<()> {
        let writes = self.keeps_text(cx);
        let Some(op) = self.take_draft_op(cx) else {
            return Ok(());
        };
        match op() {
            Err(e) if !writes => {
                report(&format!("cannot remove a draft: {e}"));
                Ok(())
            }
            result => result,
        }
    }

    /// The write or removal that brings the draft in line with the tab, for the caller to run;
    /// None when the tab keeps no draft. Cancels any pending debounce.
    pub(crate) fn take_draft_op(&mut self, cx: &mut Context<Self>) -> Option<DraftOp> {
        self.draft_task = None;
        self.draft_op(false, cx)
    }

    /// The draft and its text now, for a tab the user closes, whose draft the caller removes.
    /// Cancels any pending debounce.
    pub(crate) fn leave_draft(&mut self, cx: &mut Context<Self>) -> Option<(DraftSlot, Draft)> {
        self.draft_task = None;
        let slot = self.draft.clone()?;
        let text = self.draft_text(&slot, cx);
        Some((slot, text))
    }

    /// Takes over the new draft a write went to when it had to leave this tab's own alone; the
    /// one given up, None when nothing changed.
    pub(crate) fn follow_draft(&mut self) -> Option<Moved> {
        self.draft.as_mut()?.follow()
    }

    // After the text rests for DRAFT_DEBOUNCE, writes or removes the draft off the main
    // thread. The slot orders the operations, so a late one never undoes a newer one.
    fn schedule_draft(&mut self, cx: &mut Context<Self>) {
        if self.draft.is_none() {
            return;
        }
        self.draft_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(DRAFT_DEBOUNCE).await;
            let _ = this.update(cx, |this, cx| this.write_draft(cx));
        }));
    }

    // Starts the operation in this turn, so a crash in it still waits for the write. The job is on
    // its own, since the next keystroke ends the debounce but not the write.
    fn write_draft(&self, cx: &mut Context<Self>) {
        let Some(op) = self.draft_op(true, cx) else {
            return;
        };
        if !self.draft_ops.push_for_job(op) {
            return;
        }
        let (ops, in_flight) = (Arc::clone(&self.draft_ops), InFlight::start());
        let write = cx.background_spawn(async move {
            let _in_flight = in_flight;
            if let Err(e) = ops.run_job() {
                report(&format!("cannot save a draft: {e}"));
            }
        });
        cx.spawn(async move |this, cx| {
            write.await;
            let _ = this.update(cx, |this, cx| {
                if this.draft.as_ref().is_some_and(DraftSlot::has_moved) {
                    cx.emit(QueryTabEvent::DraftMoved);
                }
            });
        })
        .detach();
    }

    // The operation that brings the draft in line with the tab: a write when edited or
    // labelled, else a removal. It takes its place in the slot's order now. With `ask` it first
    // claims an unclaimed draft, so it must run off the main thread.
    fn draft_op(&self, ask: bool, cx: &gpui_kit::App) -> Option<DraftOp> {
        let slot = self.draft.as_ref()?;
        let text = self.draft_text(slot, cx);
        if self.keeps_text(cx) {
            return Some(Box::new(slot.write_later(text, ask)));
        }
        let remove = slot.remove_later(text, ask);
        Some(Box::new(move || remove().map(drop)))
    }

    // What the tab's draft would hold now.
    fn draft_text(&self, slot: &DraftSlot, cx: &gpui_kit::App) -> Draft {
        let spec = self.model.read(cx).spec();
        Draft::new(
            slot.id(),
            spec.workspace.dir(),
            &spec.connection,
            self.file(),
            &self.sql(cx),
        )
        .with_label(self.label.as_deref())
        .with_outside_file(self.outside_file())
    }

    /// The tab strip's name for this tab: the file name when file-backed, else its label,
    /// else "schema.name" for a table tab, else "Query N".
    pub fn title(&self) -> String {
        let path = self.file().or_else(|| self.outside_file());
        if let Some(f) = path.and_then(Path::file_name) {
            return f.to_string_lossy().into_owned();
        }
        if let Some(label) = &self.label {
            return label.clone();
        }
        if let Some(key) = &self.key_title {
            return key.clone();
        }
        match (&self.origin, self.number) {
            (Some(rel), _) => format!("{}.{}", rel.schema(), rel.name()),
            (None, Some(n)) => format!("Query {n}"),
            // Only between `push_tab` and its caller numbering the tab; no frame paints it.
            (None, None) => "Query".to_owned(),
        }
    }

    /// Turns this tab into S3 object `key`'s view in `bucket`: the editor gives way to the
    /// object's header and preview, and the tab keeps no draft. A tab whose model refuses
    /// the object (running, fenced or closed) stays as it was.
    pub fn open_object(&mut self, bucket: String, key: String, cx: &mut Context<Self>) {
        let title = ObjectView::new(bucket.clone(), key.clone()).title();
        if !self
            .model
            .update(cx, |m, cx| m.open_object(bucket, key, cx))
        {
            return;
        }
        self.key_title = Some(title);
        self.object_editor = None;
        self.draft = None;
        self.draft_task = None;
        cx.notify();
    }

    /// Turns this tab into Redis key `key`'s value view in DB `db`: the editor gives way to
    /// the key's header and paged grid, and the tab keeps no draft, having no text to keep.
    pub fn open_key(&mut self, db: u32, key: Vec<u8>, cx: &mut Context<Self>) {
        self.key_title = Some(KeyView::new(db, key.clone()).title());
        self.draft = None;
        self.draft_task = None;
        self.model.update(cx, |m, cx| m.open_key(db, key, cx));
        cx.notify();
    }

    /// The user's name for the tab, if any.
    pub fn label(&self) -> Option<&str> {
        self.label.as_deref()
    }

    /// Sets the user's name for the tab, notifies and schedules a draft write.
    pub fn set_label(&mut self, label: Option<String>, cx: &mut Context<Self>) {
        self.label = label;
        self.schedule_draft(cx);
        cx.notify();
    }

    /// Names this tab "Query `n`" while it has no file and no origin.
    pub fn set_number(&mut self, n: usize) {
        self.number = Some(n);
    }

    /// The number this tab was given, if any.
    pub fn number(&self) -> Option<usize> {
        self.number
    }

    /// Marks this tab as opened on relation `rel`, which names it.
    pub fn set_origin(&mut self, rel: RelationRef) {
        self.origin = Some(rel);
    }

    /// The relation this tab was opened on, if any.
    pub fn origin(&self) -> Option<&RelationRef> {
        self.origin.as_ref()
    }

    /// The tab this preview was opened from; None for an ordinary (pinned) tab.
    pub fn preview_of(&self) -> Option<EntityId> {
        self.preview_of
    }

    /// Whether this tab is a preview that the next follow from its origin replaces.
    pub fn is_preview(&self) -> bool {
        self.preview_of.is_some()
    }

    /// Makes this tab the preview of tab `origin`.
    pub(crate) fn set_preview_of(&mut self, origin: EntityId) {
        self.preview_of = Some(origin);
    }

    /// The reference hops this tab walked.
    pub fn nav(&self) -> &NavHistory {
        &self.nav
    }

    /// The reference hops, for a follow to push onto or Back and Forward to step.
    pub fn nav_mut(&mut self) -> &mut NavHistory {
        &mut self.nav
    }

    /// Keeps this tab: no later follow replaces it.
    pub fn pin(&mut self, cx: &mut Context<Self>) {
        if self.preview_of.take().is_some() {
            cx.notify();
        }
    }

    /// Takes `ws`'s config for display and recomputes the state against the runner's workspace
    /// (`model.spec().workspace`), whose config becomes `session_conn`.
    pub fn set_workspace(&mut self, ws: &Arc<Workspace>, cx: &mut Context<Self>) {
        self.workspace = Arc::clone(ws);
        let spec = self.model.read(cx).spec();
        if let Some(session) = spec.workspace.connection(&spec.connection) {
            self.session_conn = session.into_owned();
            self.returns.set_engine(self.session_conn.engine(), cx);
        }
        // A gone connection keeps its last display config, so the title and colour stay.
        self.state = match ws.connection(self.session_conn.name()) {
            None => ConnState::Gone,
            Some(c) => {
                let state = if c.same_session(&self.session_conn) {
                    ConnState::Current
                } else {
                    ConnState::Changed {
                        still_read_write: c.read_only() && !self.session_conn.read_only(),
                    }
                };
                self.conn = c.into_owned();
                state
            }
        };
        // A recolour keeps the session, so the displayed config's flags replace the session's.
        // While the session differs, either config asking still asks.
        let (c, s) = (&self.conn, &self.session_conn);
        let flags = match self.state {
            ConnState::Gone => None,
            ConnState::Current => Some((c.confirms_writes(), c.is_production())),
            ConnState::Changed { .. } => Some((
                c.confirms_writes() || s.confirms_writes(),
                c.is_production() || s.is_production(),
            )),
        };
        if let Some((on, prod)) = flags {
            self.model.update(cx, |m, _| m.set_display(on, prod));
        }
        let fence = self.state.fence();
        self.model.update(cx, |m, cx| m.set_fence(fence, cx));
        cx.notify();
    }

    /// Display: production band, toolbar tint, tab colour, title.
    pub fn conn(&self) -> &ConnectionConfig {
        &self.conn
    }

    /// The session's: read-only badge, engine for `run_range` and completion, confirm titles.
    pub fn session_conn(&self) -> &ConnectionConfig {
        &self.session_conn
    }

    /// How the workspace's config compares with the session's.
    pub fn conn_state(&self) -> ConnState {
        self.state
    }

    /// The SQL editor's state.
    pub fn editor(&self) -> &Entity<EditorState> {
        &self.editor
    }

    /// The editor's completion popup.
    pub fn completion(&self) -> &Entity<CompletionPopup> {
        &self.completion
    }

    /// The editor's snippet session.
    pub fn snippets(&self) -> &Entity<EditorSnippets> {
        &self.snippets
    }

    /// The state of the editor-over-results split.
    pub fn split_state(&self) -> &Entity<ResizableState> {
        &self.split
    }

    /// Opens the editor at height `h` above the results, for a tab not yet shown.
    pub fn set_editor_height(&mut self, h: Pixels) {
        self.start_height = Some(h);
    }

    /// The editor's height beside the results as last laid out, also while they are hidden, else
    /// the height it starts at; None when neither is known.
    pub fn editor_height(&self, cx: &gpui_kit::App) -> Option<f32> {
        let laid_out = self.split.read(cx).sizes().first().copied();
        self.shown_height
            .or(laid_out.or(self.start_height).map(f32::from))
    }

    /// The model behind this tab.
    pub fn model(&self) -> &Entity<TabModel> {
        &self.model
    }

    /// The results pane under the editor.
    pub fn results_pane(&self) -> &Entity<ResultsPane> {
        &self.results
    }

    /// Runs the whole editor text.
    pub fn run_all(&mut self, cx: &mut Context<Self>) {
        self.dismiss_completion(cx);
        let sql = self.editor.read(cx).value().to_string();
        self.run_asking(sql, 0, cx);
    }

    /// Runs the selection, else the statement at the caret; an editor without a statement
    /// runs nothing.
    pub fn run_statement(&mut self, cx: &mut Context<Self>) {
        self.dismiss_completion(cx);
        let e = self.editor.read(cx);
        let text = e.value();
        let Some(range) = run_range(self.session_conn.engine(), &text, e.selected_range()) else {
            return;
        };
        let (sql, start) = (text[range.clone()].to_owned(), range.start);
        self.run_asking(sql, start, cx);
    }

    // Runs text without placeholders at once; text with them waits on the prompt for values,
    // and text whose placeholders cannot be numbered runs nothing and warns.
    fn run_asking(&mut self, sql: String, start: usize, cx: &mut Context<Self>) {
        match placeholders(self.session_conn.engine(), &sql) {
            Ok(found) if found.is_empty() => {
                self.model
                    .update(cx, |m, cx| m.request_run_at(sql, start, cx));
            }
            Ok(placeholders) => {
                let ask = ParamAsk {
                    sql,
                    start,
                    placeholders,
                };
                self.model.update(cx, |m, cx| m.ask_params(ask, cx));
            }
            // A restored table tab loads its target whatever its text holds.
            Err(_) if self.model.update(cx, |m, cx| m.preempt_run(cx)) => {}
            Err(e) => {
                self.param_warning = Some(e.to_string());
                // The warning needs the window, which the model's observer brings.
                self.model.update(cx, |m, cx| {
                    m.give_up_run(cx);
                    cx.notify();
                });
            }
        }
    }

    /// Explains the selection, else the statement at the caret, in `mode`. A statement that
    /// cannot be explained shows a warning and sends nothing; no statement does nothing.
    pub fn explain(&mut self, mode: ExplainMode, window: &mut Window, cx: &mut Context<Self>) {
        self.dismiss_completion(cx);
        let engine = self.session_conn.engine();
        let e = self.editor.read(cx);
        let text = e.value();
        let Some(range) = run_range(engine, &text, e.selected_range()) else {
            return;
        };
        match explain_request(engine, &text[range.clone()], mode) {
            Ok(request) => {
                self.model
                    .update(cx, |m, cx| m.request_explain(request, range.start, cx));
            }
            Err(err) => {
                let title = crate::sidebar::engine_title(&self.session_conn);
                let text = explain_warning(&err, engine, title);
                let kind = ui::NoticeKind::Warning;
                ui::notice(window, cx, ui::Notice { text, kind });
            }
        }
    }

    /// The one save path for Ctrl+S and the toolbar icon: stages open cell and field editors,
    /// then saves the staged edits. Returns false when nothing is staged, leaving the caller
    /// to save the query instead.
    fn save_edits(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        self.results
            .update(cx, |p, cx| p.stage_open_editors(window, cx));
        if self.model.read(cx).edits().is_empty() {
            return false;
        }
        self.model.update(cx, |m, cx| m.save(cx));
        true
    }

    /// Formats the selection, else the statement at the caret, as one undo step. Never runs
    /// on its own: only the keys, the toolbar button and the editor menu call it.
    pub fn format_sql(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.dismiss_completion(cx);
        if !formats(self.session_conn.engine()) {
            return;
        }
        let e = self.editor.read(cx);
        let edit = format_edit(self.session_conn.engine(), &e.value(), e.selected_range());
        let Some((range, new)) = edit else {
            return;
        };
        let (pre_text, pre_selection) = (e.value().to_string(), e.selected_range());
        // Selecting then `replace` keeps history; `set_value` would wipe it.
        self.editor.update(cx, |e, cx| {
            e.set_selected_range(range.clone(), cx);
            e.replace(new, window, cx);
        });
        self.replace_undo = Some(ReplaceUndo {
            pre_text,
            pre_selection,
            range,
        });
    }

    /// Comments out the selected lines, or the caret's, with the tab language's line-comment
    /// marker, else uncomments them; one undo step. A language without one does nothing.
    pub fn toggle_comment(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.dismiss_completion(cx);
        let engine = self.session_conn.engine();
        let e = self.editor.read(cx);
        let (pre_text, pre_selection) = (e.value().to_string(), e.selected_range());
        let Some(edit) = toggle_line_comments(&pre_text, pre_selection.clone(), engine) else {
            return;
        };
        self.editor.update(cx, |e, cx| {
            e.set_selected_range(edit.range.clone(), cx);
            e.replace(edit.text, window, cx);
            e.set_selected_range(edit.selection, cx);
        });
        self.replace_undo = Some(ReplaceUndo {
            pre_text,
            pre_selection,
            range: edit.range,
        });
    }

    // Undoing a format or comment toggle reselects the range `replace` was given, so put the
    // selection from before it back. The kit's `replace_ranges` takes its range without selecting
    // it first, so an edit made through that would not need this.
    fn restore_replace_caret(&mut self, editor: &Entity<EditorState>, cx: &mut Context<Self>) {
        let Some(undo) = &self.replace_undo else {
            return;
        };
        // Only an undo of the replace yields its old text with exactly that range selected.
        let e = editor.read(cx);
        if *e.value() == *undo.pre_text && e.selected_range() == undo.range {
            let len = undo.pre_text.len();
            let at = undo.pre_selection.start.min(len)..undo.pre_selection.end.min(len);
            editor.update(cx, |e, cx| e.set_selected_range(at, cx));
        }
    }

    // Runs one editor menu item; Save and the clipboard focus the editor first so the
    // dispatched action reaches it, as the toolbar's Save does.
    fn editor_menu_action(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        use gpui_kit::base::input::{Copy, Cut, Paste, SelectAll};
        let action: Box<dyn gpui_kit::Action> = match id {
            "editor-menu-run" => return self.run_statement(cx),
            "editor-menu-format" => return self.format_sql(window, cx),
            "editor-menu-explain" => return self.explain(ExplainMode::Plan, window, cx),
            "editor-menu-explain-analyze" => {
                return self.explain(ExplainMode::Analyze, window, cx);
            }
            "editor-menu-toggle-comment" => return self.toggle_comment(window, cx),
            "editor-menu-save" => Box::new(SaveQuery),
            "editor-menu-cut" => Box::new(Cut),
            "editor-menu-copy" => Box::new(Copy),
            "editor-menu-paste" => Box::new(Paste),
            "editor-menu-select-all" => Box::new(SelectAll),
            _ => return,
        };
        self.editor.update(cx, |e, cx| e.focus(window, cx));
        window.dispatch_action(action, cx);
    }

    // The run keys bypass the kit's Enter, which would otherwise close an open menu.
    fn dismiss_completion(&mut self, cx: &mut Context<Self>) {
        self.completion.update(cx, |p, cx| p.close(cx));
    }

    // Runs `f` on the completion popup when it is open over the editor, and keeps the key
    // from the editor; a closed popup lets the key through.
    fn popup_key(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
        f: impl FnOnce(&mut CompletionPopup, &mut Window, &mut Context<CompletionPopup>),
    ) {
        if self.completion.read(cx).is_live(window, cx) {
            cx.stop_propagation();
            self.completion.update(cx, |p, cx| f(p, window, cx));
        }
    }

    // Tab accepts the highlighted row, else goes to the next stop. A row that would change
    // nothing must not hold the user in a stop they have finished typing.
    fn tab_key(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let popup = self.completion.read(cx);
        let accepts = popup.is_live(window, cx) && !popup.repeats_typed(cx);
        if accepts || !self.jump_key(window, cx, EditorSnippets::go_next) {
            self.popup_key(window, cx, |p, window, cx| p.accept(None, window, cx));
        }
    }

    // Moves between snippet stops with `go` and keeps the key from the editor; false when no
    // stop took it. The popup is closed by hand, since a jump can leave the caret in place.
    fn jump_key(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
        go: impl FnOnce(&mut EditorSnippets, &Window, &mut Context<EditorSnippets>) -> bool,
    ) -> bool {
        let moved = self.snippets.update(cx, |s, cx| go(s, window, cx));
        if moved {
            cx.stop_propagation();
            self.dismiss_completion(cx);
        }
        moved
    }

    // Escape closes the popup first and ends the snippet session on the next press. The search
    // panel's Escape and an input method's cancel are not the session's.
    fn escape_key(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.completion.read(cx).is_live(window, cx) {
            return self.popup_key(window, cx, |p, _, cx| p.close(cx));
        }
        let editor = self.editor.read(cx);
        let typing = editor.focus_handle(cx).is_focused(window) && !editor.is_composing();
        if typing && self.snippets.read(cx).current().is_some() {
            cx.stop_propagation();
            self.snippets.update(cx, |s, _| s.end());
        }
    }

    /// Stops the run; one waiting on its question skips that statement and ends the script.
    pub fn cancel(&mut self, cx: &mut Context<Self>) {
        self.model.update(cx, |m, cx| {
            m.cancel();
            // A filtered table whose load this stopped waits for the next run at once.
            m.flush_browse(cx);
            cx.notify();
        });
    }

    /// Counts the shown result's rows, or cancels the running count; does nothing while
    /// Count is off.
    pub fn count_rows(&mut self, cx: &mut Context<Self>) {
        let shown = self.results.read(cx).displayed(cx);
        match self.model.read(cx).count_tool(shown) {
            CountTool::Counting { .. } => self.model.update(cx, |m, _| m.cancel_count()),
            CountTool::Ready { ix, .. } => {
                self.model.update(cx, |m, cx| m.start_count(ix, cx));
            }
            CountTool::Off(_) => {}
        }
    }

    // Follows the last close, which gives the editor the page: its height is kept for the pane's
    // return, and it takes the keys, which nothing hidden can.
    fn sync_pane(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let hidden = self.model.read(cx).pane_closed();
        if hidden && !self.pane_hidden {
            self.shown_height = self.editor_height(cx);
            self.editor.update(cx, |e, cx| e.focus(window, cx));
        }
        self.pane_hidden = hidden;
    }

    /// Opens the dialog for a newly pending statement, and closes one whose question went
    /// away unanswered (cancelled, replaced by a new run, or the runner stopped).
    fn sync_confirm(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let pending = self.model.read(cx).confirm().map(|p| {
            (
                (p.run_id, p.stmt),
                p.kinds.clone(),
                p.analyze,
                p.sql.clone(),
                p.write.clone(),
                p.production,
                p.commits_open,
            )
        });
        let key = pending.as_ref().map(|(key, ..)| *key);
        if self.asking.is_some() && self.asking != key {
            self.asking = None;
            self.asking_dialog.close(window, cx);
        }
        let Some((key, kinds, analyze, sql, write, production, commits_open)) = pending else {
            return;
        };
        if self.asking == Some(key) {
            return;
        }
        self.asking = Some(key);
        let connection = self.session_conn.name();
        let engine = self.session_conn.engine();
        let kind = kinds.first().copied();
        let spec = match (analyze, commits_open) {
            (true, _) => analyze_ask(&kinds, production, connection, &sql),
            (false, Some(n)) => commit_ask(n, kind, production, engine, connection, &sql),
            (false, None) => {
                unguarded_ask(kind, write.as_ref(), production, engine, connection, &sql)
            }
        };
        let asked = ask_on(engine, spec, window, cx);
        self.question_code = asked.code;
        self.asking_dialog = asked.dialog;
        let reply = asked.answer;
        cx.spawn_in(window, async move |this, cx| {
            // A dialog that closes unanswered counts as Cancel, which stops the run.
            let reply = reply.recv().await;
            let _ = this.update(cx, |this, cx| {
                if this.asking == Some(key) {
                    this.asking = None;
                }
                // Answer only the question this dialog asked; a later one has its own.
                this.model.update(cx, |m, cx| {
                    if m.confirm().map(|p| (p.run_id, p.stmt)) == Some(key) {
                        match reply {
                            Ok(2) => m.answer_all(cx),
                            other => m.answer(other == Ok(1), cx),
                        }
                    }
                });
            });
        })
        .detach();
    }
}

impl QueryTab {
    /// What this tab's parameter values are remembered under: its file in its workspace, else the
    /// tab itself.
    pub(crate) fn param_key(&self, cx: &Context<Self>) -> MemoryKey {
        match &self.file {
            Some(FileBinding::Saved(path) | FileBinding::Outside(path)) => MemoryKey::File {
                workspace: self.model.read(cx).spec().workspace.dir().to_path_buf(),
                path: path.clone(),
            },
            None => MemoryKey::Tab(cx.entity_id().as_u64()),
        }
    }

    /// Shows a stashed placeholder warning, opens the prompt for a new parameter question
    /// and closes one whose question went away. A prompt closed unanswered cancels the run.
    fn sync_params(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(text) = self.param_warning.take() {
            let kind = ui::NoticeKind::Warning;
            ui::notice(window, cx, ui::Notice { text, kind });
        }
        let pending = self.model.read(cx).params_ask().cloned();
        if self.asking_params.is_some() && self.asking_params != pending {
            self.asking_params = None;
            self.params_dialog.close(window, cx);
        }
        let Some(ask) = pending else {
            return;
        };
        if self.asking_params.as_ref() == Some(&ask) {
            return;
        }
        self.asking_params = Some(ask.clone());
        let key = self.param_key(cx);
        let known = cx.default_global::<ParamMemory>().recall(&key);
        let rows = (ask.placeholders.iter())
            .map(|p| ParamRow {
                label: p.label.clone(),
                prefill: known.get(&p.name).cloned(),
            })
            .collect();
        let (reply, dialog) = ask_params(rows, window, cx);
        self.params_dialog = dialog;
        cx.spawn_in(window, async move |this, cx| {
            let reply = reply.recv().await.ok();
            let _ = this.update(cx, |this, cx| {
                if this.asking_params.as_ref() == Some(&ask) {
                    this.asking_params = None;
                }
                // Answer only the question this dialog asked; a later one has its own.
                if this.model.read(cx).params_ask() != Some(&ask) {
                    return;
                }
                let values = reply.map(|values| {
                    let mut out = ParamValues::default();
                    for (p, v) in ask.placeholders.iter().zip(values) {
                        out.set(p.name.clone(), v);
                    }
                    cx.default_global::<ParamMemory>().remember(key, &out);
                    out
                });
                this.model.update(cx, |m, cx| m.answer_params(values, cx));
            });
        })
        .detach();
    }

    /// Whether this tab's Commit or Roll back dialog is on screen.
    pub fn apply_dialog_open(&self) -> bool {
        self.prompting.is_some()
    }

    /// Asks Commit or Roll back once per new apply prompt. Focus opens on Roll back and Enter
    /// answers the focused button; Escape and a dialog closed unanswered also roll back, and
    /// only while that prompt still stands.
    fn sync_apply(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let current = self.model.read(cx).apply_prompt().map(|p| p.id);
        if self.prompting.is_some() && self.prompting != current {
            self.prompting = None;
            self.prompting_dialog.close(window, cx);
        }
        let Some(prompt) = self.model.read(cx).apply_prompt() else {
            return;
        };
        if self.prompting == Some(prompt.id) {
            return;
        }
        let id = prompt.id;
        let spec = Ask {
            title: prompt.title.clone().into(),
            detail: Some(prompt.detail.clone().into()),
            sql: Some(prompt.sql.clone().into()),
            language: "sql",
            choices: vec![
                Choice {
                    id: "apply-rollback",
                    label: "Roll back".into(),
                    danger: false,
                },
                Choice {
                    id: "apply-commit",
                    label: "Commit".into(),
                    danger: prompt.production,
                },
            ],
            default: 0,
            cancel: 0,
        };
        self.prompting = Some(id);
        let asked = ask_closable(spec, window, cx);
        self.prompting_dialog = asked.dialog;
        let reply = asked.answer;
        cx.spawn_in(window, async move |this, cx| {
            let commit = reply.recv().await == Ok(1);
            let _ = this.update(cx, |this, cx| {
                if this.prompting == Some(id) {
                    this.prompting = None;
                }
                this.model.update(cx, |m, cx| {
                    if m.apply_prompt().map(|p| p.id) == Some(id) {
                        if commit {
                            m.commit(cx);
                        } else {
                            m.rollback(cx);
                        }
                    }
                });
            });
        })
        .detach();
    }
}

impl QueryTab {
    /// Records the panel that follows this tab.
    pub(crate) fn followed_by(&mut self, panel: WeakEntity<ValuePanel>) {
        self.value_panel = Some(panel);
    }

    /// Drops this tab's value panel drafts without a notice: the user agreed to lose them.
    pub(crate) fn forget_panel_drafts(&mut self, cx: &mut Context<Self>) {
        self.model.update(cx, |m, _| m.note_drafts(Vec::new()));
        let id = cx.entity_id();
        if let Some(panel) = self.value_panel.as_ref().and_then(WeakEntity::upgrade) {
            panel.update(cx, |p, cx| p.forget_drafts(id, cx));
        }
    }

    /// Whether the tab's discard question is on screen.
    pub(crate) fn asks_discard(&self) -> bool {
        self.discarding.is_some()
    }

    /// Asks Keep or Discard once per discard question, and closes a dialog whose question
    /// went away unanswered. Keep after typing writes the browse SQL back; Keep after a
    /// filter puts the applied filter back into its input.
    fn sync_discard(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // What the open editors hold is staged first, so the question counts it as an edit, and
        // with nothing at stake the action goes on unasked.
        if let Some(id) = self.model.read(cx).unsettled_question() {
            let left = (self.results).update(cx, |p, cx| p.settle_editors(window, cx));
            let names: Vec<_> = left.iter().map(|f| f.name.as_str()).collect();
            if (self.model).update(cx, |m, cx| m.settle_question(id, &names, cx)) {
                self.answer_discard(id, true, window, cx);
            }
        }
        let pending = self
            .model
            .read(cx)
            .discard_question()
            .map(|q| (q.id, q.title.clone(), q.detail.clone()));
        let current = pending.as_ref().map(|(id, ..)| *id);
        if self.discarding.is_some() && self.discarding != current {
            self.discarding = None;
            self.discarding_dialog.close(window, cx);
            cx.emit(QueryTabEvent::DiscardSettled);
        }
        let Some((id, title, detail)) = pending else {
            return;
        };
        if self.discarding == Some(id) {
            return;
        }
        self.discarding = Some(id);
        let spec = Ask {
            title: title.into(),
            detail: Some(detail.into()),
            sql: None,
            language: "sql",
            choices: vec![
                Choice {
                    id: "discard-keep",
                    label: "Keep".into(),
                    danger: false,
                },
                Choice {
                    id: "discard-edits",
                    label: "Discard".into(),
                    danger: true,
                },
            ],
            default: 0,
            cancel: 0,
        };
        let asked = ask_closable(spec, window, cx);
        self.discarding_dialog = asked.dialog;
        let reply = asked.answer;
        cx.spawn_in(window, async move |this, cx| {
            let discard = reply.recv().await == Ok(1);
            let _ = this.update_in(cx, |this, window, cx| {
                if this.discarding == Some(id) {
                    this.discarding = None;
                }
                this.answer_discard(id, discard, window, cx);
                cx.emit(QueryTabEvent::DiscardSettled);
            });
        })
        .detach();
    }

    // Answers question `id` in the model and brings the editor, the WHERE bar and the open fields
    // in line with the answer. The fields go before the new rows can say that they dropped them.
    fn answer_discard(
        &mut self,
        id: u64,
        discard: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let question = self.model.read(cx).discard_question();
        let (fields, drafts) = (question.filter(|q| q.id == id))
            .map_or((false, false), |q| (q.fields > 0, q.drafts > 0));
        let answered = (self.model).update(cx, |m, cx| m.answer_discard(id, discard, cx));
        if discard && fields && answered.is_some() {
            (self.results).update(cx, |p, cx| p.discard_editors(window, cx));
        }
        if discard && drafts && answered.is_some() {
            self.forget_panel_drafts(cx);
        }
        match answered {
            Some(Discard::Edit) if !discard => {
                if let Some(sql) = self.browse_text(cx) {
                    self.set_sql(&sql, window, cx);
                    self.mark_saved(cx);
                }
            }
            Some(Discard::Filter(..)) => self.results.update(cx, |p, cx| {
                if discard {
                    p.expect_field();
                } else {
                    p.forget_field();
                    p.reset_filter(window, cx);
                }
            }),
            _ => {}
        }
    }
}

impl EventEmitter<QueryTabEvent> for QueryTab {}

impl QueryTab {
    // The note that the session no longer matches dbento.toml, with Reconnect when the
    // connection still exists; None while the session is current.
    fn chip(&self, cx: &mut Context<Self>) -> Option<impl IntoElement + use<>> {
        let text = fence_text(self.state.fence()?);
        let warning = cx.theme().warning;
        let reconnect = matches!(self.state, ConnState::Changed { .. }).then(|| {
            Button::new("conn-reconnect")
                .outline()
                .compact()
                .label("Reconnect")
                .on_click(cx.listener(|_, _, _, cx| cx.emit(QueryTabEvent::Reconnect)))
        });
        Some(
            div()
                .flex()
                .flex_shrink(1.)
                .min_w_0()
                .items_center()
                .gap_2()
                .child(
                    ui::chip_base(cx)
                        .id("conn-chip")
                        .role(Role::Status)
                        .aria_label(text)
                        .test_support()
                        .flex_shrink(1.)
                        .min_w(CHIP_MIN)
                        .overflow_hidden()
                        .border_color(warning)
                        .text_color(warning)
                        .child(div().min_w_0().truncate().child(text))
                        .tooltip(move |window, cx| theme::tooltip(text, window, cx)),
                )
                .children(reconnect),
        )
    }
}

// What the toolbar's transaction controls show, read from the model once per frame.
struct TxnBar {
    mode: TransactionMode,
    report: TxnReport,
    blocked: Option<SharedString>,
    tip: Option<SharedString>,
    warning: Option<std::time::Duration>,
    can_commit: bool,
    can_roll_back: bool,
}

impl TxnBar {
    fn of(m: &TabModel, engine: Engine) -> Self {
        let txn = m.txn();
        let blocked = m.mode_blocked();
        Self {
            mode: txn.mode(),
            report: txn.report(),
            tip: mode_tip(engine, blocked.clone()).map(SharedString::from),
            blocked: blocked.map(SharedString::from),
            warning: txn.warning(),
            can_commit: m.can_commit(),
            can_roll_back: m.can_roll_back(),
        }
    }

    // The controls' layout, without the ticking elapsed time and countdown, so the toolbar
    // re-measures its overflow when a control comes or goes but not every second.
    fn shape(&self) -> (bool, bool, bool, bool, bool, bool) {
        (
            self.mode == TransactionMode::Manual,
            self.report.open(),
            self.report.state == TxnState::Failed,
            self.blocked.is_some(),
            self.warning.is_some(),
            self.can_commit,
        )
    }
}

impl QueryTab {
    // The Auto / Manual switch; its wrapper names why it is off, else the engine's caveat, as
    // label and tooltip.
    fn txn_switch(&self, bar: &TxnBar, closed: bool, cx: &mut Context<Self>) -> impl IntoElement {
        let text = match bar.mode {
            TransactionMode::Manual => "Manual",
            TransactionMode::Auto => "Auto",
            _ => "Auto",
        };
        let next = match bar.mode {
            TransactionMode::Manual => TransactionMode::Auto,
            TransactionMode::Auto => TransactionMode::Manual,
            _ => TransactionMode::Auto,
        };
        let model = self.model.clone();
        div()
            .id("txn-mode-tip")
            .test_support()
            .when_some(bar.tip.clone(), |d, why| {
                d.aria_label(why.clone())
                    .tooltip(move |window, cx| theme::tooltip(why.clone(), window, cx))
            })
            .child(
                ui::accessibility_id(Button::new("txn-mode"), "txn-mode")
                    .ghost()
                    .small()
                    .label(text)
                    .accessibility_label(text)
                    .disabled(closed || bar.blocked.is_some())
                    .on_click(cx.listener(move |_, _, _, cx| {
                        model.update(cx, |m, cx| m.set_txn_mode(next, cx));
                        cx.notify();
                    })),
            )
    }

    // The row under the toolbar while a transaction is open: how long and how many statements,
    // Commit and Roll back, and the idle countdown with Keep open. A narrow window wraps it onto
    // more lines rather than clipping a control. None while nothing is open.
    fn txn_status(
        &self,
        bar: TxnBar,
        production: bool,
        cx: &mut Context<Self>,
    ) -> Option<impl IntoElement + use<>> {
        if !bar.report.open() {
            return None;
        }
        let warning = cx.theme().warning;
        let failed = bar.report.state == TxnState::Failed;
        let text: SharedString = indicator_text(bar.report, std::time::SystemTime::now()).into();
        let indicator = ui::chip_base(cx)
            .id("txn-indicator")
            .role(Role::Status)
            .aria_label(text.clone())
            .test_support()
            .flex_shrink(1.)
            .min_w(CHIP_MIN)
            .overflow_hidden()
            .when(failed, |d| d.border_color(warning).text_color(warning))
            .child(div().min_w_0().truncate().child(text));
        // On production Commit takes the danger style and says where it commits.
        let commit_label = if production {
            "Commit to production"
        } else {
            "Commit"
        };
        let (model, again, keep) = (self.model.clone(), self.model.clone(), self.model.clone());
        let commit = ui::accessibility_id(Button::new("txn-commit"), "txn-commit")
            .small()
            .label("Commit")
            .accessibility_label(commit_label)
            .map(|b| if production { b.danger() } else { b.primary() })
            .disabled(!bar.can_commit)
            .on_click(cx.listener(move |_, _, _, cx| {
                model.update(cx, |m, cx| m.end_txn(true, cx));
            }));
        let rollback = ui::accessibility_id(Button::new("txn-rollback"), "txn-rollback")
            .outline()
            .small()
            .label("Roll back")
            .accessibility_label("Roll back")
            .disabled(!bar.can_roll_back)
            .on_click(cx.listener(move |_, _, _, cx| {
                again.update(cx, |m, cx| m.end_txn(false, cx));
            }));
        let idle = bar.warning.map(|left| {
            let says: SharedString = format!("Rolls back in {} s", left.as_secs()).into();
            h_flex()
                .flex_none()
                .gap_1()
                .child(
                    div()
                        .id("txn-idle-warning")
                        .role(Role::Status)
                        .aria_label(says.clone())
                        .test_support()
                        .whitespace_nowrap()
                        .text_color(warning)
                        .child(says),
                )
                .child(
                    ui::accessibility_id(Button::new("txn-keep-open"), "txn-keep-open")
                        .ghost()
                        .small()
                        .label("Keep open")
                        .accessibility_label("Keep open")
                        .on_click(cx.listener(move |_, _, _, cx| {
                            keep.update(cx, |m, cx| m.keep_txn_open(cx));
                        })),
                )
        });
        let border = cx.theme().border;
        Some(
            h_flex()
                .id("txn-row")
                .test_support()
                .flex_none()
                .flex_wrap()
                .min_h(px(32.))
                .py_1()
                .px_2()
                .gap_1()
                .border_b_1()
                .border_color(border)
                .child(indicator)
                .child(commit)
                .child(rollback)
                .children(idle),
        )
    }
}

impl QueryTab {
    // The row under the toolbar saying the file changed, went or cannot be read, with the
    // choices each case offers; the shell acts on them.
    fn disk_row(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let banner = self.disk_banner.as_ref()?;
        let theme = cx.theme();
        let (says, color) = match banner {
            DiskBanner::Changed { .. } => ("Changed on disk".to_owned(), theme.foreground),
            DiskBanner::Deleted => ("Deleted on disk".to_owned(), theme.foreground),
            DiskBanner::Unreadable { reason } => (
                format!("Cannot read the file on disk: {reason}"),
                theme.danger,
            ),
        };
        let changed = matches!(banner, DiskBanner::Changed { .. });
        let deleted = matches!(banner, DiskBanner::Deleted);
        let button = |id: &'static str, text: &'static str, event: fn() -> QueryTabEvent| {
            ui::secondary(Button::new(id))
                .small()
                .label(text)
                .on_click(cx.listener(move |_, _, _, cx| cx.emit(event())))
        };
        let row = update_banner::banner_row("disk-banner", cx)
            .role(Role::Status)
            .test_support()
            .child(update_banner::label("disk-banner-text", says, color))
            .when(changed, |d| {
                d.child(button("disk-reload", "Reload", || {
                    QueryTabEvent::DiskReload
                }))
                .child(button("disk-compare", "Compare", || {
                    QueryTabEvent::DiskCompare
                }))
            })
            .child(button(
                "disk-keep",
                if changed { "Keep mine" } else { "Keep" },
                || QueryTabEvent::DiskKeep,
            ))
            .when(deleted, |d| {
                d.child(button("disk-close", "Close", || QueryTabEvent::DiskClose))
            });
        Some(row.into_any_element())
    }

    // The chip naming the tab's connection. It opens a picker over the current dbento.toml's
    // connections, except on a browsing or closed tab, which cannot switch.
    fn connection_chip(&self, cx: &mut Context<Self>) -> gpui_kit::AnyElement {
        let text: SharedString = connection_chip_text(&self.conn).into();
        let dot = self.conn.effective_color().map(|c| tag_mark(Some(c)));
        // Only a toolbar collapsed to its last level squeezes the chip; then its name truncates.
        let label = div().min_w_0().truncate().child(text.clone());
        let m = self.model.read(cx);
        if m.closed() || m.browses() {
            return ui::chip_base(cx)
                .id("query-connection")
                .aria_label(text.clone())
                .test_support()
                .flex_shrink(1.)
                .min_w(CHIP_MIN)
                .overflow_hidden()
                .children(dot)
                .child(label)
                .into_any_element();
        }
        let (workspace, sidebar) = (Arc::clone(&self.workspace), self.sidebar.clone());
        let current = m.spec().connection.clone();
        let tab = cx.entity().downgrade();
        let theme = cx.theme();
        let (radius, border, popover) = (theme.radius, theme.border, theme.popover);
        // The menu wraps the button in a box of its own, so the shrinking box is this one.
        let button = Button::new("query-connection")
            .ghost()
            .xsmall()
            .h(px(22.))
            .px_2()
            .rounded(radius)
            .border_1()
            .border_color(border)
            .bg(popover)
            .accessibility_label(text.clone())
            .children(dot)
            .child(label)
            .dropdown_caret(true);
        let button = ui::MenuButton::new(button).dropdown_menu(move |menu, _, cx| {
            let rows = pickable_connections(&workspace, sidebar.as_ref(), cx);
            connection_menu(menu, &tab, &rows, &current)
        });
        div()
            .flex_shrink(1.)
            .min_w(CHIP_MIN)
            .overflow_hidden()
            .child(button)
            .into_any_element()
    }
}

// The toolbar Count's tooltip for the result the pane shows at this moment.
fn count_tip_now(model: &Entity<TabModel>, results: &Entity<ResultsPane>, cx: &App) -> String {
    let m = model.read(cx);
    let tool = m.count_tool(results.read(cx).displayed(cx));
    let running = |ix: usize| match m.results().get(ix).map(|r| &r.count) {
        Some(CountState::Counting { started, .. }) => Some(started.elapsed()),
        Some(
            CountState::Idle
            | CountState::Done { .. }
            | CountState::Failed(_)
            | CountState::Cancelled { .. },
        )
        | None => None,
    };
    let elapsed = match &tool {
        CountTool::Counting { ix } => running(*ix).unwrap_or_default(),
        CountTool::Ready { .. } | CountTool::Off(_) => Duration::ZERO,
    };
    count_tool_tip(&tool, m.results().len(), elapsed, clock_hm)
}

// One row per connection, checked on the tab's own; picking another asks the shell to switch.
fn connection_menu(
    menu: PopupMenu,
    tab: &WeakEntity<QueryTab>,
    rows: &[ConnectionPick],
    current: &str,
) -> PopupMenu {
    rows.iter().enumerate().fold(menu, |menu, (n, row)| {
        let label: SharedString = row.name.clone().into();
        let (tab, pick, shown) = (tab.clone(), row.name.clone(), row.clone());
        let item = PopupMenuItem::element(move |_, cx| {
            pick_row("query-connection-pick", n, &shown, true, cx)
                .id(("query-connection-pick", n))
                .aria_label(label.clone())
                .test_support()
        })
        .checked(row.name == current)
        .on_click(move |_, _, cx| {
            let _ = tab.update(cx, |_, cx| {
                cx.emit(QueryTabEvent::SwitchConnection(pick.clone()))
            });
        });
        menu.item(item)
    })
}

impl Render for QueryTab {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let dim = theme::dim(cx);
        let theme = cx.theme();
        let (danger, border) = (theme.danger, theme.border);
        let (primary, primary_fg) = (theme.primary, theme.primary_foreground);
        let muted = theme.muted_foreground;
        let (mono, mono_size) = (theme.mono_font_family.clone(), theme.mono_font_size);
        self.sync_object_editor(window, cx);
        // Cancel also stops a parked result, interrupts a drain and stops a table's load.
        let m = self.model.read(cx);
        let cancellable = m.running()
            || m.paused().is_some()
            || m.parked_at_cap().is_some()
            || m.settling()
            || m.target_pending().is_some();
        // A closed tab only waits for its session to go, so nothing here may act.
        let closed = m.closed();
        // A fenced session refuses runs too, so Run's halves read as unavailable then.
        let no_run = !self.runnable(cx);
        // Explain shows only where the session's engine has it; its keys still explain why not.
        let explain = self.session_conn.engine().capabilities().explain;
        let format = formats(self.session_conn.engine());
        let staged = m.edits().len();
        let key_mode = self.key_title.is_some();
        let count_tool = m.count_tool(self.results.read(cx).displayed(cx));
        let counting = matches!(count_tool, CountTool::Counting { .. });
        let count_off = matches!(count_tool, CountTool::Off(_));
        // A key tab shows its value's header, last error and whether pages remain; a stream's
        // tab pages through its message bar instead of Load more.
        let messages = m.message_view().map(MessageBar::of);
        let object = m.object_view().map(ObjectPane::of);
        let key = (self.key_title.is_some() && object.is_none()).then(|| {
            let view = m.key_view();
            (
                view.and_then(KeyView::header).map(str::to_owned),
                view.and_then(KeyView::error).map(str::to_owned),
                view.is_some_and(KeyView::has_more) && messages.is_none(),
            )
        });
        // The summary appears once a statement has ended; its timing lives in the result footer.
        let summary = run_elapsed(m.results()).map(|_| {
            let n = m.results().iter().filter(|r| !r.closed).count();
            let s = if n == 1 { "" } else { "s" };
            format!("{n} statement{s}")
        });
        let read_only = crate::link::shows_read_only(&self.session_conn, m.read_only());
        let badge_text: SharedString =
            read_only_badge_text(&self.session_conn, m.read_only_level()).into();
        let production = self.conn.is_production();
        let limit = row_limit_label(m.max_rows());
        let txn = TxnBar::of(m, self.session_conn.engine());
        let contents = {
            let mut h = DefaultHasher::new();
            let changed = match self.state {
                ConnState::Current => 0u8,
                ConnState::Changed { still_read_write } => 1 + u8::from(still_read_write),
                ConnState::Gone => 3,
            };
            let conn = connection_chip_text(&self.conn);
            (
                conn, &summary, changed, read_only, production, explain, format, key_mode,
            )
                .hash(&mut h);
            (&badge_text, &limit).hash(&mut h);
            txn.shape().hash(&mut h);
            h.finish()
        };
        if contents != self.toolbar_contents {
            self.toolbar_contents = contents;
            self.toolbar_level = 0;
            self.toolbar_needed = [None; TOOLBAR_LEVELS];
        }
        let level = self.toolbar_level;
        let summary = summary.filter(|_| level < 1);
        let all_label = level < 3;
        let read_only_label = level < 4;
        // Production is a loud chip in the toolbar; its id keeps the old band's name.
        let prod_chip = production.then(|| {
            ui::production_chip(cx)
                .id("production-band")
                .aria_label("production")
                .test_support()
        });
        let chip = self.chip(cx);
        let connection = self.connection_chip(cx);
        let badge = read_only.then(|| {
            let tip = badge_text.clone();
            let tooltip = badge_text;
            ui::chip_base(cx)
                .id("read-only-badge")
                .aria_label(tip)
                .test_support()
                .text_color(dim)
                .child(ui::icon(ui::Icons::Lock, px(12.), dim))
                .when(read_only_label, |d| d.child("read-only"))
                .tooltip(move |window, cx| theme::tooltip(tooltip.clone(), window, cx))
        });
        let run_summary = summary.map(|text| {
            div()
                .id("run-summary")
                .ml_2()
                .aria_label(text.clone())
                .test_support()
                .flex_none()
                .whitespace_nowrap()
                .font_family(mono.clone())
                .text_size(mono_size)
                .text_color(dim)
                .child(text)
        });
        // The Run key hint, spelled from the effective keys; an unbound Run has no chip.
        let run_keys = keys_for(&RunStatement, cx).filter(|_| level < 2).map(|k| {
            let keys = chip_keys(&k);
            ui::key_chip_colored(keys.clone(), primary_fg, primary_fg.opacity(0.4), cx)
                .id("run-keys")
                .aria_label(keys)
                .test_support()
        });
        // The row keeps its natural width until the last level, so an overflow shows how much
        // room this level needs; at the last level it fits the toolbar and the chips truncate.
        let fits = Rc::new(Cell::new(None));
        let measured = Rc::clone(&fits);
        let row = div()
            .flex()
            .items_center()
            .gap_1()
            .h_full()
            .px_2()
            .map(|d| {
                if level < TOOLBAR_LEVELS {
                    d.flex_grow(1.).flex_shrink_0()
                } else {
                    d.flex_1().min_w_0()
                }
            })
            .on_prepaint(move |bounds, _, _| measured.set(Some(bounds.size.width)));
        let tab = cx.entity().downgrade();
        // The toolbar sits flat on the panel; its label still names the connection's colour.
        let mut toolbar = div().id("query-toolbar").test_support();
        if let Some(c) = self.conn.effective_color() {
            toolbar = toolbar.aria_label(color_name(c));
        }
        let row = row
            // The connection and its safety badges lead, so the tab says where it runs first.
            .child(connection)
            .children(badge)
            .children(prod_chip)
            // Run and Run all form one split button: square inner corners and a faint
            // divider between them, so the pair reads as two halves of one control. A key tab
            // has no text to run or save, so it shows neither.
            .when(!key_mode, |d| {
                d.child(
                    div()
                        .id("run-split")
                        .test_support()
                        .flex()
                        .flex_none()
                        .items_center()
                        .child(
                            Button::new("run")
                                .primary()
                                .small()
                                .h(px(28.))
                                .px_2()
                                .rounded_tr(px(0.))
                                .rounded_br(px(0.))
                                .icon(ui::Icons::Play)
                                .label("Run")
                                .accessibility_label("Run")
                                .children(run_keys)
                                .disabled(no_run)
                                .on_click(cx.listener(|this, _, _, cx| this.run_statement(cx))),
                        )
                        .child(
                            div()
                                .w(px(1.))
                                .h(px(28.))
                                .bg(primary)
                                // The divider fades as far as the disabled halves beside it.
                                .when(no_run, |d| d.opacity(ui::DISABLED_OPACITY))
                                .child(div().size_full().bg(primary_fg.opacity(0.4))),
                        )
                        .child(
                            ui::accessibility_id(Button::new("run-all"), "run-all")
                                .primary()
                                .small()
                                .h(px(28.))
                                .px_2()
                                .rounded_tl(px(0.))
                                .rounded_bl(px(0.))
                                .icon(ui::Icons::FastForward)
                                .when(all_label, |b| b.label("All"))
                                .accessibility_label("Run all")
                                .tooltip_with_action("Run all", &RunAll, Some("QueryTab"))
                                .disabled(no_run)
                                .on_click(cx.listener(|this, _, _, cx| this.run_all(cx))),
                        ),
                )
                // Count reads the shown result at hover, so its tooltip says what a click
                // does now; the wrapper also explains a disabled button.
                .child(
                    div()
                        .id("count-tip")
                        .test_support()
                        .tooltip({
                            let (model, results) = (self.model.clone(), self.results.clone());
                            move |window, cx| {
                                let tip = count_tip_now(&model, &results, cx);
                                theme::tooltip_keys(tip, keys_for(&CountRows, cx), window, cx)
                            }
                        })
                        .child(
                            ui::tool_button("count", ui::Icons::Hash, "Count rows", muted)
                                .toggled(counting)
                                .disabled(count_off)
                                .on_click(cx.listener(|this, _, _, cx| this.count_rows(cx))),
                        ),
                )
            })
            .when(format, |d| {
                // The kit button takes only a text tooltip, so the keyed one sits on a wrapper.
                d.child(
                    div()
                        .id("format-tip")
                        .test_support()
                        .tooltip(|window, cx| {
                            theme::tooltip_keys(
                                format_tooltip(cx),
                                keys_for(&FormatSql, cx),
                                window,
                                cx,
                            )
                        })
                        .child(
                            ui::tool_button("format", ui::Icons::WandSparkles, "Format SQL", muted)
                                .on_click(
                                    cx.listener(|this, _, window, cx| this.format_sql(window, cx)),
                                ),
                        ),
                )
            })
            .when(explain, |d| {
                d.child(
                    div()
                        .id("explain-tip")
                        .test_support()
                        .tooltip(|window, cx| {
                            theme::tooltip_keys("Explain plan", keys_for(&Explain, cx), window, cx)
                        })
                        .child(
                            ui::tool_button("explain", ui::Icons::ListTree, "Explain plan", muted)
                                .disabled(closed)
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.explain(ExplainMode::Plan, window, cx)
                                })),
                        ),
                )
            })
            // Stop is live only while there is something to stop; its keys work regardless. Idle,
            // a disabled twin holds its place, so Save and the row limit never shift.
            .when(!cancellable, |d| {
                d.child(
                    ui::tool_button("cancel-idle", ui::Icons::CircleStop, "Cancel", muted)
                        .disabled(true),
                )
            })
            .when(cancellable, |d| {
                d.child(
                    div()
                        .id("cancel-tip")
                        .test_support()
                        .tooltip(|window, cx| {
                            theme::tooltip_keys("Cancel", keys_for(&CancelQuery, cx), window, cx)
                        })
                        .child(
                            ui::tool_button("cancel", ui::Icons::CircleStop, "Cancel", muted)
                                .on_click(cx.listener(|this, _, _, cx| this.cancel(cx))),
                        ),
                )
            })
            // Like Ctrl+S, open editors are staged first and staged edits saved; otherwise the
            // shell owns saving the query, and focusing the editor first routes the action there.
            .when(!key_mode, |d| {
                d.child(
                    div()
                        .id("query-save-tip")
                        .test_support()
                        .tooltip(move |window, cx| {
                            let keys = save_button_keys(cx);
                            theme::tooltip_keys(save_tooltip(staged, cx), keys, window, cx)
                        })
                        .child(
                            ui::tool_button("query-save", ui::Icons::Save, "Save", muted).on_click(
                                cx.listener(|this, _, window, cx| {
                                    if !this.save_edits(window, cx) {
                                        this.editor.update(cx, |e, cx| e.focus(window, cx));
                                        window.dispatch_action(Box::new(SaveQuery), cx);
                                    }
                                }),
                            ),
                        ),
                )
            })
            .child(
                ui::accessibility_id(Button::new("row-limit"), "row-limit")
                    .ghost()
                    .small()
                    .label(limit)
                    .font_family(mono)
                    .disabled(closed)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.model.update(cx, |m, _| {
                            m.set_max_rows(next_row_limit(m.max_rows()));
                        });
                        cx.notify();
                    })),
            )
            .child(self.txn_switch(&txn, closed, cx))
            .child(div().flex_1())
            .children(chip)
            .children(run_summary);
        let toolbar = toolbar
            .flex()
            .flex_none()
            .h(TOOLBAR_HEIGHT)
            .overflow_hidden()
            .border_b_1()
            .border_color(border)
            .child(row)
            // The row prepaints first, so its width is known when the toolbar's is.
            .on_prepaint(move |bounds, _, cx| {
                let Some(row) = fits.get() else { return };
                let _ = tab.update(cx, |t, cx| {
                    let next = toolbar_level(level, &mut t.toolbar_needed, row, bounds.size.width);
                    if next != t.toolbar_level {
                        t.toolbar_level = next;
                        notify_after_frame(cx.entity().downgrade(), cx);
                    }
                });
            });
        let editor_max = (crate::shell::content_size(window).height - RESULTS_ROOM).max(EDITOR_MIN);
        let start_height = self.start_height.map(|h| h.min(editor_max));
        // The split puts the old sizes back as it draws the results again.
        let results_shown = !self.model.read(cx).pane_closed();
        if results_shown {
            self.shown_height = None;
        }
        // The Editor fills its wrapper, so a click at the wrapper's centre lands in the text.
        // It draws no box of its own: the panel and the toolbar's hairline already frame it.
        let editor = div()
            .id("editor")
            .role(Role::Group)
            .accessibility_id("editor")
            .test_support()
            .size_full()
            // The kit's menu stays enabled so a right-click still moves the caret, but its builder
            // is empty: a right-click goes on to the wrapper's menu.
            .child(
                Editor::new(&self.editor)
                    .bordered(false)
                    .h_full()
                    .context_menu(|menu, _, _| menu),
            )
            // The menu key stops at the editor while the kit's menu is enabled, empty or not, so
            // that menu is off until this key has reached the wrapper's.
            .capture_action(cx.listener(|this, _: &ShowContextMenu, window, cx| {
                let editor = this.editor.clone();
                editor.update(cx, |e, _| e.set_context_menu_enabled(false));
                window.defer(cx, move |_, cx| {
                    editor.update(cx, |e, _| e.set_context_menu_enabled(true));
                });
            }))
            // The popup's keys are caught on the way down, before the editor moves its caret.
            .capture_action(cx.listener(|this, _: &MoveUp, window, cx| {
                this.popup_key(window, cx, |p, _, cx| p.select_by(-1, cx))
            }))
            .capture_action(cx.listener(|this, _: &MoveDown, window, cx| {
                this.popup_key(window, cx, |p, _, cx| p.select_by(1, cx))
            }))
            .capture_action(cx.listener(|this, a: &Enter, window, cx| {
                if !a.secondary {
                    this.popup_key(window, cx, |p, window, cx| p.accept(None, window, cx))
                }
            }))
            .capture_action(cx.listener(|this, _: &IndentInline, window, cx| {
                this.tab_key(window, cx);
            }))
            .capture_action(cx.listener(|this, _: &OutdentInline, window, cx| {
                this.jump_key(window, cx, EditorSnippets::go_back);
            }))
            .capture_action(cx.listener(|this, _: &Escape, window, cx| {
                this.escape_key(window, cx);
            }))
            .child(self.completion.clone())
            .context_menu({
                let weak = cx.entity().downgrade();
                move |menu, _, cx| editor_menu(menu, &weak, cx)
            });
        div()
            .key_context("QueryTab")
            .on_action(cx.listener(|this, _: &RunStatement, _, cx| this.run_statement(cx)))
            .on_action(cx.listener(|this, _: &RunAll, _, cx| this.run_all(cx)))
            .on_action(cx.listener(|this, _: &FormatSql, window, cx| this.format_sql(window, cx)))
            .on_action(cx.listener(|this, _: &ToggleComment, window, cx| {
                this.toggle_comment(window, cx);
            }))
            .on_action(cx.listener(|this, _: &Explain, window, cx| {
                this.explain(ExplainMode::Plan, window, cx)
            }))
            .on_action(cx.listener(|this, _: &ExplainAnalyze, window, cx| {
                this.explain(ExplainMode::Analyze, window, cx)
            }))
            .on_action(cx.listener(|this, _: &CancelQuery, _, cx| this.cancel(cx)))
            .on_action(cx.listener(|this, _: &CountRows, _, cx| this.count_rows(cx)))
            // Ctrl+S from anywhere in the tab stages open editors, then saves staged edits;
            // with none it falls through to the SaveQuery binding of the same keys.
            .on_action(cx.listener(|this, _: &SaveEdits, window, cx| {
                if !this.save_edits(window, cx) {
                    cx.propagate();
                }
            }))
            .size_full()
            .flex()
            .flex_col()
            .min_h_0()
            .relative()
            .child(toolbar)
            .children(self.txn_status(txn, production, cx))
            .children(self.disk_row(cx))
            .when_some(object, |d, pane| {
                let editor = self.object_editor.as_ref().map(|(_, e)| e.clone());
                let hex_scroll = &self.object_hex_scroll;
                d.child(object_pane(
                    pane,
                    self.model.clone(),
                    editor,
                    hex_scroll,
                    window,
                    cx,
                ))
            })
            .when_some(key, |d, (header, error, more)| {
                d.child(key_pane(
                    KeyPane {
                        header,
                        error,
                        more,
                        messages,
                    },
                    self.results.clone(),
                    cx,
                ))
            })
            .when(self.key_title.is_none(), |d| {
                d.child(
                    div().flex_1().min_h_0().child(
                        v_resizable("query-split")
                            .with_state(&self.split)
                            .child(
                                resizable_panel()
                                    .when_some(start_height, |p, h| p.size(h))
                                    .child(editor),
                            )
                            .child(
                                resizable_panel()
                                    .visible(results_shown)
                                    .child(self.results.clone()),
                            ),
                    ),
                )
            })
            // A production tab's 2 px danger rule lies over the toolbar's top edge, drawn last
            // so it covers it, rather than pushing the toolbar down.
            .when(production, |d| {
                d.child(
                    div()
                        .id("production-rule")
                        .test_support()
                        .absolute()
                        .top_0()
                        .left_0()
                        .right_0()
                        .h(px(2.))
                        .bg(danger),
                )
            })
    }
}

impl QueryTab {
    // Keeps the preview editor holding the text of the mode shown: built when the mode
    // changes, dropped in Hex, so the text reaches the editor once per switch, not per frame.
    fn sync_object_editor(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let m = self.model.read(cx);
        let Some(view) = m.object_view() else {
            return;
        };
        let (mode, text) = match (view.mode(), view.text()) {
            (Some(mode), Some(text)) => (mode, text),
            _ => {
                self.object_editor = None;
                return;
            }
        };
        if self.object_editor.as_ref().is_some_and(|(m, _)| *m == mode) {
            return;
        }
        let text = text.to_owned();
        let editor = cx.new(|cx| {
            let mut state = EditorState::new(window, cx)
                .line_number(false)
                .folding(false)
                .soft_wrap(false)
                .default_value(text);
            state.set_readonly(true, cx);
            state
        });
        self.object_editor = Some((mode, editor));
    }

    // The hex rows `range` of the preview, each a mono line with its own id.
    fn hex_rows(&mut self, range: Range<usize>, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let (mono, mono_size) = (
            cx.theme().mono_font_family.clone(),
            cx.theme().mono_font_size,
        );
        let Some(view) = self.model.read(cx).object_view() else {
            return Vec::new();
        };
        range
            .filter_map(|i| {
                let line = view.hex_row(i)?;
                Some(
                    div()
                        .id(("object-hex-row", i))
                        .test_support()
                        .px_2()
                        .h(px(20.))
                        .font_family(mono.clone())
                        .text_size(mono_size)
                        .whitespace_nowrap()
                        .child(line)
                        .into_any_element(),
                )
            })
            .collect()
    }
}

// What an object tab shows, copied out of the model in render.
struct ObjectPane {
    key: ObjectKey,
    header: Option<String>,
    note: Option<String>,
    error: Option<String>,
    modes: Vec<PreviewMode>,
    mode: Option<PreviewMode>,
    hex_rows: usize,
}

impl ObjectPane {
    fn of(view: &ObjectView) -> Self {
        Self {
            key: view.object_key(),
            header: view.header(),
            note: view.note(),
            error: view.error().map(str::to_owned),
            modes: view.modes(),
            mode: view.mode(),
            hex_rows: view.hex_rows(),
        }
    }
}

// An object tab's body: the metadata line with its actions, the mode switch and note, then
// the text or JSON in a read-only editor or the hex rows; a failed read shows only why.
fn object_pane(
    pane: ObjectPane,
    model: Entity<TabModel>,
    editor: Option<Entity<EditorState>>,
    hex_scroll: &UniformListScrollHandle,
    window: &mut Window,
    cx: &mut Context<QueryTab>,
) -> impl IntoElement + use<> {
    let dim = theme::dim(cx);
    let theme = cx.theme();
    let (danger, border) = (theme.danger, theme.border);
    let (mono, mono_size) = (theme.mono_font_family.clone(), theme.mono_font_size);
    let line = |id: &'static str, text: String| {
        div()
            .id(id)
            .aria_label(text.clone())
            .test_support()
            .px_2()
            .py_1()
            .child(text)
    };
    let ObjectPane {
        key,
        header,
        note,
        error,
        modes,
        mode,
        hex_rows,
    } = pane;
    let action = |id: &'static str, label: &'static str| {
        Button::new(id)
            .ghost()
            .xsmall()
            .label(label)
            .accessibility_label(label)
    };
    let (shown_key, url) = (display_key(&key.key), s3_url(&key.bucket, &key.key));
    let download = key.clone();
    let actions = h_flex()
        .flex_none()
        .gap_1()
        .child(
            action("object-download", "Download").on_click(cx.listener(move |_, _, _, cx| {
                cx.emit(QueryTabEvent::DownloadObject(download.clone()));
            })),
        )
        .child(
            action("object-copy-key", "Copy key").on_click(move |_, _, cx| {
                cx.write_to_clipboard(ClipboardItem::new_string(shown_key.clone()));
            }),
        )
        .child(
            action("object-copy-url", "Copy URL").on_click(move |_, _, cx| {
                cx.write_to_clipboard(ClipboardItem::new_string(url.clone()));
            }),
        );
    let head = h_flex()
        .flex_none()
        .justify_between()
        .gap_2()
        .pr_2()
        .border_b_1()
        .border_color(border)
        .children(header.map(|h| {
            line("object-header", h)
                .min_w_0()
                .font_family(mono.clone())
                .text_size(mono_size)
                .text_color(dim)
        }))
        .when(error.is_none(), |d| d.child(actions));
    // Only the modes the bytes allow are offered, each under its own id.
    let options: Vec<(&'static str, &'static str)> = modes
        .iter()
        .map(|m| match m {
            PreviewMode::Text => ("object-mode-text", "Text"),
            PreviewMode::Json => ("object-mode-json", "JSON"),
            PreviewMode::Hex => ("object-mode-hex", "Hex"),
        })
        .collect();
    let switch = (!options.is_empty()).then(|| {
        let selected = mode
            .and_then(|m| modes.iter().position(|&o| o == m))
            .unwrap_or_default();
        let modes = modes.clone();
        ui::segmented_ids(
            "object-mode",
            &options,
            selected,
            move |ix, _, cx| {
                if let Some(&to) = modes.get(*ix) {
                    model.update(cx, |m, cx| m.set_preview_mode(to, cx));
                }
            },
            window,
            cx,
        )
    });
    let bar = h_flex()
        .flex_none()
        .gap_3()
        .px_2()
        .py_1()
        .children(switch)
        .children(note.map(|n| line("object-note", n).text_color(dim)));
    let body = match mode {
        Some(PreviewMode::Hex) => scroll_list(
            uniform_list(
                "object-hex",
                hex_rows,
                cx.processor(|this, range: Range<usize>, _, cx| this.hex_rows(range, cx)),
            )
            .flex_1()
            .min_h_0(),
            hex_scroll,
        )
        .into_any_element(),
        Some(PreviewMode::Text | PreviewMode::Json) => match editor {
            Some(editor) => div()
                .id("object-text")
                .role(Role::Group)
                .test_support()
                .flex_1()
                .min_h_0()
                .child(Editor::new(&editor).readonly(true).bordered(false).h_full())
                .into_any_element(),
            None => div().flex_1().into_any_element(),
        },
        None => div().flex_1().into_any_element(),
    };
    div()
        .id("object-view")
        .test_support()
        .flex_1()
        .min_h_0()
        .flex()
        .flex_col()
        .child(head)
        .children(error.map(|e| line("object-error", e).text_color(danger)))
        .child(bar)
        .child(body)
}

// What a stream tab's message bar and groups panel show, copied out of the model in render so
// the pane never reads it.
struct MessageBar {
    follow: Follow,
    polling: bool,
    older: bool,
    dropped: u64,
    error: Option<String>,
    groups: Option<Panel<Vec<GroupRow>>>,
    pending: Option<(String, Panel<Vec<String>>)>,
}

impl MessageBar {
    fn of(view: &MessageView) -> Self {
        Self {
            follow: view.follow(),
            polling: view.polling(),
            older: view.has_older(),
            dropped: view.dropped(),
            error: view.error().map(str::to_owned),
            groups: view.groups().cloned(),
            pending: view.pending().map(|(g, p)| (g.to_owned(), p.clone())),
        }
    }
}

// A key tab's body as render collects it: the value's header and error, whether Load more
// shows, and a stream's message bar.
struct KeyPane {
    header: Option<String>,
    error: Option<String>,
    more: bool,
    messages: Option<MessageBar>,
}

// A key tab's body: the header line, the last read's error, a stream's message bar and groups
// panel, the value grid, and Load more while pages remain. Each line carries its text as its
// accessible name.
fn key_pane(
    pane: KeyPane,
    results: Entity<ResultsPane>,
    cx: &mut Context<QueryTab>,
) -> impl IntoElement {
    let KeyPane {
        header,
        error,
        more,
        messages,
    } = pane;
    let dim = theme::dim(cx);
    let theme = cx.theme();
    let (danger, border) = (theme.danger, theme.border);
    let (mono, mono_size) = (theme.mono_font_family.clone(), theme.mono_font_size);
    let line = |id: &'static str, text: String| {
        div()
            .id(id)
            .aria_label(text.clone())
            .test_support()
            .flex_none()
            .px_2()
            .py_1()
            .child(text)
    };
    let (bar, groups) = match messages {
        Some(mut m) => {
            let panel = m
                .groups
                .take()
                .map(|g| groups_panel(g, m.pending.take(), cx));
            (Some(message_bar(m, panel.is_some(), cx)), panel)
        }
        None => (None, None),
    };
    div()
        .flex_1()
        .min_h_0()
        .flex()
        .flex_col()
        .children(header.map(|h| {
            line("key-header", h)
                .font_family(mono)
                .text_size(mono_size)
                .text_color(dim)
                .border_b_1()
                .border_color(border)
        }))
        .children(error.map(|e| line("key-error", e).text_color(danger)))
        .children(bar)
        .children(groups)
        .child(div().flex_1().min_h_0().child(results))
        .when(more, |d| {
            d.child(
                div()
                    .flex_none()
                    .p_1()
                    .border_t_1()
                    .border_color(border)
                    .child(
                        Button::new("key-load-more")
                            .outline()
                            .xsmall()
                            .label("Load more")
                            .accessibility_label("Load more")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.model.update(cx, |m, cx| {
                                    m.load_more_value(cx);
                                });
                            })),
                    ),
            )
        })
}

// A stream's bar: Follow toggles polling, Pause holds it, Older pages back, Groups opens the
// panel; the dropped count and the last read's error follow on the right.
fn message_bar(
    bar: MessageBar,
    groups_open: bool,
    cx: &mut Context<QueryTab>,
) -> impl IntoElement + use<> {
    let dim = theme::dim(cx);
    let theme = cx.theme();
    let (danger, border) = (theme.danger, theme.border);
    let following = bar.follow != Follow::Off;
    let follow = if following { "Following" } else { "Follow" };
    let pause = if bar.follow == Follow::Paused {
        "Resume"
    } else {
        "Pause"
    };
    let follow_next = if following { Follow::Off } else { Follow::On };
    let pause_next = if bar.follow == Follow::Paused {
        Follow::On
    } else {
        Follow::Paused
    };
    // The bar's name says whether a poll is in flight, so a scenario can wait for it to land.
    let name = if bar.polling {
        "messages, polling"
    } else {
        "messages"
    };
    h_flex()
        .id("message-bar")
        .aria_label(name)
        .test_support()
        .flex_none()
        .gap_1()
        .p_1()
        .border_b_1()
        .border_color(border)
        .child(
            Button::new("message-follow")
                .when(following, |b| b.primary())
                .when(!following, |b| b.outline())
                .xsmall()
                .label(follow)
                .accessibility_label(follow)
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.model.update(cx, |m, cx| m.set_follow(follow_next, cx));
                })),
        )
        .when(following, |d| {
            d.child(
                Button::new("message-pause")
                    .outline()
                    .xsmall()
                    .label(pause)
                    .accessibility_label(pause)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.model.update(cx, |m, cx| m.set_follow(pause_next, cx));
                    })),
            )
        })
        .when(bar.older, |d| {
            d.child(
                Button::new("message-older")
                    .outline()
                    .xsmall()
                    .label("Older")
                    .accessibility_label("Older")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.model.update(cx, |m, cx| {
                            m.older_messages(cx);
                        });
                    })),
            )
        })
        .child(
            Button::new("message-groups")
                .outline()
                .xsmall()
                .label("Groups")
                .accessibility_label("Groups")
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.model.update(cx, |m, cx| {
                        if groups_open {
                            m.close_groups(cx);
                        } else {
                            m.load_groups(cx);
                        }
                    });
                })),
        )
        .when(bar.dropped > 0, |d| {
            let text = dropped_text(bar.dropped);
            d.child(
                div()
                    .id("message-dropped")
                    .aria_label(text.clone())
                    .test_support()
                    .px_1()
                    .text_xs()
                    .text_color(dim)
                    .child(text),
            )
        })
        .children(bar.error.map(|e| {
            div()
                .id("message-error")
                .aria_label(e.clone())
                .test_support()
                .px_1()
                .text_xs()
                .text_color(danger)
                .child(e)
        }))
}

// The groups panel under the bar, capped in height: one row per group, a click lists that
// group's pending entries under its row.
fn groups_panel(
    groups: Panel<Vec<GroupRow>>,
    pending: Option<(String, Panel<Vec<String>>)>,
    cx: &mut Context<QueryTab>,
) -> impl IntoElement + use<> {
    let dim = theme::dim(cx);
    let theme = cx.theme();
    let (danger, border) = (theme.danger, theme.border);
    let (mono, mono_size) = (theme.mono_font_family.clone(), theme.mono_font_size);
    let text_row = |id: SharedString, text: String| {
        div()
            .id(id)
            .aria_label(text.clone())
            .test_support()
            .px_2()
            .py_0p5()
            .child(text)
    };
    let mut rows: Vec<AnyElement> = Vec::new();
    match groups {
        Panel::Loading => rows.push(
            text_row(
                "message-groups-loading".into(),
                "Loading groups\u{2026}".into(),
            )
            .text_color(dim)
            .into_any_element(),
        ),
        Panel::Failed(e) => rows.push(
            text_row("message-groups-error".into(), e)
                .text_color(danger)
                .into_any_element(),
        ),
        Panel::Ready(list) if list.is_empty() => rows.push(
            text_row("message-groups-empty".into(), "No consumer groups".into())
                .text_color(dim)
                .into_any_element(),
        ),
        Panel::Ready(list) => {
            for (i, group) in list.into_iter().enumerate() {
                let GroupRow { name, text } = group;
                let open = pending.as_ref().is_some_and(|(g, _)| *g == name);
                rows.push(
                    text_row(format!("message-group-{i}").into(), text)
                        .cursor_pointer()
                        .on_click(cx.listener(move |this, _, _, cx| {
                            let name = name.clone();
                            this.model.update(cx, |m, cx| {
                                m.load_pending(name, cx);
                            });
                        }))
                        .into_any_element(),
                );
                if let Some((_, list)) = pending.as_ref().filter(|_| open) {
                    rows.extend(pending_rows(list, &text_row, dim, danger));
                }
            }
        }
    }
    div()
        .id("message-groups-panel")
        .flex_none()
        .max_h(px(160.))
        .py_0p5()
        .border_b_1()
        .border_color(border)
        .font_family(mono)
        .text_size(mono_size)
        .children(rows)
        .scrolls(ScrollbarAxis::Vertical)
}

// A group's pending entries, indented under its row; a failed read shows its error instead.
fn pending_rows<E: Styled + IntoElement>(
    pending: &Panel<Vec<String>>,
    text_row: &impl Fn(SharedString, String) -> E,
    dim: Hsla,
    danger: Hsla,
) -> Vec<AnyElement> {
    match pending {
        Panel::Loading => Vec::new(),
        Panel::Failed(e) => vec![
            text_row("message-pending-error".into(), e.clone())
                .pl_6()
                .text_color(danger)
                .into_any_element(),
        ],
        Panel::Ready(list) => list
            .iter()
            .enumerate()
            .map(|(i, p)| {
                text_row(format!("message-pending-{i}").into(), p.clone())
                    .pl_6()
                    .text_color(dim)
                    .into_any_element()
            })
            .collect(),
    }
}

// Builds the editor menu; each item acts on the tab, the clipboard ones through the editor's
// own actions so the kit's selection rules apply.
fn editor_menu(
    menu: PopupMenu,
    weak: &WeakEntity<QueryTab>,
    cx: &mut Context<PopupMenu>,
) -> PopupMenu {
    let mut menu = menu.min_w(px(180.));
    let tab = weak.upgrade();
    let selected = tab
        .as_ref()
        .is_some_and(|t| !t.read(cx).editor.read(cx).selected_range().is_empty());
    let explain = tab
        .as_ref()
        .is_some_and(|t| t.read(cx).session_conn.engine().capabilities().explain);
    let format = tab
        .as_ref()
        .is_some_and(|t| formats(t.read(cx).session_conn.engine()));
    for MenuEntry {
        id,
        label,
        keys,
        enabled,
    } in editor_menu_entries(selected, explain, format, cx)
    {
        if id == "editor-menu-cut" {
            menu = menu.separator();
        }
        let weak = weak.clone();
        let item =
            ui::text_menu_item_if(id, label, keys, enabled, cx).on_click(move |_, window, cx| {
                let _ = weak.update(cx, |t, cx| t.editor_menu_action(id, window, cx));
            });
        menu = menu.item(item);
    }
    menu
}
