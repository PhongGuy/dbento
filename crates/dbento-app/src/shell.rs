//! The window's root view: the title bar over either the welcome view or the open
//! workspace's layout, with the status bar at the foot.

use std::borrow::Cow;
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime};

use dbento_core::data_import::{self, ImportError};
use dbento_core::ddl;
use dbento_core::snippet::WorkspaceSnippets;
use dbento_core::{
    AiFollow, ApprovalError, ApprovalRequest, ApprovalStore, Browse, Color, ColumnFilter,
    ConnectionSpec, Decision, Edit, EditError, EditPlan, EditTarget, Engine, EnvUse, FileKind,
    FileOpenError, FolderPath, GrantState, HiddenColumn, HostKey, LogoutError, ObjectKey,
    ObjectRef, OpenConflict, OpenError, ProxyFollow, QueryFileError, QueryLanguage, RelationKind,
    RelationRef, RenameMatch, SavedQuery, Secret, SecretError, SecretKey, ServerUrl,
    SessionOptions, Sort, Verdict, WatchEvent, Workspace, WorkspaceItem, WorkspaceWatcher,
    WriteError, ai_follow, ai_guidance, apply_ai_follow, apply_proxy_follow, bind_ca,
    bind_key_from_disk, connect, display_key, file_session_dir, file_workspace,
    migrate_legacy_passwords, move_secret, plan_edit, probe_writable, proxy_follow,
    proxy_secret_for, read_ca, read_text_file, resolve_key_passphrase, resolve_secret,
    secret_env_var, secret_renames, seen_text, seen_workspace, sniff, suggested_file_name,
    team_logout, tls_key_is_encrypted, trust_host_key, write_text_atomic,
};
use futures_util::FutureExt as _;
use futures_util::future::{BoxFuture, Either, Shared, join, join_all, select};
use gpui_kit::assets::IconName;
use gpui_kit::base::ElementExt as _;
use gpui_kit::base::{ObservedElement, ResizeHandleRenderer, ResizeHandleState};
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::menu::{ContextMenuExt as _, DropdownMenu as _, PopupMenu, PopupMenuItem};
use gpui_kit::component::spinner::Spinner;
use gpui_kit::component::{
    ActiveTheme as _, ResizableState, Sizable as _, TITLE_BAR_HEIGHT, TitleBar, WindowExt as _,
    h_resizable, resizable_panel, resize_handle_appearance, v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    Action as _, AnyElement, AnyView, App, AppContext as _, BackgroundExecutor, ClickEvent,
    ClipboardItem, Context, Decorations, DismissEvent, Div, ElementId, Entity, EntityId,
    FocusHandle, Focusable as _, FontWeight, InteractiveElement, IntoElement,
    ModifiersChangedEvent, MouseButton, ParentElement, PathPromptOptions, Pixels, Render, Role,
    ScrollHandle, SharedString, Size, Stateful, StatefulInteractiveElement, StyleRefinement,
    Styled, Subscription, Task, TestSupportExt, WeakEntity, Window, canvas, div, img, px,
    transparent_black,
};

use crate::ai_check::{AiCheck, ai_check_ask, ask_ai_password, check_ai_access};
use crate::ai_settings::AiPageContext;
use crate::app::{
    BrowseSaved, ColumnFilterSaved, LeftOutTab, PIN_EPOCH, RecentFile, SavedState, Services,
    SortSaved, TabState, TableState, WindowState, WorkspaceSession, recent_status,
};
use crate::approvals::{
    APPROVAL_POLL, Answer, Shown, Standing, answered_elsewhere_notice, approved_notice,
    ask_approval, denied_notice, next_pending, pending_requests, read_again, standing_after,
    still_pending, too_late_notice, verdict_of, waiting_until,
};
use crate::approvals_panel::{ApprovalsPanel, ApprovalsPanelEvent, Decided, Outcome};
use crate::browse::{BrowseEvent, BrowseState, misfits};
use crate::catalog::CatalogClosing;
use crate::confirm::{self, Ask, Choice, TextAsk, ask, ask_text};
use crate::connection_dialog::{
    ConnectionForm, ConnectionFormEvent, ErrorAt, FORM_WIDTH, Field, JumpHosts, TestState,
};
use crate::ddl_handover::{self, HandOver, HandOverRefused};
use crate::definition_panel::{DefinitionPanel, DefinitionPanelEvent};
use crate::downloads::{
    DownloadRequest, Downloads, download_dir, downloads_strip, replace_existing,
};
use crate::drafts::{DraftSlot, Drafts};
use crate::history::HistoryLog;
use crate::history_panel::{HistoryPanel, HistoryPanelEvent};
use crate::host_keys::{HostKeyAnswer, HostKeyPrompt, host_key_ask, serve_prompts};
use crate::import_data::ImportForm;
use crate::import_view::ImportDialog;
use crate::inspector::{Inspector, InspectorEvent};
use crate::keymap::{
    CheckForUpdates, CloseTab, CloseWorkspace, GoToLastTab, GoToTab1, GoToTab2, GoToTab3, GoToTab4,
    GoToTab5, GoToTab6, GoToTab7, GoToTab8, MoveTabLeft, MoveTabRight, NavBack, NavForward,
    NewConnection, NewTab, OpenCommands, OpenPalette, OpenQuery, OpenSettings, OpenWorkspace,
    RecentTabBack, RecentTabForward, ReloadWorkspace, SaveQuery, ToggleHistory, ToggleRowInspector,
    ToggleValuePanel, all_keys_for, chip_keys, keys_for,
};
use crate::launch::Target;
use crate::link::{ConnectFailure, LinkNews, pin_retarget, secret_failure};
use crate::memory_trim::Trimmer;
use crate::nav::{Hop, NavHistory};
use crate::new_index::{NEW_INDEX_ENGINES, NewIndexDialog};
use crate::palette::{self, Mode, PaletteCommand, PaletteEvent, PaletteInit, TableRef};
use crate::param_memory::ParamMemory;
use crate::password_follow::{
    PasswordFollow, apply_password_follow, keychain_backed, password_follow, pin_moves,
};
use crate::persist::ChangeQueue;
use crate::pick_row::ConnectionPick;
use crate::query_files::{ask_name, name_problem, query_rel, save_target};
use crate::query_tab::{
    FileBinding, QueryTab, QueryTabEvent, TOOLBAR_HEIGHT, notify_after_frame, toolbar_level,
};
use crate::recent_tabs::Recent;
use crate::rename_secret::{
    adopt_held, bind_rename_keys, env_lines, env_notice, move_ask, not_moved_text, probe,
    rename_keys, stays_line, still_renamed,
};
use crate::restore::{left_out, left_out_notice, plan_restore, rename_left_out};
use crate::results::ResultLedger;
use crate::results_pane::{OpenResultsSettings, ResultView};
use crate::runner::{self, Event, RunnerSpec};
use crate::schema_tree::{NodeKey, runs_on, select_text};
use crate::settings::Settings;
use crate::settings_dialog::{SettingsView, SettingsViewEvent};
use crate::settings_index::SettingsPage;
use crate::settings_store::{self, SettingsEvent, SettingsStore};
use crate::shell_link::{self, ShellLinkAction};
use crate::sidebar::{Sidebar, SidebarEvent, color_name, tag_color};
use crate::snippet_store::SnippetStore;
use crate::ssh::{SshContext, TypedHop, apply_follow, ssh_follow, ssh_route};
use crate::staged::{discard_drops, discard_title};
use crate::status_bar::{STATUS_HEIGHT, status_bar};
use crate::tab_model::{
    AutoPause, BrowseStarted, CapView, Closing, Expiry, SWITCH_WHILE_RUNNING, SchemaChanged,
    SwitchBlocked, TabModel,
};
use crate::target_pick::{PickGroup, Picked, TargetAsk, pick_target};
use crate::team::{self, TeamEvent, TeamSession};
use crate::team_dialog::{TeamDialog, TeamDialogEvent, TeamDialogMode, TeamField};
use crate::team_view;
use crate::theme::{self, Appearance, CycleAppearance};
use crate::txn::TxnOutcome;
use crate::ui::{self, Icons};
use crate::update_banner;
use crate::updates::{self, UpdatesEvent};
use crate::value_panel::{ValuePanel, ValuePanelEvent};
use crate::workspace_reload::{
    self, DiskBanner, DiskRead, TabDisk, TabVerdict, TomlVerdict, disk_diff, judge_tab, judge_toml,
    labelled_diff,
};

mod left_tabs;
mod replace;
use replace::{OPENING, field_detail, script_text, settle_all};

/// The database a Postgres Test opens when the form names none: every server has it.
const TEST_DATABASE_POSTGRES: &str = crate::connection_dialog::POSTGRES_DATABASE;
/// How long a passed Test waits for the server's database list before offering none.
const TEST_DATABASES_CAP: Duration = Duration::from_secs(5);

// The narrowest the tab area gets before the side panels give way, wide enough for the
// query toolbar's connection, production chip and Run; and the side panels' own minimum.
const MIN_TAB_AREA: Pixels = px(240.);
const PANEL_MIN: Pixels = px(100.);
// The right dock's opening width; a definition gets more, since statements run long.
const DOCK_WIDTH: Pixels = px(320.);
const DEFINITION_DOCK_WIDTH: Pixels = px(480.);

// The one panel the right dock holds, if any.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Dock {
    Closed,
    History,
    Inspector,
    Approvals,
    Definition,
    Value,
}

// The list `list` answers within `cap`, or empty when it fails; `None` once the cap passes,
// so the caller abandons the session the list still holds.
async fn listed_within<E>(
    cap: Duration,
    list: impl Future<Output = Result<Vec<String>, E>>,
) -> Option<Vec<String>> {
    let listed = tokio::time::timeout(cap, list).await.ok()?;
    Some(listed.unwrap_or_default())
}

// One open saved query's read in a reload pass: the tab, what it knew then, what was read.
type TabRead = (WeakEntity<QueryTab>, TabDisk, DiskRead);

/// The secrets a connection form typed: the database password, the client key's passphrase,
/// the SSH password, the SSH key passphrase, each jump host's secrets under its shown login,
/// and the proxy password.
type TypedSecrets = (
    Option<Secret>,
    Option<Secret>,
    Option<Secret>,
    Option<Secret>,
    Vec<TypedHop>,
    Option<Secret>,
);

// What `tab` knows of its saved query now; None for a tab with no file.
fn tab_disk(tab: &Entity<QueryTab>, cx: &App) -> Option<TabDisk> {
    let t = tab.read(cx);
    Some(TabDisk {
        file: t.file()?.to_path_buf(),
        disk: t.disk().map(str::to_owned),
    })
}

// A failed save of the app state is logged, never fatal.
fn save_state(file: &ChangeQueue<SavedState>) {
    if let Err(e) = file.write() {
        eprintln!("dbento: cannot save the app state: {e}");
    }
}

// A name no connection in `ws` has, for testing a connection not yet named.
fn unused_name(ws: &Workspace) -> String {
    let mut name = "unnamed".to_owned();
    let mut n = 1;
    while ws.connection_spec(&name).is_some() {
        n += 1;
        name = format!("unnamed-{n}");
    }
    name
}

// Plans `edit` on `ws` and writes it for the connection dialog, which shows a refusal
// inline: its text, and whether the file changed on disk since load.
fn plan_and_write(ws: &Workspace, edit: &Edit) -> Result<EditPlan, (String, bool)> {
    let plan = plan_edit(ws, edit).map_err(|e| (e.to_string(), false))?;
    plan.apply()
        .map_err(|e| (e.to_string(), matches!(e, WriteError::Changed)))?;
    Ok(plan)
}

// Every APPROVAL_POLL, starting at once, refreshes the pending list, the deadlines of the
// calls waiting on them and this session's grant readings. The refresh has its own task so
// the list and the rail badge stay live while `ask_approvals` waits on an open dialog.
fn poll_approvals(dir: PathBuf, window: &mut Window, cx: &mut Context<Shell>) -> Task<()> {
    cx.spawn_in(window, async move |this, cx| {
        loop {
            let Ok(recheck) = this.update(cx, |shell, _| shell.grants_to_recheck()) else {
                return;
            };
            let read = dir.clone();
            let (pending, deadlines, states) = cx
                .background_executor()
                .spawn(async move {
                    let states: Vec<(usize, GrantState)> = ApprovalStore::open(&read)
                        .map(|store| {
                            recheck
                                .into_iter()
                                .map(|(ix, id)| (ix, store.grant_state(&id)))
                                .collect()
                        })
                        .unwrap_or_default();
                    let pending = pending_requests(&read);
                    // Keyed by filing, so a deadline never lands on another row of the list.
                    let deadlines = pending
                        .iter()
                        .filter_map(|r| {
                            let until = waiting_until(&read, r.id())?;
                            Some(((r.id().to_owned(), r.time()), until))
                        })
                        .collect();
                    (pending, deadlines, states)
                })
                .await;
            let read = this.update(cx, |shell, cx| {
                shell.approvals_read(pending, deadlines, states, cx)
            });
            if read.is_err() {
                return;
            }
            cx.background_executor().timer(APPROVAL_POLL).await;
        }
    })
}

// Every APPROVAL_POLL, starting at once, shows the oldest pending MCP request when no other
// dialog is open, waits for its answer and records it, then looks again without waiting; one
// request is on screen at a time.
// When another window answered first, the dialog closes or the answer loses, and the notice
// shows what won. Any other failed record goes to stderr and the request shows again.
fn ask_approvals(dir: PathBuf, window: &mut Window, cx: &mut Context<Shell>) -> Task<()> {
    cx.spawn_in(window, async move |this, cx| {
        let free = |cx: &mut gpui_kit::AsyncWindowContext| {
            this.update_in(cx, |s, window, cx| {
                !s.closing && !window.has_active_dialog(cx)
            })
        };
        loop {
            match free(cx) {
                // The window is gone.
                Err(_) => return,
                Ok(false) => {}
                Ok(true) => {
                    let read = dir.clone();
                    let shown = cx
                        .background_executor()
                        .spawn(async move { next_pending(&read) })
                        .await;
                    // Another dialog may have opened during the read; then the next poll asks.
                    if let (Some(shown), Ok(true)) = (shown, free(cx)) {
                        let request = shown.request.clone();
                        let deadline = Rc::new(Cell::new(None));
                        let shown_deadline = Rc::clone(&deadline);
                        let shown = Rc::new(RefCell::new(shown));
                        let on_screen = Rc::clone(&shown);
                        // The count reads the same list as the rail badge, so the two agree.
                        let Ok(asked) = this.update_in(cx, |_, window, cx| {
                            let shell = cx.weak_entity();
                            let queued = move |cx: &App| {
                                shell
                                    .upgrade()
                                    .map_or(0, |s| s.read(cx).approvals_pending())
                            };
                            ask_approval(on_screen, queued, shown_deadline, window, cx)
                        }) else {
                            return;
                        };
                        let rereading = reread_shown(dir.clone(), Rc::clone(&shown), cx);
                        let bg = cx.background_executor().clone();
                        let answer = std::pin::pin!(asked.answer.recv());
                        let gone = std::pin::pin!(watch_shown(
                            dir.clone(),
                            request.clone(),
                            deadline,
                            cx.clone()
                        ));
                        let answered = match select(answer, gone).await {
                            Either::Left((answer, _)) => answer.ok(),
                            Either::Right(_) => {
                                let verdict = read_verdict(&dir, &request, &bg).await;
                                // The dialog closes before the read below, which can take a while.
                                let _ = this.update_in(cx, |shell, window, cx| {
                                    asked.close(window, cx);
                                    if verdict == Verdict::Withdrawn {
                                        shell.approvals_no_response(request.clone(), cx);
                                    }
                                });
                                let last = shown.borrow().standing();
                                let standing =
                                    standing_for(verdict, &dir, &request, last, &bg).await;
                                let _ = this.update_in(cx, |_, window, cx| {
                                    let notice = answered_elsewhere_notice(verdict, standing);
                                    ui::notice(window, cx, notice);
                                });
                                None
                            }
                        };
                        drop(rereading);
                        if let Some(answered) = answered {
                            let last = shown.borrow().standing();
                            record_answer(&this, &dir, request, answered, last, cx).await;
                        }
                        continue;
                    }
                }
            }
            cx.background_executor().timer(APPROVAL_POLL).await;
        }
    })
}

// Shows each unknown SSH host key the gate asks about, one dialog at a time, and writes a
// trusted key off the UI thread. Without a state folder it declines unasked; a gone window
// ends the loop, which unregisters the handler.
fn serve_host_keys(ssh: &SshContext, window: &mut Window, cx: &mut Context<Shell>) -> Task<()> {
    let prompts = ssh.gate.prompts();
    let (gate, state) = (Arc::clone(&ssh.gate), ssh.state.clone());
    cx.spawn_in(window, async move |this, cx| {
        serve_prompts(prompts, gate, async |p: &HostKeyPrompt<HostKey>| {
            let Some(state) = state.clone() else {
                return Some(HostKeyAnswer::Declined);
            };
            let spec = host_key_ask(
                &p.connection,
                &p.host,
                p.port,
                &p.fingerprint,
                &p.via,
                p.proxy_command.as_deref(),
            );
            let reply = this
                .update_in(cx, |_, window, cx| ask(spec, window, cx))
                .ok()?;
            if reply.recv().await != Ok(1) {
                return Some(HostKeyAnswer::Declined);
            }
            // The key written is the one whose fingerprint the dialog showed.
            let key = p.key.clone();
            let written = cx
                .background_executor()
                .spawn(async move { trust_host_key(&state, &key) })
                .await;
            match written {
                Ok(()) => Some(HostKeyAnswer::Trusted),
                Err(e) => {
                    let _ = this.update_in(cx, |_, window, cx| {
                        show_error("Host key not saved", e.to_string(), window, cx)
                    });
                    Some(HostKeyAnswer::Declined)
                }
            }
        })
        .await
    })
}

// Shows each SSH server question, one modal at a time in the order asked. A connect that
// gave up drops the modal's future, and its guard redraws the window so the modal sees its
// asker gone and closes. A gone window ends the loop, which unregisters the handler.
fn serve_ssh_prompts(ssh: &SshContext, window: &mut Window, cx: &mut Context<Shell>) -> Task<()> {
    struct Redraw(gpui_kit::AsyncWindowContext);
    impl Drop for Redraw {
        fn drop(&mut self) {
            let _ = self.0.update(|window, _| window.refresh());
        }
    }
    let jobs = ssh.prompts.jobs();
    cx.spawn_in(window, async move |this, cx| {
        crate::ssh_prompt::serve_ssh_prompts(jobs, async |r: &dbento_core::SshPromptRequest| {
            let _redraw = Redraw(cx.clone());
            let reply = this
                .update_in(cx, |_, window, cx| {
                    crate::ssh_prompt::ask_ssh_prompt(r, window, cx)
                })
                .ok()?;
            reply.recv().await.ok().flatten()
        })
        .await
    })
}

// Records this window's answer to the filing on screen. One that lost to another window shows the
// winner, one that lost to the AI giving up says it came too late, and any other failure goes to
// stderr. `last` is where the dialog last saw the connection stand.
async fn record_answer(
    this: &WeakEntity<Shell>,
    dir: &Path,
    request: ApprovalRequest,
    answered: Answer,
    last: Standing,
    cx: &mut gpui_kit::AsyncWindowContext,
) {
    let bg = cx.background_executor().clone();
    let (store_dir, shown) = (dir.to_path_buf(), request.clone());
    let Answer { decision, reason } = answered;
    let reason_given = reason.is_some();
    let recorded = bg
        .spawn(async move {
            ApprovalStore::open(&store_dir)
                .and_then(|s| s.decide_request(&shown, decision, reason.as_deref()))
        })
        .await;
    match recorded {
        Ok(()) => {
            // The list takes the answer at once; only the notice waits for the reading.
            let _ = this.update_in(cx, |shell, _, cx| {
                shell.approvals_decided(request.clone(), decision, cx);
            });
            let notice = match decision {
                Decision::Approve => approved_notice(standing_now(dir, &request, last, &bg).await),
                Decision::Deny => denied_notice(reason_given),
                _ => return,
            };
            let _ = this.update_in(cx, |_, window, cx| ui::notice(window, cx, notice));
        }
        // The first answer stands; this window shows it instead of its own.
        Err(ApprovalError::NotPending { .. }) => {
            let verdict = read_verdict(dir, &request, &bg).await;
            let standing = standing_for(verdict, dir, &request, last, &bg).await;
            let _ = this.update_in(cx, |shell, window, cx| {
                if verdict == Verdict::Withdrawn {
                    shell.approvals_no_response(request, cx);
                    ui::notice(window, cx, too_late_notice());
                } else {
                    ui::notice(window, cx, answered_elsewhere_notice(verdict, standing));
                }
            });
        }
        Err(e) => eprintln!("dbento: cannot record an approval: {e}"),
    }
}

// Watches the filing on screen each APPROVAL_POLL. It resolves once the filing is no longer
// pending, even when a newer filing of the same call took its place; an unreadable folder keeps
// waiting. Each reading of a waiting call's deadline replaces the dialog's, while a reading of
// none keeps the last one, so a passed deadline stays closing rather than freeing the answers.
async fn watch_shown(
    dir: PathBuf,
    request: ApprovalRequest,
    deadline: Rc<Cell<Option<SystemTime>>>,
    mut cx: gpui_kit::AsyncWindowContext,
) {
    let bg = cx.background_executor().clone();
    loop {
        bg.timer(APPROVAL_POLL).await;
        let (dir, request) = (dir.clone(), request.clone());
        let (pending, until) = bg
            .spawn(async move {
                let until = waiting_until(&dir, request.id());
                (still_pending(&dir, &request), until)
            })
            .await;
        if pending == Some(false) {
            return;
        }
        if until.is_some() {
            deadline.set(until);
        }
        // The countdown is painted from the clock, so it moves only when the window redraws.
        if deadline.get().is_some() {
            let _ = cx.update(|window, _| window.refresh());
        }
    }
}

// Reads the request on screen again each APPROVAL_POLL while the task is held; an unreadable
// folder keeps the last reading. Its own task, since a stat on a hung network path must stop
// neither the countdown nor the dialog closing on another window's answer.
fn reread_shown(
    dir: PathBuf,
    shown: Rc<RefCell<Shown>>,
    cx: &gpui_kit::AsyncWindowContext,
) -> Task<()> {
    cx.spawn(async move |cx| {
        let bg = cx.background_executor().clone();
        loop {
            bg.timer(APPROVAL_POLL).await;
            let (dir, request) = (dir.clone(), shown.borrow().request.clone());
            let read = bg.spawn(async move { read_again(&dir, request) }).await;
            let Some(read) = read.filter(|read| *read != *shown.borrow()) else {
                continue;
            };
            shown.replace(read);
            if cx.update(|window, _| window.refresh()).is_err() {
                return;
            }
        }
    })
}

// The stored winner of `request`, read off the main thread.
async fn read_verdict(
    dir: &Path,
    request: &ApprovalRequest,
    bg: &BackgroundExecutor,
) -> dbento_core::Verdict {
    let (dir, request) = (dir.to_path_buf(), request.clone());
    bg.spawn(async move { verdict_of(&dir, &request) }).await
}

// How long a notice waits to learn where the connection stands now. A path that hangs must hold
// up neither the notice nor the next request.
const STANDING_CAP: Duration = Duration::from_secs(1);

// Where `request`'s connection stands now, read again since the click can be a whole poll newer
// than the dialog's last reading; that `last` one when the read fails or hangs.
async fn standing_now(
    dir: &Path,
    request: &ApprovalRequest,
    last: Standing,
    bg: &BackgroundExecutor,
) -> Standing {
    let (dir, request) = (dir.to_path_buf(), request.clone());
    let read = bg.spawn(async move { read_again(&dir, request) });
    standing_after(read, bg.timer(STANDING_CAP), last).await
}

// `standing_now` for an approval; any other verdict says nothing about the connection.
async fn standing_for(
    verdict: Verdict,
    dir: &Path,
    request: &ApprovalRequest,
    last: Standing,
    bg: &BackgroundExecutor,
) -> Standing {
    if verdict == Verdict::Approved {
        standing_now(dir, request, last, bg).await
    } else {
        last
    }
}

// One answer of this session. `tentative` marks a first Expired reading not yet shown.
struct SessionDecision {
    decided: Decided,
    tentative: bool,
}

/// The notice a file session shows in place of a connection or folder edit.
pub const FILE_EDIT_REFUSED: &str =
    "This file is not in a workspace, so its connection cannot be changed.";
/// The notice for a pick from a list that another workspace has replaced.
pub const STALE_LIST: &str =
    "This list was for a workspace that is no longer open. Open it again and pick there.";
/// The notice for an answer in a dialog that another workspace has replaced.
pub const STALE_DIALOG: &str =
    "This dialog was for a workspace that is no longer open, so nothing was changed.";
/// The notice a file session shows in place of a reload.
pub const FILE_RELOAD_REFUSED: &str =
    "This file is not in a workspace, so there is no dbento.toml to reload.";

/// How long a window close waits for its sessions to close before closing anyway.
pub const QUIT_CAP: Duration = Duration::from_secs(12);

/// How long the transaction question waits for its Commit or Roll back before giving up;
/// a quit's bound, so it matches `QUIT_CAP`.
pub const TXN_END_CAP: Duration = QUIT_CAP;

// The transaction question's action for a quit, whose Roll back may close without an answer.
const QUIT_ACTION: &str = "Closing Dbento";

/// The most database sessions opening a workspace may start; the rest connect on first Run.
pub const PRECONNECT_CAP: usize = 4;

/// Waits for `sessions` or `cap`, whichever ends first; true when the cap fired first.
pub async fn wait_capped(
    sessions: impl Future<Output = ()>,
    cap: impl Future<Output = ()>,
) -> bool {
    let sessions = std::pin::pin!(sessions);
    let cap = std::pin::pin!(cap);
    matches!(select(sessions, cap).await, Either::Right(_))
}

// Where an opened workspace came from, which decides how it is remembered.
enum Source {
    Folder(PathBuf),
    File(OpenFile),
}

/// A database file open on its own, in place of a workspace folder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenFile {
    /// The file's canonical path.
    pub path: PathBuf,
    /// What the file holds.
    pub kind: FileKind,
    /// Whether its connection opens read-write.
    pub writable: bool,
}

/// The notice when a file remembered writable opens read-only this time, and `why`.
pub fn reopened_read_only(file_name: &str, why: &str) -> String {
    format!("{file_name} opened read-only: {why}")
}

/// How many of a script's first lines the target picker previews.
const SCRIPT_PREVIEW_LINES: usize = 6;

/// The notice when the connection picked for a script left its workspace before the pick.
pub fn script_target_gone(conn: &str) -> String {
    format!("{conn} is no longer in the workspace, so the script was not opened")
}

/// The notice when a connection of `workspace` already opens the file being added, as `name`.
pub fn already_in(workspace: &Path, name: &str) -> String {
    let shown = dunce::simplified(workspace).display();
    format!("Already in {shown} as {name}")
}

// `file` as dbento.toml records it for workspace folder `dir`: under `dir`, relative with `/`
// between components so the shared file reads the same on every platform; else absolute with
// native separators and without the Windows verbatim prefix canonical paths carry.
fn toml_path(dir: &Path, file: &Path) -> String {
    match file.strip_prefix(dir) {
        Ok(rel) => (rel.components())
            .map(|c| c.as_os_str().to_string_lossy())
            .collect::<Vec<_>>()
            .join("/"),
        Err(_) => dunce::simplified(file).to_string_lossy().into_owned(),
    }
}

// `base`, or the first of `base-2`, `base-3`… that `ws` does not declare.
fn free_name(ws: &Workspace, base: &str) -> String {
    let numbered = (2..).map(|n| format!("{base}-{n}"));
    (std::iter::once(base.to_owned()).chain(numbered))
        .find(|n| ws.declared(n).is_none())
        .unwrap_or_else(|| base.to_owned())
}

// Where a picked script opens: a database file, or a connection of a workspace folder.
#[derive(Clone)]
enum ScriptTarget {
    File(PathBuf),
    Connection { workspace: PathBuf, conn: String },
}

// Each of `folders` that opens as a workspace, with its SQL connections' names; a folder
// that fails to open or has none is left out. Reads the disk, so it runs off the UI thread.
fn sql_connections_of(folders: Vec<PathBuf>) -> Vec<(PathBuf, Vec<String>)> {
    (folders.into_iter())
        .filter_map(|dir| {
            let ws = Workspace::open(&dir).ok()?;
            let conns: Vec<String> = (ws.connections().iter())
                .filter(|c| c.engine().capabilities().language == QueryLanguage::Sql)
                .map(|c| c.name().to_owned())
                .collect();
            (!conns.is_empty()).then_some((dir, conns))
        })
        .collect()
}

// `script`'s path relative to workspace folder `dir` when it lies under its `queries/`,
// both compared canonical; None otherwise.
fn saved_query_rel(dir: &Path, script: &Path) -> Option<PathBuf> {
    let dir = std::fs::canonicalize(dir).ok()?;
    let rel = script.strip_prefix(dir).ok()?;
    rel.starts_with("queries").then(|| rel.to_path_buf())
}

/// The welcome error when the target picker for script `name` is cancelled.
pub fn not_opened(name: &str) -> String {
    format!("{name} was not opened: no target picked")
}

/// The root view of the main window.
pub struct Shell {
    services: Services,
    // Every tab records its ended statements here.
    history_log: Entity<HistoryLog>,
    // The panel the right dock shows; only history, the inspector and the value panel are saved.
    dock: Dock,
    // The open workspace's history dock.
    history_panel: Option<Entity<HistoryPanel>>,
    // The row inspector; it follows the active tab whether shown or not.
    inspector: Entity<Inspector>,
    // The value panel, shown in the dock or not.
    value_panel: Entity<ValuePanel>,
    _value_panel_events: Subscription,
    // The sidebar, tab area and dock split; its sizes are what the close saves.
    split: Entity<ResizableState>,
    // The opening width of the dock last drawn, so a switch to a dock of another width starts
    // that dock at its own width rather than the one it replaced.
    dock_width: Option<Pixels>,
    // The saved layout the panels and every new tab start from.
    sidebar_width: Option<f32>,
    editor_height: Option<f32>,
    // The welcome view's recent workspaces, newest first, each with whether it was missing.
    recent: Vec<(PathBuf, bool)>,
    // The welcome view's recent database files, newest first, each with whether it was missing.
    recent_files: Vec<(RecentFile, bool)>,
    // The state file as read at start plus this shell's changes since, which also wait in
    // `state_file` for a write; `saving` says a writer is running.
    saved: SavedState,
    saving: bool,
    state_file: Arc<ChangeQueue<SavedState>>,
    // Tables opened in the open workspace, newest first, for the palette.
    recent_tables: Vec<TableRef>,
    requested: Option<PathBuf>,
    workspace: Option<Arc<Workspace>>,
    // Set while the workspace is a database file's own, which has no folder behind it.
    file: Option<OpenFile>,
    // An unlock is waiting on the file's sessions to close and its write probe.
    unlocking: bool,
    // The installed workspace's connection list as the session keeps it, computed once per install.
    seen: Option<String>,
    // The pre-upgrade connection list frozen at open, until a migration pass clears it.
    legacy_baseline: Option<String>,
    // The open's legacy password pass while it runs, shared so a keychain reader can await it.
    migration: Option<Shared<Task<()>>>,
    sidebar: Option<Entity<Sidebar>>,
    tabs: Vec<Entity<QueryTab>>,
    // Per tab, index for index: the model observation the status bar follows, the tab's own
    // events, and the browse changes that re-save the session.
    tab_observes: Vec<[Subscription; 5]>,
    // Every tab's results are charged here, and the total last seen, so a fall wakes the tabs
    // paused at the total cap.
    ledger: ResultLedger,
    ledger_seen: u64,
    // Falls of the ledger, debounced into calls of the services' memory release, and whether a
    // task is already driving them.
    trimmer: Trimmer,
    trim_driving: bool,
    active: Option<usize>,
    // The tabs in most-recently-used order for Ctrl+Tab, and the keystroke watch that ends a
    // walk when any other key is pressed.
    tab_recency: Recent<EntityId>,
    _walk_keys: Subscription,
    error: Option<String>,
    appearance: Appearance,
    // A window close is waiting on the sessions; the next close request goes through.
    closing: bool,
    // Sessions of closed tabs, each drained off the main thread until it ends; a window close
    // waits for the unfinished ones too, taking their tasks but leaving the flags counted.
    closings: Vec<(Arc<AtomicBool>, Option<Task<()>>)>,
    // The window's object downloads, which outlive the tabs that started them.
    downloads: Entity<Downloads>,
    // The folder the last download went to, where the next save dialog opens.
    last_download_dir: Option<PathBuf>,
    // Stands in for the platform downloads folder when set, so a test reads no user folder.
    download_folder: Option<PathBuf>,
    _downloads_notify: Subscription,
    // The open import dialog, held weakly: the dialog owns its view, so closing it drops the form.
    import_dialog: Option<WeakEntity<ImportDialog>>,
    // The open New index dialog, held weakly for the same reason.
    new_index_dialog: Option<WeakEntity<NewIndexDialog>>,
    // The open workspace's team sync, when the folder is bound and team mode is installed,
    // and the observation that redraws the window when its status changes.
    team: Option<(Entity<TeamSession>, [Subscription; 2])>,
    // A discard question (window close, tab close, switch, disconnect) is on screen, so no
    // second one stacks on it; `close_confirmed` records Close on the window close question.
    asking: Option<Question>,
    questions: u64,
    // The transaction question is on screen or its Commit / Roll back is still ending.
    txn_asking: bool,
    // The quit's Roll back is still ending, so a second close request closes at once.
    txn_quit_rollback: bool,
    // The next close request skips the transaction question; closing rolls back instead.
    txn_waived: bool,
    // The file the operating system asked to open, waiting on the question whose serial is
    // `os_open_question`; a later request while that question is up replaces the path.
    os_open_pending: Option<PathBuf>,
    os_open_question: Option<u64>,
    close_confirmed: bool,
    // Tabs are being reopened from the saved session, which is saved once at the end.
    restoring: bool,
    // The next "Query N" for an untitled tab; numbers are never reused within a session.
    next_query: usize,
    // The open workspace's saved tabs whose connection is gone, carried by every session save.
    left_out: Vec<LeftOutTab>,
    // The explorer's selection serial as the last tab activation left it, so `new_tab` can
    // tell a selection the user made since.
    activated_serial: u64,
    // The tab handle last right-clicked, which the strip's one context menu acts on.
    tab_menu_target: Option<usize>,
    // The tab menu is open; tab tooltips are off while it is.
    tab_menu_open: bool,
    // The start column's collapse, as the query toolbar's: level 1 drops the key chips and
    // truncates the labels; `start_needed` is the width the full rows needed.
    start_level: usize,
    start_needed: [Option<Pixels>; 1],
    // The tab strip's sideways scroll, so the active tab can be brought into view.
    tab_scroll: ScrollHandle,
    // The strip's width at the last frame; a change re-scrolls the active tab into view.
    tab_bar_width: Rc<Cell<Option<Pixels>>>,
    // The root's focus, so window-wide actions reach the shell from any view.
    focus: FocusHandle,
    _os_appearance: Subscription,
    // The settings store; `appearance` mirrors its choice and its save failures become toasts.
    settings: Entity<SettingsStore>,
    _settings_events: [Subscription; 2],
    // The update banner's redraws and the manual check's toast; empty without an updater.
    _update_events: Vec<Subscription>,
    _sidebar_events: Option<Subscription>,
    // The foot reads the sidebar's link, so its changes redraw the shell.
    _sidebar_notify: Option<Subscription>,
    _history_events: Option<Subscription>,
    _inspector_events: Subscription,
    // The open connection dialog's form and its event subscription.
    connection_form: Option<(Entity<ConnectionForm>, Subscription)>,
    // The open Settings dialog's view and its Close subscription.
    settings_view: Option<(Entity<SettingsView>, Subscription)>,
    // The open team sign-in and join dialog and its event subscription.
    team_dialog: Option<(Entity<TeamDialog>, Subscription)>,
    // The workspace the open form was built on; Save refuses once another is installed.
    form_base: Option<Arc<Workspace>>,
    // The running Test connection; dropping it abandons the attempt.
    connection_test: Option<Task<()>>,
    // MCP requests waiting for an answer, as the approvals poll last read them.
    approvals_waiting: Vec<ApprovalRequest>,
    // When the AI calls waiting on those requests give up, keyed by filing (id and time).
    approvals_deadlines: HashMap<(String, SystemTime), SystemTime>,
    // This session's recorded answers, newest first, and the dock panel that lists both.
    approvals_decided: Vec<SessionDecision>,
    approvals_panel: Entity<ApprovalsPanel>,
    // The definition dock's panel, never saved as the open dock.
    definition_panel: Entity<DefinitionPanel>,
    _definition_events: Subscription,
    // Listens for the approvals panel's close X.
    _approvals_panel_events: Subscription,
    // The approvals poll, alive as long as the window.
    _approvals: Task<()>,
    _approval_asks: Task<()>,
    // The host-key prompt loop; it owns the gate's handler, so it unregisters with the shell.
    _host_keys: Task<()>,
    // The SSH question loop; it owns the prompt queue's handler, so it unregisters with the shell.
    _ssh_prompts: Task<()>,
    // The open workspace's watcher and the task that hands its events to the shell; each
    // workspace opened bumps the generation, so a previous watcher's late events are dropped.
    watch: Option<(WorkspaceWatcher, Task<()>)>,
    watch_generation: u64,
    // Why watching could not start or stopped, while it stays off.
    watch_problem: Option<String>,
    // Why the last read of dbento.toml could not be installed, until a good read or Same.
    toml_problem: Option<String>,
    // A reload is reading; `reload_again` asks for one more pass once it ends.
    reload_running: bool,
    reload_again: bool,
    reloads_run: u64,
    // The snippets every tab's editor offers.
    snippet_store: Entity<SnippetStore>,
    // A snippet load is reading; `snippets_again` asks for one more once it ends.
    snippets_loading: bool,
    snippets_again: bool,
    // Why changes in `snippets/` go unnoticed, while they do.
    snippets_watch_problem: Option<String>,
}

impl Shell {
    /// A shell over `services` and the app state `saved` as read from its file, in the
    /// `appearance` choice, opening `target` (a workspace folder or a database file) when
    /// given, with the history panel showing when `history_open`. Under System the theme
    /// follows later OS appearance changes.
    pub fn new(
        services: Services,
        saved: SavedState,
        target: Option<Target>,
        appearance: Appearance,
        history_open: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus = cx.focus_handle();
        window.focus(&focus, cx);
        // An installed store wins over the seed; without one (bench) an in-memory store is made.
        let settings = settings_store::ensure(appearance, cx);
        let appearance = settings.read(cx).get().appearance;
        theme::apply(appearance, window.appearance(), window, cx);
        let settings_events = [
            cx.observe_in(&settings, window, |this, store, window, cx| {
                let appearance = store.read(cx).get().appearance;
                if this.appearance != appearance {
                    this.appearance = appearance;
                    theme::apply(appearance, window.appearance(), window, cx);
                    cx.notify();
                }
                // Every open tab follows the switch; a notify makes its grid re-ask `has_more`.
                // The lifetime only shapes the next run, so it needs no notify; a changed total
                // cap does, since a paused footer may now load or name a new figure.
                let on = store.read(cx).get().load_on_scroll;
                let life = store.read(cx).get().stream_life();
                let cap = store.read(cx).get().results_memory_cap();
                // Compared before it is set: the tabs share the ledger's cap, so once it is
                // stored none of them could tell that it changed.
                let cap_changed = this.ledger.cap() != cap;
                this.ledger.set_cap(cap);
                let models: Vec<_> = this
                    .tabs
                    .iter()
                    .map(|t| t.read(cx).model().clone())
                    .collect();
                for model in models {
                    model.update(cx, |m, cx| {
                        m.set_stream_lifetime(life);
                        let mut changed = cap_changed;
                        if m.load_on_scroll_enabled() != on {
                            m.set_load_on_scroll(on);
                            changed = true;
                        }
                        if changed {
                            cx.notify();
                        }
                    });
                }
            }),
            cx.subscribe_in(&settings, window, |_, _, event, window, cx| match event {
                SettingsEvent::SaveFailed(error) => ui::notice(
                    window,
                    cx,
                    ui::Notice {
                        text: format!(
                            "settings.json could not be saved ({error}); changes last until quit"
                        ),
                        kind: ui::NoticeKind::Warning,
                    },
                ),
            }),
        ];
        let update_events = updates::global(cx)
            .map(|u| {
                vec![
                    cx.observe(&u, |_, _, cx| cx.notify()),
                    // Open Settings shows the report under Check now, so a toast would repeat
                    // it; whether Settings is open is decided when the report lands.
                    cx.subscribe_in(&u, window, |this, _, event, window, cx| match event {
                        UpdatesEvent::Reported(report) => {
                            if this.settings_view.is_none() {
                                ui::notice(window, cx, updates::report_notice(report))
                            }
                        }
                    }),
                ]
            })
            .unwrap_or_default();
        let os_appearance = cx.observe_window_appearance(window, |this, window, cx| {
            theme::apply(this.appearance, window.appearance(), window, cx);
        });
        let history_log = cx.new(|_| HistoryLog::new(services.paths.history.clone()));
        let state_file = Arc::new(ChangeQueue::new(services.paths.state.clone()));
        let approvals = poll_approvals(services.paths.approvals.clone(), window, cx);
        let approval_asks = ask_approvals(services.paths.approvals.clone(), window, cx);
        let host_keys = serve_host_keys(&services.ssh, window, cx);
        let ssh_prompts = serve_ssh_prompts(&services.ssh, window, cx);
        let inspector = cx.new(|cx| Inspector::new(window, cx));
        let inspector_events =
            cx.subscribe_in(
                &inspector,
                window,
                |this, _, event, window, cx| match event {
                    InspectorEvent::Close => this.toggle_inspector(cx),
                    InspectorEvent::Follow {
                        connection,
                        relation,
                        filter,
                    } => {
                        this.open_filtered(connection, relation, filter.clone(), window, cx);
                    }
                },
            );
        let definition_panel = cx.new(DefinitionPanel::new);
        let definition_events = cx.subscribe_in(
            &definition_panel,
            window,
            |this, _, event, window, cx| match event {
                DefinitionPanelEvent::Reload { connection, object } => {
                    this.view_definition(connection, object.clone(), window, cx)
                }
                DefinitionPanelEvent::OpenInTab { connection, sql } => {
                    this.open_sql(connection, sql, window, cx);
                }
                DefinitionPanelEvent::Close => this.set_dock(Dock::Closed, cx),
            },
        );
        let approvals_panel = cx.new(ApprovalsPanel::new);
        // Same path as the rail toggle, so the X and the rail close the dock alike.
        let approvals_events = cx.subscribe(&approvals_panel, |this, _, event, cx| match event {
            ApprovalsPanelEvent::Close => {
                if this.dock == Dock::Approvals {
                    this.toggle_approvals(cx);
                }
            }
        });
        // History wins over the inspector, and both over the value panel, as the saved state reads.
        let dock = if history_open {
            Dock::History
        } else if saved.inspector_open {
            Dock::Inspector
        } else if saved.value_panel_open {
            Dock::Value
        } else {
            Dock::Closed
        };
        let value_panel = cx.new(|cx| {
            let mut panel = ValuePanel::new(cx);
            panel.set_open(dock == Dock::Value, cx);
            panel
        });
        // The X goes the rail's way, so it is saved alike.
        let value_panel_events = cx.subscribe(&value_panel, |this, _, event, cx| match event {
            ValuePanelEvent::Close => {
                if this.dock == Dock::Value {
                    this.toggle_value_panel(cx);
                }
            }
        });
        // A walk ends on releasing Ctrl, and on any keystroke other than its own steps.
        let walk_keys = cx.observe_keystrokes(|this: &mut Shell, e, _, _| {
            let step = e.action.as_ref().is_some_and(|a| {
                a.name() == RecentTabBack.name() || a.name() == RecentTabForward.name()
            });
            if !step {
                this.tab_recency.commit();
            }
        });
        let downloads = cx.new(|_| Downloads::new());
        let downloads_notify = cx.observe(&downloads, |_, _, cx| cx.notify());
        let mut shell = Shell {
            downloads,
            last_download_dir: None,
            download_folder: None,
            _downloads_notify: downloads_notify,
            import_dialog: None,
            new_index_dialog: None,
            services,
            history_log,
            dock,
            history_panel: None,
            inspector,
            value_panel,
            _value_panel_events: value_panel_events,
            split: cx.new(|_| ResizableState::default()),
            dock_width: None,
            sidebar_width: saved.sidebar_width,
            editor_height: saved.editor_height,
            recent: recent_status(&saved.recent_workspaces),
            recent_files: recent_file_status(&saved.recent_files),
            state_file,
            saved,
            saving: false,
            recent_tables: Vec::new(),
            requested: match &target {
                Some(Target::Workspace(dir)) => Some(dir.clone()),
                Some(Target::File(_)) | None => None,
            },
            workspace: None,
            file: None,
            seen: None,
            legacy_baseline: None,
            migration: None,
            sidebar: None,
            tabs: Vec::new(),
            tab_observes: Vec::new(),
            ledger: ResultLedger::new(),
            ledger_seen: 0,
            trimmer: Trimmer::new(),
            trim_driving: false,
            active: None,
            tab_recency: Recent::default(),
            _walk_keys: walk_keys,
            error: None,
            appearance,
            closing: false,
            closings: Vec::new(),
            unlocking: false,
            team: None,
            asking: None,
            questions: 0,
            txn_asking: false,
            txn_quit_rollback: false,
            txn_waived: false,
            os_open_pending: None,
            os_open_question: None,
            close_confirmed: false,
            restoring: false,
            next_query: 1,
            left_out: Vec::new(),
            activated_serial: 0,
            tab_menu_target: None,
            tab_menu_open: false,
            start_level: 0,
            start_needed: [None],
            tab_scroll: ScrollHandle::new(),
            tab_bar_width: Rc::default(),
            focus,
            _os_appearance: os_appearance,
            settings,
            _settings_events: settings_events,
            _update_events: update_events,
            _sidebar_events: None,
            _sidebar_notify: None,
            _history_events: None,
            _inspector_events: inspector_events,
            connection_form: None,
            settings_view: None,
            team_dialog: None,
            form_base: None,
            connection_test: None,
            approvals_waiting: Vec::new(),
            approvals_deadlines: HashMap::new(),
            approvals_decided: Vec::new(),
            approvals_panel,
            _approvals_panel_events: approvals_events,
            definition_panel,
            _definition_events: definition_events,
            _approvals: approvals,
            _approval_asks: approval_asks,
            _host_keys: host_keys,
            _ssh_prompts: ssh_prompts,
            watch: None,
            watch_generation: 0,
            watch_problem: None,
            toml_problem: None,
            reload_running: false,
            reload_again: false,
            reloads_run: 0,
            snippet_store: cx.new(|_| SnippetStore::new()),
            snippets_loading: false,
            snippets_again: false,
            snippets_watch_problem: None,
        };
        // The OS close goes through `request_close`; a shell already gone lets it close.
        let this = cx.weak_entity();
        window.on_window_should_close(cx, move |window, cx| {
            this.update(cx, |shell, cx| shell.request_close(window, cx))
                .unwrap_or(true)
        });
        match target {
            Some(Target::Workspace(dir)) => shell.open_workspace(dir, window, cx),
            Some(Target::File(path)) => shell.open_file(path, window, cx),
            None => {}
        }
        shell
    }

    /// Whether the window may close now. Every tab's draft is written first; when any cannot
    /// be, it asks, answering false; Close then continues below, Keep open cancels. The first
    /// request with tabs, a catalog session or a running download closes them all, shows
    /// "closing sessions" when there is a tab, answers false, and removes the window once every
    /// closing resolves or `QUIT_CAP` passes. With neither, or on a second request, it answers true. Another
    /// discard question on screen is withdrawn as if answered Keep; while its own question is
    /// on screen it answers false and asks nothing.
    pub fn request_close(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.closing {
            self.flush_saved();
            return true;
        }
        match self.asking.take() {
            Some(q) if q.window_close => {
                self.asking = Some(q);
                return false;
            }
            Some(q) => q.dialog.close(window, cx),
            None => {}
        }
        // Open transactions are settled before anything else is asked; the close then starts
        // over. A quit already rolling back goes on, since closing a session rolls it back.
        let waived = std::mem::take(&mut self.txn_waived) || self.txn_quit_rollback;
        let open = open_txns(self.tabs.iter(), cx);
        if !waived && !open.is_empty() {
            self.ask_txn(open, QUIT_ACTION, window, cx, |shell, window, cx| {
                shell.title_close(window, cx)
            });
            return false;
        }
        if !self.close_confirmed {
            let fields = settle_all(self.tabs.iter(), window, cx);
            let lost = self.flush_drafts(cx);
            let staged = self.staged_total(cx);
            let running = running_titles(self.tabs.iter(), cx);
            let fetching = self.downloads.read(cx).running();
            let drafts = self.value_panel.read(cx).drafts_total();
            let typed = lost + staged + drafts + fields;
            if typed > 0 || !running.is_empty() || !fetching.is_empty() {
                self.ask_close(
                    lost, staged, drafts, fields, &running, &fetching, window, cx,
                );
                return false;
            }
        }
        self.save_layout(window, cx);
        self.flush_saved();
        // The window waits for the sync's last push like it waits for the sessions.
        self.stop_team(cx);
        // What was typed goes with its dialog, and so does all above it: the window may still be
        // drawn for a while, and nobody would clear what is typed into it then.
        let form = self.drop_connection_form(window, cx);
        if self.drop_team_dialog(window, cx) || form {
            window.close_all_dialogs(cx);
        }
        let catalogs = self
            .sidebar
            .as_ref()
            .map(|s| s.update(cx, |s, _| s.close_catalogs()))
            .unwrap_or_default();
        let fetching = !self.downloads.read(cx).running().is_empty();
        let downloads = self.downloads.update(cx, |d, cx| d.close_all(cx));
        if self.tabs.is_empty() && catalogs.is_empty() && self.pending_closings() == 0 && !fetching
        {
            return true;
        }
        self.closing = true;
        // The tabs stay on screen so the status bar can say what the window waits for.
        let tabs: Vec<Closing> = self
            .tabs
            .iter()
            .map(|tab| {
                let model = tab.read(cx).model().clone();
                model.update(cx, |m, cx| m.close(cx))
            })
            .collect();
        let earlier: Vec<Task<()>> = self
            .closings
            .iter_mut()
            .filter_map(|(_, task)| task.take())
            .collect();
        let sessions = async move {
            let catalogs = join_all(catalogs.into_iter().map(CatalogClosing::wait));
            let tabs = join_all(tabs.into_iter().map(Closing::wait));
            let sessions = join(join(tabs, catalogs), join_all(earlier));
            drop(join(sessions, downloads.wait()).await);
        };
        // The cap bounds the wait whatever a session does, so a quit never hangs.
        let cap = cx.background_executor().timer(QUIT_CAP);
        cx.spawn_in(window, async move |this, cx| {
            if wait_capped(sessions, cap).await {
                eprintln!(
                    "dbento: sessions still closing after {} s; closing the window anyway",
                    QUIT_CAP.as_secs()
                );
            }
            let _ = this.update(cx, |shell, _| shell.flush_saved());
            let _ = cx.update(|window, _| window.remove_window());
        })
        .detach();
        cx.notify();
        false
    }

    // Asks in one question whether closing the window may discard `staged` edits, `drafts` value
    // panel drafts, the text of `fields` open fields and the SQL of `lost` tabs whose drafts could
    // not be written, and cancel the statements of the `running` tabs. Close takes the title bar's
    // path, so the bounded shutdown runs exactly as for an unedited window.
    #[allow(clippy::too_many_arguments)] // one count per kind of loss the question names
    fn ask_close(
        &mut self,
        lost: usize,
        staged: usize,
        drafts: usize,
        fields: usize,
        running: &[String],
        downloads: &[String],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (title, go, mut parts) = match staged {
            0 => ("Close Dbento?".to_owned(), "Close", Vec::new()),
            n => (
                discard_title(n),
                "Discard",
                vec![discard_drops("Closing Dbento", n)],
            ),
        };
        parts.extend(draft_detail("Closing Dbento", drafts));
        parts.extend(field_detail("Closing Dbento", fields));
        parts.extend((lost > 0).then(|| lost_detail(lost)));
        parts.extend(running_detail("Closing Dbento", running));
        parts.extend(download_detail("Closing Dbento", downloads));
        let detail = parts.join(" ");
        self.ask_once(
            title,
            detail,
            Answers {
                keep: "Keep open",
                go,
            },
            window,
            cx,
            |shell, window, cx| shell.close_unasked(window, cx),
        );
        if let Some(q) = &mut self.asking {
            q.window_close = true;
        }
    }

    // Asks `ask_discard`'s question unless one is already on screen, running `close` on the
    // shell when the answer is `answers.go`. A question withdrawn meanwhile counts as Keep.
    fn ask_once(
        &mut self,
        title: impl Into<SharedString>,
        detail: impl Into<SharedString>,
        answers: Answers,
        window: &mut Window,
        cx: &mut Context<Self>,
        close: impl FnOnce(&mut Self, &mut Window, &mut Context<Self>) + 'static,
    ) {
        self.ask_or_save(
            title,
            detail,
            answers,
            false,
            window,
            cx,
            move |s, _, w, cx| close(s, w, cx),
        );
    }

    // `ask_once`, offering Save beside Discard when `save`; `close` learns whether Save
    // answered.
    #[allow(clippy::too_many_arguments)] // ask_once's arguments plus the Save switch
    fn ask_or_save(
        &mut self,
        title: impl Into<SharedString>,
        detail: impl Into<SharedString>,
        answers: Answers,
        save: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
        close: impl FnOnce(&mut Self, bool, &mut Window, &mut Context<Self>) + 'static,
    ) {
        if self.asking.is_some() {
            return;
        }
        self.questions += 1;
        let serial = self.questions;
        let dialog = ask_discard(title, detail, answers, save, window, cx);
        let reply = dialog.answer.clone();
        self.asking = Some(Question {
            serial,
            window_close: false,
            dialog,
        });
        cx.spawn_in(window, async move |this, cx| {
            let answer = reply.recv().await;
            let _ = this.update_in(cx, |shell, window, cx| {
                if shell.asking.as_ref().map(|q| q.serial) != Some(serial) {
                    return;
                }
                shell.asking = None;
                match answer {
                    Ok(1) => close(shell, false, window, cx),
                    Ok(2) => close(shell, true, window, cx),
                    _ => {}
                }
            });
        })
        .detach();
    }

    // Records the window bounds, the sidebar width and the active tab's editor height; a
    // panel never laid out keeps its saved size.
    fn save_layout(&mut self, window: &Window, cx: &mut Context<Self>) {
        let state = WindowState::from_bounds(window.window_bounds());
        let sidebar = self
            .sidebar
            .as_ref()
            .and_then(|_| self.split.read(cx).sizes().first().copied())
            .map(f32::from);
        // A table tab opens mostly results, which is not the height the user chose.
        let editor = self
            .tab()
            .map(|t| t.read(cx))
            .filter(|t| t.origin().is_none())
            .and_then(|t| t.editor_height(cx));
        self.update_saved(
            move |s| {
                s.window = Some(state);
                s.sidebar_width = sidebar.or(s.sidebar_width);
                s.editor_height = editor.or(s.editor_height);
            },
            cx,
        );
    }

    // Staged edits summed over every tab, for the questions that drop them all.
    fn staged_total(&self, cx: &App) -> usize {
        self.tabs.iter().map(|t| staged_count(t, cx)).sum()
    }

    /// The title bar's close button: `request_close`, removing the window when it answers true.
    pub fn title_close(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.request_close(window, cx) {
            window.remove_window();
        }
    }

    /// Closes the window as Close on the close question does: nothing more is asked, and any
    /// running statement is cancelled by the bounded shutdown.
    pub fn close_unasked(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.close_confirmed = true;
        self.title_close(window, cx);
    }

    /// The services this window was started with.
    pub fn services(&self) -> &Services {
        &self.services
    }

    /// The workspace folder resolved at startup (the argument, else the saved one), whether
    /// or not it opened; `None` when the window started on a database file.
    pub fn requested(&self) -> Option<&Path> {
        self.requested.as_deref()
    }

    /// The current appearance choice.
    pub fn appearance(&self) -> Appearance {
        self.appearance
    }

    /// Moves the store to the next appearance choice; the store observer applies it here.
    pub fn cycle_appearance(&mut self, cx: &mut Context<Self>) {
        let next = self.appearance.next();
        self.settings
            .update(cx, |s, cx| s.change(cx, |v| v.appearance = next));
    }

    // Rereads the welcome view's recent lists, with whether each entry is missing now.
    fn refresh_recents(&mut self) {
        self.recent = recent_status(&self.saved.recent_workspaces);
        self.recent_files = recent_file_status(&self.saved.recent_files);
    }

    // True in a file session, after telling the user why `text`'s action cannot run; the
    // caller then stops before any dialog or write.
    fn refused_in_file(&self, text: &str, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.file.is_none() {
            return false;
        }
        let (text, kind) = (text.to_owned(), ui::NoticeKind::Info);
        ui::notice(window, cx, ui::Notice { text, kind });
        true
    }

    // Each change touches only its own fields and is replayed onto the file as it is then,
    // so another instance's appearance, recents and sessions survive. One writer runs at a
    // time, off the UI thread, taking every change queued so far: a burst costs one write.
    fn update_saved(
        &mut self,
        change: impl Fn(&mut SavedState) + Send + 'static,
        cx: &mut Context<Self>,
    ) {
        change(&mut self.saved);
        self.state_file.push(Box::new(change));
        if std::mem::replace(&mut self.saving, true) {
            return;
        }
        let file = Arc::clone(&self.state_file);
        cx.spawn(async move |this, cx| {
            while file.pending() {
                let file = Arc::clone(&file);
                cx.background_spawn(async move { save_state(&file) }).await;
            }
            let _ = this.update(cx, |s, _| s.saving = false);
        })
        .detach();
    }

    // Writes any state change no writer has reached yet, now and on this thread, for a window
    // about to close, which may end the process before a background write lands.
    fn flush_saved(&mut self) {
        save_state(&self.state_file);
    }

    // Moves legacy passwords under the pins the pre-upgrade file gave them, off the UI thread.
    // The queued freeze is written first, so the baseline is on disk before the keychain is.
    fn start_legacy_pass(
        &mut self,
        ws: &Arc<Workspace>,
        cx: &mut Context<Self>,
    ) -> Option<Shared<Task<()>>> {
        let text = self.legacy_baseline.clone()?;
        let (store, file, current) = (
            Arc::clone(&self.services.store),
            Arc::clone(&self.state_file),
            Arc::clone(ws),
        );
        let (dir, generation) = (ws.dir().to_path_buf(), self.watch_generation);
        // On the blocking pool, as the runner's lookups are, so a slow keychain holds no UI work.
        let pass = crate::tokio_bridge::spawn(cx, async move {
            tokio::task::spawn_blocking(move || {
                save_state(&file);
                let Some(baseline) = seen_workspace(&text, &current) else {
                    return true;
                };
                migrate_legacy_passwords(&*store, &baseline)
                    .iter()
                    .all(|(_, r)| r.is_ok())
            })
            .await
            .unwrap_or(false)
        });
        let task = cx.spawn(async move |this, cx| {
            let clean = matches!(pass.await, Ok(true));
            let _ = this.update(cx, |s, cx| {
                if s.watch_generation == generation {
                    s.migration = None;
                    if clean {
                        s.legacy_baseline = None;
                    }
                }
                if clean {
                    s.update_saved(
                        move |st| {
                            if let Some(x) = st.sessions.iter_mut().find(|x| x.workspace == dir) {
                                x.legacy_baseline = None;
                            }
                        },
                        cx,
                    );
                }
            });
        });
        Some(task.shared())
    }

    // Records the open tabs as this workspace's session, so the next start reopens them.
    fn save_session(&mut self, cx: &mut Context<Self>) {
        let Some(ws) = &self.workspace else {
            return;
        };
        if self.restoring {
            return;
        }
        // A tab without a draft slot (a key's value tab) has nothing to restore, so it is left
        // out, and the active index moves to the kept tab at or before it.
        let kept: Vec<usize> = (0..self.tabs.len())
            .filter(|&i| self.tabs[i].read(cx).draft_id().is_some())
            .collect();
        let active = self.active.and_then(|a| {
            let before = kept.iter().filter(|&&i| i <= a).count();
            (!kept.is_empty()).then(|| before.saturating_sub(1))
        });
        let tabs = kept
            .iter()
            .map(|&i| {
                let tab = self.tabs[i].read(cx);
                let model = tab.model().read(cx);
                TabState {
                    connection: model.spec().connection.clone(),
                    draft: tab.draft_id().unwrap_or_default().to_owned(),
                    file: tab.file().map(Path::to_path_buf),
                    outside_file: tab.outside_file().map(Path::to_path_buf),
                    table: tab.origin().map(|rel| table_state(rel, tab, cx)),
                    number: tab.number(),
                }
            })
            .collect();
        let session = WorkspaceSession {
            workspace: ws.dir().to_path_buf(),
            tabs,
            active,
            left_out: self.left_out.clone(),
            collapsed: self
                .sidebar
                .as_ref()
                .map(|s| s.read(cx).collapsed_paths())
                .unwrap_or_default(),
            seen: self.seen.clone(),
            pin_epoch: PIN_EPOCH,
            legacy_baseline: self.legacy_baseline.clone(),
        };
        if self.file.is_some() {
            self.update_saved(move |s| s.put_file_session(session.clone()), cx);
        } else {
            self.update_saved(move |s| s.put_session(session.clone()), cx);
        }
    }

    // Writes every tab's draft now, before the tabs go away; answers how many edited tabs
    // could not be kept.
    fn flush_drafts(&mut self, cx: &mut Context<Self>) -> usize {
        self.tabs
            .iter()
            .filter(|tab| tab.update(cx, |t, cx| t.flush_draft(cx)).is_err())
            .count()
    }

    /// The open workspace, if any.
    pub fn workspace(&self) -> Option<&Arc<Workspace>> {
        self.workspace.as_ref()
    }

    /// The database file open on its own, if the workspace is one's.
    pub fn file(&self) -> Option<&OpenFile> {
        self.file.as_ref()
    }

    /// The open team dialog, if any.
    pub fn team_dialog(&self) -> Option<&Entity<TeamDialog>> {
        self.team_dialog.as_ref().map(|(d, _)| d)
    }

    /// The open Settings dialog's view, if any.
    pub fn settings_view(&self) -> Option<&Entity<SettingsView>> {
        self.settings_view.as_ref().map(|(v, _)| v)
    }

    /// The open connection dialog's form, if any.
    pub fn connection_form(&self) -> Option<&Entity<ConnectionForm>> {
        self.connection_form.as_ref().map(|(f, _)| f)
    }

    /// The open workspace's connection list, if any.
    pub fn sidebar(&self) -> Option<&Entity<Sidebar>> {
        self.sidebar.as_ref()
    }

    /// Whether the tab strip's context menu is open; tab tooltips are off while it is.
    pub fn tab_menu_open(&self) -> bool {
        self.tab_menu_open
    }

    /// The one ledger every tab's results are charged to.
    pub fn result_ledger(&self) -> &ResultLedger {
        &self.ledger
    }

    /// No memory release is pending or running.
    pub fn memory_trim_idle(&self) -> bool {
        self.trimmer.is_idle()
    }

    /// The open query tabs, left to right.
    pub fn tabs(&self) -> &[Entity<QueryTab>] {
        &self.tabs
    }

    /// The index of the active tab; None when no tab is open.
    pub fn active(&self) -> Option<usize> {
        self.active
    }

    /// The query history every tab records into.
    pub fn history_log(&self) -> &Entity<HistoryLog> {
        &self.history_log
    }

    /// The open workspace's history panel, if any.
    pub fn history_panel(&self) -> Option<&Entity<HistoryPanel>> {
        self.history_panel.as_ref()
    }

    /// Whether the history panel shows.
    pub fn history_open(&self) -> bool {
        self.dock == Dock::History
    }

    /// The state of the sidebar, tab area and history dock split.
    pub fn split_state(&self) -> &Entity<ResizableState> {
        &self.split
    }

    /// Shows the history panel when hidden (closing the inspector), else hides it; saved.
    pub fn toggle_history(&mut self, cx: &mut Context<Self>) {
        self.toggle_dock(Dock::History, cx);
    }

    /// The row inspector.
    pub fn inspector(&self) -> &Entity<Inspector> {
        &self.inspector
    }

    /// Whether the row inspector shows.
    pub fn inspector_open(&self) -> bool {
        self.dock == Dock::Inspector
    }

    /// Shows the inspector when hidden (closing the history panel), else hides it; saved.
    pub fn toggle_inspector(&mut self, cx: &mut Context<Self>) {
        self.toggle_dock(Dock::Inspector, cx);
    }

    /// Whether the approvals panel shows.
    pub fn approvals_open(&self) -> bool {
        self.dock == Dock::Approvals
    }

    /// Shows the approvals panel when hidden (closing history or the inspector), else hides
    /// it; not saved.
    pub fn toggle_approvals(&mut self, cx: &mut Context<Self>) {
        self.toggle_dock(Dock::Approvals, cx);
        self.show_approvals(cx);
    }

    /// Opens the definition dock on `object` and asks the sidebar to load it.
    pub fn view_definition(
        &mut self,
        connection: &str,
        object: ObjectRef,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(sidebar) = self.sidebar.clone() else {
            return;
        };
        if !self.may_open_on(connection, window, cx) {
            return;
        }
        self.definition_panel
            .update(cx, |p, cx| p.loading(connection, object.clone(), cx));
        self.set_dock(Dock::Definition, cx);
        sidebar.update(cx, |s, cx| s.load_definition(connection, &object, cx));
    }

    /// Whether the definition panel shows.
    pub fn definition_open(&self) -> bool {
        self.dock == Dock::Definition
    }

    /// The definition panel, shown or not.
    pub fn definition_panel(&self) -> &Entity<DefinitionPanel> {
        &self.definition_panel
    }

    /// The value panel, shown or not.
    pub fn value_panel(&self) -> &Entity<ValuePanel> {
        &self.value_panel
    }

    /// Whether the value panel shows.
    pub fn value_panel_open(&self) -> bool {
        self.dock == Dock::Value
    }

    /// Shows the value panel when hidden (closing any other dock), else hides it; saved.
    pub fn toggle_value_panel(&mut self, cx: &mut Context<Self>) {
        self.toggle_dock(Dock::Value, cx);
    }

    // Opens `dock` in the slot, or closes the slot when `dock` already shows there.
    fn toggle_dock(&mut self, dock: Dock, cx: &mut Context<Self>) {
        self.set_dock(
            if self.dock == dock {
                Dock::Closed
            } else {
                dock
            },
            cx,
        );
    }

    // The dock slot holds at most one panel; opening approvals or a definition saves every
    // saved kind as closed, since neither is ever restored.
    fn set_dock(&mut self, dock: Dock, cx: &mut Context<Self>) {
        self.dock = dock;
        let (history, inspector, value) = (
            dock == Dock::History,
            dock == Dock::Inspector,
            dock == Dock::Value,
        );
        if let Some(panel) = &self.history_panel {
            panel.update(cx, |p, cx| p.set_visible(history, cx));
        }
        self.value_panel.update(cx, |p, cx| p.set_open(value, cx));
        self.update_saved(
            move |s| {
                (s.history_open, s.inspector_open, s.value_panel_open) =
                    (history, inspector, value);
            },
            cx,
        );
        for tab in &self.tabs {
            let pane = tab.read(cx).results_pane().clone();
            pane.update(cx, |p, cx| {
                p.set_inspector_open(inspector, cx);
                p.set_value_panel_open(value, cx);
            });
        }
        cx.notify();
    }

    // Points the inspector at the active tab, so its subscriptions change with the tab
    // rather than on every render, and tells every pane whether it is the one on screen.
    fn follow_active(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let tab = self.tab().cloned();
        self.inspector
            .update(cx, |i, cx| i.follow(tab.clone(), window, cx));
        self.value_panel.update(cx, |p, cx| p.follow(tab, cx));
        for (ix, tab) in self.tabs.iter().enumerate() {
            let pane = tab.read(cx).results_pane().clone();
            pane.update(cx, |p, _| p.set_shown(self.active == Some(ix)));
        }
    }

    /// A new tab on `connection` holding `sql`, marked saved; never runs. A connection that is
    /// gone opens nothing and says so.
    pub fn open_sql(
        &mut self,
        connection: &str,
        sql: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<Entity<QueryTab>> {
        let tab = self.open_unnumbered(connection, window, cx)?;
        self.number_untitled(&tab, cx);
        tab.update(cx, |t, cx| {
            t.set_sql(sql, window, cx);
            t.mark_saved(cx);
        });
        Some(tab)
    }

    // Whether what the user aimed at connection `name` may go on. One that is gone gets a
    // warning notice instead; a closing window or no workspace refuses quietly.
    fn may_open_on(&self, name: &str, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let Some(ws) = self.workspace.as_ref().filter(|_| !self.closing) else {
            return false;
        };
        if ws.connection(name).is_some() {
            return true;
        }
        let text = HandOverRefused::Gone(name.to_owned()).to_string();
        let kind = ui::NoticeKind::Warning;
        ui::notice(window, cx, ui::Notice { text, kind });
        false
    }

    // Whether the workspace in folder `dir`, where a dialog was opened, is still the open one,
    // else a warning that `says` so. Names repeat across workspaces, so the folder decides; a
    // file session has a folder of its own, and a reload keeps it.
    fn still_in(
        &self,
        dir: &Path,
        says: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.workspace.as_ref().is_some_and(|ws| ws.dir() == dir) {
            return true;
        }
        let (text, kind) = (says.to_owned(), ui::NoticeKind::Warning);
        ui::notice(window, cx, ui::Notice { text, kind });
        false
    }

    // `still_in` for the workspace the open connection form was loaded from.
    fn form_still_here(&self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let base = self.form_base.clone();
        base.is_none_or(|ws| self.still_in(ws.dir(), STALE_DIALOG, window, cx))
    }

    /// Opens `req.sql` in a new tab on exactly the connection it was written for, and runs it when
    /// asked. `accepted` runs once every check has passed and before the tab opens, so a dialog
    /// can close first. A refusal before that opens nothing. Should the tab itself then fail to
    /// open, the error comes after `accepted`, and the caller must show it another way.
    pub fn hand_over(
        &mut self,
        req: HandOver,
        accepted: impl FnOnce(&mut Window, &mut Context<Self>),
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<(), HandOverRefused> {
        let name = req.config.name();
        let now = self.workspace.as_ref().and_then(|ws| ws.connection(name));
        let locked = now.as_deref().is_some_and(|c| {
            let sidebar = self.sidebar.as_ref();
            sidebar.is_some_and(|s| s.read(cx).shows_lock(c))
        });
        ddl_handover::check(&req.config, now.as_deref(), locked)?;
        if self.closing {
            return Err(HandOverRefused::NoTab);
        }
        accepted(window, cx);
        let Some(tab) = self.open_unnumbered(name, window, cx) else {
            return Err(HandOverRefused::NoTab);
        };
        self.number_untitled(&tab, cx);
        if tab.read(cx).model().read(cx).spec().connection != name {
            return Err(HandOverRefused::NoTab);
        }
        // Left unsaved, so closing the tab asks before the SQL is lost.
        tab.update(cx, |t, cx| {
            t.set_sql(&req.sql, window, cx);
            if req.run {
                t.run_all(cx);
            }
        });
        Ok(())
    }

    /// Opens the New index dialog on `rel`. A connection that is gone, read-only or on an engine
    /// without the dialog gets a warning notice instead; an open New index dialog is kept.
    pub fn new_index(
        &mut self,
        connection: &str,
        rel: RelationRef,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // A closed dialog stays mounted while it leaves, which must not block a new one; one
        // asked for in this same update is not on the window yet, and must.
        let open = self
            .new_index_dialog()
            .is_some_and(|dialog| dialog.read(cx).opening() || window.has_active_dialog(cx));
        if self.closing || open {
            return;
        }
        let (Some(ws), Some(sidebar)) = (&self.workspace, &self.sidebar) else {
            return;
        };
        let config = ws.connection(connection);
        let refused = match config.as_deref() {
            None => Some(HandOverRefused::Gone(connection.to_owned()).to_string()),
            Some(c) if ddl::support(c.engine()).is_none() => Some(NEW_INDEX_ENGINES.to_owned()),
            Some(c) if c.read_only() || sidebar.read(cx).shows_lock(c) => {
                Some(format!("{connection} is read-only"))
            }
            Some(_) => None,
        };
        if let Some(text) = refused {
            let kind = ui::NoticeKind::Warning;
            ui::notice(window, cx, ui::Notice { text, kind });
            return;
        }
        let Some(config) = config else {
            return;
        };
        let (config, sidebar) = (config.into_owned(), sidebar.clone());
        let shell = cx.weak_entity();
        let dialog = NewIndexDialog::open(config, rel, sidebar, shell, window, cx);
        self.new_index_dialog = Some(dialog);
    }

    // Opens New index on the explorer's selected table, or says why it cannot. Without a
    // workspace there is no explorer, and nothing happens.
    fn new_index_on_selection(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(sidebar) = &self.sidebar else {
            return;
        };
        let target = sidebar.read(cx).new_index_target();
        match target {
            Ok((connection, rel)) => self.new_index(&connection, rel, window, cx),
            Err(text) => {
                let kind = ui::NoticeKind::Warning;
                ui::notice(window, cx, ui::Notice { text, kind });
            }
        }
    }

    /// The open New index dialog; a test seam.
    #[doc(hidden)]
    pub fn new_index_dialog(&self) -> Option<Entity<NewIndexDialog>> {
        self.new_index_dialog.as_ref()?.upgrade()
    }

    /// A history row's `sql` in a new tab on `connection` when that name still resolves.
    /// Else nothing opens: a warning names the missing connection and a picker asks which
    /// connection the SQL opens on, so a row never lands silently on another one.
    pub fn open_history(
        &mut self,
        connection: &str,
        sql: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(ws) = self.workspace.clone() else {
            return;
        };
        if ws.connection(connection).is_some() {
            self.open_sql(connection, sql, window, cx);
            return;
        }
        let owned = sql.to_owned();
        self.ask_connection(
            &ws,
            connection,
            sql,
            window,
            cx,
            move |shell, name, window, cx| {
                shell.open_sql(name, &owned, window, cx);
            },
        );
    }

    // Warns that `gone` no longer exists and asks which declared connection to use instead,
    // handing the pick to `open`, which must refuse a name gone since; Cancel opens nothing.
    fn ask_connection(
        &mut self,
        ws: &Workspace,
        gone: &str,
        sql: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
        open: impl FnOnce(&mut Self, &str, &mut Window, &mut Context<Self>) + 'static,
    ) {
        let text = format!("{gone} no longer exists; pick a connection to run this.");
        let notice = ui::Notice {
            text,
            kind: ui::NoticeKind::Warning,
        };
        ui::notice(window, cx, notice);
        let names: Vec<String> = ws
            .connections()
            .iter()
            .map(|c| c.name().to_owned())
            .collect();
        let spec = confirm::PickAsk {
            tone: confirm::PickTone::Warning,
            title: format!("{gone} no longer exists").into(),
            detail: "Pick a connection to open this on.".into(),
            sql: Some(sql.to_owned().into()),
            rows: (ws.connections().iter()).map(ConnectionPick::of).collect(),
        };
        let dir = ws.dir().to_path_buf();
        let picked = confirm::pick(spec, window, cx);
        cx.spawn_in(window, async move |this, cx| {
            let Ok(ix) = picked.recv().await else {
                return;
            };
            let Some(name) = names.get(ix) else {
                return;
            };
            let _ = this.update_in(cx, |shell, window, cx| {
                if shell.still_in(&dir, STALE_LIST, window, cx) {
                    open(shell, name, window, cx);
                }
            });
        })
        .detach();
    }

    /// The active query tab, if any.
    pub fn tab(&self) -> Option<&Entity<QueryTab>> {
        self.tabs.get(self.active?)
    }

    /// Shows tab `ix`, focuses its editor and selects its connection in the explorer. A tab
    /// whose session never started connects now; a failed connect is retried by the next Run.
    pub fn activate(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(tab) = self.tabs.get(ix) else {
            return;
        };
        self.tab_recency.touch(tab.entity_id());
        self.show(ix, window, cx);
    }

    // Shows tab `ix` as `activate` does, leaving the recent order alone for a Ctrl+Tab walk.
    fn show(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(tab) = self.tabs.get(ix).cloned() else {
            return;
        };
        self.active = Some(ix);
        self.tab_scroll.scroll_to_item(ix);
        let model = tab.read(cx).model().clone();
        if model.read(cx).events().is_none() {
            self.preconnect(&model, cx);
        }
        let editor = tab.read(cx).editor().clone();
        editor.update(cx, |e, cx| e.focus(window, cx));
        self.show_in_explorer(ix, cx);
        if let Some(sidebar) = &self.sidebar {
            self.activated_serial = sidebar.read(cx).selection_serial();
        }
        self.follow_active(window, cx);
        self.save_session(cx);
        cx.notify();
    }

    // Connects `model` now, or once the open-time pass ends while one runs, so a restored tab
    // reads its password only after legacy entries are pinned. A session started meanwhile wins.
    fn preconnect(&mut self, model: &Entity<TabModel>, cx: &mut Context<Self>) {
        let Some(gate) = self.migration.clone() else {
            model.update(cx, |m, cx| m.connect(cx));
            return;
        };
        let model = model.downgrade();
        cx.spawn(async move |_, cx| {
            gate.await;
            let _ = model.update(cx, |m, cx| {
                if m.events().is_none() {
                    m.connect(cx);
                }
            });
        })
        .detach();
    }

    // One Ctrl+Tab step: shows the next tab of the walk, back to older or forward to newer.
    fn walk_recent(&mut self, back: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(id) = self.tab_recency.step(back) else {
            return;
        };
        if let Some(ix) = self.tabs.iter().position(|t| t.entity_id() == id) {
            self.show(ix, window, cx);
        }
    }

    // Ctrl+1 to Ctrl+8 by `ix`, Ctrl+9 as None for the last tab; a missing tab does nothing.
    fn go_to_tab(&mut self, ix: Option<usize>, window: &mut Window, cx: &mut Context<Self>) {
        let ix = ix.or(self.tabs.len().checked_sub(1));
        if let Some(ix) = ix.filter(|ix| *ix < self.tabs.len()) {
            self.activate(ix, window, cx);
        }
    }

    /// Moves tab `from` to position `to` in the strip, keeping the active tab active, and saves
    /// the new order to the session. An index past the last tab changes nothing.
    pub fn move_tab(&mut self, from: usize, to: usize, cx: &mut Context<Self>) {
        let n = self.tabs.len();
        if from >= n || to >= n || from == to {
            return;
        }
        let active = self.tab().map(Entity::entity_id);
        let tab = self.tabs.remove(from);
        self.tabs.insert(to, tab);
        let observes = self.tab_observes.remove(from);
        self.tab_observes.insert(to, observes);
        self.active = active.and_then(|id| self.tabs.iter().position(|t| t.entity_id() == id));
        if let Some(ix) = self.active {
            self.tab_scroll.scroll_to_item(ix);
        }
        self.tab_menu_target = None;
        self.save_session(cx);
        cx.notify();
    }

    // Ctrl+Shift+PageUp and PageDown: the active tab one place over, stopping at either end.
    fn move_active(&mut self, right: bool, cx: &mut Context<Self>) {
        let Some(at) = self.active else {
            return;
        };
        let to = if right {
            Some(at + 1)
        } else {
            at.checked_sub(1)
        };
        if let Some(to) = to {
            self.move_tab(at, to, cx);
        }
    }

    // A table tab reveals its relation in the explorer, a key tab selects its key, and any
    // other tab selects its connection.
    fn show_in_explorer(&self, ix: usize, cx: &mut Context<Self>) {
        let (Some(tab), Some(sidebar), Some(ws)) =
            (self.tabs.get(ix), &self.sidebar, &self.workspace)
        else {
            return;
        };
        let (name, origin, key) = {
            let tab = tab.read(cx);
            let model = tab.model().read(cx);
            let key = model.key_view().map(|v| (v.db(), v.key().to_vec()));
            (model.spec().connection.clone(), tab.origin().cloned(), key)
        };
        // Explorer rows are declared connections, so a child tab without an origin selects none.
        let row = ws.connections().iter().position(|c| c.name() == name);
        sidebar.update(cx, |s, cx| match (origin, row, key) {
            (_, Some(_), Some((db, key))) => s.select_key(&name, db, key, cx),
            (Some(rel), _, _) => s.reveal(NodeKey::Relation { conn: name, rel }, cx),
            (None, Some(ix), None) => s.select(ix, cx),
            (None, None, _) => {}
        });
    }

    // The name of the connection selected in the explorer: a declared one or a derived child.
    fn selected_connection(&self, cx: &App) -> Option<String> {
        self.sidebar.as_ref()?.read(cx).selected_name()
    }

    // The name of the workspace's declared connection `ix`.
    fn declared_name(&self, ix: usize) -> Option<String> {
        let ws = self.workspace.as_ref()?;
        Some(ws.connections().get(ix)?.name().to_owned())
    }

    // The connection for SQL that names none: the active tab's, else the first declared one.
    // SQL meant for a named connection never comes here.
    fn unnamed_connection(&self, ws: &Workspace, cx: &App) -> Option<String> {
        self.tab()
            .map(|t| t.read(cx).model().read(cx).spec().connection.clone())
            .filter(|name| ws.connection(name).is_some())
            .or_else(|| Some(ws.connections().first()?.name().to_owned()))
    }

    /// Opens a tab on the connection selected in the explorer since the last tab activation,
    /// else on the active tab's (the explorer's selection when no tab is open), and activates it.
    pub fn new_tab(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let moved = (self.sidebar.as_ref())
            .is_some_and(|s| s.read(cx).selection_serial() != self.activated_serial);
        let selected = self.selected_connection(cx);
        // A tab whose connection is gone counts as no tab, so the selection decides.
        let tab = self
            .tab()
            .map(|t| t.read(cx).model().read(cx).spec().connection.clone())
            .filter(|name| {
                (self.workspace.as_ref()).is_some_and(|ws| ws.connection(name).is_some())
            });
        if let Some(name) = new_tab_connection(tab, selected, moved) {
            self.open_connection_named(&name, window, cx);
        } else {
            self.pick_new_tab(window, cx);
        }
    }

    // With nothing to open on, asks which connection to use, or offers to make the first one
    // when the workspace has none; Cancel opens nothing.
    fn pick_new_tab(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(ws) = self.workspace.clone() else {
            return;
        };
        if ws.connections().is_empty() {
            return self.new_connection(window, cx);
        }
        let names: Vec<String> = (ws.connections().iter())
            .map(|c| c.name().to_owned())
            .collect();
        let spec = confirm::PickAsk {
            tone: confirm::PickTone::Plain,
            title: "New tab".into(),
            detail: "Pick a connection for the new tab.".into(),
            sql: None,
            rows: (ws.connections().iter()).map(ConnectionPick::of).collect(),
        };
        let dir = ws.dir().to_path_buf();
        let picked = confirm::pick(spec, window, cx);
        cx.spawn_in(window, async move |this, cx| {
            let Ok(ix) = picked.recv().await else {
                return;
            };
            let Some(name) = names.get(ix) else {
                return;
            };
            let _ = this.update_in(cx, |shell, window, cx| {
                if shell.still_in(&dir, STALE_LIST, window, cx) {
                    shell.open_connection_named(name, window, cx);
                }
            });
        })
        .detach();
    }

    /// Opens a new tab on the workspace's connection `ix` and activates it. Its session
    /// connects at once, so the first Run does not wait on the handshake. Nothing opens while
    /// the window closes, since the close would not wait for it.
    pub fn open_connection(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(name) = self.declared_name(ix) {
            self.open_connection_named(&name, window, cx);
        }
    }

    /// As `open_connection`, on a declared or derived connection; one that is gone opens nothing
    /// and says so.
    pub fn open_connection_named(
        &mut self,
        name: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(tab) = self.open_unnumbered(name, window, cx) {
            self.number_untitled(&tab, cx);
        }
    }

    // Opens and activates a new tab on connection `name` without naming it, for callers that
    // give it a file or an origin; activating the new tab connects it. A connection that is
    // gone opens nothing and says so.
    fn open_unnumbered(
        &mut self,
        name: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<Entity<QueryTab>> {
        if !self.may_open_on(name, window, cx) {
            return None;
        }
        let tab = self.push_tab(name, Drafts::new_id(), window, cx)?;
        self.activate(self.tabs.len() - 1, window, cx);
        Some(tab)
    }

    // Gives `tab` the next "Query N" when nothing else names it: no file, origin or number.
    fn number_untitled(&mut self, tab: &Entity<QueryTab>, cx: &mut Context<Self>) {
        let t = tab.read(cx);
        let bound = t.file().is_some() || t.outside_file().is_some();
        if bound || t.origin().is_some() || t.number().is_some() {
            return;
        }
        let n = self.next_query;
        self.next_query += 1;
        tab.update(cx, |t, cx| {
            t.set_number(n);
            cx.notify();
        });
    }

    // Appends an unconnected tab on connection `name`, declared or derived, that keeps its
    // edited text as draft `draft_id`; None without that connection or while the window closes.
    fn push_tab(
        &mut self,
        name: &str,
        draft_id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<Entity<QueryTab>> {
        let ws = self.workspace.clone()?;
        let conn = ws.connection(name)?.into_owned();
        if self.closing {
            return None;
        }
        let spec = RunnerSpec {
            workspace: ws,
            connection: conn.name().to_owned(),
            store: Arc::clone(&self.services.store),
            env: Arc::clone(&self.services.env),
            ssh: self.services.ssh.clone(),
            untrusted_file: self.file.is_some(),
        };
        let log = self.history_log.clone();
        let load_on_scroll =
            settings_store::store(cx).is_none_or(|s| s.read(cx).get().load_on_scroll);
        let (stream_life, total_cap) = settings_store::store(cx).map_or_else(
            || {
                let s = Settings::default();
                (s.stream_life(), s.results_memory_cap())
            },
            |s| {
                let s = s.read(cx).get();
                (s.stream_life(), s.results_memory_cap())
            },
        );
        let ledger = self.ledger.clone();
        let model = cx.new(|_| {
            let mut model = TabModel::new(spec);
            model.set_history(log);
            model.set_load_on_scroll(load_on_scroll);
            model.set_stream_lifetime(stream_life);
            model.set_ledger(ledger);
            model.set_total_cap(total_cap);
            model
        });
        let sidebar = self.sidebar.as_ref().map(Entity::downgrade);
        let draft = DraftSlot::new(Drafts::new(self.services.paths.drafts.clone()), draft_id);
        let height = self.editor_height.map(px);
        let snippets = self.snippet_store.clone();
        let tab = cx.new(|cx| {
            let (model, draft) = (model.clone(), Some(draft));
            let mut tab = QueryTab::new(model, conn, sidebar, draft, snippets, window, cx);
            if let Some(h) = height {
                tab.set_editor_height(h);
            }
            tab
        });
        // The status bar reads the active model, so every applied event batch re-renders; the
        // explorer's connection marks follow the sessions too. Staging an edit pins a preview
        // and clears its history, so neither a follow nor Back replaces the rows edited.
        let weak = tab.downgrade();
        let observe = cx.observe(&model, move |this, model, cx| {
            this.sync_links(cx);
            // Bytes freed here may let a tab paused at the total cap load again. Waking re-enters
            // this observe with the total unchanged, so it cannot loop.
            let total = this.ledger.total();
            if total < this.ledger_seen {
                this.wake_tabs(model.entity_id(), this.ledger_seen, cx);
            }
            this.note_ledger(total, cx);
            if !model.read(cx).edits().is_empty()
                && let Some(tab) = weak.upgrade()
                && (tab.read(cx).is_preview() || tab.read(cx).nav().current().is_some())
            {
                tab.update(cx, |t, cx| {
                    t.pin(cx);
                    t.nav_mut().clear();
                });
            }
            if let Some(tab) = weak.upgrade()
                && tab.read(cx).nav().stepping()
                && step_landed(tab.read(cx), cx)
            {
                tab.update(cx, |t, _| t.nav_mut().land());
            }
            cx.notify();
        });
        // A closed tab's model can outlive its close by a frame, and its results leave the
        // ledger only when it is released; the fall is noted once the release has finished.
        cx.observe_release(&model, |_, _, cx| {
            let shell = cx.weak_entity();
            cx.defer(move |cx| {
                shell
                    .update(cx, |this, cx| this.note_ledger(this.ledger.total(), cx))
                    .ok();
            });
        })
        .detach();
        let events = cx.subscribe_in(&tab, window, |this, tab, event, window, cx| match event {
            QueryTabEvent::Reconnect => this.ask_reconnect(tab, window, cx),
            QueryTabEvent::SwitchConnection(name) => {
                this.switch_tab_connection(tab, name, window, cx)
            }
            QueryTabEvent::OpenTable(rel) => {
                let name = tab.read(cx).model().read(cx).spec().connection.clone();
                this.open_relation_named(&name, rel, RelationKind::Table, window, cx);
            }
            // No session opened, so nothing is lost by reconnecting without asking.
            QueryTabEvent::Retry => this.reconnect_asked(tab, window, cx),
            QueryTabEvent::Retarget(uses) => this.allow_new_targets(tab, uses.clone(), window, cx),
            QueryTabEvent::EditConnection => {
                let name = tab.read(cx).model().read(cx).spec().connection.clone();
                this.edit_connection(&name, window, cx);
            }
            QueryTabEvent::CloseResults(which) => this.close_results(tab, which, window, cx),
            QueryTabEvent::DiskReload => this.take_disk_text(tab, window, cx),
            QueryTabEvent::DiskKeep => tab.update(cx, |t, cx| t.keep_mine(cx)),
            QueryTabEvent::DiskClose => {
                if let Some(ix) = this.tabs.iter().position(|t| t == tab) {
                    this.close_tab_at(ix, window, cx);
                }
            }
            QueryTabEvent::DiskCompare => this.ask_disk_compare(tab, window, cx),
            QueryTabEvent::DownloadObject(key) => {
                let name = tab.read(cx).model().read(cx).spec().connection.clone();
                this.download_object(&name, key.clone(), window, cx);
            }
        });
        // A filter, a sort or leaving the browse changes what the session restores.
        let weak = tab.downgrade();
        let browse = cx.subscribe(&model, move |this, model, e: &BrowseEvent, cx| {
            if let Some(tab) = weak.upgrade() {
                if *e == BrowseEvent::Stayed {
                    this.step_given_up(&tab, cx);
                } else if matches!(e, BrowseEvent::Refused(_)) && at_rest(model.read(cx)) {
                    // The tab waits on the link's own table or text, so the step stands.
                    tab.update(cx, |t, _| t.nav_mut().land());
                }
            }
            if matches!(
                e,
                BrowseEvent::Run(_)
                    | BrowseEvent::Cleared
                    | BrowseEvent::Refused(_)
                    | BrowseEvent::Stayed
                    | BrowseEvent::Unavailable(_)
            ) {
                this.save_session(cx);
            }
        });
        let started = cx.subscribe(&model, |this, _, _: &BrowseStarted, cx| {
            this.save_session(cx);
        });
        let schema = cx.subscribe(&model, |this, _, e: &SchemaChanged, cx| {
            this.schema_changed(e.connection(), cx)
        });
        let (inspector, value) = (self.dock == Dock::Inspector, self.dock == Dock::Value);
        let pane = tab.read(cx).results_pane().clone();
        pane.update(cx, |p, cx| {
            p.set_inspector_open(inspector, cx);
            p.set_value_panel_open(value, cx);
        });
        self.tab_observes
            .push([observe, events, browse, started, schema]);
        self.tab_recency.add(tab.entity_id());
        self.tabs.push(tab.clone());
        Some(tab)
    }

    /// A click on connection `ix` in the explorer: activates the newest query tab on it, else
    /// opens one.
    pub fn click_connection(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(name) = self.declared_name(ix) else {
            return;
        };
        // A key tab hides its editor, so opening the connection skips it for one that has one.
        let newest = self.tabs.iter().rposition(|tab| {
            let model = tab.read(cx).model().read(cx);
            model.spec().connection == name
                && model.key_view().is_none()
                && model.object_view().is_none()
        });
        match newest {
            Some(tab) => self.activate(tab, window, cx),
            None => self.open_connection(ix, window, cx),
        }
    }

    /// Opens `rel` on `connection`. A table opens as a browse tab: the tab whose browse
    /// state or pending target is `rel` is activated and re-run, else a new tab loads the
    /// target and runs once it lands. Any other kind shows `select_text` and runs it, in a tab
    /// already holding exactly that SELECT or a new one, so no edited SQL is ever replaced.
    pub fn open_relation(
        &mut self,
        connection: usize,
        rel: &RelationRef,
        kind: RelationKind,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(name) = self.declared_name(connection) {
            self.open_relation_named(&name, rel, kind, window, cx);
        }
    }

    /// As `open_relation`, on a declared or derived connection by name; one that is gone opens
    /// nothing and says so.
    pub fn open_relation_named(
        &mut self,
        connection: &str,
        rel: &RelationRef,
        kind: RelationKind,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.may_open_on(connection, window, cx) {
            return;
        }
        let Some(conn) = (self.workspace.as_ref())
            .and_then(|ws| ws.connection(connection))
            .map(Cow::into_owned)
        else {
            return;
        };
        let recent = TableRef {
            connection: conn.name().to_owned(),
            rel: rel.clone(),
            kind,
        };
        palette::push_recent(&mut self.recent_tables, recent);
        let sql = select_text(&conn, rel);
        let table = kind == RelationKind::Table;
        if let Some(ix) = self.relation_tab(conn.name(), rel, &sql, table, cx) {
            self.activate(ix, window, cx);
            // A pending browse tab runs when its target lands; one whose target failed asks
            // for it again; any other reused tab re-runs.
            if let Some(tab) = self.tab().cloned() {
                tab.update(cx, |t, cx| {
                    let m = t.model().read(cx);
                    let (browsing, waiting) = (m.browse().is_some(), m.browses());
                    if !table || browsing {
                        t.run_all(cx);
                    } else if !waiting {
                        t.model()
                            .clone()
                            .update(cx, |m, cx| m.load_target(rel.clone(), cx));
                    }
                });
            }
            return;
        }
        self.open_relation_tab(connection, rel, table, None, window, cx);
    }

    /// Shows `rel` of connection `connection` (by name) filtered by `filter` in the active
    /// tab's preview: the active tab when it is a preview, else the preview opened from it,
    /// else a new preview after the other tabs. A preview on another connection, or whose SQL
    /// the user edited, is pinned and a new one opens. The preview is activated, selects a
    /// single landed row and records the hop for Back. False, with a notice, when no connection
    /// has that name.
    pub fn open_filtered(
        &mut self,
        connection: &str,
        rel: &RelationRef,
        filter: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if !self.may_open_on(connection, window, cx) {
            return false;
        }
        let origin = self.tab().cloned();
        let target = origin.as_ref().and_then(|o| {
            if o.read(cx).is_preview() {
                return self.active;
            }
            let id = o.entity_id();
            self.tabs
                .iter()
                .position(|t| t.read(cx).preview_of() == Some(id))
        });
        let on_conn = |t: &Entity<QueryTab>, cx: &App| {
            t.read(cx).model().read(cx).spec().connection == connection
        };
        let target = match target {
            Some(t) if !on_conn(&self.tabs[t], cx) || self.tabs[t].read(cx).edited(cx) => {
                self.pin_tab(t, cx);
                None
            }
            t => t,
        };
        let hop = Hop::new(rel.clone(), filter.clone());
        // The first follow also records where it started, so Back returns to that row.
        let start = origin.as_ref().and_then(|o| start_hop(o, cx));
        let tab = match target {
            Some(t) => {
                self.activate(t, window, cx);
                self.load_hop(t, hop.clone(), window, cx);
                self.tabs[t].clone()
            }
            None => {
                let Some(tab) =
                    self.open_relation_tab(connection, rel, true, Some(filter), window, cx)
                else {
                    return true;
                };
                // The new tab previews the one followed from; without one it is an ordinary tab.
                if let Some(o) = &origin {
                    let id = o.entity_id();
                    tab.update(cx, |t, cx| {
                        t.set_preview_of(id);
                        cx.notify();
                    });
                }
                let pane = tab.read(cx).results_pane().clone();
                pane.update(cx, |p, cx| p.select_single_landed(cx));
                tab
            }
        };
        tab.update(cx, |t, _| {
            if t.nav().current().is_none()
                && let Some(start) = start
            {
                t.nav_mut().push(start);
            }
            t.nav_mut().push(hop);
        });
        cx.notify();
        true
    }

    // Shows `hop` in tab `t`, selecting its row or else a single landed row. Within the relation
    // already browsed it only swaps the filters, so staged edits get the discard question; column
    // filters that no longer fit load the table anew, which holds the tab and says why.
    fn load_hop(&mut self, t: usize, hop: Hop, window: &mut Window, cx: &mut Context<Self>) {
        let Some(tab) = self.tabs.get(t).cloned() else {
            return;
        };
        let model = tab.read(cx).model().clone();
        let m = model.read(cx);
        let swaps = m.browse().is_some_and(|b| {
            same_relation(m, b.target().relation(), &hop.relation)
                && (!m.edits().is_empty() || misfits(b.target(), &hop.columns).is_empty())
        });
        let Hop {
            relation,
            filter,
            columns,
            row,
        } = hop;
        if swaps {
            model.update(cx, |m, cx| m.replace_filters(&filter, columns, cx));
        } else {
            let browse = Browse::new(Some(filter), None).with_columns(columns);
            self.load_relation(t, &relation, true, browse, window, cx);
        }
        let pane = tab.read(cx).results_pane().clone();
        pane.update(cx, |p, cx| p.select_landed(row, cx));
    }

    /// Steps the active tab back to its previous hop and loads it; false when there is
    /// nothing to walk to, or the tab holds SQL the user typed, which a hop would replace.
    pub fn nav_back(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        self.nav_step(NavHistory::back, window, cx)
    }

    /// Steps the active tab forward to its next hop and loads it; false as for `nav_back`.
    pub fn nav_forward(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        self.nav_step(NavHistory::forward, window, cx)
    }

    fn nav_step(
        &mut self,
        step: fn(&mut NavHistory) -> Option<Hop>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(t) = self.active.filter(|_| !self.closing) else {
            return false;
        };
        let tab = self.tabs[t].clone();
        if tab.read(cx).edited(cx) {
            return false;
        }
        let Some(hop) = tab.update(cx, |t, _| step(t.nav_mut())) else {
            return false;
        };
        self.load_hop(t, hop, window, cx);
        cx.notify();
        true
    }

    // `tab` stayed on its table: a step that did not land is taken back, and the explorer
    // selects the active tab's table again. A newer step still loading is left to its own end.
    fn step_given_up(&mut self, tab: &Entity<QueryTab>, cx: &mut Context<Self>) {
        let t = tab.read(cx);
        let m = t.model().read(cx);
        if m.target_on_its_way().is_some() {
            return;
        }
        let hop = t.nav().current();
        // A quick second link within the table gives up the first one's table and shows itself.
        if m.browse()
            .is_some_and(|b| hop.is_some_and(|hop| !shows(m, b, hop)))
        {
            tab.update(cx, |t, _| t.nav_mut().give_up());
        }
        if let Some(ix) = self.active.filter(|&ix| self.tabs.get(ix) == Some(tab)) {
            self.show_in_explorer(ix, cx);
        }
        cx.notify();
    }

    /// Pins tab `ix`, so no later follow replaces it.
    pub fn pin_tab(&mut self, ix: usize, cx: &mut Context<Self>) {
        if let Some(tab) = self.tabs.get(ix).cloned() {
            tab.update(cx, |t, cx| t.pin(cx));
            cx.notify();
        }
    }

    // The tab on connection `name` showing `rel`: one holding exactly its select `sql`, or for
    // a `table` one that browses it or is on its way to it. A table whose target failed is the
    // unsaved tab opened from it that still holds only its select.
    fn relation_tab(
        &self,
        name: &str,
        rel: &RelationRef,
        sql: &str,
        table: bool,
        cx: &App,
    ) -> Option<usize> {
        self.tabs.iter().position(|tab| {
            let tab = tab.read(cx);
            let m = tab.model().read(cx);
            if m.spec().connection != name {
                return false;
            }
            let same = |r: &RelationRef| same_relation(m, r, rel);
            if !table {
                return tab.sql(cx) == sql;
            }
            if !m.browses() {
                return tab.file().is_none()
                    && tab.origin().is_some_and(same)
                    && tab.sql(cx) == sql;
            }
            m.heads_for().is_some_and(|h| same(h.relation))
        })
    }

    /// Opens Redis key `key` of DB `db` on connection `connection` in a new value tab, which
    /// reads the value's first page at once.
    pub fn open_key(
        &mut self,
        connection: &str,
        db: u32,
        key: Vec<u8>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(tab) = self.open_unnumbered(connection, window, cx) {
            tab.update(cx, |t, cx| t.open_key(db, key, cx));
            // Opening selected the bare connection before the tab became the key's.
            if let Some(ix) = self.active.filter(|&ix| self.tabs.get(ix) == Some(&tab)) {
                self.show_in_explorer(ix, cx);
                if let Some(sidebar) = &self.sidebar {
                    self.activated_serial = sidebar.read(cx).selection_serial();
                }
            }
            // Opening recorded the tab while it still had a draft; it now has none to keep.
            self.save_session(cx);
        }
    }

    /// Opens S3 object `key` in `bucket` of connection `connection` in a tab of its own,
    /// reading its metadata and preview at once.
    pub fn open_object(
        &mut self,
        connection: &str,
        bucket: String,
        key: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(tab) = self.open_unnumbered(connection, window, cx) {
            tab.update(cx, |t, cx| t.open_object(bucket, key, cx));
            // Opening recorded the tab while it still had a draft; it now has none to keep.
            self.save_session(cx);
        }
    }

    /// Asks where to save S3 object `key` of connection `connection`, then downloads it there
    /// on a session of its own; the dialog opens where the last download went.
    pub fn download_object(
        &mut self,
        connection: &str,
        key: ObjectKey,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(ws) = self.workspace.clone() else {
            return;
        };
        if self.closing {
            return;
        }
        if ws.connection(connection).is_none() {
            let text = format!(
                "Cannot download {}: connection {connection} is not in this workspace.",
                suggested_file_name(&key.key)
            );
            let notice = ui::Notice {
                text,
                kind: ui::NoticeKind::Warning,
            };
            ui::notice(window, cx, notice);
            return;
        }
        let spec = RunnerSpec {
            workspace: ws,
            connection: connection.to_owned(),
            store: Arc::clone(&self.services.store),
            env: Arc::clone(&self.services.env),
            ssh: self.services.ssh.clone(),
            untrusted_file: self.file.is_some(),
        };
        // A set folder stands in for the platform ones, which are then never read.
        let (downloads, home) = match &self.download_folder {
            Some(dir) => (Some(dir.clone()), None),
            None => (dirs::download_dir(), dirs::home_dir()),
        };
        let dir = download_dir(
            self.last_download_dir.as_deref(),
            downloads.as_deref(),
            home.as_deref(),
        )
        .unwrap_or_else(std::env::temp_dir);
        let reply = cx.prompt_for_new_path(&dir, Some(&suggested_file_name(&key.key)));
        cx.spawn_in(window, async move |this, cx| {
            let dest = match reply.await {
                Ok(Ok(Some(path))) => path,
                Ok(Ok(None)) | Err(_) => return,
                Ok(Err(e)) => {
                    let notice = ui::Notice {
                        text: format!("Download failed: {e}"),
                        kind: ui::NoticeKind::Warning,
                    };
                    let _ = this.update_in(cx, |_, window, cx| ui::notice(window, cx, notice));
                    return;
                }
            };
            let _ = this.update(cx, |shell, cx| {
                if shell.closing {
                    return;
                }
                // The dialog asked before choosing a file that exists, so only then is it replaced.
                let force = replace_existing(&dest);
                shell.last_download_dir = dest.parent().map(Path::to_path_buf);
                let mut req = DownloadRequest::new(spec, key, dest);
                req.force = force;
                shell.downloads.update(cx, |d, cx| d.start(req, cx));
            });
        })
        .detach();
    }

    /// Asks for a file to import into table `rel` of `connection`, then describes the table on
    /// a session of its own and opens the import dialog; a cancelled pick does nothing and a
    /// failed describe shows its text as a warning. An open import dialog is kept as it is, and
    /// a workspace closed or switched while the picker was up is not used.
    pub fn import_data(
        &mut self,
        connection: &str,
        rel: RelationRef,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.import_open() || !self.may_open_on(connection, window, cx) {
            return;
        }
        let Some(dir) = self.workspace.as_ref().map(|ws| ws.dir().to_path_buf()) else {
            return;
        };
        let connection = connection.to_owned();
        let reply = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some("Import data".into()),
        });
        cx.spawn_in(window, async move |this, cx| {
            let path = match reply.await {
                Ok(Ok(Some(paths))) => paths.into_iter().next(),
                Ok(Ok(None) | Err(_)) | Err(_) => None,
            };
            let Some(path) = path else {
                return;
            };
            // The spec comes from the workspace open now, so one closed during the pick is
            // never used. The file's likely format is read off the UI thread beside the table
            // describe; a guess that fails to run leaves the form on CSV.
            let file = path.clone();
            let Ok(Some(work)) = this.update_in(cx, |shell, window, cx| {
                let spec = shell.import_spec(&connection, &dir, window, cx)?;
                let describe = describe_import(spec, rel);
                let work = crate::tokio_bridge::spawn(cx, async move {
                    let guess =
                        tokio::task::spawn_blocking(move || data_import::guess_format(&file));
                    let (described, guess) = tokio::join!(describe, guess);
                    (described, guess.ok())
                });
                Some(work)
            }) else {
                return;
            };
            let (described, guess) = match work.await {
                Ok(done) => done,
                Err(e) => (Err(format!("Describing the table failed: {e}")), None),
            };
            let _ = this.update_in(cx, |shell, window, cx| {
                // The workspace may have closed or reloaded during the describe, so the dialog
                // runs on a spec taken from it now.
                let Some(spec) = shell.import_spec(&connection, &dir, window, cx) else {
                    return;
                };
                match described {
                    Ok(target) if !shell.import_open() => {
                        let form = match &guess {
                            Some(guess) => ImportForm::guessed(path, target, guess),
                            None => ImportForm::new(path, target),
                        };
                        shell.import_dialog = Some(ImportDialog::open(form, spec, window, cx));
                        cx.notify();
                    }
                    Ok(_) => {}
                    Err(text) => {
                        let notice = ui::Notice {
                            text,
                            kind: ui::NoticeKind::Warning,
                        };
                        ui::notice(window, cx, notice);
                    }
                }
            });
        })
        .detach();
    }

    // Whether an import dialog is open.
    fn import_open(&self) -> bool {
        self.import_dialog
            .as_ref()
            .is_some_and(|d| d.upgrade().is_some())
    }

    // The runner spec for an import on `connection` of the open workspace; None while closing,
    // when the open workspace is not the one in folder `dir`, or, with a notice, when the
    // connection is gone.
    fn import_spec(
        &self,
        connection: &str,
        dir: &Path,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<RunnerSpec> {
        let ws = self.workspace.clone().filter(|ws| ws.dir() == dir)?;
        if !self.may_open_on(connection, window, cx) {
            return None;
        }
        Some(RunnerSpec {
            workspace: ws,
            connection: connection.to_owned(),
            store: Arc::clone(&self.services.store),
            env: Arc::clone(&self.services.env),
            ssh: self.services.ssh.clone(),
            untrusted_file: self.file.is_some(),
        })
    }

    /// The open import dialog's form; None once that dialog has closed.
    pub fn import_form<'a>(&self, cx: &'a App) -> Option<&'a ImportForm> {
        let dialog = self.import_dialog.as_ref()?.upgrade()?;
        Some(dialog.read(cx).form())
    }

    /// Sets the folder the first save dialog opens in, in place of the platform's downloads
    /// folder.
    pub fn set_download_folder(&mut self, dir: PathBuf) {
        self.download_folder = Some(dir);
    }

    /// The window's downloads.
    pub fn downloads(&self) -> &Entity<Downloads> {
        &self.downloads
    }

    // Opens a new tab on `connection` holding `rel`'s select and loads it (`load_relation`);
    // None when the tab cannot open.
    fn open_relation_tab(
        &mut self,
        connection: &str,
        rel: &RelationRef,
        table: bool,
        filter: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<Entity<QueryTab>> {
        let tab = self.open_unnumbered(connection, window, cx)?;
        let height = relation_editor_height(window);
        tab.update(cx, |t, _| t.set_editor_height(height));
        let browse = Browse::new(filter, None);
        self.load_relation(self.tabs.len() - 1, rel, table, browse, window, cx);
        Some(tab)
    }

    // Points tab `ix` at `rel`'s select, marked saved. A table loads its target and shows it as
    // `browse`; anything else runs the select at once.
    fn load_relation(
        &mut self,
        ix: usize,
        rel: &RelationRef,
        table: bool,
        browse: Browse,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(tab) = self.tabs.get(ix).cloned() else {
            return;
        };
        tab.update(cx, |t, cx| {
            point_at(t, rel, window, cx);
            // A table runs nothing until its target lands as a `BrowseEvent`.
            if table {
                t.model()
                    .clone()
                    .update(cx, |m, cx| m.load_target_browse(rel.clone(), browse, cx));
            } else {
                t.run_all(cx);
            }
            cx.notify();
        });
        // Activation ran before the tab had this origin, so reveal it now.
        self.show_in_explorer(ix, cx);
    }

    /// Opens the palette on the saved queries (`#` mode), read afresh so files added on disk show.
    pub fn open_query(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.open_palette(Mode::Queries, window, cx);
    }

    /// Opens the palette in `mode` over the explorer's loaded catalog, the saved queries (read
    /// afresh; an error shows "Cannot open") and the recent tables. Nothing without a workspace.
    pub fn open_palette(&mut self, mode: Mode, window: &mut Window, cx: &mut Context<Self>) {
        let (Some(ws), Some(sidebar)) = (self.workspace.clone(), self.sidebar.clone()) else {
            return;
        };
        let queries = match ws.saved_queries() {
            Ok(queries) => queries,
            Err(e) => return show_error("Cannot open", e.to_string(), window, cx),
        };
        let init = PaletteInit {
            sidebar,
            queries,
            recent: self.recent_tables.clone(),
        };
        let dir = ws.dir().to_path_buf();
        let palette = palette::open(init, mode, window, cx);
        cx.subscribe_in(&palette, window, move |this, _, event, window, cx| {
            window.close_dialog(cx);
            // A command acts on what is open now; every other row names something in `dir`.
            let command = matches!(event, PaletteEvent::Run(_));
            if command || this.still_in(&dir, STALE_LIST, window, cx) {
                this.on_palette(event, window, cx);
            }
        })
        .detach();
    }

    /// The tables opened since the workspace was, newest first (at most 20).
    pub fn recent_tables(&self) -> &[TableRef] {
        &self.recent_tables
    }

    // Connections are named in palette rows; a name the workspace no longer has opens nothing
    // and says so.
    fn on_palette(&mut self, event: &PaletteEvent, window: &mut Window, cx: &mut Context<Self>) {
        match event {
            PaletteEvent::OpenTable(t) => {
                self.open_relation_named(&t.connection, &t.rel, t.kind, window, cx)
            }
            PaletteEvent::OpenQuery(q) => self.open_saved(q, window, cx),
            PaletteEvent::OpenConnection(name) => self.open_connection_named(name, window, cx),
            PaletteEvent::Run(cmd) => self.run_palette_command(*cmd, window, cx),
        }
    }

    /// Runs `cmd` after the palette closed. Tab commands (RunStatement, RunAll, FormatSql,
    /// ToggleComment, CancelQuery, CountRows) focus the active tab's editor and dispatch the action; the rest call the
    /// shell's own method. Without a tab, tab commands do nothing.
    pub fn run_palette_command(
        &mut self,
        cmd: PaletteCommand,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use PaletteCommand as C;
        match cmd {
            C::NewTab => self.new_tab(window, cx),
            C::CloseTab => {
                if let Some(ix) = self.active {
                    self.close_tab_at(ix, window, cx);
                }
            }
            C::CloseResult | C::CloseAllResults => {
                self.close_active_results(cmd == C::CloseAllResults, window, cx)
            }
            C::CloseOtherResults => self.drop_other_results(self.active, window, cx),
            C::SaveQuery => self.save_active(window, cx),
            C::NewConnection => self.new_connection(window, cx),
            C::NewIndex => self.new_index_on_selection(window, cx),
            C::ReloadWorkspace => self.reload_workspace(window, cx),
            C::OpenWorkspace => self.prompt_open(window, cx),
            C::CloseWorkspace => self.close_workspace(window, cx),
            C::ToggleHistory => self.toggle_history(cx),
            C::ToggleRowInspector => self.toggle_inspector(cx),
            C::ToggleValuePanel => self.toggle_value_panel(cx),
            C::CycleAppearance => self.cycle_appearance(cx),
            C::OpenSettings => self.open_settings(window, cx),
            C::DiscardLeftTabs => self.discard_left_tabs(window, cx),
            C::JoinTeamWorkspace => self.open_team_dialog(TeamDialogMode::Join, window, cx),
            C::TeamSignOut => self.team_sign_out(window, cx),
            C::CheckForUpdates => updates::check_now(cx),
            C::InstallShellCommand => shell_link::run(ShellLinkAction::Install, window, cx),
            C::RemoveShellCommand => shell_link::run(ShellLinkAction::Remove, window, cx),
            // Like the `query-save` button: focus the editor so the action reaches the tab's
            // own handlers, whatever the dialog refocused on close.
            C::RunStatement
            | C::RunAll
            | C::FormatSql
            | C::Explain
            | C::ExplainAnalyze
            | C::ToggleComment
            | C::CancelQuery
            | C::CountRows => {
                let (Some(tab), Some(action)) = (self.tab().cloned(), cmd.action()) else {
                    return;
                };
                let editor = tab.read(cx).editor().clone();
                editor.update(cx, |e, cx| e.focus(window, cx));
                window.dispatch_action(action, cx);
            }
            // The palette handles it itself and never emits it.
            C::KeyboardShortcuts => {}
        }
    }

    /// Activates the tab holding `q`, else opens it in a new tab on its folder's connection
    /// (no folder: the active tab's, else the first). A folder whose connection is gone asks
    /// which to use, judged by the workspace now, not when `q` was listed. A failed read shows
    /// "Cannot open".
    pub fn open_saved(&mut self, q: &SavedQuery, window: &mut Window, cx: &mut Context<Self>) {
        let Some(ws) = self.workspace.clone() else {
            return;
        };
        if let Some(ix) = self
            .tabs
            .iter()
            .position(|t| t.read(cx).file() == Some(q.path()))
        {
            return self.activate(ix, window, cx);
        }
        let text = match ws.read_query(q) {
            Ok(text) => text,
            Err(e) => return show_error("Cannot open", e.to_string(), window, cx),
        };
        // A folder naming a connection that is gone asks rather than landing on another one.
        let folder = ws.folder_connection(q.path());
        if let Some(gone) = folder.clone().filter(|name| ws.connection(name).is_none()) {
            let q = q.clone();
            let sql = text.clone();
            return self.ask_connection(
                &ws,
                &gone,
                &sql,
                window,
                cx,
                move |shell, name, window, cx| shell.open_saved_on(&q, name, text, window, cx),
            );
        }
        let Some(conn) = folder.or_else(|| self.unnamed_connection(&ws, cx)) else {
            return;
        };
        self.open_saved_on(q, &conn, text, window, cx);
    }

    // Opens `q`, read as `text`, in a new tab on `conn`, bound to its file. Nothing opens
    // while the window closes.
    fn open_saved_on(
        &mut self,
        q: &SavedQuery,
        conn: &str,
        text: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(tab) = self.open_unnumbered(conn, window, cx) else {
            return;
        };
        tab.update(cx, |t, cx| {
            t.set_sql(&text, window, cx);
            t.set_file(q.path().to_path_buf(), text.clone(), cx);
        });
        self.save_session(cx);
    }

    /// Saves the active tab: to its saved query or outside script when bound; else in a file
    /// session to a script picked in the save dialog, and in a workspace under a name asked
    /// for, relative to `queries/<connection>/`; the name dialog settles bad paths and overwrites.
    pub fn save_active(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(tab) = self.tab().cloned() else {
            return;
        };
        if let Some(binding) = binding_of(&tab, cx) {
            return self.save_bound(&tab, &binding, window, cx);
        }
        if let Some(database) = self.file.as_ref().map(|f| f.path.clone()) {
            return self.save_as_file(&tab, database, window, cx);
        }
        let conn = tab.read(cx).model().read(cx).spec().connection.clone();
        // The file takes the extension of the connection's query language (`.js` on MongoDB).
        let ext = tab
            .read(cx)
            .conn()
            .engine()
            .capabilities()
            .language
            .file_extension();
        let Some(ws) = self.workspace.clone() else {
            return;
        };
        let tab = tab.downgrade();
        let reply = ask_name("untitled", ext, &conn, ws, window, cx);
        cx.spawn_in(window, async move |this, cx| {
            let Ok(name) = reply.recv().await else {
                return;
            };
            let _ = this.update_in(cx, |shell, window, cx| {
                if let Some(tab) = tab.upgrade() {
                    shell.save_as(&tab, &conn, name.trim(), ext, window, cx);
                }
            });
        })
        .detach();
    }

    // Saves `tab` to its own file, unless the file changed since the tab last read or wrote
    // it: then asks Reload, Overwrite or Cancel. A deleted file is simply recreated, one that
    // cannot be read shows "Cannot save" and writes nothing, and a read-only script is refused.
    fn save_bound(
        &mut self,
        tab: &Entity<QueryTab>,
        binding: &FileBinding,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let FileBinding::Outside(path) = binding
            && self.refused_read_only(path, window, cx)
        {
            return;
        }
        match self.read_bound(binding) {
            Some(Ok(Some(text))) if tab.read(cx).disk() != Some(text.as_str()) => {}
            Some(Ok(_)) => return self.write_tab(tab, binding, window, cx),
            Some(Err(e)) => return show_error("Cannot save", e, window, cx),
            None => return,
        }
        let shown = match binding {
            FileBinding::Saved(path) | FileBinding::Outside(path) => path.display().to_string(),
        };
        let reply = ask(
            Ask {
                title: "The file changed on disk".into(),
                detail: Some(
                    format!(
                        "{shown} was changed outside this tab since the tab last loaded or saved it."
                    )
                    .into(),
                ),
                sql: None,
                language: "sql",
                choices: vec![
                    Choice {
                        id: "save-conflict-cancel",
                        label: "Cancel".into(),
                        danger: false,
                    },
                    Choice {
                        id: "save-conflict-reload",
                        label: "Reload".into(),
                        danger: false,
                    },
                    Choice {
                        id: "save-conflict-overwrite",
                        label: "Overwrite".into(),
                        danger: true,
                    },
                ],
                default: 0,
                cancel: 0,
            },
            window,
            cx,
        );
        let (tab, binding) = (tab.downgrade(), binding.clone());
        cx.spawn_in(window, async move |this, cx| {
            let Ok(choice @ 1..=2) = reply.recv().await else {
                return;
            };
            let _ = this.update_in(cx, |shell, window, cx| {
                let Some(tab) = tab.upgrade() else {
                    return;
                };
                if choice == 2 {
                    return shell.write_tab(&tab, &binding, window, cx);
                }
                shell.reload_tab(&tab, &binding, window, cx);
            });
        })
        .detach();
    }

    // Replaces `tab`'s text with what its file holds now, read again since the question was
    // asked; a file gone or unreadable meanwhile shows "Cannot reload" and changes nothing.
    fn reload_tab(
        &mut self,
        tab: &Entity<QueryTab>,
        binding: &FileBinding,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let text = match self.read_bound(binding) {
            Some(Ok(Some(text))) => text,
            Some(Ok(None)) => {
                let (FileBinding::Saved(path) | FileBinding::Outside(path)) = binding;
                let gone = format!("{} no longer exists.", path.display());
                return show_error("Cannot reload", gone, window, cx);
            }
            Some(Err(e)) => return show_error("Cannot reload", e, window, cx),
            None => return,
        };
        tab.update(cx, |t, cx| {
            t.set_sql(&text, window, cx);
            match binding {
                FileBinding::Saved(rel) => t.set_file(rel.clone(), text.clone(), cx),
                FileBinding::Outside(path) => {
                    t.set_outside_file(path.clone(), Some(text.clone()), cx);
                }
            }
        });
        self.save_session(cx);
        cx.notify();
    }

    // Saves `tab` as `name` with extension `ext` in `conn`'s folder, over any file there: the
    // name dialog has already asked about it.
    fn save_as(
        &mut self,
        tab: &Entity<QueryTab>,
        conn: &str,
        name: &str,
        ext: &'static str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // The dialog refuses these; a caller that skipped it writes nothing.
        if name_problem(name, ext).is_some() {
            return;
        }
        let binding = FileBinding::Saved(query_rel(conn, name, ext));
        self.write_tab(tab, &binding, window, cx);
    }

    // Asks where to save `tab` as a script, in the folder of the file session's `database`,
    // and saves there once the pick passes `save_target` and is writable.
    fn save_as_file(
        &mut self,
        tab: &Entity<QueryTab>,
        database: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let dir = database
            .parent()
            .map_or_else(PathBuf::new, Path::to_path_buf);
        let reply = cx.prompt_for_new_path(&dir, Some("query.sql"));
        let tab = tab.downgrade();
        cx.spawn_in(window, async move |this, cx| {
            let picked = match reply.await {
                Ok(Ok(Some(path))) => path,
                Ok(Ok(None)) | Err(_) => return,
                Ok(Err(e)) => {
                    let _ = this.update_in(cx, |_, window, cx| {
                        show_error("Cannot save", e.to_string(), window, cx);
                    });
                    return;
                }
            };
            let _ = this.update_in(cx, |shell, window, cx| {
                let Some(tab) = tab.upgrade().filter(|_| !shell.closing) else {
                    return;
                };
                let target = match save_target(&picked, &database) {
                    Ok(target) => target,
                    Err(text) => {
                        let kind = ui::NoticeKind::Warning;
                        return ui::notice(window, cx, ui::Notice { text, kind });
                    }
                };
                if !shell.refused_read_only(&target, window, cx) {
                    shell.write_tab(&tab, &FileBinding::Outside(target), window, cx);
                }
            });
        })
        .detach();
    }

    // True after telling the user why the script at `path` cannot be written: it is read-only,
    // or its permissions cannot be read. A missing file counts as writable, so the write makes
    // it or reports its own error; the atomic rename would otherwise replace a read-only file.
    fn refused_read_only(&self, path: &Path, window: &mut Window, cx: &mut Context<Self>) -> bool {
        match std::fs::metadata(path) {
            Ok(meta) if meta.permissions().readonly() => {
                let text = format!("{} is read-only", file_name_of(path));
                let kind = ui::NoticeKind::Warning;
                ui::notice(window, cx, ui::Notice { text, kind });
                true
            }
            Ok(_) => false,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
            Err(e) => {
                show_error("Cannot save", e.to_string(), window, cx);
                true
            }
        }
    }

    // What the file `binding` names holds now (None inside: missing); None when a saved
    // query has no workspace to read it from.
    fn read_bound(&self, binding: &FileBinding) -> Option<Result<Option<String>, String>> {
        let read = match binding {
            FileBinding::Saved(rel) => self.workspace.as_ref()?.read_query_at(rel),
            FileBinding::Outside(path) => read_text_file(path),
        };
        Some(read.map_err(|e| e.to_string()))
    }

    // Writes `tab`'s text to the file `binding` names (a saved query through core, a script
    // atomically), ties the tab to it and says where it went; a refusal or I/O error is
    // shown and leaves the tab as it was.
    fn write_tab(
        &mut self,
        tab: &Entity<QueryTab>,
        binding: &FileBinding,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let sql = tab.read(cx).sql(cx);
        let written = match binding {
            FileBinding::Saved(rel) => {
                let Some(ws) = self.workspace.clone() else {
                    return;
                };
                ws.write_query(rel, &sql)
                    .map(|q| FileBinding::Saved(q.path().to_path_buf()))
            }
            FileBinding::Outside(path) => {
                write_text_atomic(path, &sql).map(|()| FileBinding::Outside(path.clone()))
            }
        };
        match written {
            Ok(bound) => {
                // Only one tab is ever bound to a file: another tab on it keeps its text, unbound.
                let unbound: Vec<_> = self
                    .tabs
                    .iter()
                    .filter(|t| *t != tab && binding_of(t, cx).as_ref() == Some(&bound))
                    .cloned()
                    .collect();
                // An unbound tab keeps its remembered values under its own key.
                for other in unbound {
                    other.update(cx, |t, cx| {
                        let old = t.param_key(cx);
                        t.unbind_file(cx);
                        let new = t.param_key(cx);
                        cx.default_global::<ParamMemory>().moved(&old, new);
                    });
                    self.number_untitled(&other, cx);
                }
                let shown = match &bound {
                    FileBinding::Saved(rel) => rel.display().to_string(),
                    FileBinding::Outside(path) => file_name_of(path),
                };
                // Remembered parameter values follow the tab to the file it now names.
                tab.update(cx, |t, cx| {
                    let old = t.param_key(cx);
                    match bound {
                        FileBinding::Saved(rel) => t.set_file(rel, sql, cx),
                        FileBinding::Outside(path) => t.set_outside_file(path, Some(sql), cx),
                    }
                    let new = t.param_key(cx);
                    cx.default_global::<ParamMemory>().moved(&old, new);
                });
                let text = format!("Saved {shown}");
                let kind = ui::NoticeKind::Success;
                ui::notice(window, cx, ui::Notice { text, kind });
            }
            // A script refused for what is at its path, as when a database replaced it.
            Err(QueryFileError::Refused { reason: text, .. })
                if matches!(binding, FileBinding::Outside(_)) =>
            {
                let kind = ui::NoticeKind::Warning;
                ui::notice(window, cx, ui::Notice { text, kind });
            }
            Err(e) => show_error("Cannot save", e.to_string(), window, cx),
        }
        self.save_session(cx);
        cx.notify();
    }

    /// Closes tab `ix`, first asking when it has staged edits, a value panel draft, edited SQL
    /// or a running statement, since closing loses them; one question names every loss. An
    /// open transaction is committed or rolled back before any of that. An edited saved
    /// query is offered Save, which writes the file and closes only once it is written.
    pub fn close_tab_at(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(tab) = self.tabs.get(ix) else {
            return;
        };
        // An open transaction is settled first; the close then asks its own questions again.
        if txn_open(tab, cx) {
            let id = tab.entity_id();
            return self.ask_txn(
                vec![tab.clone()],
                "Closing the tab",
                window,
                cx,
                move |shell, window, cx| {
                    if let Some(ix) = shell.tabs.iter().position(|t| t.entity_id() == id) {
                        shell.close_tab_at(ix, window, cx);
                    }
                },
            );
        }
        let fields = settle_all(std::iter::once(tab), window, cx);
        let fields = field_detail("Closing the tab", fields);
        let edited = tab.read(cx).edited(cx);
        let binding = binding_of(tab, cx);
        // Closing a tab answers its open apply prompt with a roll back, so it asks nothing more.
        let staged = if tab.read(cx).apply_dialog_open() {
            0
        } else {
            staged_count(tab, cx)
        };
        let running = running_detail("Closing", &running_titles(std::iter::once(tab), cx));
        let unsaved = edited.then(|| unsaved_detail(binding.as_ref()));
        let drafts = draft_detail(
            "Closing the tab",
            self.value_panel.read(cx).drafts_for(tab.entity_id()),
        );
        let rest = [drafts, fields, running, unsaved];
        if staged == 0 && rest.iter().all(Option::is_none) {
            return self.remove_tab(ix, window, cx);
        }
        let save = edited && binding.is_some();
        // Beside Save, the button names what happens to the SQL that Save would write.
        let (title, go) = match staged {
            0 if save => ("Close this tab?".to_owned(), "Discard"),
            0 => ("Close this tab?".to_owned(), "Close"),
            n => (discard_title(n), "Discard"),
        };
        let drops = (staged > 0).then(|| discard_drops("Closing the tab", staged));
        let detail = (drops.into_iter())
            .chain(rest.into_iter().flatten())
            .collect::<Vec<_>>()
            .join(" ");
        let id = tab.entity_id();
        self.ask_or_save(
            title,
            detail,
            Answers { keep: "Keep", go },
            save,
            window,
            cx,
            move |shell, save, window, cx| {
                // Other tabs may have closed meanwhile, so find this one again by identity.
                let Some(ix) = shell.tabs.iter().position(|t| t.entity_id() == id) else {
                    return;
                };
                if save {
                    let tab = shell.tabs[ix].clone();
                    let Some(binding) = binding_of(&tab, cx) else {
                        return;
                    };
                    shell.save_bound(&tab, &binding, window, cx);
                    // A failed write or a conflict question leaves the SQL edited and the tab open.
                    if tab.read(cx).edited(cx) {
                        return;
                    }
                }
                if let Some(ix) = shell.tabs.iter().position(|t| t.entity_id() == id) {
                    shell.remove_tab(ix, window, cx);
                }
            },
        );
    }

    /// Closes every tab except `keep` (all with None), asking once when any closing tab holds
    /// staged edits, a value panel draft, unsaved SQL or a running statement; Keep closes none.
    pub fn close_tabs_except(
        &mut self,
        keep: Option<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let closing: Vec<&Entity<QueryTab>> = self
            .tabs
            .iter()
            .enumerate()
            .filter(|(ix, _)| Some(*ix) != keep)
            .map(|(_, t)| t)
            .collect();
        // As in `close_tab_at`, open transactions are settled first and the close starts over.
        let open = open_txns(closing.iter().copied(), cx);
        if !open.is_empty() {
            let keep_id = keep.and_then(|ix| self.tabs.get(ix)).map(|t| t.entity_id());
            return self.ask_txn(
                open,
                "Closing these tabs",
                window,
                cx,
                move |shell, w, cx| {
                    let keep =
                        keep_id.and_then(|id| shell.tabs.iter().position(|t| t.entity_id() == id));
                    if keep_id.is_none() || keep.is_some() {
                        shell.close_tabs_except(keep, w, cx);
                    }
                },
            );
        }
        let fields = settle_all(closing.iter().copied(), window, cx);
        let running = running_titles(closing.iter().copied(), cx);
        // As in `close_tab_at`, a tab whose apply prompt is open rolls back without asking.
        let staged: usize = closing
            .iter()
            .filter(|t| !t.read(cx).apply_dialog_open())
            .map(|t| staged_count(t, cx))
            .sum();
        let edited = closing.iter().filter(|t| t.read(cx).edited(cx)).count();
        let ids: Vec<EntityId> = closing.iter().map(|t| t.entity_id()).collect();
        let keep = keep.and_then(|ix| self.tabs.get(ix)).map(|t| t.entity_id());
        let panel = self.value_panel.read(cx);
        let drafts: usize = ids.iter().map(|id| panel.drafts_for(*id)).sum();
        if staged + edited + drafts + fields == 0 && running.is_empty() {
            return self.remove_tabs(&ids, keep, window, cx);
        }
        let (ask, verb) = match closing.len() {
            1 => ("Close this tab?", "Closing the tab"),
            _ => ("Close these tabs?", "Closing the tabs"),
        };
        let (title, go) = match staged {
            0 => (ask.to_owned(), "Close"),
            n => (discard_title(n), "Discard"),
        };
        let drops = (staged > 0).then(|| discard_drops(verb, staged));
        let unsaved = match edited {
            0 => None,
            1 => Some("1 closing tab has SQL not saved anywhere.".to_owned()),
            n => Some(format!("{n} closing tabs have SQL not saved anywhere.")),
        };
        let (drafts, fields) = (draft_detail(verb, drafts), field_detail(verb, fields));
        let detail = [
            drops,
            drafts,
            fields,
            running_detail(verb, &running),
            unsaved,
        ]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(" ");
        self.ask_once(
            title,
            detail,
            Answers { keep: "Keep", go },
            window,
            cx,
            move |shell, window, cx| shell.remove_tabs(&ids, keep, window, cx),
        );
    }

    /// Drops the results of every tab but `keep` (all with None), keeping each tab, its SQL
    /// and history. A parked read is ended with its session; a tab that is busy or holds work
    /// keeps its results, and one notice then names each such tab with its reason.
    pub fn drop_other_results(
        &mut self,
        keep: Option<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (mut kept, mut ended, mut closings) = (Vec::new(), Vec::new(), Vec::new());
        for (ix, tab) in self.tabs.iter().enumerate() {
            if Some(ix) == keep {
                continue;
            }
            let model = tab.read(cx).model().clone();
            let reason = kept_reason(
                txn_open(tab, cx),
                model.read(cx).drop_refusal(),
                tab.read(cx).apply_dialog_open(),
                self.value_panel.read(cx).drafts_for(tab.entity_id()),
            );
            if let Some(reason) = reason {
                kept.push((tab.read(cx).title(), reason));
                continue;
            }
            // A parked read is ended first, as closing the tab would, its closing kept to drain.
            let m = model.read(cx);
            if m.paused().is_some() || m.parked_at_cap().is_some() {
                let closing = model.update(cx, |m, cx| m.disconnect(cx));
                closings.push(closing);
                ended.push(tab.read(cx).title());
            }
            if model.update(cx, |m, cx| m.drop_results(cx)) {
                let pane = tab.read(cx).results_pane().clone();
                pane.update(cx, |p, cx| p.reset_dropped(window, cx));
            }
        }
        for closing in closings {
            let settled = self.settle(closing, cx);
            self.keep_closing(settled, cx);
        }
        if let Some(text) = kept_results_notice(&kept, &ended) {
            let kind = ui::NoticeKind::Info;
            ui::notice(window, cx, ui::Notice { text, kind });
        }
    }

    // Closes the results `which` of `tab`. The pane cannot tell that the value panel holds a draft
    // on one of them, so its closes come through here.
    fn close_results(
        &mut self,
        tab: &Entity<QueryTab>,
        which: &[usize],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let drafts = self.value_panel.read(cx).drafts_for(tab.entity_id()) > 0;
        let pane = tab.read(cx).results_pane().clone();
        pane.update(cx, |p, cx| p.close_results(which, drafts, window, cx));
    }

    // Closes the active tab's shown result, or `all` its results. Without a tab or a result it
    // does nothing.
    fn close_active_results(&mut self, all: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(tab) = self.active.map(|ix| self.tabs[ix].clone()) else {
            return;
        };
        let which: Vec<usize> = if all {
            (0..tab.read(cx).model().read(cx).results().len()).collect()
        } else {
            let pane = tab.read(cx).results_pane().read(cx);
            pane.subject(cx).into_iter().collect()
        };
        self.close_results(&tab, &which, window, cx);
    }

    /// Removes the tabs `ids` still open, asking nothing, with nothing active, so no closing tab
    /// is activated (and connected) on the way, then activates `keep`, else the first tab left.
    pub fn remove_tabs(
        &mut self,
        ids: &[EntityId],
        keep: Option<EntityId>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.active = None;
        for id in ids {
            if let Some(ix) = self.tabs.iter().position(|t| t.entity_id() == *id) {
                self.remove_tab(ix, window, cx);
            }
        }
        if self.tabs.is_empty() {
            return;
        }
        let next = keep
            .and_then(|k| self.tabs.iter().position(|t| t.entity_id() == k))
            .unwrap_or(0);
        self.activate(next, window, cx);
    }

    /// Asks for a label (`confirm::ask_text`, initial: the current title, empty refused);
    /// nothing on a tab bound to a saved query or script, whose title stays its file name.
    pub fn rename_tab(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(tab) = self.tabs.get(ix) else {
            return;
        };
        if binding_of(tab, cx).is_some() {
            return;
        }
        let spec = TextAsk {
            title: "Rename tab".into(),
            hint: "Name shown on the tab".into(),
            ok: "Rename".into(),
            initial: tab.read(cx).title(),
            check: Rc::new(|name: &str| name.is_empty().then(|| "Enter a name.".into())),
        };
        let tab = tab.downgrade();
        let reply = ask_text(spec, window, cx);
        cx.spawn_in(window, async move |_, cx| {
            let Ok(name) = reply.recv().await else { return };
            let _ = tab.update(cx, |t, cx| t.set_label(Some(name), cx));
        })
        .detach();
    }

    /// A new tab on tab `ix`'s connection holding its SQL, activated, unsaved, never run.
    pub fn duplicate_tab(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(tab) = self.tabs.get(ix) else {
            return;
        };
        let (name, sql) = {
            let t = tab.read(cx);
            (t.model().read(cx).spec().connection.clone(), t.sql(cx))
        };
        // A fresh "Query N" keeps an empty baseline, so the copied SQL reads as unsaved.
        let Some(copy) = self.open_unnumbered(&name, window, cx) else {
            return;
        };
        self.number_untitled(&copy, cx);
        copy.update(cx, |t, cx| t.set_sql(&sql, window, cx));
    }

    /// Activates tab `ix`, then `save_active`.
    pub fn save_tab(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        if ix < self.tabs.len() {
            self.activate(ix, window, cx);
            self.save_active(window, cx);
        }
    }

    // Hands the explorer every tab session's news per connection name, and the
    // connections a tab session reported read-only, which the lock draws like the badge.
    fn sync_links(&self, cx: &mut Context<Self>) {
        let Some(sidebar) = self.sidebar.clone() else {
            return;
        };
        let mut links: HashMap<String, Vec<LinkNews>> = HashMap::new();
        let mut read_only = HashSet::new();
        for tab in &self.tabs {
            let model = tab.read(cx).model().read(cx);
            let entry = links.entry(model.spec().connection.clone()).or_default();
            entry.push(model.news());
            if model.read_only() == Some(true) {
                read_only.insert(model.spec().connection.clone());
            }
        }
        sidebar.update(cx, |s, cx| {
            s.set_session_links(links, cx);
            s.set_session_read_only(read_only, cx);
        });
    }

    // Drops tab `ix` with its draft and closes its session without waiting. The active tab
    // keeps its place when another closes; closing the active one activates the tab now at
    // its index.
    fn remove_tab(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        let tab = self.tabs.remove(ix);
        self.tab_recency.remove(tab.entity_id());
        // Closing the tab rolls its held transaction back, so its Commit dialog goes too.
        if tab.read(cx).apply_dialog_open() {
            window.close_dialog(cx);
        }
        tab.update(cx, |t, cx| t.discard_draft(cx));
        drop(self.tab_observes.remove(ix));
        let model = tab.read(cx).model().clone();
        let closing = model.update(cx, |m, cx| m.close(cx));
        let settled = self.settle(closing, cx);
        self.keep_closing(settled, cx);
        self.sync_links(cx);
        let next = match self.active {
            _ if self.tabs.is_empty() => None,
            Some(a) if a > ix => Some(a - 1),
            Some(a) if a == ix => Some(ix.min(self.tabs.len() - 1)),
            other => other,
        };
        self.active = None;
        match next {
            Some(next) => self.activate(next, window, cx),
            // The root keeps focus so the window-wide keys still reach the shell.
            None => {
                self.follow_active(window, cx);
                window.focus(&self.focus, cx);
            }
        }
        // After the follow above, which parks a draft and holds a form of the closing tab.
        self.inspector.update(cx, |i, _| i.keep_tabs(&self.tabs));
        self.value_panel
            .update(cx, |p, _| p.drop_tab(tab.entity_id()));
        self.save_session(cx);
        // Reseated once this update drops the closed model, so the woken tabs' observes see no fresh
        // fall. The last drawn frame may hold a shown tab's model past that; the old total stored
        // then only makes the next model event wake the paused tabs once more.
        let shell = cx.weak_entity();
        cx.defer(move |cx| {
            shell
                .update(cx, |this, cx| this.note_ledger(this.ledger.total(), cx))
                .ok();
        });
        self.wake_tabs(model.entity_id(), self.ledger.total(), cx);
        cx.notify();
    }

    // Reseats the ledger total last seen at `total`. A fall counts toward giving freed memory
    // back to the OS, which a task debounces and runs off the UI thread, one release at a time.
    fn note_ledger(&mut self, total: u64, cx: &mut Context<Self>) {
        if total < self.ledger_seen && self.services.release_memory.is_some() {
            let now = cx.background_executor().now();
            self.trimmer.on_ledger_fall(self.ledger_seen - total, now);
            self.drive_trims(cx);
        }
        self.ledger_seen = total;
    }

    fn drive_trims(&mut self, cx: &mut Context<Self>) {
        let Some(release) = self.services.release_memory.clone() else {
            return;
        };
        if self.trim_driving || self.trimmer.due().is_none() {
            return;
        }
        self.trim_driving = true;
        // Sleeps until the trimmer's due time, which a later fall may push back, and stops once
        // nothing more is due; falls during a release are picked up when it ends.
        cx.spawn(async move |this, cx| {
            loop {
                let Ok(next) = this.update(cx, |s, cx| {
                    let now = cx.background_executor().now();
                    if s.trimmer.poll(now) {
                        return TrimStep::Release;
                    }
                    match s.trimmer.due() {
                        Some(due) => TrimStep::Sleep(due.saturating_duration_since(now)),
                        None => {
                            s.trim_driving = false;
                            TrimStep::Stop
                        }
                    }
                }) else {
                    return;
                };
                match next {
                    TrimStep::Stop => return,
                    TrimStep::Sleep(wait) => cx.background_executor().timer(wait).await,
                    TrimStep::Release => {
                        let release = Arc::clone(&release);
                        // A panicking release must still mark the trim finished, or trims
                        // would stop for the rest of the session.
                        cx.background_spawn(async move {
                            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                release()
                            }));
                        })
                        .await;
                        if this.update(cx, |s, _| s.trimmer.finished()).is_err() {
                            return;
                        }
                    }
                }
            }
        })
        .detach();
    }

    // Notifies the open tabs but `except` that the total cap held when the ledger stood at
    // `before`, so their footers re-read the total; any other tab is left alone.
    fn wake_tabs(&self, except: EntityId, before: u64, cx: &mut Context<Self>) {
        for tab in &self.tabs {
            let model = tab.read(cx).model().clone();
            if model.entity_id() != except && paused_by_total(model.read(cx), before) {
                model.update(cx, |_, cx| cx.notify());
            }
        }
    }

    // Closes every tab's session without waiting, for a workspace change. Drafts and the
    // saved session stay, so the workspace reopens with these tabs.
    fn close_all_tabs(&mut self, cx: &mut Context<Self>) {
        self.tab_observes.clear();
        self.tab_recency = Recent::default();
        self.active = None;
        self.value_panel.update(cx, |p, cx| p.drop_all(cx));
        for tab in std::mem::take(&mut self.tabs) {
            let model = tab.read(cx).model().clone();
            let closing = model.update(cx, |m, cx| m.close(cx));
            // The workspace leaves with its tabs, so a refresh they owed has no one to go to.
            self.keep_closing(closing.wait().map(drop), cx);
        }
        self.sync_links(cx);
    }

    // Drains a tab's or catalog's closing off the main thread at once, since an undrained one
    // keeps its runner blocked on a full channel, and keeps it for a window close to wait on.
    fn keep_closing(
        &mut self,
        closing: impl Future<Output = ()> + Send + 'static,
        cx: &mut Context<Self>,
    ) {
        self.closings
            .retain(|(done, _)| !done.load(Ordering::SeqCst));
        let done = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&done);
        let task = cx.background_spawn(async move {
            closing.await;
            flag.store(true, Ordering::SeqCst);
        });
        self.closings.push((done, Some(task)));
    }

    // Drains `closing` like any other, then pays what its session owed on the main thread.
    fn settle(
        &self,
        closing: Closing,
        cx: &mut Context<Self>,
    ) -> impl Future<Output = ()> + Send + 'static + use<> {
        let (tx, rx) = async_channel::bounded::<String>(1);
        cx.spawn(async move |this, cx| {
            if let Ok(connection) = rx.recv().await {
                let _ = this.update(cx, |s, cx| s.schema_changed(&connection, cx));
            }
        })
        .detach();
        async move {
            if let Some(connection) = closing.wait().await {
                let _ = tx.try_send(connection);
            }
        }
    }

    // Reloads what shows `connection`'s schema: the explorer, and the definition dock while it
    // is open. Only over an open catalog session, so DDL after a disconnect does not reconnect.
    fn schema_changed(&mut self, connection: &str, cx: &mut Context<Self>) {
        let Some(sidebar) = self.sidebar.clone() else {
            return;
        };
        let shown = (self.dock == Dock::Definition)
            .then(|| self.definition_panel.read(cx).reload_target())
            .flatten()
            .filter(|(shown, _)| runs_on(shown, connection));
        sidebar.update(cx, |s, cx| {
            s.refresh_quietly(connection, cx);
            if let Some((shown, object)) = shown
                && s.has_catalog(&shown)
            {
                s.load_definition(&shown, &object, cx);
            }
        });
    }

    // Stops the team sync off the UI thread, keeping its flush for a window close to wait on.
    fn stop_team(&mut self, cx: &mut Context<Self>) {
        if let Some((team, _)) = self.team.take()
            && let Some(stopping) = team.update(cx, |t, _| t.stop())
        {
            self.keep_closing(stopping, cx);
        }
    }

    /// The open workspace's team session, if it has one.
    pub fn team(&self) -> Option<&Entity<TeamSession>> {
        self.team.as_ref().map(|(team, _)| team)
    }

    /// Signs the open team workspace's account out: `team_logout` on the background executor,
    /// then `TeamSession::retry`, so the chip lands on Signed out. Nothing without a session.
    pub fn team_sign_out(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (Some(team), Some(hooks)) = (self.team().cloned(), team::hooks(cx)) else {
            return;
        };
        let record = team.read(cx).record().clone();
        // Revoking talks to the server and the token store may block, so neither runs here.
        let job = cx.background_spawn(async move {
            let server = ServerUrl::parse(&record.server).map_err(|e| e.to_string())?;
            match team_logout(
                hooks.tokens().as_ref(),
                hooks.paths(),
                &server,
                Some(&record.username),
            ) {
                Ok(report) => Ok(!report.revoked),
                // An account already gone is as signed out as one just removed.
                Err(LogoutError::NotSignedIn { .. }) => Ok(false),
                Err(e) => Err(e.to_string()),
            }
        });
        // A workspace closed meanwhile has no session left to tell.
        let team = team.downgrade();
        cx.spawn_in(window, async move |_, cx| {
            let outcome = job.await;
            let _ = team.update(cx, |t, cx| match outcome {
                // The next cycle finds no token and reports Signed out.
                Ok(live) => {
                    t.set_revoke_note(live.then_some(team_view::NOT_REVOKED), cx);
                    t.retry();
                }
                Err(why) => t.set_sign_out_error(Some(why), cx),
            });
        })
        .detach();
    }

    /// How many times the app state file has been written since start.
    pub fn state_writes(&self) -> usize {
        self.state_file.writes()
    }

    /// How many closed tabs' and catalogs' sessions, and stopped team syncs, are still closing.
    pub fn pending_closings(&self) -> usize {
        self.closings
            .iter()
            .filter(|(done, _)| !done.load(Ordering::SeqCst))
            .count()
    }

    /// `open_workspace(dir)` once every tab's draft is written, so the tabs come back when
    /// this workspace reopens; first asking, in one question, when a draft cannot be written,
    /// edits are staged or a statement runs. Does nothing while the window is closing, so the
    /// saved session stays as it was.
    pub fn switch_workspace(&mut self, dir: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        self.switch_to(Some(dir), window, cx);
    }

    /// `switch_workspace` to no workspace: once asked as for a switch, closes the open one,
    /// shows the welcome view and forgets it as the next start's. Nothing without one.
    pub fn close_workspace(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.workspace.is_some() {
            self.switch_to(None, window, cx);
        }
    }

    // The one way a workspace changes in a window: `Some` opens that folder, `None` returns
    // to the welcome view, both behind the same keep or discard question.
    fn switch_to(&mut self, target: Option<PathBuf>, window: &mut Window, cx: &mut Context<Self>) {
        if self.closing {
            return;
        }
        // From an open workspace, the same folder (by any path) is a no-op and one that cannot
        // open is refused before anything closes; the welcome view shows its own error instead.
        if let (Some(dir), Some(ws)) = (&target, &self.workspace) {
            if std::fs::canonicalize(dir).is_ok_and(|real| real == ws.dir()) {
                return;
            }
            if let Err(e) = Workspace::open(dir) {
                self.refresh_recents();
                cx.notify();
                return show_error("Cannot open workspace", e.to_string(), window, cx);
            }
        }
        let verb = match target {
            Some(_) => "Switching workspaces",
            None => "Closing the workspace",
        };
        // Open transactions are settled first; the switch then starts over and asks the rest.
        let open = open_txns(self.tabs.iter(), cx);
        if !open.is_empty() {
            return self.ask_txn(open, verb, window, cx, move |shell, window, cx| {
                shell.switch_to(target, window, cx)
            });
        }
        self.guard_discard(verb, window, cx, move |shell, window, cx| {
            shell.enter(target, window, cx);
        });
    }

    // Runs `then` at once when no draft, staged edit, typed connection form or running statement
    // is at risk, else behind the keep-or-discard question that names `verb` as what drops them.
    fn guard_discard(
        &mut self,
        verb: &'static str,
        window: &mut Window,
        cx: &mut Context<Self>,
        then: impl FnOnce(&mut Self, &mut Window, &mut Context<Self>) + 'static,
    ) {
        let fields = settle_all(self.tabs.iter(), window, cx);
        let lost = self.flush_drafts(cx);
        let staged = self.staged_total(cx);
        let running = running_titles(self.tabs.iter(), cx);
        let drafts = self.value_panel.read(cx).drafts_total();
        let form = self.form_unsaved(cx);
        if staged + lost + drafts + fields == 0 && running.is_empty() && !form {
            return then(self, window, cx);
        }
        let (title, go, mut parts) = match staged {
            0 => ("Close the open tabs?".to_owned(), "Close", Vec::new()),
            n => (discard_title(n), "Discard", vec![discard_drops(verb, n)]),
        };
        parts.extend(draft_detail(verb, drafts));
        parts.extend(field_detail(verb, fields));
        parts.extend((lost > 0).then(|| lost_detail(lost)));
        parts.extend(form.then(|| format!("{verb} drops unsaved changes in the connection form.")));
        parts.extend(running_detail(verb, &running));
        let opened = self.workspace.as_ref().map(|ws| ws.dir().to_path_buf());
        self.ask_once(
            title,
            parts.join(" "),
            Answers { keep: "Keep", go },
            window,
            cx,
            move |s, w, cx| {
                if opened.is_none_or(|dir| s.still_in(&dir, STALE_DIALOG, w, cx)) {
                    // Agreed now, so a later step does not ask about it again.
                    if form {
                        s.shut_connection_form(w, cx);
                    }
                    then(s, w, cx);
                }
            },
        );
    }

    // Closes the connection form with all that lies above it: it could save nowhere once its
    // workspace is gone.
    fn shut_connection_form(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.drop_connection_form(window, cx) {
            window.close_all_dialogs(cx);
        }
    }

    // Whether the open connection form holds changes that are not saved.
    fn form_unsaved(&self, cx: &App) -> bool {
        let form = self.connection_form.as_ref();
        form.is_some_and(|(f, _)| f.read(cx).unsaved(cx))
    }

    /// Opens `path`, handed over by the operating system, without dropping work silently:
    /// a file that cannot open is refused before anything closes, the file already open only
    /// stays, and anything else goes behind the keep-or-discard question a workspace switch
    /// asks. A request while its own question is up replaces the target.
    pub fn open_requested(&mut self, path: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        if self.closing {
            return;
        }
        // With a workspace open a bad file is refused in a dialog; the welcome view instead
        // goes the `open_file` way, which shows its own error.
        let resolved = resolve_file(&path).and_then(|(canonical, kind)| {
            if kind == FileKind::Script {
                script_text(&canonical)?;
            }
            Ok(canonical)
        });
        let canonical = match resolved {
            Ok(canonical) => canonical,
            Err(e) if self.workspace.is_some() => {
                return show_error("Cannot open file", e, window, cx);
            }
            Err(_) => path,
        };
        let open = self.file.as_ref().map(|f| &f.path);
        if open.is_some_and(|p| std::fs::canonicalize(p).is_ok_and(|real| real == canonical)) {
            return;
        }
        // Only the question this method asked takes a newer path; any other question on
        // screen keeps the user's attention and the request is dropped.
        if let Some(q) = &self.asking {
            if Some(q.serial) == self.os_open_question {
                self.os_open_pending = Some(canonical);
            } else {
                eprintln!(
                    "dbento: skipped opening {}: another question is open",
                    canonical.display()
                );
            }
            return;
        }
        // Open transactions are settled first, as for a workspace switch; the request then
        // starts over and asks the rest.
        let open = open_txns(self.tabs.iter(), cx);
        if !open.is_empty() {
            return self.ask_txn(open, OPENING, window, cx, move |shell, window, cx| {
                shell.open_requested(canonical, window, cx)
            });
        }
        // No question is up, so whatever an earlier one left behind (its Keep) is stale.
        self.os_open_question = None;
        self.os_open_pending = Some(canonical);
        self.guard_discard(OPENING, window, cx, |shell, window, cx| {
            shell.os_open_question = None;
            if let Some(p) = shell.os_open_pending.take() {
                shell.open_file(p, window, cx);
            }
        });
        if self.os_open_pending.is_some() {
            self.os_open_question = self.asking.as_ref().map(|q| q.serial);
        }
    }

    fn enter(&mut self, target: Option<PathBuf>, window: &mut Window, cx: &mut Context<Self>) {
        match target {
            Some(dir) => self.open_workspace(dir, window, cx),
            None => self.leave_workspace(window, cx),
        }
    }

    // Closes the workspace's tabs and catalog sessions, keeping their drafts and saved
    // session, and drops what names its objects: the step before any workspace change.
    fn shut_workspace(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.shut_connection_form(window, cx);
        self.close_all_tabs(cx);
        if let Some(sidebar) = &self.sidebar {
            for closing in sidebar.update(cx, |s, _| s.close_catalogs()) {
                self.keep_closing(closing.wait(), cx);
            }
        }
        self.follow_active(window, cx);
        // Named by connection, so one left here could open a same-named table elsewhere.
        self.recent_tables.clear();
        self.inspector.update(cx, |i, _| i.keep_tabs(&self.tabs));
        // The dock names an object of the old workspace, whose sidebar would answer its load.
        if self.dock == Dock::Definition {
            self.dock = Dock::Closed;
        }
        self.definition_panel.update(cx, |p, cx| p.clear(cx));
        self.watch = None;
        self.watch_generation = self.watch_generation.wrapping_add(1);
        self.watch_problem = None;
        self.toml_problem = None;
        self.snippets_watch_problem = None;
        self.snippet_store.update(cx, |store, _| store.clear());
        self.stop_team(cx);
    }

    fn clear_workspace(&mut self) {
        self.workspace = None;
        self.file = None;
        self.seen = None;
        self.legacy_baseline = None;
        self.migration = None;
        self.left_out = Vec::new();
        self.sidebar = None;
        self._sidebar_events = None;
        self._sidebar_notify = None;
        self.history_panel = None;
        self._history_events = None;
    }

    // The welcome view, which the next start shows too; the folder stays in the recents.
    fn leave_workspace(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.shut_workspace(window, cx);
        self.clear_workspace();
        self.error = None;
        self.update_saved(|s| s.last_workspace = None, cx);
        self.refresh_recents();
        self.show_approvals(cx);
        cx.notify();
    }

    /// Opens the workspace in `dir` and remembers it for the next start. On failure the
    /// welcome view shows the error and any open workspace is closed.
    pub fn open_workspace(&mut self, dir: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        self.shut_workspace(window, cx);
        match Workspace::open(&dir) {
            Ok(ws) => self.adopt(ws, Source::Folder(dir), window, cx),
            Err(e) => {
                self.clear_workspace();
                self.error = Some(crate::labels::sentence(&e.to_string()));
                self.forget_if_saved(&dir, cx);
            }
        }
        self.refresh_recents();
        self.show_approvals(cx);
        cx.notify();
    }

    /// Opens the database file at `path` as a one-connection session of its own, read-only
    /// unless an earlier unlock is remembered and still holds, and lists it as a recent file.
    /// On failure the welcome view shows the error and any open workspace is closed.
    /// A `.sql` script instead asks for its target first, and a cancelled pick says so.
    pub fn open_file(&mut self, path: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        self.open_file_as(path, true, window, cx);
    }

    // `open_file`, where `announce_cancel` says whether a script's cancelled pick shows
    // the welcome error; anything else goes the database way, which reports its errors.
    fn open_file_as(
        &mut self,
        path: PathBuf,
        announce_cancel: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match resolve_file(&path) {
            Ok((canonical, FileKind::Script)) => {
                self.open_script(canonical, announce_cancel, window, cx);
            }
            _ => self.open_database(path, window, cx),
        }
    }

    // Opens the database file at `path` in place of whatever is open; a script is refused.
    fn open_database(&mut self, path: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        self.shut_workspace(window, cx);
        if let Err(e) = self.try_open_file(&path, window, cx) {
            self.fail_open(&e);
        }
        self.refresh_recents();
        self.show_approvals(cx);
        cx.notify();
    }

    // Leaves the window on the welcome view showing why a file did not open.
    fn fail_open(&mut self, e: &str) {
        self.clear_workspace();
        eprintln!("dbento: {e}");
        self.error = Some(crate::labels::sentence(e));
    }

    fn try_open_file(
        &mut self,
        path: &Path,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        let (canonical, kind) = resolve_file(path)?;
        if kind == FileKind::Script {
            return Err(format!("{}: not a database file", path.display()));
        }
        // A remembered unlock is probed again, since the file may have been write-protected
        // since; a failed probe opens read-only this time but keeps the unlock remembered.
        let remembered = self
            .saved
            .recent_file(&canonical)
            .is_some_and(|f| f.writable);
        let mut downgraded = None;
        let writable = remembered
            && match probe_writable(&canonical, kind) {
                Ok(()) => true,
                Err(e) => {
                    let name = display_name(&canonical);
                    downgraded = Some(reopened_read_only(&name, &e.to_string()));
                    false
                }
            };
        let files = self.services.paths.files.clone();
        let dir = file_session_dir(&files, &canonical);
        let ws = file_workspace(&canonical, kind, !writable, dir).map_err(|e| e.to_string())?;
        let file = OpenFile {
            path: canonical.clone(),
            kind,
            writable,
        };
        self.adopt(ws, Source::File(file), window, cx);
        let recent = RecentFile::new(canonical, kind, remembered);
        self.update_saved(move |s| s.remember_file(recent.clone(), &files), cx);
        if let Some(text) = downgraded {
            let kind = ui::NoticeKind::Warning;
            ui::notice(window, cx, ui::Notice { text, kind });
        }
        Ok(())
    }

    // Reads the script at `script`, then asks where it opens: a recent workspace's connection,
    // a recent database file, or one chosen in a files-only dialog. A read error is the welcome
    // error; a cancelled pick, the dialog's included, says so only when `announce_cancel`.
    fn open_script(
        &mut self,
        script: PathBuf,
        announce_cancel: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let text = match script_text(&script) {
            Ok(text) => text,
            Err(e) if self.workspace.is_some() => {
                return show_error("Cannot open file", e, window, cx);
            }
            Err(e) => return self.open_database_failed(&e, window, cx),
        };
        // Whatever is at risk now was asked about on the way here; the pick may take a while,
        // so only work that is new by then is asked about again.
        let agreed = self.at_risk(window, cx);
        let name = display_name(&script);
        let folders = self.saved.recent_workspaces.clone();
        let files: Vec<PathBuf> = (self.saved.recent_files.iter())
            .map(|f| f.path.clone())
            .filter(|p| p.is_file())
            .collect();
        cx.spawn_in(window, async move |this, cx| {
            // Each workspace is read off the UI thread; one that fails to open or offers no
            // SQL connection is left out.
            let workspaces = cx
                .background_spawn(async move { sql_connections_of(folders) })
                .await;
            let mut groups = Vec::new();
            let mut targets = Vec::new();
            for (dir, conns) in workspaces {
                groups.push(PickGroup {
                    heading: dir.display().to_string().into(),
                    rows: conns.iter().map(|c| c.clone().into()).collect(),
                });
                let rows = conns.into_iter().map(|conn| ScriptTarget::Connection {
                    workspace: dir.clone(),
                    conn,
                });
                targets.extend(rows);
            }
            // An empty group would be a heading over nothing, so it is left out.
            if !files.is_empty() {
                groups.push(PickGroup {
                    heading: "Recent files".into(),
                    rows: (files.iter())
                        .map(|p| p.display().to_string().into())
                        .collect(),
                });
                targets.extend(files.into_iter().map(ScriptTarget::File));
            }
            let preview = text.lines().take(SCRIPT_PREVIEW_LINES).collect::<Vec<_>>();
            let spec = TargetAsk {
                title: format!("Open {name} on").into(),
                preview: Some(preview.join("\n").into()),
                groups,
                choose: "Choose database file…".into(),
            };
            let Ok(picked) = this.update_in(cx, |_, window, cx| pick_target(spec, window, cx))
            else {
                return;
            };
            let target = match picked.recv().await {
                Ok(Picked::Row(ix)) => targets.get(ix).cloned(),
                Ok(Picked::Choose) => {
                    let Ok(reply) = this.update(cx, |_, cx| {
                        cx.prompt_for_paths(PathPromptOptions {
                            files: true,
                            directories: false,
                            multiple: false,
                            prompt: Some("Choose database file".into()),
                        })
                    }) else {
                        return;
                    };
                    match reply.await {
                        Ok(Ok(Some(paths))) => paths.into_iter().next().map(ScriptTarget::File),
                        Ok(Ok(None) | Err(_)) | Err(_) => None,
                    }
                }
                Err(_) => None,
            };
            let _ = this.update_in(cx, |shell, window, cx| match target {
                Some(target) => {
                    shell.open_script_target(target, script, text, agreed, window, cx);
                }
                None if announce_cancel && shell.workspace.is_none() => {
                    shell.error = Some(crate::labels::sentence(&not_opened(&name)));
                    cx.notify();
                }
                None => {}
            });
        })
        .detach();
    }

    // Opens workspace `dir` and the script in a tab on its connection `conn`; a connection
    // gone from the workspace since the picker showed it is a warning and opens no tab.
    fn open_script_in(
        &mut self,
        dir: PathBuf,
        conn: &str,
        script: PathBuf,
        text: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_workspace(dir, window, cx);
        self.bind_script_to(conn, script, text, window, cx);
    }

    // The script in a tab on connection `conn` of the open workspace, or a warning without it.
    fn bind_script_to(
        &mut self,
        conn: &str,
        script: PathBuf,
        text: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(ws) = self.workspace.as_ref() else {
            return;
        };
        if !ws.connections().iter().any(|c| c.name() == conn) {
            let text = script_target_gone(conn);
            let kind = ui::NoticeKind::Warning;
            return ui::notice(window, cx, ui::Notice { text, kind });
        }
        self.bind_script(conn, script, text, window, cx);
    }

    // The welcome view with error `e`, as a database file that fails to open leaves it.
    fn open_database_failed(&mut self, e: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.shut_workspace(window, cx);
        self.fail_open(e);
        self.refresh_recents();
        self.show_approvals(cx);
        cx.notify();
    }

    // Opens database file `db` and, once its session stands, the script in a tab on it.
    fn open_script_on(
        &mut self,
        db: PathBuf,
        script: PathBuf,
        text: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_database(db, window, cx);
        self.bind_script_to_file(script, text, window, cx);
    }

    // The script in a tab on the open file session's connection; nothing without a session.
    fn bind_script_to_file(
        &mut self,
        script: PathBuf,
        text: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let ws = self.file.as_ref().and(self.workspace.as_ref());
        let Some(conn) = ws.and_then(|ws| ws.connections().first().map(|c| c.name().to_owned()))
        else {
            return;
        };
        self.bind_script(&conn, script, text, window, cx);
    }

    // Shows the outside script `script` on `conn`: a tab already bound to it is activated,
    // else a new tab gets `text`, read from it, and is not run. A script under a workspace
    // folder's `queries/` binds as that saved query. Nothing opens while the window closes.
    fn bind_script(
        &mut self,
        conn: &str,
        script: PathBuf,
        text: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let rel = (self.file.is_none())
            .then(|| self.workspace.as_ref().map(|ws| ws.dir().to_path_buf()))
            .flatten()
            .and_then(|dir| saved_query_rel(&dir, &script));
        let open = self.tabs.iter().position(|t| {
            let t = t.read(cx);
            t.outside_file() == Some(script.as_path())
                || (rel.is_some() && t.file() == rel.as_deref())
        });
        if let Some(ix) = open {
            return self.activate(ix, window, cx);
        }
        let Some(tab) = self.open_unnumbered(conn, window, cx) else {
            return;
        };
        tab.update(cx, |t, cx| {
            t.set_sql(&text, window, cx);
            match rel {
                Some(rel) => t.set_file(rel, text.clone(), cx),
                None => t.set_outside_file(script, Some(text.clone()), cx),
            }
        });
        self.save_session(cx);
    }

    /// Installs an opened workspace as the window's: its sidebar and history dock, then its
    /// tabs. A folder also gets its watcher and team session and is remembered for the next start.
    fn adopt(
        &mut self,
        ws: Workspace,
        source: Source,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // A file's workspace is built in memory over no folder, so none of a folder's
        // watching, team sync, legacy passwords or remembering applies to it.
        let dir = match source {
            Source::Folder(dir) => {
                self.file = None;
                Some(dir)
            }
            Source::File(file) => {
                self.file = Some(file);
                None
            }
        };
        // Read the last installed list before any save of this folder replaces it.
        let session = dir.as_ref().and(self.saved.session(ws.dir()));
        let previous = session.and_then(|s| s.seen.clone());
        // A session an older app wrote holds the evidence its passwords sit unpinned;
        // a newer one carries the evidence it froze, until a pass clears it.
        let frozen = session.and_then(|s| match s.pin_epoch {
            0 => s.seen.clone(),
            _ => s.legacy_baseline.clone(),
        });
        let ws = Arc::new(ws);
        let opened = Arc::clone(&ws);
        let services = self.services.clone();
        let untrusted = self.file.is_some();
        let sidebar = cx.new(|cx| Sidebar::new(Arc::clone(&ws), services, untrusted, window, cx));
        self._sidebar_events = Some(cx.subscribe_in(
            &sidebar,
            window,
            |this, _, event, window, cx| match event {
                SidebarEvent::Open(ix) => this.click_connection(*ix, window, cx),
                SidebarEvent::OpenRelation {
                    connection,
                    rel,
                    kind,
                } => this.open_relation_named(connection, rel, *kind, window, cx),
                SidebarEvent::Reload => this.reload_workspace(window, cx),
                SidebarEvent::NewConnection => this.new_connection(window, cx),
                SidebarEvent::Edit(name) => this.edit_connection(name, window, cx),
                SidebarEvent::CollapseChanged => this.save_session(cx),
                SidebarEvent::Move { item, to } => {
                    let edit = Edit::Move {
                        item: item.clone(),
                        to: to.clone(),
                    };
                    this.apply_edit(edit, window, cx);
                }
                SidebarEvent::NewFolder { parent } => this.new_folder(parent.clone(), window, cx),
                SidebarEvent::Rename(item) => this.rename_item(item, window, cx),
                SidebarEvent::Recolor { item, color } => {
                    this.recolor_item(item, *color, window, cx)
                }
                SidebarEvent::Delete(item) => this.delete_item(item, window, cx),
                SidebarEvent::NewQuery { connection, sql } => {
                    this.open_sql(connection, sql, window, cx);
                }
                SidebarEvent::OpenIndex { connection, sql } => {
                    if let Some(tab) = this.open_sql(connection, sql, window, cx) {
                        tab.update(cx, |t, cx| t.run_all(cx));
                    }
                }
                SidebarEvent::Notice(notice) => ui::notice(window, cx, notice.clone()),
                SidebarEvent::Disconnect(name) => this.disconnect(name, window, cx),
                SidebarEvent::Duplicate(name) => this.duplicate_connection(name, window, cx),
                SidebarEvent::CheckAi(name) => this.check_ai_access(name, window, cx),
                SidebarEvent::HideFromAi {
                    connection,
                    rel,
                    column,
                    columns,
                } => {
                    this.hide_from_ai(connection, rel, column.clone(), columns.clone(), window, cx)
                }
                SidebarEvent::UnhideFromAi {
                    connection,
                    rel,
                    column,
                    columns,
                } => this.unhide_from_ai(
                    connection,
                    rel,
                    column.clone(),
                    columns.clone(),
                    window,
                    cx,
                ),
                SidebarEvent::ViewDefinition { connection, object } => {
                    this.view_definition(connection, object.clone(), window, cx)
                }
                SidebarEvent::OpenKey {
                    connection,
                    db,
                    key,
                } => this.open_key(connection, *db, key.clone(), window, cx),
                SidebarEvent::OpenObject {
                    connection,
                    bucket,
                    key,
                } => this.open_object(connection, bucket.clone(), key.clone(), window, cx),
                SidebarEvent::DownloadObject { connection, key } => {
                    this.download_object(connection, key.clone(), window, cx)
                }
                SidebarEvent::ImportData { connection, rel } => {
                    this.import_data(connection, rel.clone(), window, cx)
                }
                SidebarEvent::NewIndex { connection, rel } => {
                    this.new_index(connection, rel.clone(), window, cx)
                }
                SidebarEvent::Definition {
                    connection,
                    object,
                    result,
                } => {
                    let result = result.clone();
                    this.definition_panel.update(cx, |p, cx| {
                        p.show(connection, object, result, window, cx);
                    });
                }
            },
        ));
        // Restored before `restore_tabs`, whose session save would otherwise drop it.
        let collapsed: Vec<FolderPath> = self
            .saved
            .session(ws.dir())
            .map(|x| x.collapsed.iter().filter_map(|p| p.parse().ok()).collect())
            .unwrap_or_default();
        let file_mode = self.file.is_some();
        sidebar.update(cx, |s, cx| {
            s.set_collapsed(collapsed, cx);
            s.set_file_mode(file_mode, cx);
        });
        self._sidebar_notify = Some(cx.observe(&sidebar, |_, _, cx| cx.notify()));
        let explorer = sidebar.downgrade();
        self.sidebar = Some(sidebar);
        let log = self.history_log.clone();
        let open = self.dock == Dock::History;
        let panel = cx.new(|cx| {
            let mut panel = HistoryPanel::new(log, Arc::clone(&ws), Some(explorer), window, cx);
            panel.set_visible(open, cx);
            panel
        });
        self._history_events =
            Some(
                cx.subscribe_in(&panel, window, |this, _, event, window, cx| match event {
                    HistoryPanelEvent::Open { connection, sql } => {
                        this.open_history(connection, sql, window, cx)
                    }
                    // Same path as the rail toggle, so the closed dock is saved alike.
                    HistoryPanelEvent::Close => {
                        if this.dock == Dock::History {
                            this.toggle_history(cx);
                        }
                    }
                }),
            );
        self.history_panel = Some(panel);
        // Recent entries name the real folder, so a link or `..` path adds no duplicate.
        let real = ws.dir().to_path_buf();
        self.seen = seen_text(&ws);
        self.legacy_baseline = frozen.clone();
        self.workspace = Some(ws);
        self.watch_generation = self.watch_generation.wrapping_add(1);
        self.error = None;
        let Some(dir) = dir else {
            self.migration = None;
            self.restore_tabs(window, cx);
            return;
        };
        self.start_watch(&real, window, cx);
        self.load_snippets(cx);
        self.team = team::session_for(&real, cx).map(|session| {
            let redraw = cx.observe(&session, |_, _, cx| cx.notify());
            // Settling a conflict writes the winning side; the sync made that change, so
            // only the tabs reread it.
            let settled =
                cx.subscribe_in(&session, window, |this, _, _: &TeamEvent, window, cx| {
                    this.reread_workspace_files(window, cx);
                });
            (session, [redraw, settled])
        });
        // Forgetting the folder next time is a small loss, so it never blocks opening.
        self.update_saved(
            move |s| {
                s.remember_workspace(&real);
                s.last_workspace = Some(dir.clone());
                // Freezing here, on a write no restore skips, keeps the snapshot on
                // disk even when the restore that follows saves nothing.
                if let Some(kept) = s.sessions.iter_mut().find(|k| k.workspace == real) {
                    kept.pin_epoch = PIN_EPOCH;
                    kept.legacy_baseline = frozen.clone();
                }
            },
            cx,
        );
        self.migration = self.start_legacy_pass(&opened, cx);
        self.restore_tabs(window, cx);
        // A rename made while this folder was not open moves its secrets now, unless
        // the window is closing or the list is the one last installed.
        if !self.closing
            && let Some(p) = previous.filter(|p| Some(p) != self.seen.as_ref())
            && let Some(old) = seen_workspace(&p, &opened)
        {
            self.carry_renamed_secrets(Arc::new(old), window, cx);
        }
    }

    // Asks before reconnecting `tab` on the current workspace, since its session's open
    // transaction is rolled back; the answer reconnects only a tab still open on a connection
    // still in the workspace.
    fn ask_reconnect(
        &mut self,
        tab: &Entity<QueryTab>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.closing {
            return;
        }
        // The transaction question replaces the plain one: its answer already ends the block.
        if txn_open(tab, cx) {
            let tab = tab.clone();
            return self.ask_txn(
                vec![tab.clone()],
                "Reconnecting",
                window,
                cx,
                move |shell, window, cx| shell.reconnect_asked(&tab, window, cx),
            );
        }
        let name = tab.read(cx).session_conn().name().to_owned();
        let reply = ask(
            Ask {
                title: format!("Reconnect {name}?").into(),
                detail: Some("An open transaction will be rolled back.".into()),
                sql: None,
                language: "sql",
                choices: vec![
                    Choice {
                        id: "reconnect-cancel",
                        label: "Cancel".into(),
                        danger: false,
                    },
                    Choice {
                        id: "reconnect-ok",
                        label: "Reconnect".into(),
                        danger: true,
                    },
                ],
                default: 0,
                cancel: 0,
            },
            window,
            cx,
        );
        let tab = tab.downgrade();
        cx.spawn_in(window, async move |this, cx| {
            if reply.recv().await != Ok(1) {
                return;
            }
            let _ = this.update_in(cx, |shell, window, cx| {
                if let Some(tab) = tab.upgrade() {
                    shell.reconnect_asked(&tab, window, cx);
                }
            });
        })
        .detach();
    }

    /// Asks Commit, Roll back or Cancel for the open transactions of `tabs`; Commit or Roll
    /// back ends each (a tab already ending the same way is waited on), and `then` runs only
    /// once every one has ended. Cancel runs nothing; a tab that refuses, fails, is already
    /// ending the other way or does not end within `TXN_END_CAP` is named in an error instead,
    /// except that a quit's Roll back then closes anyway, or past a Commit under way on the
    /// next close. The idle rollback waits while the question is up. Commit is offered only
    /// while every tab can commit.
    fn ask_txn(
        &mut self,
        tabs: Vec<Entity<QueryTab>>,
        action: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
        then: impl FnOnce(&mut Self, &mut Window, &mut Context<Self>) + 'static,
    ) {
        if self.txn_asking {
            return;
        }
        let commit = tabs
            .iter()
            .all(|t| t.read(cx).model().read(cx).can_commit());
        let production = txn_production(&tabs, cx);
        let titles: Vec<String> = tabs.iter().map(|t| t.read(cx).title()).collect();
        let mut choices = vec![
            Choice {
                id: "txn-ask-cancel",
                label: "Cancel".into(),
                danger: false,
            },
            Choice {
                id: "txn-ask-rollback",
                label: "Roll back".into(),
                danger: false,
            },
        ];
        if commit {
            choices.push(Choice {
                id: "txn-ask-commit",
                label: "Commit".into(),
                danger: production,
            });
        }
        let (title, detail) = txn_question(action, &titles);
        let reply = ask(
            Ask {
                title: title.into(),
                detail: Some(detail.into()),
                sql: None,
                language: "sql",
                choices,
                default: 0,
                cancel: 0,
            },
            window,
            cx,
        );
        self.txn_asking = true;
        for tab in &tabs {
            let model = tab.read(cx).model().clone();
            model.update(cx, |m, cx| m.hold_txn(true, cx));
        }
        let tabs: Vec<WeakEntity<QueryTab>> = tabs.iter().map(Entity::downgrade).collect();
        let (action, quit) = (action.to_owned(), action == QUIT_ACTION);
        cx.spawn_in(window, async move |this, cx| {
            let commit = match reply.recv().await {
                Ok(1) => Some(false),
                Ok(2) => Some(true),
                Ok(_) | Err(_) => None,
            };
            // The idle clocks held while the question was up start again. Every tab is then asked
            // to end, so a refusal never stops the loop partway; a tab already ending the chosen
            // way is waited on, and one ending the other way is named rather than counted.
            let ends: Vec<(String, EndWait)> = this
                .update(cx, |shell, cx| {
                    let live: Vec<_> = tabs.iter().filter_map(WeakEntity::upgrade).collect();
                    for tab in &live {
                        let model = tab.read(cx).model().clone();
                        model.update(cx, |m, cx| m.hold_txn(false, cx));
                    }
                    let Some(commit) = commit else {
                        return Vec::new();
                    };
                    shell.txn_quit_rollback = quit && !commit;
                    open_txns(live.iter(), cx)
                        .into_iter()
                        .map(|tab| {
                            let model = tab.read(cx).model().clone();
                            let end = model.update(cx, |m, cx| match m.txn().ending_commit() {
                                Some(under_way) if under_way != commit => EndWait::Crossed,
                                Some(_) => EndWait::from(m.pending_txn_end()),
                                None => EndWait::from(m.end_txn(commit, cx)),
                            });
                            (tab.read(cx).title(), end)
                        })
                        .collect()
                })
                .unwrap_or_default();
            // One cap bounds the whole wait; once it fires, the rest are read without waiting.
            let mut cap = std::pin::pin!(cx.background_executor().timer(TXN_END_CAP));
            let (mut capped, mut failed, mut slow, mut crossed) =
                (false, Vec::new(), Vec::new(), Vec::new());
            for (title, end) in ends {
                let outcome = match end {
                    EndWait::Crossed => {
                        crossed.push(title);
                        continue;
                    }
                    EndWait::Refused => Some(None),
                    EndWait::On(end) if capped => end.try_recv().ok().map(Some),
                    EndWait::On(end) => {
                        match select(std::pin::pin!(end.recv()), cap.as_mut()).await {
                            Either::Left((got, _)) => Some(got.ok()),
                            Either::Right(_) => {
                                capped = true;
                                end.try_recv().ok().map(Some)
                            }
                        }
                    }
                };
                match outcome {
                    Some(Some(TxnOutcome::Ended)) => {}
                    Some(_) => failed.push(title),
                    None => slow.push(title),
                }
            }
            let _ = this.update_in(cx, |shell, window, cx| {
                shell.txn_asking = false;
                shell.txn_quit_rollback = false;
                // A second close request already closed the window without this answer.
                if commit.is_none() || shell.closing {
                    return;
                }
                // A quit's Roll back closes past a failed or slow end, never past a Commit
                // already under way, whose outcome the user has not seen.
                let ended = failed.is_empty() && slow.is_empty() && crossed.is_empty();
                if ended || (quit && commit == Some(false) && crossed.is_empty()) {
                    shell.txn_waived = !ended;
                    return then(shell, window, cx);
                }
                let mut parts = vec![format!("{action} did not go ahead.")];
                if !failed.is_empty() {
                    parts.push(format!(
                        "{} could not commit or roll back.",
                        failed.join(", ")
                    ));
                }
                if !crossed.is_empty() {
                    parts.push(format!(
                        "{} was already ending the other way.",
                        crossed.join(", ")
                    ));
                }
                if !slow.is_empty() {
                    parts.push(format!(
                        "{} did not answer within {} s.",
                        slow.join(", "),
                        TXN_END_CAP.as_secs()
                    ));
                }
                // A Commit under way may never answer, so a quit's Roll back lets the next close
                // go ahead under the quit's own cap instead of asking forever.
                if quit && commit == Some(false) && !crossed.is_empty() {
                    parts
                        .push("Close again to quit; that Commit's outcome will be unknown.".into());
                    shell.txn_waived = true;
                }
                show_error("Transaction not ended", parts.join(" "), window, cx);
            });
        })
        .detach();
    }

    // `reconnect_tab` when the user asked for it: a connection gone meanwhile is named.
    fn reconnect_asked(
        &mut self,
        tab: &Entity<QueryTab>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let name = tab.read(cx).session_conn().name().to_owned();
        if self.tabs.contains(tab) && self.may_open_on(&name, window, cx) {
            self.reconnect_tab(tab, cx);
        }
    }

    /// Reconnects `tab` on the current dbento.toml; nothing while closing or once the tab
    /// or its connection is gone.
    fn reconnect_tab(&mut self, tab: &Entity<QueryTab>, cx: &mut Context<Self>) {
        let Some(ws) = self.workspace.clone() else {
            return;
        };
        let name = tab.read(cx).session_conn().name().to_owned();
        if self.closing || !self.tabs.contains(tab) || ws.connection(&name).is_none() {
            return;
        }
        let model = tab.read(cx).model().clone();
        let closing = model.update(cx, |m, cx| m.reconnect(Arc::clone(&ws), cx));
        let settled = self.settle(closing, cx);
        self.keep_closing(settled, cx);
        tab.update(cx, |t, cx| t.set_workspace(&ws, cx));
        cx.notify();
    }

    /// Asks to allow the refused environment secrets `uses` their new targets. Confirm pins
    /// exactly these on the blocking pool, then reconnects `tab`; a pin that fails becomes the
    /// tab's connect failure, with no retry. Cancel changes nothing.
    fn allow_new_targets(
        &mut self,
        tab: &Entity<QueryTab>,
        uses: Vec<EnvUse>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let answer = confirm::ask_retarget(uses.clone(), window, cx);
        let targets = Arc::clone(&self.services.ssh.env_targets);
        let tab = tab.downgrade();
        cx.spawn_in(window, async move |this, cx| {
            if answer.recv().await != Ok(true) {
                return;
            }
            let pinned = crate::tokio_bridge::spawn(cx, async move {
                tokio::task::spawn_blocking(move || pin_retarget(&*targets, &uses))
                    .await
                    .unwrap_or_else(|e| Err(e.to_string()))
            });
            let outcome = pinned.await.unwrap_or_else(|e| Err(e.to_string()));
            let _ = this.update_in(cx, |shell, window, cx| {
                let Some(tab) = tab.upgrade() else {
                    return;
                };
                match outcome {
                    Ok(()) => shell.reconnect_asked(&tab, window, cx),
                    Err(message) => {
                        let model = tab.read(cx).model().clone();
                        model.update(cx, |m, cx| {
                            m.apply(Event::ConnectFailed {
                                message,
                                fix: None,
                                retarget: Vec::new(),
                            });
                            cx.notify();
                        });
                    }
                }
            });
        })
        .detach();
    }

    /// Switches `tab` to connection `name` of the current dbento.toml, asking first only about
    /// an open transaction: the old session closes in the background, the tab and explorer
    /// follow and the session is saved.
    /// A refused switch changes nothing; one refused for a running statement says so.
    pub fn switch_tab_connection(
        &mut self,
        tab: &Entity<QueryTab>,
        name: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.closing {
            return;
        }
        let Some(ws) = self.workspace.clone() else {
            return;
        };
        if txn_open(tab, cx) {
            let (tab, name) = (tab.clone(), name.to_owned());
            return self.ask_txn(
                vec![tab.clone()],
                "Switching the connection",
                window,
                cx,
                move |shell, window, cx| {
                    if shell.tabs.contains(&tab) {
                        shell.switch_tab_connection(&tab, &name, window, cx);
                    }
                },
            );
        }
        let model = tab.read(cx).model().clone();
        let switched = model.update(cx, |m, cx| m.switch_connection(name, Arc::clone(&ws), cx));
        let closing = match switched {
            Ok(closing) => closing,
            Err(SwitchBlocked::Running) => {
                let notice = ui::Notice {
                    text: SWITCH_WHILE_RUNNING.to_owned(),
                    kind: ui::NoticeKind::Warning,
                };
                ui::notice(window, cx, notice);
                return;
            }
            Err(SwitchBlocked::Unknown) => {
                self.may_open_on(name, window, cx);
                return;
            }
            Err(SwitchBlocked::Closed | SwitchBlocked::Same | SwitchBlocked::Browse) => return,
        };
        let settled = self.settle(closing, cx);
        self.keep_closing(settled, cx);
        tab.update(cx, |t, cx| t.follow_connection(cx));
        if let Some(ix) = self.active.filter(|&ix| self.tabs.get(ix) == Some(tab)) {
            self.show_in_explorer(ix, cx);
            if let Some(sidebar) = &self.sidebar {
                self.activated_serial = sidebar.read(cx).selection_serial();
            }
        }
        self.save_session(cx);
        cx.notify();
    }

    /// The open workspace's watcher generation; events tagged with any other are dropped.
    pub fn watch_generation(&self) -> u64 {
        self.watch_generation
    }

    /// The snippets every editor of this window offers.
    pub fn snippet_store(&self) -> &Entity<SnippetStore> {
        &self.snippet_store
    }

    /// Whether a reload of the workspace files is running.
    pub fn reloading(&self) -> bool {
        self.reload_running
    }

    /// How many read-and-judge passes over the workspace files have completed.
    pub fn reloads_run(&self) -> u64 {
        self.reloads_run
    }

    /// Takes one report from the watcher of `generation`: a failure, of the whole watch or of
    /// `snippets/` alone, is kept for display, and a change starts a reload. Once `snippets/` is
    /// watched again its files are reread. Reports from any watcher but the current one are
    /// dropped.
    pub fn watch_event(
        &mut self,
        generation: u64,
        event: WatchEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if generation != self.watch_generation {
            return;
        }
        // The watcher stays in place: this runs inside its pump, which ends on its own once
        // the stopped watcher's channel closes.
        if let WatchEvent::Failed { reason } = event {
            self.watch_problem = Some(reason);
            cx.notify();
        } else if let WatchEvent::SnippetsWatch { problem } = event {
            // What changed while nobody watched was never reported, so read the files again.
            if problem.is_none() {
                self.load_snippets(cx);
            }
            self.snippets_watch_problem = problem;
            cx.notify();
        } else {
            self.workspace_files_changed(window, cx);
        }
    }

    /// Rereads the workspace files off the main thread and installs what changed. Calls made
    /// while a reload runs fold into one follow-up pass; a closing window starts nothing.
    pub fn workspace_files_changed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.closing || self.workspace.is_none() {
            return;
        }
        if let Some((team, _)) = &self.team {
            team.read(cx).changed();
        }
        self.reread_workspace_files(window, cx);
    }

    // The reread alone, for changes the sync made itself and so must not be told about.
    fn reread_workspace_files(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.closing || self.workspace.is_none() {
            return;
        }
        self.load_snippets(cx);
        if self.reload_running {
            self.reload_again = true;
            return;
        }
        self.reload_running = true;
        self.read_workspace_files(false, window, cx);
    }

    // Reads the workspace's snippet files off the main thread. Apart from the dbento.toml pass,
    // so a broken dbento.toml does not stop them. A single opened file has no workspace folder.
    fn load_snippets(&mut self, cx: &mut Context<Self>) {
        let Some(ws) = self
            .workspace
            .as_ref()
            .filter(|_| self.file.is_none() && !self.closing)
        else {
            return;
        };
        if self.snippets_loading {
            self.snippets_again = true;
            return;
        }
        self.snippets_loading = true;
        let (dir, generation) = (ws.dir().to_path_buf(), self.watch_generation);
        let read = cx.background_spawn(async move { WorkspaceSnippets::load(&dir) });
        cx.spawn(async move |this, cx| {
            let loaded = read.await;
            let _ = this.update(cx, |s, cx| {
                s.snippets_loading = false;
                // Another workspace may be open by now; its own load was asked for meanwhile.
                if s.watch_generation == generation {
                    s.snippet_store
                        .update(cx, |store, _| store.install(&loaded));
                    cx.notify();
                }
                if std::mem::take(&mut s.snippets_again) {
                    s.load_snippets(cx);
                }
            });
        })
        .detach();
    }

    // Watches `dir` when this process asked for watching, pumping each report into
    // `watch_event` under the current generation. A watcher that cannot start is reported.
    fn start_watch(&mut self, dir: &Path, window: &mut Window, cx: &mut Context<Self>) {
        self.watch = None;
        if !workspace_reload::watching_enabled(cx) {
            return;
        }
        let (tx, rx) = async_channel::unbounded();
        let watcher = match WorkspaceWatcher::start(dir, move |e| {
            let _ = tx.send_blocking(e);
        }) {
            Ok(w) => w,
            Err(e) => {
                self.watch_problem = Some(e.to_string());
                return;
            }
        };
        let generation = self.watch_generation;
        let pump = cx.spawn_in(window, async move |this, cx| {
            while let Ok(event) = rx.recv().await {
                let sent = this.update_in(cx, |s, w, cx| s.watch_event(generation, event, w, cx));
                if sent.is_err() {
                    return;
                }
            }
        });
        self.watch = Some((watcher, pump));
    }

    // Reads dbento.toml and every open saved query's file on a background thread, then judges
    // the reads against the workspace and the tabs as they were when it began.
    fn read_workspace_files(&mut self, retried: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(ws) = self.workspace.clone() else {
            self.reload_running = false;
            return;
        };
        let (generation, snapshot) = (self.watch_generation, ws.source_text().to_owned());
        let tabs: Vec<_> = self
            .tabs
            .iter()
            .filter_map(|tab| tab_disk(tab, cx).map(|disk| (tab.downgrade(), disk)))
            .collect();
        let read = cx.background_spawn(async move {
            let toml = workspace_reload::read_disk(&ws.dir().join("dbento.toml"));
            let tabs: Vec<TabRead> = tabs
                .into_iter()
                .map(|(tab, disk)| {
                    let read = match ws.read_query_at(&disk.file) {
                        Ok(Some(text)) => DiskRead::Text(text),
                        Ok(None) => DiskRead::Missing,
                        Err(e) => DiskRead::Unreadable(e.to_string()),
                    };
                    (tab, disk, read)
                })
                .collect();
            (toml, tabs)
        });
        cx.spawn_in(window, async move |this, cx| {
            let reads = read.await;
            let _ = this.update_in(cx, |s, w, cx| {
                s.judge_reload(generation, &snapshot, reads, retried, w, cx)
            });
        })
        .detach();
    }

    // Applies each open saved query's read: a read the tab moved past asks for another pass,
    // a clean tab takes new text, and an edited one shows the banner. Text equal to the
    // editor's is in sync whatever the tab knew, so it is taken as saved.
    fn judge_tabs(&mut self, reads: Vec<TabRead>, window: &mut Window, cx: &mut Context<Self>) {
        let mut taken = false;
        for (weak, snapshot, read) in reads {
            let Some(tab) = weak.upgrade().filter(|t| self.tabs.contains(t)) else {
                continue;
            };
            let Some(now) = tab_disk(&tab, cx) else {
                continue;
            };
            let edits = tab.read(cx).has_local_edits(cx);
            match judge_tab(&snapshot, &now, edits, &read) {
                TabVerdict::Stale => self.reload_again = true,
                TabVerdict::Same => tab.update(cx, |t, cx| t.set_disk_banner(None, cx)),
                TabVerdict::Take(text) | TabVerdict::Show(DiskBanner::Changed { disk: text })
                    if text == tab.read(cx).sql(cx) =>
                {
                    tab.update(cx, |t, cx| {
                        t.set_file(now.file, text, cx);
                        t.set_disk_banner(None, cx);
                    });
                    taken = true;
                }
                TabVerdict::Take(text) => {
                    tab.update(cx, |t, cx| {
                        t.set_sql(&text, window, cx);
                        t.set_file(now.file, text, cx);
                        t.set_disk_banner(None, cx);
                    });
                    taken = true;
                }
                TabVerdict::Show(banner) => {
                    tab.update(cx, |t, cx| t.set_disk_banner(Some(banner), cx))
                }
            }
        }
        if taken {
            self.save_session(cx);
        }
    }

    // Shows the changed file against the tab's text, then reloads or keeps as the banner's own
    // buttons do. An answer counts only while the banner still reports the text it compared,
    // since a reload may have replaced it while the dialog was up.
    fn ask_disk_compare(
        &mut self,
        tab: &Entity<QueryTab>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let t = tab.read(cx);
        let (Some(DiskBanner::Changed { disk }), Some(file)) =
            (t.disk_banner().cloned(), t.file().map(Path::to_path_buf))
        else {
            return;
        };
        let reply = ask(
            Ask {
                title: "Changed on disk".into(),
                detail: Some(
                    format!("{}: lines on disk (-) and in this tab (+).", file.display()).into(),
                ),
                sql: Some(disk_diff(&disk, &t.sql(cx)).into()),
                language: "text",
                choices: vec![
                    Choice {
                        id: "disk-compare-cancel",
                        label: "Cancel".into(),
                        danger: false,
                    },
                    Choice {
                        id: "disk-compare-reload",
                        label: "Reload".into(),
                        danger: false,
                    },
                    Choice {
                        id: "disk-compare-keep",
                        label: "Keep mine".into(),
                        danger: false,
                    },
                ],
                default: 0,
                cancel: 0,
            },
            window,
            cx,
        );
        let tab = tab.downgrade();
        cx.spawn_in(window, async move |this, cx| {
            let answer = reply.recv().await;
            let _ = this.update_in(cx, |shell, window, cx| {
                let Some(tab) = tab.upgrade() else {
                    return;
                };
                let same = matches!(
                    tab.read(cx).disk_banner(),
                    Some(DiskBanner::Changed { disk: now }) if *now == disk
                );
                match answer {
                    Ok(1) if same => shell.take_disk_text(&tab, window, cx),
                    Ok(2) if same => tab.update(cx, |t, cx| t.keep_mine(cx)),
                    _ => {}
                }
            });
        })
        .detach();
    }

    /// Shows `conflict` as the file on disk (-) against my saved copy (+);
    /// its choices act as the banner's while the file is still conflicted when the answer comes,
    /// and Keep mine replaces only the text shown here.
    pub fn ask_team_compare(
        &mut self,
        conflict: OpenConflict,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(team) = self.team().cloned() else {
            return;
        };
        let session = team.read(cx);
        let (theirs, code) = match session.server_side(&conflict) {
            Ok(there) => there,
            Err(text) => {
                let kind = ui::NoticeKind::Warning;
                return ui::notice(window, cx, ui::Notice { text, kind });
            }
        };
        let mine = team::my_side(&conflict);
        let both = conflict.can_keep_both();
        // Even an empty file has a code.
        let empty = theirs.is_empty() && code.is_none();
        let there = match (empty, conflict.changed) {
            (true, _) => "nothing",
            (false, true) => "folder",
            (false, false) => "server",
        };
        let reply = ask(
            Ask {
                title: format!("Conflict in {}", conflict.path).into(),
                detail: Some(team_view::compare_detail(&conflict, empty).into()),
                sql: Some(labelled_diff(there, &theirs, "mine", &mine).into()),
                language: "text",
                choices: [
                    Some(Choice {
                        id: "team-compare-cancel",
                        label: "Cancel".into(),
                        danger: false,
                    }),
                    Some(Choice {
                        id: "team-compare-theirs",
                        label: team_view::take_theirs_label(&conflict).into(),
                        danger: false,
                    }),
                    both.then(|| Choice {
                        id: "team-compare-both",
                        label: "Keep both".into(),
                        danger: false,
                    }),
                    Some(Choice {
                        id: "team-compare-keep",
                        label: "Keep mine".into(),
                        danger: false,
                    }),
                ]
                .into_iter()
                .flatten()
                .collect(),
                default: 0,
                cancel: 0,
            },
            window,
            cx,
        );
        let team = team.downgrade();
        cx.spawn_in(window, async move |this, cx| {
            let answer = reply.recv().await;
            let _ = this.update_in(cx, |_, _, cx| {
                let Some(team) = team.upgrade() else {
                    return;
                };
                let still = team.read(cx).is_open(&conflict);
                match answer {
                    Ok(1) if still => team.read(cx).take_theirs(&conflict),
                    Ok(2) if still && both => team.read(cx).keep_both(&conflict),
                    // Keep mine is the last choice, wherever that is.
                    Ok(2 | 3) if still => team.read(cx).keep_mine(&conflict, code),
                    _ => {}
                }
            });
        })
        .detach();
    }

    // Takes the text the disk banner reported into `tab`, as a reload applies a read.
    fn take_disk_text(
        &mut self,
        tab: &Entity<QueryTab>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let t = tab.read(cx);
        let (Some(DiskBanner::Changed { disk }), Some(file)) =
            (t.disk_banner().cloned(), t.file().map(Path::to_path_buf))
        else {
            return;
        };
        tab.update(cx, |t, cx| {
            t.set_sql(&disk, window, cx);
            t.set_file(file, disk, cx);
            t.set_disk_banner(None, cx);
        });
        self.save_session(cx);
        cx.notify();
    }

    // After an outside edit replaced `old`, moves keychain secrets of renamed connections to
    // their new names off the UI thread, one rename at a time in name order; a SameLogin
    // rename asks first, and variables that cannot be renamed are listed once at the end.
    fn carry_renamed_secrets(
        &mut self,
        old: Arc<Workspace>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(new) = self.workspace.clone() else {
            return;
        };
        let dir = new.dir().to_path_buf();
        let home = self.services.ssh.home().cloned();
        let store = Arc::clone(&self.services.store);
        let env = Arc::clone(&self.services.env);
        let gate = self.migration.clone();
        cx.spawn_in(window, async move |this, cx| {
            // The probe pairs pinned keys, so it waits for the open-time pass to pin legacy
            // entries under the old name first. Resolving an SSH login reads ~/.ssh/config, so
            // pairing the keys runs off the UI thread too.
            if let Some(gate) = gate {
                gate.await;
            }
            let probing = Arc::clone(&store);
            let jobs = cx
                .background_executor()
                .spawn(async move {
                    secret_renames(&old, &new)
                        .into_iter()
                        .map(|r| {
                            // The password and AI pairs bind to their CA first; an unreadable
                            // CA reports as a failed probe, so nothing moves.
                            let keys = rename_keys(&old, &new, &r, home.as_ref());
                            let (keys, held) = match bind_rename_keys(keys.clone()) {
                                Ok(bound) => {
                                    let held = probe(&*probing, &bound);
                                    (bound, held)
                                }
                                Err(e) => (keys, Err(e)),
                            };
                            let asked = new.declared(&r.to).cloned();
                            (r, keys, asked, held)
                        })
                        .collect::<Vec<_>>()
                })
                .await;
            if jobs.is_empty() {
                return;
            }
            let mut lines = Vec::new();
            for (r, keys, asked, held) in jobs {
                let held = match held {
                    Ok(held) => held,
                    Err(e) => {
                        let detail = not_moved_text(&e, &r.to, None);
                        let _ = cx.update(|w, cx| show_error("Password not moved", detail, w, cx));
                        continue;
                    }
                };
                lines.extend(env_lines(&r, held, &env));
                // Said before the movable check, so a rename that moves nothing still says it.
                if let Some(line) = stays_line(&r, &keys, held) {
                    let _ = cx.update(|w, cx| show_error("SSH password not moved", line, w, cx));
                }
                if !held.movable() {
                    continue;
                }
                if r.matched != RenameMatch::Exact {
                    let Ok(reply) = this.update_in(cx, |_, w, cx| ask(move_ask(&r, held), w, cx))
                    else {
                        return;
                    };
                    if reply.recv().await != Ok(1) {
                        continue;
                    }
                }
                // The file may have changed while this or an earlier question was open.
                let Ok(still) = this.update(cx, |s, _| {
                    s.workspace
                        .as_deref()
                        .zip(asked.as_ref())
                        .is_some_and(|(now, a)| still_renamed(now, &dir, &r, a))
                }) else {
                    return;
                };
                if !still {
                    continue;
                }
                let store = Arc::clone(&store);
                let moved = cx
                    .background_executor()
                    .spawn(async move { adopt_held(&*store, &keys, held) })
                    .await;
                if let Err(e) = moved {
                    let detail = not_moved_text(&e, &r.to, Some(held));
                    let _ = cx.update(|w, cx| show_error("Password not moved", detail, w, cx));
                }
            }
            if !lines.is_empty() {
                let _ = cx.update(|w, cx| {
                    let _ = ask(env_notice(&lines), w, cx);
                });
            }
        })
        .detach();
    }

    // Applies one pass's reads, dbento.toml's then the tabs'. A pass from an earlier
    // generation, or one the app's own write overtook, is dropped and the files read again.
    fn judge_reload(
        &mut self,
        generation: u64,
        snapshot: &str,
        (toml, tabs): (DiskRead, Vec<TabRead>),
        retried: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.reloads_run += 1;
        let current = match &self.workspace {
            Some(ws) if generation == self.watch_generation => Arc::clone(ws),
            _ => return self.end_reload(true, window, cx),
        };
        let problem = match judge_toml(snapshot, current.source_text(), &toml) {
            TomlVerdict::Stale => {
                self.reload_again = true;
                None
            }
            TomlVerdict::Same => {
                self.toml_problem = None;
                None
            }
            TomlVerdict::Parse(text) => {
                let file = current.dir().join("dbento.toml");
                match Workspace::from_text(current.dir().to_path_buf(), &file, &text) {
                    Ok(ws) => {
                        self.toml_problem = None;
                        self.install_workspace(ws, window, cx);
                        self.carry_renamed_secrets(Arc::clone(&current), window, cx);
                        None
                    }
                    Err(e) => Some(open_problem(e)),
                }
            }
            TomlVerdict::Missing => Some(workspace_reload::TOML_MISSING.to_owned()),
            TomlVerdict::Unreadable(why) => Some(why),
        };
        self.judge_tabs(tabs, window, cx);
        if let Some(reason) = problem {
            // A first bad read may be an editor's write caught halfway, so it is read once
            // more after a pause before the banner says anything.
            if !retried {
                return self.retry_reload(window, cx);
            }
            self.toml_problem = Some(reason);
        }
        self.end_reload(false, window, cx);
    }

    // Reads the workspace files again after `TOML_RETRY`, keeping the reload running. A
    // workspace switched meanwhile gets a fresh first read; a closing window reads nothing.
    fn retry_reload(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let generation = self.watch_generation;
        let wait = cx.background_executor().timer(workspace_reload::TOML_RETRY);
        cx.spawn_in(window, async move |this, cx| {
            wait.await;
            let _ = this.update_in(cx, |s, w, cx| {
                if s.closing {
                    s.end_reload(false, w, cx);
                } else {
                    s.read_workspace_files(generation == s.watch_generation, w, cx);
                }
            });
        })
        .detach();
    }

    // Ends a pass: another starts when `again` or a change arrived meanwhile, unless the
    // window is closing; otherwise the reload is over.
    fn end_reload(&mut self, again: bool, window: &mut Window, cx: &mut Context<Self>) {
        let again = again || std::mem::take(&mut self.reload_again);
        if again && !self.closing {
            return self.read_workspace_files(false, window, cx);
        }
        self.reload_running = false;
        self.reload_again = false;
        cx.notify();
    }

    /// Re-reads dbento.toml through the reload path; a file that cannot be used is reported in
    /// the workspace banner while the current workspace stays.
    pub fn reload_workspace(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.refused_in_file(FILE_RELOAD_REFUSED, window, cx) {
            return;
        }
        self.workspace_files_changed(window, cx);
    }

    /// Makes `ws` current for the explorer, the history panel, new tabs and open tabs; an open
    /// tab shows the new settings but keeps its session until the user reconnects.
    pub fn install_workspace(
        &mut self,
        ws: Workspace,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // One shared value, so every view and every later tab agrees on the same workspace.
        let ws = Arc::new(ws);
        self.seen = seen_text(&ws);
        self.workspace = Some(Arc::clone(&ws));
        let closings = self
            .sidebar
            .as_ref()
            .map(|s| s.update(cx, |s, cx| s.set_workspace(Arc::clone(&ws), cx)))
            .unwrap_or_default();
        for closing in closings {
            self.keep_closing(closing.wait(), cx);
        }
        if let Some(panel) = &self.history_panel {
            panel.update(cx, |p, cx| p.set_workspace(Arc::clone(&ws), cx));
        }
        for tab in &self.tabs {
            tab.update(cx, |t, cx| t.set_workspace(&ws, cx));
        }
        self.save_session(cx);
        cx.notify();
    }

    /// Plans `edit` on the installed workspace, writes it and installs the result, carrying collapse
    /// through `folder_after`. Returns true when written or when there was nothing to write.
    pub fn apply_edit(&mut self, edit: Edit, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.refused_in_file(FILE_EDIT_REFUSED, window, cx) {
            return false;
        }
        let plan = match self.write_edit(&edit, window, cx) {
            Written::Failed => return false,
            Written::Unchanged => return true,
            Written::Done(plan) => *plan,
        };
        // Remapped first, so installing keeps each collapsed folder under its new path.
        if let Some(sidebar) = &self.sidebar {
            sidebar.update(cx, |s, cx| s.remap_folders(|p| plan.folder_after(p), cx));
        }
        self.install_workspace(plan.into_workspace(), window, cx);
        true
    }

    // Plans `edit` on the installed workspace and writes it, showing any refusal as a dialog;
    // the caller installs the written plan.
    fn write_edit(&mut self, edit: &Edit, window: &mut Window, cx: &mut Context<Self>) -> Written {
        let Some(ws) = self.workspace.clone() else {
            return Written::Failed;
        };
        if self.closing {
            return Written::Failed;
        }
        let plan = match plan_edit(&ws, edit) {
            Ok(plan) => plan,
            Err(e) => {
                show_error("Cannot change dbento.toml", e.to_string(), window, cx);
                return Written::Failed;
            }
        };
        // Writing an unchanged file would only risk a refusal for nothing.
        if plan.new_text() == ws.source_text() {
            return Written::Unchanged;
        }
        if let Err(e) = plan.apply() {
            if matches!(e, WriteError::Changed) {
                self.ask_reload(e.to_string(), window, cx);
            } else {
                show_error("Cannot change dbento.toml", e.to_string(), window, cx);
            }
            return Written::Failed;
        }
        Written::Done(Box::new(plan))
    }

    // A file changed on disk since load: the edit is dropped and Reload installs what is there.
    fn ask_reload(&mut self, detail: String, window: &mut Window, cx: &mut Context<Self>) {
        let reply = ask(
            Ask {
                title: "dbento.toml changed".into(),
                detail: Some(detail.into()),
                sql: None,
                language: "sql",
                choices: vec![
                    Choice {
                        id: "edit-error-ok",
                        label: "Close".into(),
                        danger: false,
                    },
                    Choice {
                        id: "edit-reload",
                        label: "Reload workspace".into(),
                        danger: false,
                    },
                ],
                default: 0,
                cancel: 0,
            },
            window,
            cx,
        );
        cx.spawn_in(window, async move |this, cx| {
            if reply.recv().await == Ok(1) {
                let _ = this.update_in(cx, |shell, window, cx| shell.reload_workspace(window, cx));
            }
        })
        .detach();
    }

    /// Asks for a folder name and declares it under `parent` (None = top level).
    pub fn new_folder(
        &mut self,
        parent: Option<FolderPath>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.refused_in_file(FILE_EDIT_REFUSED, window, cx) {
            return;
        }
        let Some(ws) = self.workspace.clone() else {
            return;
        };
        let dir = ws.dir().to_path_buf();
        let check = {
            let parent = parent.clone();
            move |name: &str| match folder_named(&ws, parent.as_ref(), name, None) {
                Ok(path) => plan_edit(&ws, &Edit::PutFolder { path, color: None })
                    .err()
                    .map(|e| e.to_string().into()),
                Err(says) => Some(says),
            }
        };
        let spec = TextAsk {
            title: "New folder".into(),
            hint: format!(
                "Name, {}",
                parent
                    .as_ref()
                    .map_or("at the top level".to_owned(), |p| format!(
                        "in {}",
                        p.as_str()
                    ))
            )
            .into(),
            ok: "Create".into(),
            initial: String::new(),
            check: Rc::new(check),
        };
        let reply = ask_text(spec, window, cx);
        cx.spawn_in(window, async move |this, cx| {
            let Ok(name) = reply.recv().await else { return };
            let _ = this.update_in(cx, |shell, window, cx| {
                if !shell.still_in(&dir, STALE_DIALOG, window, cx) {
                    return;
                }
                let Ok(path) = child_text(parent.as_ref(), &name).parse::<FolderPath>() else {
                    return;
                };
                shell.apply_edit(Edit::PutFolder { path, color: None }, window, cx);
            });
        })
        .detach();
    }

    /// Asks for a new name for a folder and renames its subtree.
    pub fn rename_item(
        &mut self,
        item: &WorkspaceItem,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.refused_in_file(FILE_EDIT_REFUSED, window, cx) {
            return;
        }
        if let WorkspaceItem::Connection(name) = item {
            return self.rename_connection(name, window, cx);
        }
        let (Some(ws), WorkspaceItem::Folder(from)) = (self.workspace.clone(), item) else {
            return;
        };
        let parent = from.parent();
        let dir = ws.dir().to_path_buf();
        let check = {
            let (from, parent) = (from.clone(), parent.clone());
            move |name: &str| match folder_named(&ws, parent.as_ref(), name, Some(&from)) {
                Ok(to) => {
                    let edit = Edit::RenameFolder {
                        from: from.clone(),
                        to,
                    };
                    plan_edit(&ws, &edit).err().map(|e| e.to_string().into())
                }
                Err(says) => Some(says),
            }
        };
        let spec = TextAsk {
            title: format!("Rename folder {}", from.name()).into(),
            hint: "New name".into(),
            ok: "Rename".into(),
            initial: from.name().to_owned(),
            check: Rc::new(check),
        };
        let reply = ask_text(spec, window, cx);
        let from = from.clone();
        cx.spawn_in(window, async move |this, cx| {
            let Ok(name) = reply.recv().await else { return };
            let _ = this.update_in(cx, |shell, window, cx| {
                if !shell.still_in(&dir, STALE_DIALOG, window, cx) {
                    return;
                }
                let Ok(to) = child_text(parent.as_ref(), &name).parse::<FolderPath>() else {
                    return;
                };
                shell.apply_edit(Edit::RenameFolder { from, to }, window, cx);
            });
        })
        .detach();
    }

    /// Sets or clears a folder's or connection's own colour.
    pub fn recolor_item(
        &mut self,
        item: &WorkspaceItem,
        color: Option<Color>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.refused_in_file(FILE_EDIT_REFUSED, window, cx) {
            return;
        }
        let edit = match item {
            WorkspaceItem::Folder(path) => Edit::PutFolder {
                path: path.clone(),
                color,
            },
            WorkspaceItem::Connection(name) => {
                let spec = self
                    .workspace
                    .as_ref()
                    .and_then(|ws| ws.connection_spec(name));
                let Some(mut spec) = spec else { return };
                spec.color = color;
                Edit::PutConnection {
                    previous: Some(name.clone()),
                    name: name.clone(),
                    spec,
                }
            }
        };
        self.apply_edit(edit, window, cx);
    }

    /// Asks, then deletes a folder (its contents move up to its parent) or a connection.
    pub fn delete_item(
        &mut self,
        item: &WorkspaceItem,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.refused_in_file(FILE_EDIT_REFUSED, window, cx) {
            return;
        }
        if let WorkspaceItem::Connection(name) = item {
            return self.ask_delete_connection(name.clone(), None, window, cx);
        }
        let (Some(ws), WorkspaceItem::Folder(path)) = (&self.workspace, item) else {
            return;
        };
        let dir = ws.dir().to_path_buf();
        let up = path.parent();
        let detail = format!(
            "Its connections and folders move to {}.",
            up.as_ref().map_or("the top level", |p| p.as_str())
        );
        let reply = ask(
            Ask {
                title: format!("Delete folder {}?", path.name()).into(),
                detail: Some(detail.into()),
                sql: None,
                language: "sql",
                choices: vec![
                    Choice {
                        id: "delete-cancel",
                        label: "Cancel".into(),
                        danger: false,
                    },
                    Choice {
                        id: "delete-ok",
                        label: "Delete".into(),
                        danger: true,
                    },
                ],
                default: 0,
                cancel: 0,
            },
            window,
            cx,
        );
        let path = path.clone();
        cx.spawn_in(window, async move |this, cx| {
            if reply.recv().await != Ok(1) {
                return;
            }
            let _ = this.update_in(cx, |shell, window, cx| {
                if shell.still_in(&dir, STALE_DIALOG, window, cx) {
                    shell.apply_edit(Edit::DeleteFolder { path }, window, cx);
                }
            });
        })
        .detach();
    }

    // The menu's rename: refused while a tab runs on the connection, and checked by planning
    // the edit, so a bad or taken name stays in the dialog.
    fn rename_connection(&mut self, old: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(ws) = self.workspace.clone() else {
            return;
        };
        if self.closing {
            return;
        }
        if self.connection_in_use(old, cx) {
            show_error("Connection in use", IN_USE.to_owned(), window, cx);
            return;
        }
        let renamed = |ws: &Workspace, old: &str, name: &str| {
            ws.connection_spec(old).map(|spec| Edit::PutConnection {
                previous: Some(old.to_owned()),
                name: name.to_owned(),
                spec,
            })
        };
        // The check runs per keystroke, so it reads the spec once rather than reparsing.
        let Some(spec) = ws.connection_spec(old) else {
            return;
        };
        let dir = ws.dir().to_path_buf();
        let check = {
            let old = old.to_owned();
            move |name: &str| {
                let edit = Edit::PutConnection {
                    previous: Some(old.clone()),
                    name: name.to_owned(),
                    spec: spec.clone(),
                };
                plan_edit(&ws, &edit)
                    .err()
                    .map(|e| edit_error_text(&e).into())
            }
        };
        let env = secret_env_var(old);
        let mut hint = NAME_RULE_HINT.to_owned();
        if (self.services.env)(&env).is_some() {
            hint.push_str(&format!(
                " Its password variable {env} becomes DBENTO_SECRET_<NEW NAME>."
            ));
        }
        let spec = TextAsk {
            title: format!("Rename connection {old}").into(),
            hint: hint.into(),
            ok: "Rename".into(),
            initial: old.to_owned(),
            check: Rc::new(check),
        };
        let reply = ask_text(spec, window, cx);
        let old = old.to_owned();
        cx.spawn_in(window, async move |this, cx| {
            let Ok(name) = reply.recv().await else { return };
            let _ = this.update_in(cx, |shell, window, cx| {
                if !shell.still_in(&dir, STALE_DIALOG, window, cx) {
                    return;
                }
                // A tab may have opened on it while the dialog was up.
                if shell.connection_in_use(&old, cx) {
                    show_error("Connection in use", IN_USE.to_owned(), window, cx);
                    return;
                }
                let Some(base) = shell.workspace.clone() else {
                    return;
                };
                // Plan from the spec installed now, so a reload while the dialog was up stands.
                let Some(edit) = renamed(&base, &old, &name) else {
                    show_error(
                        "Connection gone",
                        format!("{old} is no longer in dbento.toml"),
                        window,
                        cx,
                    );
                    return;
                };
                if let Written::Done(plan) = shell.write_edit(&edit, window, cx) {
                    let typed = (None, None, None, None, Vec::new(), None);
                    shell.finish_connection_write(base, &old, &name, *plan, typed, window, cx);
                }
            });
        })
        .detach();
    }

    /// Opens the connection dialog on a new Postgres connection.
    pub fn new_connection(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.refused_in_file(FILE_EDIT_REFUSED, window, cx) {
            return;
        }
        self.open_connection_form(FormStart::New, window, cx);
    }

    /// Opens the connection dialog on `name`'s keys as written; an unknown name does nothing.
    pub fn edit_connection(&mut self, name: &str, window: &mut Window, cx: &mut Context<Self>) {
        if self.refused_in_file(FILE_EDIT_REFUSED, window, cx) {
            return;
        }
        let spec = self
            .workspace
            .as_ref()
            .and_then(|ws| ws.connection_spec(name));
        if let Some(spec) = spec {
            self.open_connection_form(FormStart::Edit(name.to_owned(), spec), window, cx);
        }
    }

    /// Opens one AI session on connection `connection` off the UI thread and shows what it
    /// found: Copy fix puts the remedy on the clipboard, Check again reruns, and Enter password
    /// stores the AI login's password, then reruns.
    pub fn check_ai_access(
        &mut self,
        connection: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(ws) = self.workspace.clone() else {
            return;
        };
        let Some(conn) = ws.connection(connection) else {
            return;
        };
        let owner = conn.secret_owner().to_owned();
        let login = conn.ai().and_then(|ai| ai.user()).map(str::to_owned);
        let spec = RunnerSpec {
            workspace: Arc::clone(&ws),
            connection: conn.name().to_owned(),
            store: Arc::clone(&self.services.store),
            env: Arc::clone(&self.services.env),
            ssh: self.services.ssh.clone(),
            untrusted_file: self.file.is_some(),
        };
        let name = spec.connection.clone();
        let store = Arc::clone(&spec.store);
        let run = crate::tokio_bridge::spawn(cx, async move { check_ai_access(&spec).await });
        cx.spawn_in(window, async move |this, cx| {
            let check = run
                .await
                .unwrap_or_else(|e| AiCheck::Failed(e.to_string()));
            let shown = ai_check_ask(&owner, &check);
            let Ok(answer) = cx.update(|window, cx| ask(shown.clone(), window, cx)) else {
                return;
            };
            let Ok(ix) = answer.recv().await else {
                return;
            };
            match (shown.choices.get(ix).map(|c| c.id), &check) {
                (Some("ai-check-copy"), AiCheck::Refused { remedy: Some(remedy), .. }) => {
                    let remedy = remedy.clone();
                    let _ = cx.update(|_, cx| {
                        cx.write_to_clipboard(ClipboardItem::new_string(remedy));
                    });
                }
                (Some("ai-check-retry"), _) => {
                    let _ = this.update_in(cx, |s, window, cx| {
                        if s.still_in(ws.dir(), STALE_DIALOG, window, cx) {
                            s.check_ai_access(&name, window, cx);
                        }
                    });
                }
                (Some("ai-check-password"), AiCheck::NoAiPassword { variable }) => {
                    let (Some(login), Some(key)) = (login, ws.ai_password_target(&owner)) else {
                        return;
                    };
                    let Ok(typed) =
                        cx.update(|window, cx| ask_ai_password(&owner, &login, window, cx))
                    else {
                        return;
                    };
                    // An empty field is a cancel: storing it would only fail the rerun.
                    let Ok(Some(secret)) = typed.recv().await else {
                        return;
                    };
                    if secret.expose().is_empty() {
                        return;
                    }
                    // The keychain call and the CA read can block, so they run off the UI thread;
                    // the key binds to the CA a connect will release it under.
                    let stored = cx
                        .background_executor()
                        .spawn(async move { store.set(&bind_key_from_disk(&key)?, &secret) })
                        .await;
                    let _ = match stored {
                        Ok(()) => {
                            this.update_in(cx, |s, window, cx| {
                                // The password is stored, so a switch only drops the rerun.
                                if s.workspace.as_ref().is_some_and(|w| w.dir() == ws.dir()) {
                                    s.check_ai_access(&name, window, cx);
                                }
                            })
                        }
                        Err(e) => cx.update(|window, cx| {
                            let detail = format!(
                                "{e}\n\nSave it with `dbento secret set {owner} --ai-password`, or set {variable}."
                            );
                            show_error("AI login password not saved", detail, window, cx);
                        }),
                    };
                }
                _ => {}
            }
        })
        .detach();
    }

    /// Hides `column` of `rel` from the AI on connection `connection`: the edit goes to the
    /// declared entry that owns the connection's `ai` table. A Postgres, MySQL or SQL Server
    /// entry without `ai.user` first asks for the AI login (the AI user on SQL Server). After the write, a note shows the grants to run, if
    /// any.
    pub fn hide_from_ai(
        &mut self,
        connection: &str,
        rel: &RelationRef,
        column: HiddenColumn,
        columns: Vec<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.refused_in_file(FILE_EDIT_REFUSED, window, cx) {
            return;
        }
        let Some(ws) = self.workspace.clone() else {
            return;
        };
        let Some(conn) = ws.connection(connection) else {
            return;
        };
        let owner = conn.secret_owner().to_owned();
        let hide = move |user: Option<String>| Edit::HideFromAi {
            connection: owner.clone(),
            column: column.clone(),
            user,
        };
        let has_login = conn.ai().and_then(|ai| ai.user()).is_some();
        let engine = conn.engine();
        if !matches!(engine, Engine::Postgres | Engine::Mysql | Engine::Mssql) || has_login {
            return self.finish_ai_edit(hide(None), connection, rel, &columns, window, cx);
        }
        // SQL Server's AI identity is a database user the main login impersonates, not a login.
        let mssql = engine == Engine::Mssql;
        let what = if mssql { "AI user" } else { "AI login" };
        let dir = ws.dir().to_path_buf();
        // The login is checked as the edit it becomes, so the dialog refuses what would not plan.
        let check = {
            let (ws, hide) = (Arc::clone(&ws), hide.clone());
            move |login: &str| {
                if login.is_empty() {
                    return Some(format!("Name the {what}.").into());
                }
                plan_edit(&ws, &hide(Some(login.to_owned())))
                    .err()
                    .map(|e| e.to_string().into())
            }
        };
        let spec = TextAsk {
            title: what.into(),
            hint: if mssql {
                format!(
                    "The database user MCP sessions on {} impersonate",
                    conn.secret_owner()
                )
            } else {
                format!(
                    "The database login MCP sessions on {} log in as",
                    conn.secret_owner()
                )
            }
            .into(),
            ok: "Hide".into(),
            initial: String::new(),
            check: Rc::new(check),
        };
        let reply = ask_text(spec, window, cx);
        let (connection, rel) = (connection.to_owned(), rel.clone());
        cx.spawn_in(window, async move |this, cx| {
            let Ok(login) = reply.recv().await else {
                return;
            };
            let _ = this.update_in(cx, |shell, window, cx| {
                if shell.still_in(&dir, STALE_DIALOG, window, cx) {
                    let edit = hide(Some(login));
                    shell.finish_ai_edit(edit, &connection, &rel, &columns, window, cx);
                }
            });
        })
        .detach();
    }

    /// Gives `column` of `rel` back to the AI on connection `connection`, editing the declared
    /// entry that owns its `ai` table; on Postgres or MySQL a note then shows the grants to run.
    pub fn unhide_from_ai(
        &mut self,
        connection: &str,
        rel: &RelationRef,
        column: HiddenColumn,
        columns: Vec<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(owner) = (self.workspace.as_ref()).and_then(|ws| {
            ws.connection(connection)
                .map(|c| c.secret_owner().to_owned())
        }) else {
            return;
        };
        let edit = Edit::UnhideFromAi {
            connection: owner,
            column,
        };
        self.finish_ai_edit(edit, connection, rel, &columns, window, cx);
    }

    // Writes a hide or unhide through `apply_edit`, then shows the note for the new workspace:
    // Postgres and MySQL get the grants with Copy SQL and Check now, a SQLite hide only says it
    // applies.
    fn finish_ai_edit(
        &mut self,
        edit: Edit,
        connection: &str,
        rel: &RelationRef,
        columns: &[String],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let hidden = matches!(edit, Edit::HideFromAi { .. });
        if !self.apply_edit(edit, window, cx) {
            return;
        }
        let Some(ws) = self.workspace.clone() else {
            return;
        };
        let Some(conn) = ws.connection(connection) else {
            return;
        };
        let Some(shown) = ai_guidance_ask(
            conn.engine(),
            connection,
            hidden,
            ai_guidance(&conn, rel, columns),
        ) else {
            return;
        };
        let answer = ask(shown.clone(), window, cx);
        let connection = connection.to_owned();
        let dir = ws.dir().to_path_buf();
        cx.spawn_in(window, async move |this, cx| {
            let Ok(ix) = answer.recv().await else {
                return;
            };
            match (shown.choices.get(ix).map(|c| c.id), &shown.sql) {
                (Some("ai-guidance-copy"), Some(sql)) => {
                    let sql = sql.to_string();
                    let _ =
                        cx.update(|_, cx| cx.write_to_clipboard(ClipboardItem::new_string(sql)));
                }
                (Some("ai-guidance-check"), _) => {
                    let _ = this.update_in(cx, |s, window, cx| {
                        if s.still_in(&dir, STALE_DIALOG, window, cx) {
                            s.check_ai_access(&connection, window, cx);
                        }
                    });
                }
                _ => {}
            }
        })
        .detach();
    }

    /// Opens the connection dialog as a new connection copied from `name`, named "<name>-copy"
    /// (or the first free "<name>-copy-N"); no secret is read or copied.
    pub fn duplicate_connection(
        &mut self,
        name: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.refused_in_file(FILE_EDIT_REFUSED, window, cx) {
            return;
        }
        let Some(ws) = self.workspace.clone() else {
            return;
        };
        let Some(spec) = ws.connection_spec(name) else {
            return;
        };
        let (mut copy, mut n) = (format!("{name}-copy"), 2);
        while ws.declared(&copy).is_some() {
            copy = format!("{name}-copy-{n}");
            n += 1;
        }
        let from = name.to_owned();
        self.open_connection_form(
            FormStart::Copy {
                from,
                name: copy,
                spec,
            },
            window,
            cx,
        );
    }

    /// Asks once when a tab on `conn` or a child of it holds staged edits or runs a statement,
    /// then disconnects those tabs and catalogs; children share the parent's credentials. Close drops the staged edits and cancels the statements; the tabs
    /// stay open and reconnect on their next run.
    pub fn disconnect(&mut self, conn: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(dir) = self.workspace.as_ref().map(|ws| ws.dir().to_path_buf()) else {
            return;
        };
        // Open transactions on `conn` are settled first; the disconnect then starts over.
        let on_conn = self
            .tabs
            .iter()
            .filter(|t| runs_on(&t.read(cx).model().read(cx).spec().connection, conn));
        let open = open_txns(on_conn, cx);
        if !open.is_empty() {
            let conn = conn.to_owned();
            return self.ask_txn(open, "Disconnecting", window, cx, move |shell, w, cx| {
                if shell.still_in(&dir, STALE_DIALOG, w, cx) {
                    shell.disconnect(&conn, w, cx);
                }
            });
        }
        let ask = (format!("Disconnect {conn}?"), "Disconnect");
        let Some((title, go, detail)) = self.retire_question(conn, ask, "Disconnecting", cx) else {
            return self.disconnect_now(conn, cx);
        };
        let conn = conn.to_owned();
        let answers = Answers { keep: "Keep", go };
        self.ask_once(title, detail, answers, window, cx, move |shell, w, cx| {
            if shell.still_in(&dir, STALE_DIALOG, w, cx) {
                shell.disconnect_now(&conn, cx);
            }
        });
    }

    // The question before `verb` retires `conn`'s sessions, as title, button and detail, when a
    // tab on it holds staged edits or runs a statement; `plain` is the title and button without
    // staged edits.
    fn retire_question(
        &self,
        conn: &str,
        plain: (String, &'static str),
        verb: &str,
        cx: &App,
    ) -> Option<(String, &'static str, String)> {
        let on_conn: Vec<&Entity<QueryTab>> = self
            .tabs
            .iter()
            .filter(|t| runs_on(&t.read(cx).model().read(cx).spec().connection, conn))
            .collect();
        let staged: usize = on_conn.iter().map(|t| staged_count(t, cx)).sum();
        let running = running_titles(on_conn.into_iter(), cx);
        if staged == 0 && running.is_empty() {
            return None;
        }
        let ((title, go), mut parts) = match staged {
            0 => (plain, Vec::new()),
            n => ((discard_title(n), "Discard"), vec![discard_drops(verb, n)]),
        };
        parts.extend(running_detail(verb, &running));
        Some((title, go, parts.join(" ")))
    }

    // Retires every runner on `conn` or its children and their catalog sessions, draining each
    // closing like a closed tab's.
    fn disconnect_now(&mut self, conn: &str, cx: &mut Context<Self>) {
        for closing in self.retire_connection(conn, cx) {
            self.keep_closing(closing, cx);
        }
    }

    // Ends every runner on `conn` or its children and their catalog sessions, returning their
    // closings for the caller to drain, then reverts staged edits: disconnecting ends a save
    // in flight, so the revert takes.
    fn retire_connection(
        &mut self,
        conn: &str,
        cx: &mut Context<Self>,
    ) -> Vec<BoxFuture<'static, ()>> {
        let models: Vec<_> = self
            .tabs
            .iter()
            .map(|t| t.read(cx).model().clone())
            .filter(|m| runs_on(&m.read(cx).spec().connection, conn))
            .collect();
        let mut closings = Vec::new();
        for model in models {
            let closing = model.update(cx, |m, cx| {
                let closing = m.disconnect(cx);
                m.revert_edits(cx);
                closing
            });
            closings.push(self.settle(closing, cx).boxed());
        }
        if let Some(sidebar) = self.sidebar.clone() {
            let catalogs = sidebar.update(cx, |s, cx| {
                let closings = s.disconnect(conn);
                cx.notify();
                closings
            });
            closings.extend(catalogs.into_iter().map(|c| c.wait().boxed()));
        }
        self.sync_links(cx);
        cx.notify();
        closings
    }

    // `retire_connection`, keeping each closing for a window close to wait on as well.
    fn retire_awaited(
        &mut self,
        conn: &str,
        cx: &mut Context<Self>,
    ) -> Vec<Shared<BoxFuture<'static, ()>>> {
        self.retire_connection(conn, cx)
            .into_iter()
            .map(|closing| {
                let shared = closing.shared();
                self.keep_closing(shared.clone(), cx);
                shared
            })
            .collect()
    }

    /// Writes the file session's connection into a workspace the user picks, a recent one or
    /// a folder chosen in a dialog, then offers to switch to it. Only that workspace's
    /// dbento.toml is written. Nothing outside a file session or once the pick is cancelled.
    pub fn add_to_workspace(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (Some(file), Some(session)) = (&self.file, &self.workspace) else {
            return;
        };
        let opened = session.dir().to_path_buf();
        let folders = self.saved.recent_workspaces.clone();
        // An empty group would be a heading over nothing, so it is left out.
        let groups = (!folders.is_empty())
            .then(|| PickGroup {
                heading: "Recent workspaces".into(),
                rows: (folders.iter())
                    .map(|p| p.display().to_string().into())
                    .collect(),
            })
            .into_iter()
            .collect();
        let spec = TargetAsk {
            title: format!("Add {} to", display_name(&file.path)).into(),
            preview: None,
            groups,
            choose: "Choose folder…".into(),
        };
        let picked = pick_target(spec, window, cx);
        cx.spawn_in(window, async move |this, cx| {
            let dir = match picked.recv().await {
                Ok(Picked::Row(ix)) => folders.get(ix).cloned(),
                Ok(Picked::Choose) => {
                    let Ok(reply) = this.update(cx, |_, cx| {
                        cx.prompt_for_paths(PathPromptOptions {
                            files: false,
                            directories: true,
                            multiple: false,
                            prompt: Some("Add to workspace".into()),
                        })
                    }) else {
                        return;
                    };
                    match reply.await {
                        Ok(Ok(Some(paths))) => paths.into_iter().next(),
                        Ok(Ok(None) | Err(_)) | Err(_) => None,
                    }
                }
                Err(_) => None,
            };
            let Some(dir) = dir else {
                return;
            };
            let _ = this.update_in(cx, |shell, window, cx| {
                if shell.still_in(&opened, STALE_DIALOG, window, cx) {
                    shell.add_file_to(&dir, window, cx);
                }
            });
        })
        .detach();
    }

    // Adds the file session's connection to workspace folder `dir` unless one of its
    // connections already opens the same file: by a path relative to the folder when the file
    // lies under it, read-only unless unlocked, under the session's name numbered until free.
    fn add_file_to(&mut self, dir: &Path, window: &mut Window, cx: &mut Context<Self>) {
        let (Some(file), Some(session)) = (self.file.clone(), self.workspace.clone()) else {
            return;
        };
        let Some(conn) = session.connections().first() else {
            return;
        };
        if self.closing {
            return;
        }
        let w = match Workspace::open(dir) {
            Ok(w) => w,
            Err(e) => return show_error("Cannot open workspace", e.to_string(), window, cx),
        };
        let held = w.connections().iter().find(|c| {
            (c.file_path()).is_some_and(|p| std::fs::canonicalize(p).is_ok_and(|p| p == file.path))
        });
        if let Some(held) = held {
            let text = already_in(w.dir(), held.name());
            let kind = ui::NoticeKind::Info;
            return ui::notice(window, cx, ui::Notice { text, kind });
        }
        let mut spec = ConnectionSpec::new(conn.engine());
        spec.path = Some(toml_path(w.dir(), &file.path));
        spec.read_only = Some(!file.writable);
        let name = free_name(&w, conn.name());
        let edit = Edit::PutConnection {
            previous: None,
            name: name.clone(),
            spec,
        };
        let written = (plan_edit(&w, &edit).map_err(|e| e.to_string()))
            .and_then(|plan| plan.apply().map_err(|e| e.to_string()));
        if let Err(e) = written {
            return show_error("Cannot add to workspace", e, window, cx);
        }
        let target = w.dir().to_path_buf();
        let reply = ask(
            Ask {
                title: format!("Added {name} to {}", dunce::simplified(&target).display()).into(),
                detail: None,
                sql: None,
                language: "sql",
                choices: vec![
                    Choice {
                        id: "added-stay",
                        label: "Stay".into(),
                        danger: false,
                    },
                    Choice {
                        id: "added-open",
                        label: "Open workspace".into(),
                        danger: false,
                    },
                ],
                default: 0,
                cancel: 0,
            },
            window,
            cx,
        );
        cx.spawn_in(window, async move |this, cx| {
            if reply.recv().await != Ok(1) {
                return;
            }
            let _ = this.update_in(cx, |shell, window, cx| {
                shell.switch_to(Some(target), window, cx)
            });
        })
        .detach();
    }

    /// Reopens a read-only file session read-write: asks first when a tab on it holds staged
    /// edits or runs a statement, closes every session on the file, probes it for writing and
    /// on success reconnects every tab writable and remembers the unlock. A refused probe
    /// reconnects the tabs read-only and says why. Nothing while an unlock is already running.
    pub fn unlock_file(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(file) = self.file.as_ref().filter(|f| !f.writable) else {
            return;
        };
        let Some(ws) = self.workspace.clone() else {
            return;
        };
        let Some(conn) = ws.connections().first().map(|c| c.name().to_owned()) else {
            return;
        };
        if self.unlocking || self.closing {
            return;
        }
        let ask = (format!("Unlock {}?", display_name(&file.path)), "Unlock");
        let Some((title, go, detail)) = self.retire_question(&conn, ask, "Unlocking", cx) else {
            return self.unlock_now(&conn, window, cx);
        };
        self.ask_once(
            title,
            detail,
            Answers { keep: "Keep", go },
            window,
            cx,
            move |shell, window, cx| {
                if shell.still_in(ws.dir(), STALE_DIALOG, window, cx) {
                    shell.unlock_now(&conn, window, cx);
                }
            },
        );
    }

    // Retires the file's sessions and probes the file once every one has closed, so no lease
    // of the read-only open is still held when the read-write open is tried.
    fn unlock_now(&mut self, conn: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(file) = self.file.clone().filter(|f| !f.writable) else {
            return;
        };
        if self.unlocking || self.closing {
            return;
        }
        self.unlocking = true;
        let waits = self.retire_awaited(conn, cx);
        cx.spawn_in(window, async move |this, cx| {
            join_all(waits).await;
            let (path, kind) = (file.path.clone(), file.kind);
            let probe = (cx.background_spawn(async move { probe_writable(&path, kind) })).await;
            let _ = this.update_in(cx, |s, w, cx| s.finish_unlock(&file.path, probe, w, cx));
        })
        .detach();
    }

    // Installs the writable workspace once the probe passed, else keeps the read-only one;
    // either way every tab reconnects, since a disconnected tab keeps its old workspace until
    // it does. Nothing once the window is closing or another file has opened meanwhile.
    fn finish_unlock(
        &mut self,
        path: &Path,
        probe: Result<(), FileOpenError>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.unlocking = false;
        let Some(file) = self.file.clone() else {
            return;
        };
        let Some(dir) = self.workspace.as_ref().map(|ws| ws.dir().to_path_buf()) else {
            return;
        };
        if self.closing || file.path != path {
            return;
        }
        match probe.and_then(|()| file_workspace(path, file.kind, false, dir)) {
            Ok(ws) => {
                self.install_workspace(ws, window, cx);
                if let Some(f) = &mut self.file {
                    f.writable = true;
                }
                self.reconnect_all_tabs(cx);
                let path = path.to_owned();
                self.update_saved(move |s| s.set_file_writable(&path, true), cx);
            }
            Err(e) => {
                self.reconnect_all_tabs(cx);
                let text = format!("Cannot unlock {}: {e}", display_name(path));
                let kind = ui::NoticeKind::Warning;
                ui::notice(window, cx, ui::Notice { text, kind });
            }
        }
        cx.notify();
    }

    fn reconnect_all_tabs(&mut self, cx: &mut Context<Self>) {
        for tab in self.tabs.clone() {
            self.reconnect_tab(&tab, cx);
        }
    }

    // One dialog at a time, and none while the window closes. The form lives as the dialog's
    // child; Escape asks like Cancel, while a stray click outside keeps the typed fields.
    fn open_connection_form(
        &mut self,
        start: FormStart,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(ws) = self.workspace.clone() else {
            return;
        };
        if self.closing || self.connection_form.is_some() {
            return;
        }
        let title = match start {
            FormStart::Edit(..) => "Edit connection",
            FormStart::New | FormStart::Copy { .. } => "New connection",
        };
        let folders = ws.folders().to_vec();
        let dir = ws.dir().to_path_buf();
        let secrets_in_memory = self.services.secrets_in_memory;
        let ssh_home = self.services.ssh.home().map(|h| h.dir().to_path_buf());
        let env_fallback = match &start {
            FormStart::Edit(name, _) => (self.services.env)(&secret_env_var(name)).is_some(),
            FormStart::New | FormStart::Copy { .. } => false,
        };
        // Only an edited connection has a saved route whose hops the form can show.
        let tunnelled = match &start {
            FormStart::Edit(name, _) => ws
                .declared(name)
                .is_some_and(|c| c.ssh().is_some())
                .then(|| name.clone()),
            FormStart::New | FormStart::Copy { .. } => None,
        };
        let form = cx.new(|cx| {
            let form = match start {
                FormStart::New => ConnectionForm::new(None, folders, secrets_in_memory, window, cx),
                FormStart::Edit(name, spec) => {
                    ConnectionForm::new(Some((name, spec)), folders, secrets_in_memory, window, cx)
                }
                FormStart::Copy { from, name, spec } => ConnectionForm::copy_of(
                    &from,
                    &name,
                    spec,
                    folders,
                    secrets_in_memory,
                    window,
                    cx,
                ),
            };
            form.with_base_dir(dir)
                .with_env_fallback(env_fallback)
                .with_ssh_home(ssh_home)
        });
        let events = cx.subscribe_in(&form, window, |this, form, event, window, cx| match event {
            ConnectionFormEvent::Save => this.save_connection(window, cx),
            ConnectionFormEvent::Cancel => {
                if this.cancel_connection_form(window, cx) {
                    this.close_connection_form(window, cx);
                }
            }
            ConnectionFormEvent::Reload => this.rebase_connection_form(form, window, cx),
            ConnectionFormEvent::Test => this.test_connection(form, window, cx),
            ConnectionFormEvent::Delete => {
                if let Some(name) = form.read(cx).previous().map(str::to_owned) {
                    this.ask_delete_connection(name, Some(form), window, cx);
                }
            }
            // Dropping the task aborts the attempt made with the old values.
            ConnectionFormEvent::Edited => {
                this.connection_test = None;
                let moved = this.form_moves_pin(form, cx);
                form.update(cx, |f, cx| f.set_pin_moved(moved, cx));
            }
        });
        self.connection_form = Some((form.clone(), events));
        self.form_base = Some(Arc::clone(&ws));
        if let Some(name) = tunnelled {
            self.load_jump_hosts(&form, ws, name, window, cx);
        }
        let shell = cx.weak_entity();
        window.defer(cx, move |window, cx| {
            let first = form.focus_handle(cx);
            window.open_dialog(cx, move |dialog, window, cx| {
                let shell = shell.clone();
                let muted = cx.theme().muted_foreground;
                // The form never grows past the window's foot, so the kit keeps the top edge
                // where it is instead of sliding the dialog up as fields come and go.
                let top = (content_size(window).height / 10.).max(px(64.));
                let dialog = confirm::frame(dialog, FORM_WIDTH, None, cx)
                    .overlay_closable(false)
                    .on_cancel({
                        let shell = shell.clone();
                        move |_, window, cx| {
                            shell
                                .update(cx, |s, cx| s.cancel_connection_form(window, cx))
                                .unwrap_or(true)
                        }
                    })
                    .on_close(move |_, window, cx| {
                        let _ = shell.update(cx, |s, cx| s.drop_connection_form(window, cx));
                    });
                let form = form.clone();
                confirm::capped(dialog, top, window, move |column, _, cx| {
                    column
                        .child(
                            confirm::title_row(Some((Icons::Database, muted)), title, cx)
                                .flex_none(),
                        )
                        .child(form.clone())
                })
            });
            // The kit focuses its own host on open; moving focus into the form keeps
            // Escape and Enter on the dialog and lets Ctrl+S reach SaveConnection.
            first.focus(window, cx);
        });
    }

    // Resolves the saved route's hop logins and ProxyCommand off the UI thread, since that may
    // run `ssh -G` per hop, and shows them only if the same form is still open.
    fn load_jump_hosts(
        &mut self,
        form: &Entity<ConnectionForm>,
        ws: Arc<Workspace>,
        name: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        form.update(cx, |f, cx| f.set_jump_hosts(JumpHosts::Loading, window, cx));
        let home = self.services.ssh.home().cloned();
        let done = cx.background_spawn(async move { ssh_route(&ws, &name, home.as_ref()) });
        let id = form.entity_id();
        cx.spawn_in(window, async move |this, cx| {
            let hosts = match done.await {
                Ok(route) => JumpHosts::Hops(route),
                Err(why) => JumpHosts::Failed(why),
            };
            let _ = this.update_in(cx, |this, window, cx| {
                let Some((form, _)) = this
                    .connection_form
                    .as_ref()
                    .filter(|(f, _)| f.entity_id() == id)
                else {
                    return;
                };
                form.clone()
                    .update(cx, |f, cx| f.set_jump_hosts(hosts, window, cx));
            });
        })
        .detach();
    }

    /// Opens the Settings dialog on `page`; an already open dialog only switches page.
    pub fn open_settings_on(
        &mut self,
        page: SettingsPage,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_settings(window, cx);
        if let Some(view) = self.settings_view() {
            view.update(cx, |v, cx| v.set_page(page, cx));
        }
    }

    /// Opens the Settings dialog; does nothing while it or any other dialog is open.
    pub fn open_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.closing || self.settings_view.is_some() || window.has_active_dialog(cx) {
            return;
        }
        let ai = AiPageContext::new(self.services.paths.clone(), self.workspace.clone());
        let view = cx.new(|cx| SettingsView::with_ai(Some(ai), window, cx));
        let events = cx.subscribe_in(&view, window, |this, _, event, window, cx| match event {
            SettingsViewEvent::Close => {
                if this.settings_view.take().is_some() {
                    window.close_dialog(cx);
                }
            }
        });
        self.settings_view = Some((view.clone(), events));
        let shell = cx.weak_entity();
        window.defer(cx, move |window, cx| {
            // Another dialog may have opened since the call; it keeps the window.
            if window.has_active_dialog(cx) {
                let _ = shell.update(cx, |s, _| s.settings_view = None);
                return;
            }
            let opened = view.clone();
            window.open_dialog(cx, move |dialog, window, cx| {
                let shell = shell.clone();
                let muted = cx.theme().muted_foreground;
                let (width, body_h, top) = settings_geometry(content_size(window));
                confirm::frame(dialog, width, None, cx)
                    .margin_top(top)
                    .on_close({
                        let view = view.clone();
                        move |_, _, cx| {
                            view.update(cx, |v, cx| v.cancel_recording(cx));
                            let _ = shell.update(cx, |s, _| s.settings_view = None);
                        }
                    })
                    .content({
                        let view = view.clone();
                        move |content, _, cx| {
                            content.min_h_0().child(
                                v_flex()
                                    .flex_1()
                                    .min_h_0()
                                    .child(confirm::title_row(
                                        Some((Icons::Settings, muted)),
                                        "Settings",
                                        cx,
                                    ))
                                    .child(
                                        v_flex()
                                            .flex_none()
                                            .h(body_h + SETTINGS_FOOTER_H)
                                            .child(view.clone()),
                                    ),
                            )
                        }
                    })
            });
            // Typing right after opening searches; Escape still reaches the dialog through it.
            opened.update(cx, |v, cx| v.focus_search(window, cx));
        });
    }

    /// Opens the team dialog in `mode`; does nothing without installed team hooks or while
    /// any other dialog is open. A join switches to the joined folder; a sign-in retries the
    /// open workspace's held sync.
    pub fn open_team_dialog(
        &mut self,
        mode: TeamDialogMode,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(hooks) = team::hooks(cx) else {
            return;
        };
        if self.closing || self.team_dialog.is_some() || window.has_active_dialog(cx) {
            return;
        }
        let view = cx.new(|cx| TeamDialog::new(mode, hooks, window, cx));
        let events = cx.subscribe_in(
            &view,
            window,
            |this, dialog, event, window, cx| match event {
                // A call in flight keeps the dialog, so its result is always seen.
                TeamDialogEvent::Close if dialog.read(cx).signing_in() => {}
                TeamDialogEvent::Close => this.close_team_dialog(window, cx),
                TeamDialogEvent::SignedIn => {
                    this.close_team_dialog(window, cx);
                    if let Some(team) = this.team() {
                        team.update(cx, |t, cx| {
                            t.set_revoke_note(None, cx);
                            t.retry();
                        });
                    }
                }
                TeamDialogEvent::Joined(folder) => {
                    let folder = folder.clone();
                    this.close_team_dialog(window, cx);
                    this.switch_workspace(folder, window, cx);
                }
            },
        );
        self.team_dialog = Some((view.clone(), events));
        let shell = cx.weak_entity();
        window.defer(cx, move |window, cx| {
            // Another dialog may have opened since the call; it keeps the window.
            if window.has_active_dialog(cx) {
                let _ = shell.update(cx, |s, cx| s.drop_team_dialog(window, cx));
                return;
            }
            let first = view.read(cx).input(TeamField::Server).focus_handle(cx);
            window.open_dialog(cx, move |dialog, window, cx| {
                let shell = shell.clone();
                let muted = cx.theme().muted_foreground;
                // Escape waits while a call is in flight, like Cancel.
                let busy = view.read(cx).signing_in();
                confirm::frame(dialog, px(520.), None, cx)
                    .margin_top((content_size(window).height / 10.).max(px(64.)))
                    .overlay_closable(false)
                    .keyboard(!busy)
                    .on_close(move |_, window, cx| {
                        let _ = shell.update(cx, |s, cx| s.drop_team_dialog(window, cx));
                    })
                    .content({
                        let view = view.clone();
                        move |content, _, cx| {
                            content.min_h_0().child(
                                v_flex()
                                    .flex_1()
                                    .min_h_0()
                                    .child(confirm::title_row(
                                        Some((Icons::FolderSync, muted)),
                                        "Team workspace",
                                        cx,
                                    ))
                                    .child(view.clone()),
                            )
                        }
                    })
            });
            first.focus(window, cx);
        });
    }

    fn close_team_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.drop_team_dialog(window, cx) {
            window.close_dialog(cx);
        }
    }

    // Lets go of the dialog and its typed password and stops waiting on its call; true when
    // one was open.
    fn drop_team_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let Some((dialog, _)) = self.team_dialog.take() else {
            return false;
        };
        let typed = dialog.read(cx).input(TeamField::Password).clone();
        typed.update(cx, |s, cx| s.set_value("", window, cx));
        true
    }

    // Reloads at once, then moves the form onto the new file so Save diffs against what is
    // there now. A failed reload keeps the form and its error and names the cause in the
    // banner; a vanished connection says so inline.
    fn rebase_connection_form(
        &mut self,
        form: &Entity<ConnectionForm>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let before = self.workspace.clone();
        let Some(dir) = before.as_ref().map(|ws| ws.dir().to_path_buf()) else {
            return;
        };
        if self.closing || !self.form_still_here(window, cx) {
            return;
        }
        // The same read and wording as the watcher's reload, only done here and now.
        let file = dir.join("dbento.toml");
        let opened = match workspace_reload::read_disk(&file) {
            DiskRead::Text(text) => Workspace::from_text(dir, &file, &text).map_err(open_problem),
            DiskRead::Missing => Err(workspace_reload::TOML_MISSING.to_owned()),
            DiskRead::Unreadable(why) => Err(why),
        };
        match opened {
            Ok(ws) => {
                self.toml_problem = None;
                self.install_workspace(ws, window, cx);
            }
            Err(why) => {
                self.toml_problem = Some(why);
                cx.notify();
            }
        }
        let Some(ws) = self.workspace.clone() else {
            return;
        };
        if before.is_some_and(|b| Arc::ptr_eq(&b, &ws)) {
            return;
        }
        // A Test of the old form must not answer for the rebased one.
        self.connection_test = None;
        self.form_base = Some(Arc::clone(&ws));
        form.update(cx, |f, cx| f.set_test(TestState::Idle, cx));
        let previous = form.read(cx).previous().map(str::to_owned);
        let loaded = previous.as_deref().and_then(|n| ws.connection_spec(n));
        let error = match (&previous, &loaded) {
            (Some(name), None) => Some(format!("`{name}` is no longer in dbento.toml")),
            _ => None,
        };
        let folders = ws.folders().to_vec();
        form.update(cx, |f, cx| {
            f.rebase(loaded, folders, window, cx);
            f.set_error(error, false, cx);
        });
        let moved = self.form_moves_pin(form, cx);
        form.update(cx, |f, cx| f.set_pin_moved(moved, cx));
    }

    // True when the form's edit, planned against the file it was loaded from, points the
    // edited name's saved password at another target. An empty name keeps the old one, as
    // Test does; an edit that does not plan shows no note.
    fn form_moves_pin(&self, form: &Entity<ConnectionForm>, cx: &App) -> bool {
        let Some(base) = self.form_base.as_deref() else {
            return false;
        };
        let f = form.read(cx);
        let Some(old) = f.previous() else {
            return false;
        };
        let Ok((name, spec)) = f.test_edit(cx) else {
            return false;
        };
        let name = if name.is_empty() {
            old.to_owned()
        } else {
            name
        };
        let edit = Edit::PutConnection {
            previous: Some(old.to_owned()),
            name: name.clone(),
            spec,
        };
        plan_edit(base, &edit).is_ok_and(|plan| pin_moves(base, old, plan.workspace(), &name))
    }

    // Whether the connection dialog may close now. An unchanged form may; a changed one asks
    // "Discard changes?" and stays, Discard closing it later; another question on screen keeps it.
    fn cancel_connection_form(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let Some((form, _)) = &self.connection_form else {
            return true;
        };
        if self.asking.is_some() {
            return false;
        }
        let form = form.read(cx);
        if !form.unsaved(cx) {
            return true;
        }
        let detail = match form.previous() {
            Some(name) => format!("Your changes to {name} are not saved."),
            None => "This connection is not saved.".to_owned(),
        };
        self.ask_once(
            "Discard changes?",
            detail,
            Answers {
                keep: "Keep editing",
                go: "Discard",
            },
            window,
            cx,
            |shell, window, cx| shell.close_connection_form(window, cx),
        );
        false
    }

    fn close_connection_form(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.drop_connection_form(window, cx) {
            window.close_dialog(cx);
        }
    }

    // Lets go of the form, its typed secrets and any running test; true when one was open.
    fn drop_connection_form(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        self.connection_test = None;
        self.form_base = None;
        let Some((form, _)) = self.connection_form.take() else {
            return false;
        };
        form.update(cx, |f, cx| f.forget_secrets(window, cx));
        true
    }

    // Plans the edit without writing it and opens a session on the result with the typed
    // password, or the stored secret when the field is empty. It runs nothing and closes the
    // session; the keychain read and the connect both stay off the UI thread.
    fn test_connection(
        &mut self,
        form: &Entity<ConnectionForm>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(ws) = self.workspace.clone() else {
            return;
        };
        if self.closing || !self.form_still_here(window, cx) {
            return;
        }
        let f = form.read(cx);
        let typed = f.password(cx);
        let typed_passphrase = f.key_passphrase(cx);
        let (typed_ssh_password, typed_ssh_passphrase) =
            (f.ssh_password(cx), f.ssh_key_passphrase(cx));
        let typed_hops = f.typed_jump_secrets(cx);
        let typed_proxy = f.proxy_password(cx);
        let previous = f.previous().map(str::to_owned);
        let planned = f.test_edit(cx).and_then(|(name, mut spec)| {
            // A Test needs no name: an unnamed edit keeps its old name, so stored secrets
            // still answer, and an unnamed new connection borrows one no connection has.
            let stand_in = name.is_empty() && previous.is_none();
            let name = match (name.is_empty(), &previous) {
                (false, _) => name,
                (true, Some(old)) => old.clone(),
                (true, None) => unused_name(&ws),
            };
            // Postgres needs a database to connect to, but the database is what a Test lists:
            // with Database left empty, the test opens the server's own `postgres` instead, so
            // Host, User and Password are enough to pick from the list. Save still needs one.
            if spec.engine == Engine::Postgres
                && spec.database.as_deref().is_none_or(|d| d.trim().is_empty())
            {
                spec.database = Some(TEST_DATABASE_POSTGRES.to_owned());
            }
            let edit = Edit::PutConnection {
                previous: f.previous().map(str::to_owned),
                name: name.clone(),
                spec,
            };
            // A refusal names the connection; the stand-in name means nothing to the user.
            plan_edit(&ws, &edit)
                .map_err(|e| {
                    let says = e.to_string();
                    let prefix = format!("connection `{name}`: ");
                    match says.strip_prefix(&prefix) {
                        Some(rest) if stand_in => rest.to_owned(),
                        _ => says,
                    }
                })
                .map(|plan| (name, plan))
        });
        let (name, plan) = match planned {
            Ok(planned) => planned,
            Err(says) => {
                form.update(cx, |f, cx| f.set_test(TestState::Failed(says), cx));
                return;
            }
        };
        // A rename is not applied yet, so stored secrets are still under the old name.
        let renamed = previous.filter(|p| *p != name);
        form.update(cx, |f, cx| f.set_test(TestState::Testing, cx));
        let (store, env, ssh) = (
            Arc::clone(&self.services.store),
            Arc::clone(&self.services.env),
            self.services.ssh.clone(),
        );
        let attempt = crate::tokio_bridge::spawn(cx, async move {
            let plan = Arc::new(plan);
            let key_passphrase = match typed_passphrase {
                Some(typed) => Some(typed),
                None => {
                    let (plan, name) = (Arc::clone(&plan), name.clone());
                    let (store, env, renamed) =
                        (Arc::clone(&store), Arc::clone(&env), renamed.clone());
                    tokio::task::spawn_blocking(move || {
                        let ws = plan.workspace();
                        let conn = ws.connection(&name).ok_or_else(|| missing(&name))?;
                        let found = resolve_key_passphrase(ws, &conn, &*store, &*env)
                            .map_err(|e| e.to_string())?;
                        // Only a key that needs a passphrase reads the old name's slot, so a
                        // plain key still never touches the keychain.
                        match (found, renamed) {
                            (None, Some(old)) if tls_key_is_encrypted(&conn) => {
                                match store.get(&SecretKey::key_passphrase(ws.dir(), old)) {
                                    Ok(found) => Ok(found),
                                    Err(SecretError::Unavailable { .. }) => Ok(None),
                                    Err(e) => Err(e.to_string()),
                                }
                            }
                            (found, _) => Ok(found),
                        }
                    })
                    .await
                    .map_err(|e| e.to_string())??
                }
            };
            // A typed proxy password beats the stored one. That is pinned to the proxy login;
            // before a rename is saved it is still under the old name, read when the typed name
            // holds none.
            let proxy_secret = if let Some(typed) = typed_proxy {
                Some(typed)
            } else {
                let (plan, name) = (Arc::clone(&plan), name.clone());
                let (store, env, renamed) = (Arc::clone(&store), Arc::clone(&env), renamed.clone());
                let targets = Arc::clone(&ssh.env_targets);
                tokio::task::spawn_blocking(move || {
                    let ws = plan.workspace();
                    let conn = ws.connection(&name).ok_or_else(|| missing(&name))?;
                    let found = proxy_secret_for(ws, &conn, &*store, &*env, &*targets)
                        .map_err(|e| failure_line(secret_failure(&e, &conn)))?;
                    let login = conn.proxy().and_then(|p| p.login());
                    match (found, renamed, login) {
                        (None, Some(old), Some(login)) => {
                            match store.get(&SecretKey::proxy_password(ws.dir(), &old, login)) {
                                Ok(found) => Ok(found),
                                Err(SecretError::Unavailable { .. }) => Ok(None),
                                Err(e) => Err(e.to_string()),
                            }
                        }
                        (found, _, _) => Ok(found),
                    }
                })
                .await
                .map_err(|e| e.to_string())??
            };
            // One read of tls_ca serves the connect and, when nothing was typed, the saved
            // password's release, so both use the same bytes.
            let (secret, ca) = {
                let (plan, name) = (Arc::clone(&plan), name.clone());
                let (store, env) = (Arc::clone(&store), Arc::clone(&env));
                let targets = Arc::clone(&ssh.env_targets);
                tokio::task::spawn_blocking(move || {
                    let ws = plan.workspace();
                    let conn = ws.connection(&name).ok_or_else(|| missing(&name))?;
                    let ca = read_ca(&conn).map_err(|e| failure_line(secret_failure(&e, &conn)))?;
                    if typed.is_some() {
                        return Ok::<_, String>((typed, ca));
                    }
                    let found = resolve_secret(ws, &conn, ca.as_ref(), &*store, &*env, &*targets)
                        .map_err(|e| failure_line(secret_failure(&e, &conn)))?;
                    // Only a keychain connection reads the old name's secret.
                    let found = match (found, renamed) {
                        (None, Some(old)) if keychain_backed(&conn) => {
                            let key = SecretKey::password(ws.dir(), old, &conn.secret_pin());
                            bind_ca(&key, ca.as_ref())
                                .and_then(|key| store.get(&key))
                                .map_err(|e| failure_line(secret_failure(&e, &conn)))?
                        }
                        (found, _) => found,
                    };
                    Ok((found, ca))
                })
                .await
                .map_err(|e| e.to_string())??
            };
            // SSH secrets are read under the name as typed, never a rename's old name.
            let mut ssh_secrets = {
                let (plan, name, ssh) = (Arc::clone(&plan), name.clone(), ssh.clone());
                tokio::task::spawn_blocking(move || {
                    let ws = plan.workspace();
                    let conn = ws.connection(&name).ok_or_else(|| missing(&name))?;
                    crate::ssh::ssh_secrets(ws, &conn, &ssh, &*store, &*env).map_err(failure_line)
                })
                .await
                .map_err(|e| e.to_string())??
            };
            // What the form holds now beats what is stored, so a Test checks the typed login.
            if typed_ssh_password.is_some() {
                ssh_secrets.password = typed_ssh_password;
            }
            if typed_ssh_passphrase.is_some() {
                ssh_secrets.key_passphrase = typed_ssh_passphrase;
            }
            // Typed hop secrets go under the login shown when the dialog opened; a route
            // edited since then no longer has that login, so the overlay misses.
            for (login, password, passphrase) in typed_hops {
                if password.is_some() || passphrase.is_some() {
                    ssh_secrets = ssh_secrets.with_hop(&login, password, passphrase);
                }
            }
            let ws = plan.workspace();
            let conn = ws.connection(&name).ok_or_else(|| missing(&name))?;
            let mut options = SessionOptions::default();
            options.key_passphrase = key_passphrase;
            options.ca = ca;
            options.proxy_secret = proxy_secret;
            // Signs in on its own SSH connection, so the typed login is what gets checked.
            ssh.apply(&mut options, ssh_secrets);
            // An unknown host key asks the user, as a tab's connect does, then tries once more.
            let attempt = || connect(ws, &conn, secret.clone(), options.clone());
            let unknown = |e: &dbento_core::ConnectError| crate::ssh::unknown_key(&name, e);
            let mut session = crate::host_keys::with_trust(&ssh.gate, unknown, attempt)
                .await
                .map_err(|g| match g {
                    crate::host_keys::Gated::Failed(e) => {
                        crate::ssh::connect_message(&name, &e, &ssh)
                    }
                    crate::host_keys::Gated::NotTrusted { host, port, answer } => {
                        crate::ssh::not_trusted_text(&name, &host, port, answer)
                    }
                })?;
            // The server's databases fill Database's suggestions. The session connected, so a
            // list the engine lacks, the login may not read or the server stalls on leaves the
            // test passed.
            let Some(databases) = listed_within(TEST_DATABASES_CAP, session.databases()).await
            else {
                crate::catalog::abandon(session);
                return Ok(Vec::new());
            };
            // A connection test runs nothing that writes, so close has nothing to report.
            let _ = session.close().await;
            Ok::<Vec<String>, String>(databases)
        });
        let form = form.downgrade();
        self.connection_test = Some(cx.spawn_in(window, async move |_, cx| {
            let (state, databases) = match attempt.await {
                Ok(Ok(databases)) => (TestState::Connected, databases),
                Ok(Err(says)) => (TestState::Failed(says), Vec::new()),
                Err(e) => (TestState::Failed(e.to_string()), Vec::new()),
            };
            // Only the attempt the form still waits on may answer.
            let _ = form.update(cx, |f, cx| {
                if *f.test_state() == TestState::Testing {
                    f.set_test(state, cx);
                    f.set_databases(databases, cx);
                }
            });
        }));
    }

    // True when an open tab runs on `name`; such a connection cannot be renamed or deleted.
    fn connection_in_use(&self, name: &str, cx: &Context<Self>) -> bool {
        self.tabs
            .iter()
            .any(|t| runs_on(&t.read(cx).model().read(cx).spec().connection, name))
    }

    // Reads the form, plans the edit and writes it. Every failure before the file is replaced
    // stays inline in the dialog, and a file changed since load offers Reload; success
    // installs the validated workspace without reading the file again.
    fn save_connection(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (Some(form), Some(ws)) = (self.connection_form().cloned(), self.workspace.clone())
        else {
            return;
        };
        if self.closing || !self.form_still_here(window, cx) {
            return;
        }
        // A workspace installed behind the form's back (a reload elsewhere) makes its loaded
        // values stale, as a hand edit does.
        if !self.form_base.as_ref().is_some_and(|b| Arc::ptr_eq(b, &ws)) {
            let says = WriteError::Changed.to_string();
            form.update(cx, |f, cx| f.set_error(Some(says), true, cx));
            return;
        }
        let previous = form.read(cx).previous().map(str::to_owned);
        let copied_from = form.read(cx).copied_from().map(str::to_owned);
        let written = form
            .read(cx)
            .checked_edit(cx)
            .map_err(|r| (r.at, r.says, false));
        let written = written.and_then(|(name, spec)| {
            // Checked before planning, so a refused rename never touches disk.
            if let Some(old) = previous.as_deref().filter(|old| *old != name)
                && self.connection_in_use(old, cx)
            {
                return Err((None, IN_USE.to_owned(), false));
            }
            // A duplicate copies its source's entry, so keys the form does not show (the AI
            // login and hidden columns, session settings, jump hosts) are kept, never dropped.
            let edit = match &copied_from {
                Some(from) => Edit::CopyConnection {
                    from: from.clone(),
                    name: name.clone(),
                    spec,
                },
                None => Edit::PutConnection {
                    previous: previous.clone(),
                    name: name.clone(),
                    spec,
                },
            };
            // A taken or malformed name is about the Name field; the rest is about the file.
            let plan = plan_edit(&ws, &edit).map_err(|e| {
                let at = matches!(
                    e,
                    EditError::NameTaken { .. } | EditError::InvalidName { .. }
                )
                .then_some(ErrorAt::Field(Field::Name));
                (at, edit_error_text(&e), false)
            })?;
            plan.apply()
                .map_err(|e| (None, e.to_string(), matches!(e, WriteError::Changed)))?;
            Ok((name, plan))
        });
        match written {
            Err((at, says, stale)) => {
                form.update(cx, |f, cx| f.set_error_at(at, Some(says), stale, cx));
            }
            Ok((name, plan)) => {
                // Read before the form closes, which clears the password field.
                let password = form.read(cx).password(cx);
                let key_passphrase = form.read(cx).key_passphrase(cx);
                let ssh_password = form.read(cx).ssh_password(cx);
                let ssh_passphrase = form.read(cx).ssh_key_passphrase(cx);
                let hops = form.read(cx).typed_jump_secrets(cx);
                let proxy_password = form.read(cx).proxy_password(cx);
                let old_name = previous.clone().unwrap_or_else(|| name.clone());
                let typed = (
                    password,
                    key_passphrase,
                    ssh_password,
                    ssh_passphrase,
                    hops,
                    proxy_password,
                );
                self.finish_connection_write(ws, &old_name, &name, plan, typed, window, cx);
            }
        }
    }

    // After a connection edit from `base` is written: a rename moves `queries/<old>/` before
    // install (a failed move keeps the rename and says so), the form closes, and the keychain
    // follows off the UI thread. `typed` holds the DB and SSH passwords and key passphrases, the
    // secrets typed for each jump host, and the proxy password.
    #[allow(clippy::too_many_arguments)]
    fn finish_connection_write(
        &mut self,
        base: Arc<Workspace>,
        old_name: &str,
        name: &str,
        plan: EditPlan,
        typed: TypedSecrets,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (password, key_passphrase, ssh_password, ssh_passphrase, hops, proxy_password) = typed;
        let reads_key =
            |ws: &Workspace, name: &str| ws.declared(name).is_some_and(|c| c.tls_key().is_some());
        let key_before = reads_key(&base, old_name);
        let key_after = reads_key(plan.workspace(), name);
        let renamed = plan
            .renamed_connection()
            .map(|(old, new)| (old.to_owned(), new.to_owned()));
        let moved = renamed.as_ref().map(|_| plan.move_queries());
        let folder = renamed.as_ref().filter(|_| matches!(moved, Some(Err(_))));
        let folder =
            folder.map(|(old, new)| format!("Move queries/{old} to queries/{new} by hand."));
        let follow = password_follow(&base, old_name, plan.workspace(), name, password.is_some());
        let proxy = proxy_follow(&base, old_name, plan.workspace(), name);
        let ai = ai_follow(&base, old_name, plan.workspace(), name);
        // A new connection has no old passphrase slot, so its key comes from the written plan.
        let passphrase_from = base
            .key_passphrase_target(old_name)
            .or_else(|| plan.workspace().key_passphrase_target(name));
        // Open tabs follow the moved folder before install, so no reload reads them as deleted.
        if let (Some(Ok(())), Some((old, new))) = (&moved, &renamed) {
            let (from, to) = (
                Path::new("queries").join(old),
                Path::new("queries").join(new),
            );
            for tab in &self.tabs {
                tab.update(cx, |t, cx| t.rebase_file(&from, &to, cx));
            }
        }
        if let Some((old, new)) = &renamed {
            rename_left_out(&mut self.left_out, old, new, matches!(moved, Some(Ok(()))));
        }
        self.install_workspace(plan.into_workspace(), window, cx);
        if matches!(moved, Some(Ok(()))) {
            self.save_session(cx);
        }
        self.close_connection_form(window, cx);
        self.follow_password(follow, password, name, window, cx);
        self.follow_proxy_password(proxy, proxy_password, name, window, cx);
        self.follow_ai_password(ai, name, window, cx);
        if let Some(from) = passphrase_from {
            self.follow_key_passphrase(
                from,
                name,
                (key_before, key_after),
                key_passphrase,
                window,
                cx,
            );
        }
        self.follow_ssh_secrets(
            base,
            old_name,
            name,
            (ssh_password, ssh_passphrase, hops),
            window,
            cx,
        );
        if let Some(detail) = folder {
            show_error("Saved queries not moved", detail, window, cx);
        }
    }

    // The SSH entries follow the saved connection off the UI thread, since resolving its login
    // reads ~/.ssh/config. A login that cannot be resolved is only worth saying when an SSH
    // password was typed for it; each typed jump host secret that was refused says why.
    fn follow_ssh_secrets(
        &mut self,
        base: Arc<Workspace>,
        old_name: &str,
        name: &str,
        (password, passphrase, hops): (Option<Secret>, Option<Secret>, Vec<TypedHop>),
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(now) = self.workspace.clone() else {
            return;
        };
        let tunnelled = |ws: &Workspace, n: &str| ws.declared(n).is_some_and(|c| c.ssh().is_some());
        if !tunnelled(&base, old_name) && !tunnelled(&now, name) {
            return;
        }
        let store = Arc::clone(&self.services.store);
        let home = self.services.ssh.home().cloned();
        let (old_name, name) = (old_name.to_owned(), name.to_owned());
        let done = cx.background_spawn(async move {
            let follow = ssh_follow(&base, &old_name, &now, &name, home.as_ref());
            let refused = apply_follow(
                &*store,
                &follow,
                password.as_ref(),
                passphrase.as_ref(),
                hops,
            )?;
            let lines: Vec<String> = follow
                .problem
                .filter(|_| password.is_some())
                .into_iter()
                .chain(refused)
                .collect();
            Ok::<_, SecretError>(lines.join("\n"))
        });
        cx.spawn_in(window, async move |_, cx| {
            let detail = match done.await {
                Ok(lines) if lines.is_empty() => return,
                Ok(lines) => lines,
                Err(e) => e.to_string(),
            };
            let _ = cx.update(|window, cx| show_error("SSH secret not saved", detail, window, cx));
        })
        .detach();
    }

    // The client key's passphrase follows its connection as the password does, off the UI
    // thread: dropped once no `tls_key` reads it, moved on a rename, and replaced by a typed
    // one when the saved connection has a key.
    fn follow_key_passphrase(
        &mut self,
        from: SecretKey,
        name: &str,
        (before, after): (bool, bool),
        typed: Option<Secret>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let to = from.renamed(name);
        let typed = typed.filter(|_| after);
        let stays = before && after && from == to;
        if typed.is_none() && (stays || !before) {
            return;
        }
        let store = Arc::clone(&self.services.store);
        let done = cx.background_spawn(async move {
            match (before, after) {
                (true, false) => store.delete(&from)?,
                (true, true) => {
                    move_secret(&*store, &from, &to)?;
                }
                _ => {}
            }
            match typed {
                Some(secret) => store.set(&to, &secret),
                None => Ok(()),
            }
        });
        cx.spawn_in(window, async move |_, cx| {
            if let Err(e) = done.await {
                let _ = cx.update(|window, cx| {
                    show_error("Key passphrase not saved", e.to_string(), window, cx)
                });
            }
        })
        .detach();
    }

    // Carries out the password follow off the UI thread (a keychain call can take seconds); a
    // failure keeps the written file and asks for the password again.
    fn follow_password(
        &mut self,
        follow: PasswordFollow,
        password: Option<Secret>,
        name: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if follow == PasswordFollow::default() {
            return;
        }
        let store = Arc::clone(&self.services.store);
        let name = name.to_owned();
        let applied = cx.background_spawn(async move {
            apply_password_follow(&*store, &follow, password.as_ref())
        });
        cx.spawn_in(window, async move |_, cx| {
            if let Err(e) = applied.await {
                let detail = format!("{e}. Enter the password again for {name}.");
                let _ =
                    cx.update(|window, cx| show_error("Password not saved", detail, window, cx));
            }
        })
        .detach();
    }

    // The proxy password follows the saved connection off the UI thread: a typed one is stored
    // at its pinned entry, a rename under one login moves it, and an entry whose login is gone
    // is dropped.
    fn follow_proxy_password(
        &mut self,
        follow: ProxyFollow,
        typed: Option<Secret>,
        name: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if follow.moved.is_none() && follow.drops.is_empty() && typed.is_none() {
            return;
        }
        let store = Arc::clone(&self.services.store);
        let name = name.to_owned();
        let applied = cx
            .background_spawn(async move { apply_proxy_follow(&*store, &follow, typed.as_ref()) });
        cx.spawn_in(window, async move |_, cx| {
            if let Err(e) = applied.await {
                let detail = format!("{e}. Store the proxy password again for {name}.");
                let _ = cx.update(|window, cx| {
                    show_error("Proxy password not saved", detail, window, cx)
                });
            }
        })
        .detach();
    }

    // The AI login password follows the saved connection off the UI thread: a rename under the
    // same AI login and server moves it, and an entry that pin no longer reaches is dropped.
    // A failure keeps the written edit and says how to store the password again.
    fn follow_ai_password(
        &mut self,
        follow: AiFollow,
        name: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if follow.moved.is_none() && follow.drops.is_empty() {
            return;
        }
        let store = Arc::clone(&self.services.store);
        let name = name.to_owned();
        let applied = cx.background_spawn(async move { apply_ai_follow(&*store, &follow) });
        cx.spawn_in(window, async move |_, cx| {
            if let Err(e) = applied.await {
                let detail =
                    format!("{e}. Store it again with `dbento secret set {name} --ai-password`.");
                let _ = cx.update(|window, cx| {
                    show_error("AI login password not moved", detail, window, cx)
                });
            }
        })
        .detach();
    }

    // Delete asks once, and is refused while a tab runs on the connection. The refusal goes
    // to `form` when the dialog asked, else to an error dialog.
    fn ask_delete_connection(
        &mut self,
        name: String,
        form: Option<&Entity<ConnectionForm>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.closing || (form.is_some() && !self.form_still_here(window, cx)) {
            return;
        }
        let Some(dir) = self.workspace.as_ref().map(|ws| ws.dir().to_path_buf()) else {
            return;
        };
        if self.connection_in_use(&name, cx) {
            Self::refuse_in_use(form, window, cx);
            return;
        }
        let reply = ask(
            Ask {
                title: format!("Delete {name}?").into(),
                detail: Some(format!("Its saved queries stay in queries/{name}/.").into()),
                sql: None,
                language: "sql",
                choices: vec![
                    Choice {
                        id: "delete-cancel",
                        label: "Cancel".into(),
                        danger: false,
                    },
                    Choice {
                        id: "delete-ok",
                        label: "Delete".into(),
                        danger: true,
                    },
                ],
                default: 0,
                cancel: 0,
            },
            window,
            cx,
        );
        let form = form.map(|f| f.downgrade());
        cx.spawn_in(window, async move |this, cx| {
            if reply.recv().await != Ok(1) {
                return;
            }
            let _ = this.update_in(cx, |shell, window, cx| {
                if !shell.still_in(&dir, STALE_DIALOG, window, cx) {
                    return;
                }
                match form {
                    Some(form) => {
                        if let Some(form) = form.upgrade() {
                            shell.delete_connection(Some(&form), &name, window, cx);
                        }
                    }
                    None => shell.delete_connection(None, &name, window, cx),
                }
            });
        })
        .detach();
    }

    fn refuse_in_use(
        form: Option<&Entity<ConnectionForm>>,
        window: &mut Window,
        cx: &mut gpui_kit::App,
    ) {
        match form {
            Some(form) => form.update(cx, |f, cx| f.set_error(Some(IN_USE.to_owned()), false, cx)),
            None => show_error("Connection in use", IN_USE.to_owned(), window, cx),
        }
    }

    // Removes the entry from dbento.toml, then the stored secret off the UI thread; the
    // secret goes only once the file no longer names the connection.
    // Without a form, refusals show as `write_edit`'s dialogs.
    fn delete_connection(
        &mut self,
        form: Option<&Entity<ConnectionForm>>,
        name: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(ws) = self.workspace.clone() else {
            return;
        };
        // The answer may arrive after the dialog closed or a tab opened on the connection.
        let current = form.is_none_or(|form| self.connection_form().is_some_and(|f| f == form));
        if self.closing || !current {
            return;
        }
        if self.connection_in_use(name, cx) {
            Self::refuse_in_use(form, window, cx);
            return;
        }
        let edit = Edit::DeleteConnection {
            name: name.to_owned(),
        };
        let plan = match form {
            None => match self.write_edit(&edit, window, cx) {
                Written::Done(plan) => *plan,
                Written::Failed | Written::Unchanged => return,
            },
            Some(form) => match plan_and_write(&ws, &edit) {
                Ok(plan) => plan,
                Err((says, stale)) => {
                    form.update(cx, |f, cx| f.set_error(Some(says), stale, cx));
                    return;
                }
            },
        };
        let had_keychain = ws.declared(name).is_some_and(keychain_backed);
        let had_key = ws.declared(name).is_some_and(|c| c.tls_key().is_some());
        self.install_workspace(plan.into_workspace(), window, cx);
        self.close_connection_form(window, cx);
        // The pre-pinning entry under the bare name goes too, as `dbento secret delete` does.
        if let Some(key) = ws.secret_target(name).filter(|_| had_keychain) {
            self.remove_secret(key, window, cx);
            self.remove_secret(SecretKey::legacy_password(ws.dir(), name), window, cx);
        }
        if let Some(key) = ws.key_passphrase_target(name).filter(|_| had_key) {
            self.remove_secret(key, window, cx);
        }
        if let Some(key) = ws.ai_password_target(name) {
            self.remove_secret(key, window, cx);
        }
    }

    // Deletes a stored secret no connection reads any more, off the UI thread. A CA-pinned key
    // binds to its CA first; an unreadable CA leaves the entry and says so.
    fn remove_secret(&mut self, key: SecretKey, window: &mut Window, cx: &mut Context<Self>) {
        let store = Arc::clone(&self.services.store);
        let removed = cx.background_spawn(async move { store.delete(&bind_key_from_disk(&key)?) });
        cx.spawn_in(window, async move |_, cx| {
            if let Err(e) = removed.await {
                let _ = cx.update(|window, cx| {
                    show_error("Password not removed", e.to_string(), window, cx)
                });
            }
        })
        .detach();
    }

    // Reopens the workspace's saved tabs and its unclaimed drafts without running anything;
    // only the activated tab connects. A saved query that no longer reads leaves its tab
    // unbound, keeping the draft text.
    fn restore_tabs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(ws) = self.workspace.clone() else {
            return;
        };
        let drafts = Drafts::new(self.services.paths.drafts.clone()).load(ws.dir());
        // A child is not declared, so every saved, left-out or drafted name that resolves now
        // joins the declared ones; a child the parent no longer lists stays out.
        let session = self.saved.session(ws.dir());
        let mut owned: Vec<String> = ws
            .connections()
            .iter()
            .map(|c| c.name().to_owned())
            .collect();
        let carried = session.into_iter().flat_map(|s| &s.left_out);
        let used = session
            .map_or(&[][..], |s| &s.tabs[..])
            .iter()
            .chain(carried.map(|l| &l.tab))
            .map(|t| t.connection.as_str())
            .chain(drafts.iter().map(|d| d.connection.as_str()));
        for name in used {
            if !owned.iter().any(|n| n == name) && ws.connection(name).is_some() {
                owned.push(name.to_owned());
            }
        }
        let names: Vec<&str> = owned.iter().map(String::as_str).collect();
        let mut left = left_out(session, &drafts, &names);
        let (plan, active) = plan_restore(session, drafts, &names);
        if let Some(text) = left_out_notice(&left) {
            let kind = ui::NoticeKind::Warning;
            ui::notice(window, cx, ui::Notice { text, kind });
        }
        left.iter_mut().for_each(|l| l.told = true);
        self.left_out = left;
        // The folder is listed only when some tab edits a saved query.
        let queries = if plan.iter().any(|t| t.file.is_some()) {
            ws.saved_queries().unwrap_or_default()
        } else {
            Vec::new()
        };
        self.restoring = true;
        // Saved numbers come back as they were, so a tab opened later counts on past them, the
        // ones left closed included.
        let closed = self.left_out.iter().filter_map(|l| l.tab.number);
        let numbers = plan.iter().filter_map(|t| t.number).chain(closed);
        self.next_query = numbers.max().unwrap_or(0) + 1;
        // A tab the closing window refuses must not drop out of the saved session.
        let mut refused = false;
        for restored in plan {
            let Some(tab) = self.push_tab(&restored.connection, restored.draft, window, cx) else {
                refused = true;
                continue;
            };
            let file = restored.file.and_then(|rel| {
                let q = queries.iter().find(|q| q.path() == rel)?;
                Some((ws.read_query(q).ok()?, rel))
            });
            // An outside script stays bound whatever its read finds, so a missing or unreadable
            // file shows its banner instead of the tab silently forgetting where it saves.
            let outside = restored.outside_file.map(|path| {
                let read = dbento_core::read_text_file(&path);
                (path, read)
            });
            // The saved height is a query tab's, so a table tab opens as it did the first time.
            let height = restored
                .table
                .is_some()
                .then(|| relation_editor_height(window));
            tab.update(cx, |t, cx| {
                if let Some(h) = height {
                    t.set_editor_height(h);
                }
                if restored.label.is_some() {
                    t.set_label(restored.label, cx);
                }
                if let Some(n) = restored.number {
                    t.set_number(n);
                }
                let bound = file.is_some();
                if let Some((text, rel)) = file {
                    t.set_sql(&text, window, cx);
                    t.set_file(rel, text, cx);
                }
                let bound = bound || outside.is_some();
                if let Some((path, read)) = outside {
                    match read {
                        Ok(Some(text)) => {
                            t.set_sql(&text, window, cx);
                            t.set_outside_file(path, Some(text), cx);
                        }
                        Ok(None) => {
                            t.set_outside_file(path, None, cx);
                            t.set_disk_banner(Some(DiskBanner::Deleted), cx);
                        }
                        Err(e) => {
                            t.set_outside_file(path, None, cx);
                            let reason = e.to_string();
                            t.set_disk_banner(Some(DiskBanner::Unreadable { reason }), cx);
                        }
                    }
                }
                if let Some(table) = &restored.table {
                    restore_table(t, table, !bound && restored.sql.is_none(), window, cx);
                }
                if let Some(sql) = &restored.sql {
                    t.set_sql(sql, window, cx);
                    // A browsing tab's draft holds its browse SQL, which counts as saved.
                    if restored.table.as_ref().is_some_and(|t| t.browse.is_some()) {
                        t.mark_saved(cx);
                    }
                }
            });
            self.number_untitled(&tab, cx);
        }
        if let Some(active) = active {
            self.activate(active, window, cx);
        }
        // Only the activated tab connects here, which keeps a large session within the cap.
        debug_assert!(
            self.tabs
                .iter()
                .filter(|t| t.read(cx).model().read(cx).events().is_some())
                .count()
                <= PRECONNECT_CAP,
            "a restored session connects at most PRECONNECT_CAP tabs"
        );
        self.restoring = false;
        if !refused {
            self.save_session(cx);
        }
    }

    // A saved folder that no longer opens stops being the next start's, so its error does not
    // greet every later start; it stays in the recent list, where an unmounted drive or share
    // can be opened again once it is back.
    fn forget_if_saved(&mut self, dir: &Path, cx: &mut Context<Self>) {
        if self.saved.last_workspace.as_deref() != Some(dir) {
            return;
        }
        let dir = dir.to_path_buf();
        self.update_saved(
            move |s| {
                if s.last_workspace.as_deref() == Some(dir.as_path()) {
                    s.last_workspace = None;
                }
            },
            cx,
        );
    }

    // Asks for one folder and opens it; cancelling the prompt changes nothing.
    fn prompt_open(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let reply = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("Open workspace".into()),
        });
        cx.spawn_in(window, async move |this, cx| {
            let Ok(Ok(Some(paths))) = reply.await else {
                return;
            };
            let Some(dir) = paths.into_iter().next() else {
                return;
            };
            let _ = this.update_in(cx, |shell, window, cx| {
                shell.switch_workspace(dir, window, cx)
            });
        })
        .detach();
    }

    // Asks for one database file or script and opens it; cancelling either prompt changes nothing.
    fn prompt_open_file(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let reply = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some("Open file".into()),
        });
        cx.spawn_in(window, async move |this, cx| {
            let Ok(Ok(Some(paths))) = reply.await else {
                return;
            };
            let Some(path) = paths.into_iter().next() else {
                return;
            };
            let _ = this.update_in(cx, |shell, window, cx| {
                // Something may have opened while the prompt was up; its work is asked about
                // first, as for a file the system hands over.
                if shell.workspace.is_some() || shell.closing {
                    shell.open_requested(path, window, cx);
                } else {
                    shell.open_file_as(path, false, window, cx);
                }
            });
        })
        .detach();
    }

    // Drops a recent file from the welcome list with its remembered unlock and tab session.
    // Its unsaved tab texts stay on disk and come back when the file is opened again.
    fn remove_recent_file(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        let files = self.services.paths.files.clone();
        self.update_saved(move |s| s.forget_file(&path, &files), cx);
        self.refresh_recents();
        cx.notify();
    }

    // The strip, Zed-style: the active tab sits on the editor surface and joins it, inactive
    // tabs sit on the chrome behind the hairline. Each tagged tab wears its connection's
    // colour as a top line, and its close button shows on hover, always on the active tab.
    fn tab_area(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let area = panel_box(cx)
            .id("tab-area")
            .test_support()
            .flex()
            .flex_col();
        let Some(tab) = self.tab().cloned() else {
            return area
                .items_center()
                .justify_center()
                .child(self.start_card(cx));
        };
        let theme = cx.theme();
        let bar = theme.tab_bar;
        let strip = div()
            .id("tab-bar")
            .role(Role::TabList)
            .aria_label("Open tabs")
            .test_support()
            .flex()
            .flex_none()
            .h(TAB_STRIP)
            .bg(bar)
            .overflow_hidden()
            // One menu on the strip, as in the explorer: capture clears the target, a handle's
            // bubble handler sets it, and the deferred builder reads it.
            .capture_any_mouse_down(cx.listener(|this, _, _, _| this.tab_menu_target = None));
        // Tabs keep a readable minimum width; past that the tabs alone scroll sideways under
        // the wheel, and the new-tab button stays put beside them.
        let tabs = div()
            .id("tab-scroll")
            .test_support()
            .flex()
            .flex_shrink(1.)
            .min_w_0()
            .h_full()
            .overflow_x_scroll()
            .track_scroll(&self.tab_scroll)
            .children({
                let titles: Vec<(String, String)> = self
                    .tabs
                    .iter()
                    .map(|t| {
                        let t = t.read(cx);
                        (t.title(), t.conn().name().to_owned())
                    })
                    .collect();
                let pairs: Vec<(&str, &str)> = titles
                    .iter()
                    .map(|(t, c)| (t.as_str(), c.as_str()))
                    .collect();
                tab_labels(&pairs)
                    .into_iter()
                    .enumerate()
                    .map(|(ix, label)| self.tab_handle(ix, label, cx))
                    .collect::<Vec<_>>()
            });
        // Narrowing the strip (a dock, a resize, a splitter) brings the active tab back into
        // view. The watcher comes before "tab-scroll" so its request lands in that frame's scroll.
        let watcher = {
            let (scroll, width, active) = (
                self.tab_scroll.clone(),
                Rc::clone(&self.tab_bar_width),
                self.active,
            );
            canvas(
                move |bounds, _, _| {
                    if width.replace(Some(bounds.size.width)) != Some(bounds.size.width)
                        && let Some(ix) = active
                    {
                        scroll.scroll_to_item(ix);
                    }
                },
                |_, _, _, _| {},
            )
            .absolute()
            .size_full()
        };
        let strip = strip
            .child(watcher)
            .child(tabs)
            .child(
                div()
                    .flex()
                    .flex_none()
                    .items_center()
                    .px_1()
                    .border_b_1()
                    .border_color(cx.theme().border)
                    .child(
                        Button::new("tab-new")
                            .accessibility_id("tab-new")
                            .accessibility_label("New tab")
                            .ghost()
                            .compact()
                            .icon(Icons::Plus)
                            .on_click(cx.listener(|this, _, window, cx| this.new_tab(window, cx))),
                    ),
            )
            .child(div().flex_1().border_b_1().border_color(cx.theme().border))
            .context_menu({
                let weak = cx.entity().downgrade();
                move |menu, _, cx| {
                    // As in the explorer, the menu counts as open from its build until dismissed.
                    let _ = weak.update(cx, |s, cx| {
                        s.tab_menu_open = true;
                        cx.notify();
                    });
                    let closed = weak.clone();
                    cx.subscribe_self(move |_, _: &DismissEvent, cx| {
                        let _ = closed.update(cx, |s, cx| {
                            s.tab_menu_open = false;
                            cx.notify();
                        });
                    })
                    .detach();
                    tab_menu(menu, &weak, cx)
                }
            });
        area.child(strip).child(div().flex_1().min_h_0().child(tab))
    }

    // One tab handle: `("tab", ix)` labelled with its strip label `title`, holding the kind glyph
    // `("tab-connection", ix)` named after the connection, the name (truncated) and
    // `("tab-close", ix)`, holding `("tab-dirty", ix)` while the SQL is edited. Its connection's
    // colour is the top line alone, so the one dot on a tab means unsaved. Only the active
    // tab's is `tab-accent`. A clash suffix is its own `("tab-suffix", ix)` so the title
    // truncates and the connection stays readable.
    fn tab_handle(
        &self,
        ix: usize,
        title: String,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let theme = cx.theme();
        let border = theme.border;
        let active = self.active == Some(ix);
        let (surface, fg) = if active {
            (theme.tab_active, theme.tab_active_foreground)
        } else {
            (theme.tab_bar, theme.tab_foreground)
        };
        let muted = theme.muted_foreground;
        let (wash, bar) = (theme.drop_target, theme.drag_border);
        let tab = self.tabs[ix].read(cx);
        let conn = SharedString::from(tab.conn().name().to_owned());
        let tip = SharedString::from(tab_tooltip(&tab.title(), tab.file(), &conn));
        let glyph = if tab.origin().is_some() {
            Icons::Table2
        } else {
            Icons::FileCode
        };
        let kind = div()
            .id(("tab-connection", ix))
            .aria_label(conn.clone())
            .test_support()
            .flex()
            .flex_none()
            .child(ui::icon(glyph, px(14.), muted));
        // A running tab spins in the strip, so a run behind another tab still shows.
        let running = tab.model().read(cx).running().then(|| {
            div()
                .id(("tab-running", ix))
                .aria_label("Running")
                .test_support()
                .flex()
                .flex_none()
                .child(
                    Spinner::new()
                        .with_size(gpui_kit::component::Size::Size(px(12.)))
                        .color(muted),
                )
        });
        let color = tab.conn().effective_color();
        // A tagged tab carries a top line; only the active tab's is `tab-accent`.
        let strength = tab_line_strength(active, tab.conn().is_production());
        let line = color.map(|color| {
            let id: ElementId = if active {
                "tab-accent".into()
            } else {
                ("tab-line", ix).into()
            };
            div()
                .id(id)
                .aria_label(color_name(color))
                .test_support()
                .absolute()
                .top_0()
                .left_0()
                .right_0()
                .h(px(2.))
                .bg(tag_color(color).alpha(strength))
        });
        let suffix = format!(" \u{B7} {conn}");
        let name = match title.strip_suffix(suffix.as_str()) {
            Some(head) => div()
                .flex()
                .flex_1()
                .min_w_0()
                .child(div().min_w_0().truncate().child(head.to_owned()))
                .child(
                    div()
                        .id(("tab-suffix", ix))
                        .aria_label(conn.clone())
                        .test_support()
                        .flex_none()
                        .whitespace_nowrap()
                        .child(suffix),
                ),
            None => div().flex_1().min_w_0().truncate().child(title.clone()),
        };
        // A preview's name is italic and marked, as the follow that opened it may replace it.
        let name = if tab.is_preview() {
            div()
                .id(("tab-preview", ix))
                .aria_label("Preview")
                .test_support()
                .flex()
                .flex_1()
                .min_w_0()
                .italic()
                .child(name)
                .into_any_element()
        } else {
            name.into_any_element()
        };
        let group = SharedString::from(format!("tab-{ix}"));
        // Edited SQL shows a dot in the text colour where the X sits, as Zed does; hovering
        // the tab swaps the X back.
        let dirty = tab.edited(cx);
        let unsaved = dirty.then(|| {
            div()
                .id(("tab-dirty", ix))
                .aria_label("Unsaved")
                .test_support()
                .absolute()
                .top(px(5.))
                .left(px(5.))
                .size(px(6.))
                .rounded_full()
                .bg(fg)
                .group_hover(group.clone(), |s| s.bg(transparent_black()))
        });
        let shown = active && !dirty;
        let close = ui::tab_close("tab-close", ix, "Close tab", group.clone(), shown, cx)
            .children(unsaved)
            .tooltip(|window, cx| {
                theme::tooltip_keys("Close tab", keys_for(&CloseTab, cx), window, cx)
            })
            .on_click(cx.listener(move |this, _, window, cx| {
                cx.stop_propagation();
                this.close_tab_at(ix, window, cx);
            }));
        let handle = div()
            .id(("tab", ix))
            .group(group)
            .role(Role::Tab)
            .accessibility_id(format!("tab-{ix}"))
            .aria_label(title.clone())
            .aria_selected(active)
            .test_support()
            .relative()
            .flex()
            .flex_shrink(1.)
            .min_w(TAB_MIN_WIDTH)
            .max_w(px(280.))
            .items_center()
            .gap_2()
            .pl_3()
            .pr_1()
            .bg(surface)
            .text_color(fg)
            .border_r_1()
            .border_color(border)
            .text_sm()
            .cursor_pointer()
            .children(line)
            .child(kind)
            .child(name)
            .children(running)
            .child(close)
            .when(!self.tab_menu_open, |h| {
                h.tooltip(move |window, cx| theme::tooltip(tip.clone(), window, cx))
            })
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |this, _, _, _| this.tab_menu_target = Some(ix)),
            )
            // A tab dragged onto another takes that one's place in the strip.
            .on_drag(DraggedTab(ix, title.clone().into()), |d, _, _, cx| {
                cx.new(|_| TabDragPreview(d.1.clone()))
            })
            .drag_over::<DraggedTab>(move |style, _, _, _| style.bg(wash).border_color(bar))
            .on_drop(cx.listener(move |this, d: &DraggedTab, _, cx| this.move_tab(d.0, ix, cx)))
            // A middle click closes as the close button does, guard included, without activating.
            .on_aux_click(cx.listener(move |this, e: &ClickEvent, window, cx| {
                if e.is_middle_click() {
                    cx.stop_propagation();
                    this.close_tab_at(ix, window, cx);
                }
            }))
            // A double click also pins a preview.
            .on_click(cx.listener(move |this, e: &ClickEvent, window, cx| {
                if e.click_count() == 2 {
                    this.pin_tab(ix, cx);
                }
                this.activate(ix, window, cx);
            }));
        // Inactive tabs sit behind the strip's hairline; the active one opens onto the editor.
        if active { handle } else { handle.border_b_1() }
    }

    // The row under the title bar saying why the shown workspace may not match the folder: a
    // dbento.toml that could not be used, snippet files that are not offered, and watching that
    // is off, with Reload where a change would go unnoticed.
    fn workspace_banner(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let store = self.snippet_store.read(cx);
        let problems = match store.shows_problems() {
            true => store.problems(),
            false => &[],
        };
        let unnoticed = self.watch_problem.is_some()
            || self.snippets_watch_problem.is_some()
            || (!problems.is_empty() && store.needs_reload());
        if self.toml_problem.is_none() && problems.is_empty() && !unnoticed {
            return None;
        }
        let error = self.toml_problem.as_deref().map(|why| {
            let says = workspace_reload::toml_problem_text(why);
            update_banner::label("workspace-banner-error", says, cx.theme().danger)
        });
        let watch = self.watch_problem.as_deref().map(|why| {
            let says = workspace_reload::watch_problem_text(why);
            update_banner::label("workspace-banner-watch", says, cx.theme().foreground)
        });
        let snippets = workspace_reload::snippet_problem_text(problems).map(|says| {
            update_banner::label("workspace-banner-snippets", says, cx.theme().foreground)
        });
        let show_all = (problems.len() > 1).then(|| {
            ui::secondary(Button::new("workspace-banner-snippets-all"))
                .small()
                .label("Show all")
                .on_click(cx.listener(|this, _, w, cx| this.show_snippet_problems(w, cx)))
        });
        let dismiss = (!problems.is_empty()).then(|| {
            ui::secondary(Button::new("workspace-banner-snippets-dismiss"))
                .small()
                .label("Dismiss")
                .on_click(cx.listener(|this, _, _, cx| {
                    this.snippet_store.update(cx, |store, _| store.dismiss());
                    cx.notify();
                }))
        });
        // A failed watch of the whole workspace already covers `snippets/`.
        let snippets_only = self.snippets_watch_problem.as_deref();
        let snippets_only = snippets_only.filter(|_| self.watch_problem.is_none());
        let snippets_watch = snippets_only.map(|why| {
            let says = workspace_reload::snippet_watch_text(why);
            update_banner::label(
                "workspace-banner-snippets-watch",
                says,
                cx.theme().foreground,
            )
        });
        let reload = unnoticed.then(|| {
            ui::secondary(Button::new("workspace-banner-reload"))
                .small()
                .label("Reload")
                .on_click(cx.listener(|this, _, w, cx| this.reload_workspace(w, cx)))
        });
        let row = update_banner::banner_row("workspace-banner", cx)
            .role(Role::Status)
            .test_support()
            .children(error)
            .children(snippets)
            .children(show_all)
            .children(dismiss)
            .children(watch)
            .children(snippets_watch)
            .children(reload);
        Some(row.into_any_element())
    }

    // Lists every snippet file problem, with a blank line between, since long ones wrap.
    fn show_snippet_problems(&self, window: &mut Window, cx: &mut Context<Self>) {
        let problems = self.snippet_store.read(cx).problems();
        let lines: Vec<String> = problems.iter().map(ToString::to_string).collect();
        show_error(
            "Snippet files with problems",
            lines.join("\n\n"),
            window,
            cx,
        );
    }

    // The status bar over the open tab's connection and model, when there is a tab.
    fn foot(&self, window: &Window, cx: &mut Context<Self>) -> impl IntoElement {
        // A file session never has a team, so its badge takes the team chip's place.
        let team = match self.team() {
            Some(t) => Some(team_view::chip(&cx.entity(), t, cx)),
            None => self.file_badge(cx),
        };
        let tab = self.tab().map(|t| t.read(cx));
        // Without a tab the bar names the explorer's selected connection and its link.
        let idle = match (&tab, self.sidebar.as_ref().map(|s| s.read(cx))) {
            (None, Some(sidebar)) => self.selected_connection(cx).map(|name| {
                let link = sidebar.link(&name);
                (name, link)
            }),
            _ => None,
        };
        let idle = idle.as_ref().map(|(n, l)| (n.as_str(), l));
        status_bar(
            tab.map(|t| (t, t.model().read(cx))),
            idle,
            self.closing,
            team,
            content_size(window).width,
            cx,
        )
    }

    // A file session's mode for the status bar, with Unlock beside it while read-only and
    // Add to workspace always.
    fn file_badge(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let writable = self.file.as_ref()?.writable;
        let text = if writable { "Writable" } else { "Read-only" };
        let unlock = (!writable).then(|| {
            ui::accessibility_id(Button::new("unlock-file"), "unlock-file")
                .ghost()
                .xsmall()
                .label("Unlock")
                .on_click(cx.listener(|s, _, w, cx| s.unlock_file(w, cx)))
        });
        let add = ui::accessibility_id(Button::new("add-to-workspace"), "add-to-workspace")
            .ghost()
            .xsmall()
            .label("Add to workspace")
            .on_click(cx.listener(|s, _, w, cx| s.add_to_workspace(w, cx)));
        let badge = div()
            .flex()
            .items_center()
            .gap_1p5()
            .child(ui::chip("file-mode", text, cx))
            .children(unlock)
            .child(add);
        Some(badge.into_any_element())
    }

    // The no-tab column: four start actions, each calling the same method as its key binding.
    // New tab keeps Ctrl T's meaning, so with no tab and no selection it asks for a connection.
    fn start_card(&self, cx: &mut Context<Self>) -> impl IntoElement {
        type Action = fn(&mut Shell, &mut Window, &mut Context<Shell>);
        let actions: [(&str, IconName, Option<SharedString>, Action); 4] = [
            ("New tab", Icons::Plus, keys_for(&NewTab, cx), |s, w, cx| {
                s.new_tab(w, cx)
            }),
            (
                "Open query",
                Icons::FileCode,
                keys_for(&OpenQuery, cx),
                |s, w, cx| s.open_query(w, cx),
            ),
            (
                "New connection",
                Icons::Database,
                keys_for(&NewConnection, cx),
                |s, w, cx| s.new_connection(w, cx),
            ),
            (
                "History",
                Icons::Clock,
                keys_for(&ToggleHistory, cx),
                |s, _, cx| s.toggle_history(cx),
            ),
        ];
        let theme = cx.theme();
        let (muted, hover, radius) = (theme.muted_foreground, theme.list_hover, theme.radius);
        // Until collapsed, each row's content keeps its natural width so the widest one can be
        // measured against the column; collapsed, it drops the chip and truncates its label.
        let collapsed = self.start_level > 0;
        let widest = Rc::new(Cell::new(px(0.)));
        let rows = actions
            .into_iter()
            .enumerate()
            .map(|(ix, (label, glyph, keys, act))| {
                let widest = Rc::clone(&widest);
                let name = div().id(("start-label", ix)).test_support().child(label);
                let content = div()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .h_full()
                    .px(px(8.))
                    .child(ui::icon(glyph, px(14.), muted))
                    .map(|d| {
                        if collapsed {
                            d.flex_1()
                                .min_w_0()
                                .child(name.flex_1().min_w_0().truncate())
                        } else {
                            d.flex_grow(1.)
                                .flex_shrink_0()
                                .child(name.flex_grow(1.))
                                .children(keys.map(|k| {
                                    ui::key_chip(chip_keys(&k), cx)
                                        .id(("start-keys", ix))
                                        .test_support()
                                }))
                        }
                    })
                    .on_prepaint(move |b, _, _| widest.set(widest.get().max(b.size.width)));
                div()
                    .id(("start-action", ix))
                    .role(Role::Button)
                    .accessibility_id(format!("start-action-{ix}"))
                    .aria_label(label)
                    .test_support()
                    .flex()
                    .w_full()
                    .h(px(32.))
                    .overflow_hidden()
                    .rounded(radius)
                    .cursor_pointer()
                    .hover(move |s| s.bg(hover))
                    .child(content)
                    .on_click(cx.listener(move |this, _, window, cx| act(this, window, cx)))
            });
        let (level, shell) = (self.start_level, cx.entity().downgrade());
        column("No tab open", "start-title", cx)
            .id("start-card")
            .test_support()
            .child(ui::section_label("Start", cx).mt(px(4.)))
            .children(rows)
            // The rows prepaint first, so the widest is known when the column's width is.
            .on_prepaint(move |bounds, _, cx| {
                let _ = shell.update(cx, |s, cx| {
                    let next =
                        toolbar_level(level, &mut s.start_needed, widest.get(), bounds.size.width);
                    if next != s.start_level {
                        s.start_level = next;
                        notify_after_frame(cx.entity().downgrade(), cx);
                    }
                });
            })
    }

    // The welcome view's recent database files: a click opens one, a missing one stays
    // listed and marked, and its remove button forgets it without opening it.
    fn recent_files_section(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        if self.recent_files.is_empty() {
            return None;
        }
        let theme = cx.theme();
        let (muted, fg, hover, radius) = (
            theme.muted_foreground,
            theme.foreground,
            theme.list_hover,
            theme.radius,
        );
        let rows = self
            .recent_files
            .iter()
            .enumerate()
            .map(|(ix, (file, missing))| {
                let label = SharedString::from(file.path.display().to_string());
                let (open, gone) = (file.path.clone(), file.path.clone());
                let mark = missing.then(|| {
                    div()
                        .id(("recent-file-missing", ix))
                        .test_support()
                        .flex_none()
                        .pl(px(8.))
                        .text_xs()
                        .child("not found")
                });
                let remove = Button::new(("recent-file-remove", ix))
                    .accessibility_label("Remove from recent files")
                    .ghost()
                    .xsmall()
                    .icon(Icons::X)
                    .tooltip("Remove from recent files")
                    .on_click(cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        this.remove_recent_file(gone.clone(), cx);
                    }));
                div()
                    .id(("recent-file", ix))
                    .aria_label(label.clone())
                    .test_support()
                    .flex()
                    .items_center()
                    .w_full()
                    .h(px(28.))
                    .px(px(8.))
                    .rounded(radius)
                    .text_sm()
                    .text_color(muted)
                    .cursor_pointer()
                    .hover(move |s| s.bg(hover).text_color(fg))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis_start()
                            .child(label),
                    )
                    .children(mark)
                    .child(remove)
                    .when(*missing, |row| row.opacity(0.6))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.open_file(open.clone(), window, cx)
                    }))
            });
        Some(
            div()
                .flex()
                .flex_col()
                .w_full()
                .mt(px(4.))
                .child(ui::section_label("Recent files", cx).mb(px(4.)))
                .children(rows),
        )
    }

    // The welcome column: the open button, the recent workspaces and an error slot.
    fn welcome(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let (muted, danger, fg, hover, radius) = (
            theme.muted_foreground,
            theme.danger,
            theme.foreground,
            theme.list_hover,
            theme.radius,
        );
        let recent = self.recent.iter().enumerate().map(|(ix, (dir, missing))| {
            let label = SharedString::from(dir.display().to_string());
            let dir = dir.clone();
            // A missing folder stays listed, dimmed and marked; a click retries it.
            let mark = missing.then(|| {
                div()
                    .id(("recent-missing", ix))
                    .test_support()
                    .flex_none()
                    .pl(px(8.))
                    .text_xs()
                    .child("not found")
            });
            div()
                .id(("recent-workspace", ix))
                .aria_label(label.clone())
                .test_support()
                .flex()
                .items_center()
                .w_full()
                .h(px(28.))
                .px(px(8.))
                .rounded(radius)
                .text_sm()
                .text_color(muted)
                .cursor_pointer()
                .hover(move |s| s.bg(hover).text_color(fg))
                // A long path drops its head, so the folder name at its end stays readable.
                .child(
                    div()
                        .min_w_0()
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_ellipsis_start()
                        .child(label),
                )
                .children(mark)
                .when(*missing, |row| row.opacity(0.6))
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.switch_workspace(dir.clone(), window, cx)
                }))
        });
        let recents = (!self.recent.is_empty()).then(|| {
            div()
                .flex()
                .flex_col()
                .w_full()
                .mt(px(4.))
                .child(ui::section_label("Recent", cx).mb(px(4.)))
                .children(recent)
        });
        let body = column("Open a workspace", "welcome-title", cx)
            .id("welcome-card")
            .test_support()
            .child(
                div()
                    .text_sm()
                    .text_color(theme::dim(cx))
                    .child("Open a workspace folder that holds a dbento.toml."),
            )
            .child(
                Button::new("welcome-open")
                    .primary()
                    .w_full()
                    .label("Open workspace")
                    .on_click(cx.listener(|this, _, window, cx| this.prompt_open(window, cx))),
            )
            .child(
                Button::new("welcome-open-file")
                    .w_full()
                    .label("Open file…")
                    .on_click(cx.listener(|this, _, window, cx| this.prompt_open_file(window, cx))),
            )
            .children(recents)
            .children(self.recent_files_section(cx));
        // The error slot sits below the column and keeps its height when empty, so the column
        // stays tight and does not jump when an error appears.
        let slot = div()
            .w(px(360.))
            .min_h(px(48.))
            .pt(px(8.))
            .children(self.error.clone().map(|error| {
                div()
                    .id("welcome-error")
                    .aria_label(error.clone())
                    .test_support()
                    .text_color(danger)
                    .child(error)
            }));
        div()
            .id("welcome")
            .test_support()
            .size_full()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .px_4()
            .child(body)
            .child(slot)
    }
}

/// The label each tab shows, from `(title, connection)` in strip order: a title carried by
/// tabs on two or more connections gets " · connection" on every tab carrying it.
pub fn tab_labels(tabs: &[(&str, &str)]) -> Vec<String> {
    tabs.iter()
        .map(|&(title, conn)| {
            let clash = tabs.iter().any(|&(t, c)| t == title && c != conn);
            if clash {
                format!("{title} \u{B7} {conn}")
            } else {
                title.to_owned()
            }
        })
        .collect()
}

/// A tab's tooltip: its full title, the saved query's path when it has one, and its connection.
pub fn tab_tooltip(title: &str, file: Option<&std::path::Path>, conn: &str) -> String {
    let mut tip = title.to_owned();
    if let Some(file) = file {
        tip.push('\n');
        tip.push_str(&file.display().to_string());
    }
    tip.push_str("\nConnection: ");
    tip.push_str(conn);
    tip
}

/// How strongly a tagged tab draws its top line: full when active or production, else half.
pub fn tab_line_strength(active: bool, production: bool) -> f32 {
    if active || production { 1. } else { 0.5 }
}

// The column shared by the start and welcome views, 360 px or its pane's width if narrower:
// no box, so the tab area's fill shows through, led by its SemiBold heading. Callers add the body.
fn column(title: &'static str, title_id: &'static str, cx: &App) -> Div {
    div()
        .flex()
        .flex_col()
        .flex_none()
        .gap(px(8.))
        .w_full()
        .max_w(px(360.))
        .min_w_0()
        .text_color(cx.theme().foreground)
        .child(
            div()
                .id(title_id)
                .aria_label(title)
                .test_support()
                .font_weight(FontWeight::SEMIBOLD)
                .child(title),
        )
}

/// The connection a new tab opens on: the explorer's selection when it `moved` since the last
/// tab activation, else the active `tab`'s, else the selection.
pub fn new_tab_connection<T>(tab: Option<T>, selected: Option<T>, moved: bool) -> Option<T> {
    match selected {
        Some(s) if moved => Some(s),
        _ => tab.or(selected),
    }
}

/// The part of a `viewport` that layout can use: with client `decorations`, the kit pads each
/// untiled side with an `inset` of shadow that nothing can draw into.
pub fn usable_size(
    viewport: Size<Pixels>,
    decorations: Decorations,
    inset: Option<Pixels>,
) -> Size<Pixels> {
    let (Decorations::Client { tiling }, Some(inset)) = (decorations, inset) else {
        return viewport;
    };
    let shadowed = |a: bool, b: bool| inset * [a, b].iter().filter(|t| !**t).count() as f32;
    Size {
        width: viewport.width - shadowed(tiling.left, tiling.right),
        height: viewport.height - shadowed(tiling.top, tiling.bottom),
    }
}

// The Settings view's own footer height, under the fixed-height body.
const SETTINGS_FOOTER_H: Pixels = px(48.);

// The Settings modal's width, body height and top margin for a window of `size`: wide on a
// big window, never wider than the window, and short enough that its footer stays on screen.
fn settings_geometry(size: Size<Pixels>) -> (Pixels, Pixels, Pixels) {
    let (w, h) = (f32::from(size.width), f32::from(size.height));
    let width = (w - 48.).clamp(560., 880.).min(w - 16.);
    let body = (h - 140.).clamp(120., 640.);
    // The title row, the footer and the borders around the body.
    let dialog = body + 86.;
    let top = (h / 10.).max(64.).min(((h - dialog) / 2.).max(16.));
    (px(width), px(body), px(top))
}

/// The window's content size: its viewport less the client-decoration shadow.
pub(crate) fn content_size(window: &Window) -> Size<Pixels> {
    usable_size(
        window.viewport_size(),
        window.window_decorations(),
        window.client_inset(),
    )
}

impl Render for Shell {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // The side panels share what the tab area leaves at its minimum, so a narrow window
        // squeezes them instead of pushing the dock out of sight.
        // The expanded record takes the inspector's place; the dock stays open underneath.
        let expanded = self
            .tab()
            .is_some_and(|t| t.read(cx).results_pane().read(cx).view() == ResultView::Record);
        let docked: Option<AnyView> = match self.dock {
            Dock::Closed => None,
            Dock::History => self.history_panel.clone().map(Into::into),
            Dock::Inspector => (!expanded).then(|| self.inspector.clone().into()),
            Dock::Approvals => Some(self.approvals_panel.clone().into()),
            Dock::Definition => Some(self.definition_panel.clone().into()),
            Dock::Value => Some(self.value_panel.clone().into()),
        };
        let sides = if docked.is_some() { 2. } else { 1. };
        let split_width = content_size(window).width - RAIL_WIDTH - GUTTER;
        let side_max = ((split_width - MIN_TAB_AREA) / sides).max(PANEL_MIN);
        // The gutters are padding inside the resizable panels, every gap on the tab area's
        // side, so the sidebar box is its panel's saved width and each resize handle stays on
        // a box edge, reaching into the gap beside it.
        let dock_width = match self.dock {
            Dock::Definition | Dock::Value => DEFINITION_DOCK_WIDTH,
            Dock::Closed | Dock::History | Dock::Inspector | Dock::Approvals => DOCK_WIDTH,
        };
        let shown = docked.as_ref().map(|_| dock_width);
        if let (Some(was), Some(now)) = (self.dock_width, shown)
            && was != now
        {
            self.split.update(cx, |split, cx| {
                if split.sizes().len() > 2 {
                    split.remove_panel(2, cx);
                }
            });
        }
        self.dock_width = shown;
        let dock = docked.map(|panel| {
            // The value panel is cached so a grid scroll, which re-renders the shell, reuses
            // its last frame. A reused frame drops accessibility nodes, so not while a11y is on.
            let panel = if matches!(self.dock, Dock::Value) && !window.is_a11y_active() {
                panel
                    .cached(StyleRefinement::default().size_full())
                    .into_any_element()
            } else {
                panel.into_any_element()
            };
            resizable_panel()
                .size(dock_width + GUTTER)
                .size_range(PANEL_MIN..side_max)
                .flex_shrink_0()
                .fixed()
                .child(gutter(px(0.), GUTTER).child(panel))
        });
        let content = match &self.sidebar {
            // The side panels are fixed, so a panel added or removed, or the window resized,
            // resizes only the tab area; a drag still moves them, since it sets their size.
            Some(sidebar) => h_resizable("shell-split")
                .with_handle_appearance(gap_handle())
                .with_state(&self.split)
                .child(
                    resizable_panel()
                        .size(px(self.sidebar_width.unwrap_or(260.)))
                        .size_range(PANEL_MIN..side_max)
                        .flex_shrink_0()
                        .fixed()
                        .child(
                            gutter(px(0.), px(0.)).child(
                                panel_box(cx)
                                    .id("sidebar")
                                    .test_support()
                                    .child(sidebar.clone()),
                            ),
                        ),
                )
                .child(resizable_panel().child(gutter(GUTTER, GUTTER).child(self.tab_area(cx))))
                // The group's `children` replaces the panels, so the dock is added with `child`.
                .when_some(dock, |group, panel| group.child(panel))
                .into_any_element(),
            None => self.welcome(cx).into_any_element(),
        };
        // Only a workspace has panels to switch, so the welcome view has no rail.
        let rail = self.sidebar.as_ref().map(|_| self.rail(cx));
        let rail_shown = rail.is_some();
        div()
            .id("shell")
            .test_support()
            .track_focus(&self.focus)
            .on_action(cx.listener(|this, _: &CycleAppearance, _, cx| this.cycle_appearance(cx)))
            .on_action(
                cx.listener(|this, _: &OpenSettings, window, cx| this.open_settings(window, cx)),
            )
            .on_action(cx.listener(|this, _: &OpenResultsSettings, window, cx| {
                this.open_settings_on(SettingsPage::Results, window, cx)
            }))
            .on_action(cx.listener(|_, _: &CheckForUpdates, _, cx| updates::check_now(cx)))
            .on_action(cx.listener(|this, _: &NewTab, window, cx| this.new_tab(window, cx)))
            .on_action(
                cx.listener(|this, _: &NewConnection, window, cx| this.new_connection(window, cx)),
            )
            .on_action(cx.listener(|this, _: &ToggleHistory, _, cx| this.toggle_history(cx)))
            .on_action(cx.listener(|this, _: &ToggleRowInspector, _, cx| this.toggle_inspector(cx)))
            .on_action(cx.listener(|this, _: &ToggleValuePanel, _, cx| this.toggle_value_panel(cx)))
            .on_action(cx.listener(|this, _: &NavBack, window, cx| {
                this.nav_back(window, cx);
            }))
            .on_action(cx.listener(|this, _: &NavForward, window, cx| {
                this.nav_forward(window, cx);
            }))
            .on_action(
                cx.listener(|this, _: &OpenWorkspace, window, cx| this.prompt_open(window, cx)),
            )
            .on_action(
                cx.listener(|this, _: &CloseWorkspace, window, cx| {
                    this.close_workspace(window, cx)
                }),
            )
            .on_action(cx.listener(|this, _: &ReloadWorkspace, window, cx| {
                this.reload_workspace(window, cx)
            }))
            .on_action(cx.listener(|this, _: &SaveQuery, window, cx| this.save_active(window, cx)))
            .on_action(cx.listener(|this, _: &OpenQuery, window, cx| this.open_query(window, cx)))
            .on_action(cx.listener(|this, _: &OpenPalette, window, cx| {
                this.open_palette(Mode::All, window, cx)
            }))
            .on_action(cx.listener(|this, _: &OpenCommands, window, cx| {
                this.open_palette(Mode::Commands, window, cx)
            }))
            .on_action(cx.listener(|this, _: &CloseTab, window, cx| {
                if let Some(ix) = this.active {
                    this.close_tab_at(ix, window, cx);
                }
            }))
            .on_action(
                cx.listener(|this, _: &RecentTabBack, window, cx| {
                    this.walk_recent(true, window, cx)
                }),
            )
            .on_action(cx.listener(|this, _: &RecentTabForward, window, cx| {
                this.walk_recent(false, window, cx)
            }))
            .on_modifiers_changed(cx.listener(|this, e: &ModifiersChangedEvent, _, _| {
                if !e.modifiers.control {
                    this.tab_recency.commit();
                }
            }))
            .on_action(cx.listener(|this, _: &GoToTab1, w, cx| this.go_to_tab(Some(0), w, cx)))
            .on_action(cx.listener(|this, _: &GoToTab2, w, cx| this.go_to_tab(Some(1), w, cx)))
            .on_action(cx.listener(|this, _: &GoToTab3, w, cx| this.go_to_tab(Some(2), w, cx)))
            .on_action(cx.listener(|this, _: &GoToTab4, w, cx| this.go_to_tab(Some(3), w, cx)))
            .on_action(cx.listener(|this, _: &GoToTab5, w, cx| this.go_to_tab(Some(4), w, cx)))
            .on_action(cx.listener(|this, _: &GoToTab6, w, cx| this.go_to_tab(Some(5), w, cx)))
            .on_action(cx.listener(|this, _: &GoToTab7, w, cx| this.go_to_tab(Some(6), w, cx)))
            .on_action(cx.listener(|this, _: &GoToTab8, w, cx| this.go_to_tab(Some(7), w, cx)))
            .on_action(cx.listener(|this, _: &GoToLastTab, w, cx| this.go_to_tab(None, w, cx)))
            .on_action(cx.listener(|this, _: &MoveTabLeft, _, cx| this.move_active(false, cx)))
            .on_action(cx.listener(|this, _: &MoveTabRight, _, cx| this.move_active(true, cx)))
            .size_full()
            .flex()
            .flex_col()
            .bg(cx.theme().background)
            .text_color(cx.theme().foreground)
            .child(self.title_bar(window, cx))
            .children(self.workspace_banner(cx))
            .children(self.team().and_then(|t| team_view::refusal_panel(t, cx)))
            .children(self.team().and_then(|t| team_view::failure_banner(t, cx)))
            .children(self.team().and_then(|t| team_view::sign_out_banner(t, cx)))
            .children(self.team().and_then(|t| team_view::deletes_banner(t, cx)))
            .children(
                self.team()
                    .and_then(|t| team_view::conflict_banners(&cx.entity(), t, cx)),
            )
            .children(update_banner::banner(&cx.entity(), window, cx))
            .child(
                div().flex_1().min_h_0().flex().children(rail).child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .h_full()
                        .when(rail_shown, |d| d.pl(GUTTER))
                        .child(content),
                ),
            )
            .children(downloads_strip(&self.downloads, cx))
            .child(self.foot(window, cx))
    }
}

impl Shell {
    // The 40 px bar on the frame: the app icon at left and, with a workspace open, the
    // Open-query pill centred on the window rather than on the space the controls leave.
    fn title_bar(&self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        // Linux draws its own close button, which otherwise removes the window directly. The
        // named copy drawn over it, and above an open dialog, closes the same way.
        let this = cx.weak_entity();
        let close: crate::window_controls::CloseAction = Rc::new(move |window, cx| {
            let _ = this.update(cx, |shell, cx| shell.title_close(window, cx));
        });
        let kit_close = Rc::clone(&close);
        let bar = TitleBar::new()
            .h(TITLE_BAR)
            .border_b_0()
            .on_close_window(move |_, window, cx| kit_close(window, cx));
        // The workspace pill follows the icon and stops short of the centred search pill; the
        // bar spreads its children, so the two share one.
        let room = ((content_size(window).width - SEARCH_PILL_WIDTH) / 2.)
            .max(TITLE_BAR_HEIGHT * 3.)
            - px(56.);
        let bar = bar.child(
            div()
                .flex()
                .items_center()
                .gap_2()
                .child(img(ui::APP_ICON).size(px(16.)).flex_none())
                .children(self.workspace_pill(room, cx)),
        );
        let pill = self.sidebar.as_ref().map(|_| self.title_pill(cx));
        let controls = crate::window_controls::Controls::drawn(window);
        div()
            .relative()
            .flex_none()
            .child(bar)
            .children(pill.map(|pill| {
                div()
                    .absolute()
                    .top_0()
                    .left_0()
                    .size_full()
                    // Equal insets keep the pill centred and off the minimise, maximise and
                    // close buttons; in a narrow window the pill shrinks instead.
                    .px(TITLE_BAR_HEIGHT * 3.)
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(pill)
            }))
            .children(crate::window_controls::over_kit(
                controls,
                Rc::clone(&close),
                window,
                cx,
            ))
            .children(crate::window_controls::over_dialogs(
                controls, close, window, cx,
            ))
    }

    // The open workspace's folder name beside the search pill; its menu offers the other
    // recent workspaces, a folder picker and a way back to the welcome view.
    fn workspace_pill(
        &self,
        room: Pixels,
        cx: &mut Context<Self>,
    ) -> Option<impl IntoElement + use<>> {
        let ws = self.workspace.as_ref()?;
        // In file mode the session dir is a hash, so the file names the session instead.
        let shown = self.file.as_ref().map_or(ws.dir(), |f| f.path.as_path());
        let name = shown.file_name().map_or_else(
            || shown.display().to_string(),
            |n| n.to_string_lossy().into_owned(),
        );
        let others: Vec<(PathBuf, bool)> = (self.recent.iter())
            .filter(|(dir, _)| dir != ws.dir())
            .cloned()
            .collect();
        let shell = cx.weak_entity();
        let (open_keys, close_keys) = (keys_for(&OpenWorkspace, cx), keys_for(&CloseWorkspace, cx));
        let button = Button::new("title-workspace")
            .ghost()
            .small()
            .label(name)
            .dropdown_caret(true);
        let button = ui::MenuButton::new(button).dropdown_menu(move |menu, _, cx| {
            workspace_menu(
                menu,
                &shell,
                &others,
                [open_keys.clone(), close_keys.clone()],
                cx,
            )
        });
        // The title bar starts a window move on a press, which a click here must not do.
        Some(
            div()
                .flex_none()
                .max_w(room.min(px(240.)))
                .overflow_hidden()
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .child(button),
        )
    }

    fn title_pill(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let (dim, fill) = (theme::dim(cx), theme::editor_fill(cx));
        let theme = cx.theme();
        div()
            .id("title-search")
            .role(Role::Button)
            .accessibility_id("title-search")
            .aria_label(PALETTE_LABEL)
            .test_support()
            .flex()
            .items_center()
            .gap_2()
            .w(SEARCH_PILL_WIDTH)
            .max_w_full()
            .h(px(28.))
            .pl_2()
            .pr_1()
            .rounded(theme.radius)
            .border_1()
            .border_color(theme.border)
            .bg(fill)
            .text_sm()
            .text_color(dim)
            .cursor_pointer()
            .hover(|s| s.border_color(theme.input))
            .child(ui::icon(Icons::Search, px(14.), theme.muted_foreground))
            .child(div().flex_1().min_w_0().truncate().child(PALETTE_LABEL))
            .children(keys_for(&OpenPalette, cx).map(|k| {
                let keys = chip_keys(&k);
                ui::key_chip(keys.clone(), cx)
                    .id("title-search-keys")
                    .aria_label(keys)
                    .test_support()
            }))
            // The title bar starts a window move on a press, which a click here must not do.
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(cx.listener(|this, _, window, cx| this.open_palette(Mode::All, window, cx)))
    }

    // The activity rail: one button per panel or picker, each calling what its key calls,
    // with Appearance pinned to the bottom group (where room is left for more).
    fn rail(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let appearance = format!("Appearance: {}", self.appearance.label());
        div()
            .flex_none()
            .w(RAIL_WIDTH)
            .h_full()
            .flex()
            .flex_col()
            .items_center()
            .py(GUTTER)
            .gap_1()
            .child(
                rail_button("rail-explorer", Icons::Database, "Explorer", None, true, cx)
                    .on_click(cx.listener(|this, _, window, cx| this.focus_filter(window, cx))),
            )
            .child(
                rail_button(
                    "rail-queries",
                    Icons::FileCode,
                    "Saved queries",
                    keys_for(&OpenQuery, cx),
                    false,
                    cx,
                )
                .on_click(cx.listener(|this, _, window, cx| this.open_query(window, cx))),
            )
            .child(
                rail_button(
                    "history-toggle",
                    Icons::Clock,
                    "History",
                    keys_for(&ToggleHistory, cx),
                    self.dock == Dock::History,
                    cx,
                )
                .on_click(cx.listener(|this, _, _, cx| this.toggle_history(cx))),
            )
            .child(self.approvals_button(cx))
            .child(div().flex_1())
            .child(
                rail_button(
                    "rail-settings",
                    Icons::Settings,
                    "Settings",
                    keys_for(&OpenSettings, cx),
                    false,
                    cx,
                )
                .on_click(cx.listener(|this, _, window, cx| this.open_settings(window, cx))),
            )
            .child(
                rail_button(
                    "rail-appearance",
                    theme::appearance_icon(self.appearance),
                    appearance,
                    keys_for(&theme::CycleAppearance, cx),
                    false,
                    cx,
                )
                .on_click(cx.listener(|this, _, _, cx| this.cycle_appearance(cx))),
            )
    }

    // The MCP approvals button, toggling its panel, with an accent badge counting the pending
    // requests at its top right while there are any: round for one digit, a pill past that.
    fn approvals_button(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let theme = cx.theme();
        let badge = (!self.approvals_waiting.is_empty()).then(|| {
            let count = SharedString::from(badge_count(self.approvals_waiting.len()));
            div()
                .id("rail-approvals-badge")
                .aria_label(count.clone())
                .test_support()
                .absolute()
                .top(px(-2.))
                .right(px(-2.))
                .h(px(14.))
                .min_w(px(14.))
                .px(px(3.))
                .rounded_full()
                .flex()
                .items_center()
                .justify_center()
                .bg(theme.primary)
                .text_color(theme.primary_foreground)
                .text_size(px(10.))
                .line_height(px(14.))
                .child(count)
        });
        rail_button(
            "rail-approvals",
            Icons::Bot,
            "MCP approvals",
            None,
            self.dock == Dock::Approvals,
            cx,
        )
        .children(badge)
        .on_click(cx.listener(|this, _, _, cx| this.toggle_approvals(cx)))
    }

    /// MCP requests waiting for an answer, as the approvals poll last counted them.
    pub fn approvals_pending(&self) -> usize {
        self.approvals_waiting.len()
    }

    // This session's approvals whose grant may still change, with their index: those still
    // waiting, those started with no outcome yet, and those held back after a first Expired.
    fn grants_to_recheck(&self) -> Vec<(usize, String)> {
        self.approvals_decided
            .iter()
            .enumerate()
            .filter(|(_, d)| {
                d.tentative
                    || matches!(
                        d.decided.outcome,
                        Outcome::Granted(GrantState::Waiting | GrantState::Started)
                    )
            })
            .map(|(ix, d)| (ix, d.decided.request.id().to_owned()))
            .collect()
    }

    // Takes one poll's readings. A first Expired keeps the previous word for a tick, since
    // `claim` takes the grant before it writes the marker; a second one stands. Expired after
    // Started only means the marker aged out, so the row stays Started.
    fn approvals_read(
        &mut self,
        pending: Vec<ApprovalRequest>,
        deadlines: HashMap<(String, SystemTime), SystemTime>,
        states: Vec<(usize, GrantState)>,
        cx: &mut Context<Self>,
    ) {
        if pending.len() != self.approvals_waiting.len() {
            cx.notify();
        }
        self.approvals_waiting = pending;
        self.approvals_deadlines = deadlines;
        for (ix, state) in states {
            let Some(d) = self.approvals_decided.get_mut(ix) else {
                continue;
            };
            let was_started = d.decided.outcome == Outcome::Granted(GrantState::Started);
            match state {
                GrantState::Expired if was_started => {}
                GrantState::Expired if !d.tentative => d.tentative = true,
                state @ (GrantState::Waiting | GrantState::Ran | GrantState::Expired | _) => {
                    d.decided.outcome = Outcome::Granted(state);
                    d.tentative = false;
                }
            }
        }
        self.show_approvals(cx);
    }

    // Records an answer the store accepted, newest first; an Approve starts out waiting.
    fn approvals_decided(
        &mut self,
        request: ApprovalRequest,
        decision: Decision,
        cx: &mut Context<Self>,
    ) {
        let Some(outcome) = Outcome::of(decision) else {
            return;
        };
        // The answered request leaves the list now rather than at the next poll.
        self.approvals_waiting.retain(|r| r.id() != request.id());
        let decided = SessionDecision {
            decided: Decided::new(request, outcome),
            tentative: false,
        };
        self.approvals_decided.insert(0, decided);
        self.show_approvals(cx);
        cx.notify();
    }

    // Records a request closed because the AI stopped waiting, newest first.
    fn approvals_no_response(&mut self, request: ApprovalRequest, cx: &mut Context<Self>) {
        // Only this filing leaves the list; a newer filing of the same call still waits.
        self.approvals_waiting
            .retain(|r| r.id() != request.id() || r.time() != request.time());
        let decided = SessionDecision {
            decided: Decided::new(request, Outcome::NoResponse),
            tentative: false,
        };
        self.approvals_decided.insert(0, decided);
        self.show_approvals(cx);
        cx.notify();
    }

    // Hands the panel the current lists and the workspace its connect command names.
    fn show_approvals(&self, cx: &mut Context<Self>) {
        let pending = self.approvals_waiting.clone();
        let decided = self
            .approvals_decided
            .iter()
            .map(|d| d.decided.clone())
            .collect();
        let dir = self.workspace.as_ref().map(|ws| ws.dir().to_path_buf());
        let deadlines = self.approvals_deadlines.clone();
        self.approvals_panel.update(cx, |p, cx| {
            p.set(pending, decided, dir, cx);
            p.set_deadlines(deadlines, cx);
        });
    }

    // The Explorer button's action: the sidebar always shows, so it moves focus to the filter.
    fn focus_filter(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(sidebar) = &self.sidebar {
            let filter = sidebar.read(cx).filter_state().clone();
            filter.update(cx, |input, cx| input.focus(window, cx));
        }
    }
}

// The split's dividers in a gutter: nothing at rest, since the panel boxes draw their own
// edges, and the kit's pill once the pointer engages one.
fn gap_handle() -> ResizeHandleRenderer {
    let kit = resize_handle_appearance();
    Rc::new(move |handle, window, cx| match handle.state() {
        ResizeHandleState::Idle => Some(div().flex_none().w(px(1.)).h_full().into_any_element()),
        ResizeHandleState::Hovered | ResizeHandleState::Pressed | ResizeHandleState::Dragging => {
            kit(handle, window, cx)
        }
    })
}

// The workspace pill's menu: each other recent folder (a missing one marked, as on the
// welcome view, and still tried on a click), then Open workspace and Close workspace.
fn workspace_menu(
    menu: PopupMenu,
    shell: &WeakEntity<Shell>,
    recent: &[(PathBuf, bool)],
    [open_keys, close_keys]: [Option<SharedString>; 2],
    cx: &App,
) -> PopupMenu {
    let menu = recent
        .iter()
        .enumerate()
        .fold(menu, |menu, (ix, (dir, missing))| {
            let label = SharedString::from(dir.display().to_string());
            let (shell, dir, missing) = (shell.clone(), dir.clone(), *missing);
            let row = PopupMenuItem::element(move |_, _| {
                div()
                    .id(("title-workspace-recent", ix))
                    .aria_label(label.clone())
                    .test_support()
                    .flex()
                    .flex_1()
                    .min_w_0()
                    .items_center()
                    .when(missing, |row| row.opacity(0.6))
                    .child(div().min_w_0().truncate().child(label.clone()))
                    .children(missing.then(|| {
                        div()
                            .id(("title-workspace-missing", ix))
                            .test_support()
                            .flex_none()
                            .pl(px(8.))
                            .text_xs()
                            .child("not found")
                    }))
            })
            .on_click(move |_, window, cx| {
                let _ = shell.update(cx, |s, cx| s.switch_workspace(dir.clone(), window, cx));
            });
            menu.item(row)
        });
    let (open, close) = (shell.clone(), shell.clone());
    menu.when(!recent.is_empty(), |menu| menu.separator())
        .item(
            ui::text_menu_item(
                "title-workspace-open",
                "Open workspace\u{2026}",
                open_keys,
                cx,
            )
            .on_click(move |_, window, cx| {
                let _ = open.update(cx, |s, cx| s.prompt_open(window, cx));
            }),
        )
        .item(
            ui::text_menu_item("title-workspace-close", "Close workspace", close_keys, cx)
                .on_click(move |_, window, cx| {
                    let _ = close.update(cx, |s, cx| s.close_workspace(window, cx));
                }),
        )
}

/// The title pill's text and aria label: what the palette searches.
const PALETTE_LABEL: &str = "Search tables, queries and commands";
const SEARCH_PILL_WIDTH: Pixels = px(420.);
const GUTTER: Pixels = px(6.);
const TITLE_BAR: Pixels = px(40.);
const TAB_STRIP: Pixels = px(36.);
// Room for the kind icon, about nine characters of title and the close button.
const TAB_MIN_WIDTH: Pixels = px(136.);

// Whether `a` and `b` name one relation on `m`'s connection; SQLite names match without
// regard to case, as the database matches them.
fn same_relation(m: &TabModel, a: &RelationRef, b: &RelationRef) -> bool {
    let name = &m.spec().connection;
    let sqlite = m
        .spec()
        .workspace
        .connection(name)
        .is_some_and(|c| c.engine() == Engine::Sqlite);
    a == b
        || sqlite
            && a.schema().eq_ignore_ascii_case(b.schema())
            && a.name().eq_ignore_ascii_case(b.name())
}

// Names `tab` after `rel` and shows its select as saved text: what opening a relation and
// restoring a table tab share.
fn point_at(
    tab: &mut QueryTab,
    rel: &RelationRef,
    window: &mut Window,
    cx: &mut Context<QueryTab>,
) {
    let sql = select_text(tab.conn(), rel);
    tab.set_origin(rel.clone());
    tab.set_sql(&sql, window, cx);
    tab.mark_saved(cx);
}

// Gives a restored tab its table back, with its saved browse text (else the select) when
// `fresh` (no draft or file text). A tab that still browsed defers its target to the first
// run, so restoring runs nothing; a table gone by then runs the SQL as a plain query, or with
// a filter saved waits with the reason.
fn restore_table(
    tab: &mut QueryTab,
    table: &TableState,
    fresh: bool,
    window: &mut Window,
    cx: &mut Context<QueryTab>,
) {
    let rel = RelationRef::new(&table.schema, &table.name);
    let saved = table.browse.as_ref().and_then(|b| b.sql.as_deref());
    match saved.filter(|_| fresh) {
        // set_sql emits no Change, so the deferral set below survives it.
        Some(sql) => {
            tab.set_origin(rel.clone());
            tab.set_sql(sql, window, cx);
            tab.mark_saved(cx);
        }
        None if fresh => point_at(tab, &rel, window, cx),
        None => tab.set_origin(rel.clone()),
    }
    if let Some(b) = &table.browse {
        let sort = b.sort.as_ref().map(|s| Sort::new(&s.column, s.descending));
        let columns = b
            .columns
            .iter()
            .map(|c| ColumnFilter::new(&c.column, &c.text));
        let browse = Browse::new(b.filter.clone(), sort).with_columns(columns.collect());
        let sql = b.sql.clone();
        tab.model().clone().update(cx, |m, cx| {
            if let Some(sql) = sql {
                m.remember_sql(rel.clone(), browse.clone(), sql);
            }
            m.defer_target(rel, browse, cx);
        });
        tab.results_pane()
            .clone()
            .update(cx, |p, cx| p.reset_filter(window, cx));
    }
}

// What the session keeps of a tab opened on `rel`. One that browses gives its table, filters, sort
// and SQL in one answer, so none is saved with another's; the SQL is left out once the text in the
// editor was edited, which its draft keeps.
fn table_state(rel: &RelationRef, tab: &QueryTab, cx: &App) -> TableState {
    let heading = tab.model().read(cx).heads_for();
    let rel = heading.as_ref().map_or(rel, |h| h.relation);
    let column = |c: &ColumnFilter| ColumnFilterSaved {
        column: c.column().to_owned(),
        text: c.text().to_owned(),
    };
    let browse = heading.as_ref().map(|h| BrowseSaved {
        filter: h.browse.filter.clone(),
        sort: h.browse.sort.as_ref().map(|s| SortSaved {
            column: s.column.clone(),
            descending: s.descending,
        }),
        sql: h.sql.clone().filter(|_| !tab.edited(cx)),
        columns: h.browse.columns.iter().map(column).collect(),
    });
    TableState {
        schema: rel.schema().to_owned(),
        name: rel.name().to_owned(),
        browse,
    }
}

// A tab opened on a relation gives a fifth of the query split to the editor.
fn relation_editor_height(window: &Window) -> Pixels {
    (content_size(window).height - query_chrome()).max(px(0.)) * 0.2
}

// The window height outside a tab's query split: the title bar, the tab strip, the tab's
// toolbar, the status bar and the gutters between them.
fn query_chrome() -> Pixels {
    TITLE_BAR + GUTTER + TAB_STRIP + TOOLBAR_HEIGHT + GUTTER + STATUS_HEIGHT
}
const RAIL_WIDTH: Pixels = px(44.);

// A panel's slot inside its resizable panel: the gutter above and below, and `left` and
// `right` at the sides.
fn gutter(left: Pixels, right: Pixels) -> Div {
    div().size_full().py(GUTTER).pl(left).pr(right)
}

// A floating panel: the panel fill with a hairline edge and the shared radius.
pub(crate) fn panel_box(cx: &App) -> Div {
    let theme = cx.theme();
    div()
        .size_full()
        .overflow_hidden()
        .rounded(theme.radius)
        .border_1()
        .border_color(theme.border)
        .bg(theme.sidebar)
}

// The rail badge's text: the count, capped so it stays a small pill.
fn badge_count(n: usize) -> String {
    if n > 99 {
        "99+".to_owned()
    } else {
        n.to_string()
    }
}

// A 32 px rail button with an 18 px icon, labelled `label`; its tooltip boxes `keys` when
// the button has a shortcut. An active one wears the selection fill and a 2 px accent bar.
fn rail_button(
    id: &'static str,
    name: IconName,
    label: impl Into<SharedString>,
    keys: Option<SharedString>,
    active: bool,
    cx: &App,
) -> ObservedElement<Stateful<Div>> {
    let label: SharedString = label.into();
    let theme = cx.theme();
    let (fg, dim, hover) = (theme.foreground, theme::dim(cx), theme.list_hover);
    let bar = active.then(|| {
        div()
            .absolute()
            .left(px(-6.))
            .top_0()
            .w(px(2.))
            .h_full()
            .bg(theme.primary)
    });
    let tip = label.clone();
    div()
        .id(id)
        .role(Role::Button)
        .aria_label(label)
        .test_support()
        .relative()
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .size(px(32.))
        .rounded(theme.radius)
        .cursor_pointer()
        .when(active, |s| s.bg(theme.list_active))
        .when(!active, |s| s.hover(|s| s.bg(hover)))
        .children(bar)
        // The icon names itself, so a test can read which glyph the rail shows.
        .child(
            div()
                .id(SharedString::from(format!("{id}-icon")))
                .aria_label(format!("{name:?}"))
                .test_support()
                .child(ui::icon(name, px(18.), if active { fg } else { dim })),
        )
        .tooltip(move |window, cx| theme::tooltip_keys(tip.clone(), keys.clone(), window, cx))
}

// The tab strip's context menu for the right-clicked handle; each row finds its tab again by
// identity on click, since tabs may close while the menu is open.
fn tab_menu(menu: PopupMenu, weak: &WeakEntity<Shell>, cx: &mut App) -> PopupMenu {
    let Some(shell) = weak.upgrade() else {
        return menu;
    };
    let (id, file) = {
        let s = shell.read(cx);
        let Some(tab) = s.tab_menu_target.and_then(|ix| s.tabs.get(ix)) else {
            return menu;
        };
        (tab.entity_id(), binding_of(tab, cx).is_some())
    };
    let act = |f: fn(&mut Shell, usize, &mut Window, &mut Context<Shell>)| {
        let weak = weak.clone();
        move |_: &ClickEvent, window: &mut Window, cx: &mut App| {
            let _ = weak.update(cx, |s, cx| {
                if let Some(ix) = s.tabs.iter().position(|t| t.entity_id() == id) {
                    f(s, ix, window, cx);
                }
            });
        }
    };
    let row = |id, icon, text, keys| ui::menu_item(id, icon, text, keys, cx);
    menu.min_w(px(180.))
        .item(
            row(
                "tab-menu-close",
                Some(Icons::X),
                "Close",
                keys_for(&CloseTab, cx),
            )
            .on_click(act(Shell::close_tab_at)),
        )
        .item(
            row("tab-menu-close-others", None, "Close others", None)
                .on_click(act(|s, ix, w, cx| s.close_tabs_except(Some(ix), w, cx))),
        )
        .item(
            row(
                "tab-menu-close-other-results",
                None,
                "Close results in other tabs",
                None,
            )
            .on_click(act(|s, ix, w, cx| s.drop_other_results(Some(ix), w, cx))),
        )
        .item(
            row("tab-menu-close-all", None, "Close all", None)
                .on_click(act(|s, _, w, cx| s.close_tabs_except(None, w, cx))),
        )
        .separator()
        .item(
            ui::menu_item_if(
                "tab-menu-rename",
                Some(Icons::Pencil),
                "Rename",
                None,
                !file,
                cx,
            )
            .on_click(act(Shell::rename_tab)),
        )
        .item(
            row(
                "tab-menu-duplicate",
                Some(Icons::CopyPlus),
                "Duplicate",
                None,
            )
            .on_click(act(Shell::duplicate_tab)),
        )
        .item(
            row(
                "tab-menu-save",
                Some(Icons::Save),
                "Save as query",
                all_keys_for(&SaveQuery, cx).into_iter().next(),
            )
            .on_click(act(Shell::save_tab)),
        )
}

// The real path of `path` and what it holds, or why it cannot be opened.
fn resolve_file(path: &Path) -> Result<(PathBuf, FileKind), String> {
    let canonical = std::fs::canonicalize(path).map_err(|e| {
        let error = if e.kind() == std::io::ErrorKind::NotFound {
            FileOpenError::NotFound {
                path: path.to_owned(),
            }
        } else {
            FileOpenError::Io {
                path: path.to_owned(),
                message: e.to_string(),
            }
        };
        error.to_string()
    })?;
    let kind = sniff(&canonical).map_err(|e| e.to_string())?;
    Ok((canonical, kind))
}

// A file's name as notices show it.
fn display_name(path: &Path) -> String {
    path.file_name()
        .map_or_else(String::new, |n| n.to_string_lossy().into_owned())
}

// How many edits `tab` has staged, its apply prompt's held ones included.
fn staged_count(tab: &Entity<QueryTab>, cx: &App) -> usize {
    tab.read(cx).model().read(cx).edits().len()
}

// Each recent file with whether it is missing now, as when its drive is unmounted.
fn recent_file_status(files: &[RecentFile]) -> Vec<(RecentFile, bool)> {
    files
        .iter()
        .map(|f| (f.clone(), !f.path.is_file()))
        .collect()
}

// Whether `tab`'s session holds an open transaction, healthy or failed.
fn txn_open(tab: &Entity<QueryTab>, cx: &App) -> bool {
    tab.read(cx).model().read(cx).txn().open()
}

// What the transaction question waits on for one tab: its end, nothing when the end was
// refused, or an end already under way the other way than the user chose.
enum EndWait {
    On(async_channel::Receiver<TxnOutcome>),
    Refused,
    Crossed,
}

impl From<Option<async_channel::Receiver<TxnOutcome>>> for EndWait {
    fn from(end: Option<async_channel::Receiver<TxnOutcome>>) -> Self {
        end.map_or(EndWait::Refused, EndWait::On)
    }
}

// The tabs among `tabs` whose session holds an open transaction.
fn open_txns<'a>(
    tabs: impl Iterator<Item = &'a Entity<QueryTab>>,
    cx: &App,
) -> Vec<Entity<QueryTab>> {
    tabs.filter(|t| txn_open(t, cx)).cloned().collect()
}

/// Whether the transaction question's Commit is styled as production for `tabs`: any one
/// production tab makes it so. Each tab's flag follows a recolour; while its session differs
/// from the config, either one being red keeps it red.
pub fn txn_production(tabs: &[Entity<QueryTab>], cx: &App) -> bool {
    tabs.iter()
        .any(|t| t.read(cx).model().read(cx).is_production())
}

// The transaction question's title and detail for the tabs titled `titles`: both of two,
// else the first and a count of the rest.
fn txn_question(action: &str, titles: &[String]) -> (String, String) {
    let (title, names, its) = match titles {
        [] | [_] => (
            "Open transaction".to_owned(),
            titles.first().cloned().unwrap_or_default(),
            "its open transaction",
        ),
        [a, b] => (
            "2 open transactions".to_owned(),
            format!("{a} and {b}"),
            "their open transactions",
        ),
        [a, rest @ ..] => (
            format!("{} open transactions", titles.len()),
            format!("{a} and {} more tabs", rest.len()),
            "their open transactions",
        ),
    };
    let detail = format!("{action} ends the session of {names}. Commit or roll back {its} first?");
    (title, detail)
}

// The titles of the tabs whose statement would be cancelled: one executing (fetching past
// its cap included) or a write draining. A result parked on its rows has them on screen.
fn running_titles<'a>(tabs: impl Iterator<Item = &'a Entity<QueryTab>>, cx: &App) -> Vec<String> {
    tabs.filter(|t| {
        let m = t.read(cx).model().read(cx);
        m.running() || m.settling()
    })
    .map(|t| t.read(cx).title())
    .collect()
}

// The question's sentence naming the tabs whose statements `action` cancels: both of two,
// else the first and a count of the rest.
fn running_detail(action: &str, titles: &[String]) -> Option<String> {
    let names = match titles {
        [] => return None,
        [one] => return Some(format!("{action} cancels the statement running in {one}.")),
        [a, b] => format!("{a} and {b}"),
        [a, rest @ ..] => format!("{a} and {} more tabs", rest.len()),
    };
    Some(format!(
        "{action} cancels the statements running in {names}."
    ))
}

// Why Close results in other tabs keeps a tab's results, if it does: an open transaction first, then
// the model's own refusal, then an apply dialog or value panel drafts still on screen.
fn kept_reason(
    txn: bool,
    model: Option<&'static str>,
    apply_dialog: bool,
    drafts: usize,
) -> Option<&'static str> {
    if txn {
        return Some("open transaction");
    }
    model
        .or(apply_dialog.then_some("staged edits"))
        .or((drafts > 0).then_some("unsaved value edits"))
}

// The notice naming each tab whose results were kept with its reason, then each tab whose
// open result was ended, since its session reconnects; None when there is neither.
fn kept_results_notice(kept: &[(String, &str)], ended: &[String]) -> Option<String> {
    let named: Vec<String> = kept.iter().map(|(t, why)| format!("{t} ({why})")).collect();
    let kept = ui::and_list(&named).map(|l| format!("Kept the results of {l}."));
    let ended = ui::and_list(ended).map(|l| match ended.len() {
        1 => format!("Ended the open result of {l}; it reconnects on its next run."),
        _ => format!("Ended the open results of {l}; they reconnect on their next run."),
    });
    match (kept, ended) {
        (Some(k), Some(e)) => Some(format!("{k} {e}")),
        (k, e) => k.or(e),
    }
}

// The question's sentence naming the downloads `action` cancels, each file name escaped: both
// of two, else the first and a count of the rest.
fn download_detail(action: &str, files: &[String]) -> Option<String> {
    let shown: Vec<String> = files.iter().map(|f| display_key(f)).collect();
    let text = match shown.as_slice() {
        [] => return None,
        [one] => format!("the download of {one}"),
        [a, b] => format!("the downloads of {a} and {b}"),
        [a, rest @ ..] => format!("the download of {a} and {} others", rest.len()),
    };
    Some(format!("{action} cancels {text}."))
}

// The file `tab` edits and saves to, of either kind.
fn binding_of(tab: &Entity<QueryTab>, cx: &App) -> Option<FileBinding> {
    let t = tab.read(cx);
    let saved = t.file().map(|rel| FileBinding::Saved(rel.to_path_buf()));
    saved.or_else(|| {
        t.outside_file()
            .map(|p| FileBinding::Outside(p.to_path_buf()))
    })
}

// The last component of `path` as text, or the whole path when it has none.
fn file_name_of(path: &Path) -> String {
    path.file_name().map_or_else(
        || path.display().to_string(),
        |n| n.to_string_lossy().into_owned(),
    )
}

// The close-tab question's sentence for edited SQL: a bound tab names its file.
fn unsaved_detail(binding: Option<&FileBinding>) -> String {
    let file = binding.map(|(FileBinding::Saved(p) | FileBinding::Outside(p))| p.as_path());
    match file.and_then(Path::file_name) {
        Some(name) => format!("Changes to {} are not saved.", name.to_string_lossy()),
        None => "Its SQL is not saved anywhere.".to_owned(),
    }
}

// The question's detail when `lost` tabs' drafts could not be written.
fn lost_detail(lost: usize) -> String {
    match lost {
        1 => "1 tab could not be kept as a draft.".to_owned(),
        n => format!("{n} tabs could not be kept as drafts."),
    }
}

// The sentence naming the `n` unapplied value panel drafts that `verb` drops; None for none.
fn draft_detail(verb: &str, n: usize) -> Option<String> {
    match n {
        0 => None,
        1 => Some(format!("{verb} drops an unapplied value panel draft.")),
        n => Some(format!("{verb} drops {n} unapplied value panel drafts.")),
    }
}

// The shell's discard question on screen; `serial` tells its answer from a later question's.
struct Question {
    serial: u64,
    window_close: bool,
    dialog: confirm::Asked,
}

// The button labels of a question: `keep` leaves everything as it is, `go` does what the title
// asks.
#[derive(Clone, Copy)]
struct Answers {
    keep: &'static str,
    go: &'static str,
}

// The question before work is lost: `answers`, and Save beside them with `save`. Keep is the
// default and the cancel answer, so neither Enter nor Escape loses anything.
fn ask_discard(
    title: impl Into<SharedString>,
    detail: impl Into<SharedString>,
    answers: Answers,
    save: bool,
    window: &mut Window,
    cx: &mut gpui_kit::App,
) -> confirm::Asked {
    let choice = |id, label: &'static str, danger| Choice {
        id,
        label: label.into(),
        danger,
    };
    let mut choices = vec![
        choice("discard-keep", answers.keep, false),
        choice("discard-close", answers.go, true),
    ];
    choices.extend(save.then(|| choice("discard-save", "Save", false)));
    confirm::ask_closable(
        Ask {
            title: title.into(),
            detail: Some(detail.into()),
            sql: None,
            language: "sql",
            choices,
            default: 0,
            cancel: 0,
        },
        window,
        cx,
    )
}

// How the connection dialog opens: blank, on an existing connection, or as a copy of one
// under a new name.
enum FormStart {
    New,
    Edit(String, ConnectionSpec),
    Copy {
        from: String,
        name: String,
        spec: ConnectionSpec,
    },
}

// What `write_edit` did: refused (already shown), found nothing to write, or wrote the plan.
enum Written {
    Failed,
    Unchanged,
    Done(Box<EditPlan>),
}

// The refusal to rename or delete a connection an open tab runs on.
const IN_USE: &str = "Close its tabs first";

// The rename dialog's hint: the name rule, and why it is stricter than a folder's.
const NAME_RULE_HINT: &str = "New name, in letters, digits, - and _ only. It also names the \
    connection's password variable, so it is stricter than a folder name.";

// An edit's refusal as the dialogs show it, the name rule in plain words.
fn edit_error_text(e: &EditError) -> String {
    if let EditError::InvalidName { .. } = e {
        return "Use letters, digits, - and _ only.".to_owned();
    }
    e.to_string()
}

/// `failure` as one line for the connection test: the message, then its fix when known.
fn failure_line(failure: ConnectFailure) -> String {
    match failure.fix {
        Some(fix) => format!("{} {fix}", failure.message),
        None => failure.message,
    }
}

// A planned edit always holds its connection; this only guards the lookup.
fn missing(name: &str) -> String {
    format!("`{name}` is not in the planned dbento.toml")
}

// The text of folder `name` inside `parent` (None = top level).
fn child_text(parent: Option<&FolderPath>, name: &str) -> String {
    match parent {
        Some(p) => format!("{}/{name}", p.as_str()),
        None => name.to_owned(),
    }
}

// The folder a name dialog's `name` means under `parent`, or why it cannot be one. `current` is
// the folder being renamed, which may keep its own name.
fn folder_named(
    ws: &Workspace,
    parent: Option<&FolderPath>,
    name: &str,
    current: Option<&FolderPath>,
) -> Result<FolderPath, SharedString> {
    if name.is_empty() {
        return Err("Enter a name.".into());
    }
    if name.contains('/') {
        return Err("A folder name cannot contain /.".into());
    }
    let path: FolderPath = child_text(parent, name)
        .parse()
        .map_err(|e| SharedString::from(format!("{e}")))?;
    let taken = ws.folders().iter().any(|f| f.path() == &path);
    if taken && current != Some(&path) {
        return Err(format!("A folder `{}` already exists.", path.as_str()).into());
    }
    Ok(path)
}

// Describes table `rel` on a read-only catalog session of the spec's connection, with its
// timeout, secrets and SSH settings; an unknown host key asks once and retries. A failure is
// the text to show.
async fn describe_import(spec: RunnerSpec, rel: RelationRef) -> Result<EditTarget, String> {
    let found = runner::resolve(&spec).await?;
    let options = runner::shared_options(
        &spec,
        crate::catalog::catalog_options(found.conn.statement_timeout()),
        found.ca,
        found.key_passphrase,
        found.proxy_secret,
        found.ssh_secrets,
    );
    let attempt = || {
        data_import::describe(
            &spec.workspace,
            &found.conn,
            found.secret.clone(),
            options.clone(),
            &rel,
        )
    };
    let unknown = |e: &ImportError| crate::import_view::unknown_key(&spec.connection, e);
    crate::host_keys::with_trust(&spec.ssh.gate, unknown, attempt)
        .await
        .map_err(|g| crate::import_view::failure_text(&spec, g))
}

// Why a dbento.toml could not be used, for the banner: a parse error's own message, which
// names the key, without the file path the banner already implies.
fn open_problem(e: OpenError) -> String {
    if let OpenError::Parse { message, .. } = e {
        return message;
    }
    e.to_string()
}

// A one-button error dialog, `save-error-ok`, for a saved query that cannot be read or written.
fn show_error(title: &'static str, detail: String, window: &mut Window, cx: &mut gpui_kit::App) {
    let ok = Choice {
        id: "save-error-ok",
        label: "OK".into(),
        danger: false,
    };
    let _ = ask(
        Ask {
            title: title.into(),
            detail: Some(detail.into()),
            sql: None,
            language: "sql",
            choices: vec![ok],
            default: 0,
            cancel: 0,
        },
        window,
        cx,
    );
}

// A tab handle being dragged: its strip index and title.
struct DraggedTab(usize, SharedString);

// The chip under the pointer while a tab is dragged, named after the tab.
struct TabDragPreview(SharedString);

impl Render for TabDragPreview {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        div()
            .id("tab-drag-preview")
            .aria_label(self.0.clone())
            .test_support()
            .h(TAB_STRIP)
            .px_3()
            .flex()
            .items_center()
            .max_w(px(280.))
            .truncate()
            .text_sm()
            .bg(theme.popover)
            .text_color(theme.popover_foreground)
            .border_1()
            .border_color(theme.drag_border)
            .rounded(theme.radius)
            .shadow_md()
            .opacity(0.9)
            .child(self.0.clone())
    }
}

// Whether `browse` is what `hop` asked for.
fn shows(m: &TabModel, browse: &BrowseState, hop: &Hop) -> bool {
    let applied = browse.browse();
    same_relation(m, browse.target().relation(), &hop.relation)
        && applied.filter.as_deref().unwrap_or_default().trim() == hop.filter.trim()
        && applied.columns == hop.columns
}

// Whether no table is on its way and no change of the browse still waits for its run.
fn at_rest(m: &TabModel) -> bool {
    m.target_on_its_way().is_none()
        && m.started_browse().map(|b| b.sql()) == m.browse().map(|b| b.sql())
}

// Whether `tab`'s last step came to its end: its rows run, or the tab left its earlier browse.
fn step_landed(tab: &QueryTab, cx: &App) -> bool {
    let m = tab.model().read(cx);
    at_rest(m)
        && m.browse()
            .is_none_or(|b| tab.nav().current().is_some_and(|hop| shows(m, b, hop)))
}

// Where a follow from `tab` starts: the relation it browses, its applied filters and its
// current row.
fn start_hop(tab: &Entity<QueryTab>, cx: &App) -> Option<Hop> {
    let tab = tab.read(cx);
    let browse = tab.model().read(cx).browse()?;
    let Browse {
        filter, columns, ..
    } = browse.browse().clone();
    let row = tab.results_pane().read(cx).current_row(cx);
    let hop = Hop::new(
        browse.target().relation().clone(),
        filter.unwrap_or_default(),
    );
    Some(hop.with_columns(columns).with_row(row))
}

// The note after a hide or unhide on `connection`: on Postgres, MySQL or SQL Server the grants
// `sql` with Copy SQL and Check now, on SQLite a hide's plain note. None when there is nothing
// to say.
fn ai_guidance_ask(
    engine: Engine,
    connection: &str,
    hidden: bool,
    sql: Option<String>,
) -> Option<Ask> {
    let choice = |id: &'static str, label: &'static str| Choice {
        id,
        label: label.into(),
        danger: false,
    };
    let title = if hidden {
        "Hidden from the AI"
    } else {
        "Unhidden from the AI"
    };
    let (detail, sql, choices) = match (engine, sql) {
        (engine @ (Engine::Postgres | Engine::Mysql), Some(sql)) => {
            let mysql = engine == Engine::Mysql;
            let runner = if mysql {
                "an account that can grant on the table"
            } else {
                "the table's owner"
            };
            // A MariaDB unhide gives nothing back while the table holds another hidden column,
            // so the MySQL note says what the grants allow rather than promising the column.
            let detail = if hidden {
                format!(
                    "MCP sessions on `{connection}` refuse the connection until the AI login cannot read the column. Run this SQL as {runner}."
                )
            } else if mysql {
                format!(
                    "Run this SQL as {runner} so the AI login on `{connection}` gets the grants `ai.hidden` now allows (on MariaDB, the table stays hidden while it holds another hidden column)."
                )
            } else {
                format!(
                    "Run this SQL as {runner} so the AI login on `{connection}` can read the column again."
                )
            };
            let choices = vec![
                choice("ai-guidance-close", "Close"),
                choice("ai-guidance-copy", "Copy SQL"),
                choice("ai-guidance-check", "Check now"),
            ];
            (detail, Some(sql.into()), choices)
        }
        (Engine::Mssql, Some(sql)) => {
            let runner = "the table's owner or a db_owner";
            let detail = if hidden {
                format!(
                    "MCP sessions on `{connection}` refuse the connection until the AI user cannot read the column. Run this SQL as {runner}. A later table-wide GRANT on the table undoes the DENY, and the check then refuses until the DENY is run again."
                )
            } else {
                format!(
                    "Run this SQL as {runner} so the AI user on `{connection}` can read the column again."
                )
            };
            let choices = vec![
                choice("ai-guidance-close", "Close"),
                choice("ai-guidance-copy", "Copy SQL"),
                choice("ai-guidance-check", "Check now"),
            ];
            (detail, Some(sql.into()), choices)
        }
        (Engine::Sqlite, _) if hidden => (
            format!("Every MCP session on `{connection}` now refuses reads of the column."),
            None,
            vec![choice("ai-guidance-close", "Close")],
        ),
        _ => return None,
    };
    Some(Ask {
        title: title.into(),
        detail: Some(detail.into()),
        sql,
        language: "sql",
        choices,
        default: 0,
        cancel: 0,
    })
}

// Whether the total cap held `m` when the ledger stood at `before`: its cap was reached then,
// and a result would auto-load now, is still paused by the total alone, or stopped at it.
fn paused_by_total(m: &TabModel, before: u64) -> bool {
    m.total_cap().is_some_and(|cap| before >= cap)
        && (0..m.results().len()).any(|ix| {
            let Some(r) = m.open_result(ix) else {
                return false;
            };
            m.scroll_load(ix).is_some()
                || matches!(m.auto_load_paused(ix), Some(AutoPause::Total { .. }))
                || matches!(
                    m.cap_view(r.stmt),
                    Some(CapView::Ended {
                        expired: Some(Expiry::Memory)
                    })
                )
        })
}

// What the memory release task does next.
enum TrimStep {
    Release,
    Sleep(std::time::Duration),
    Stop,
}

#[cfg(test)]
mod tests {
    use super::{ai_guidance_ask, kept_reason, kept_results_notice, listed_within};
    use dbento_core::Engine;
    use std::time::Duration;

    #[test]
    fn an_open_transaction_outranks_every_other_reason_to_keep_results() {
        assert_eq!(kept_reason(false, None, false, 0), None);
        assert_eq!(
            kept_reason(true, Some("running"), true, 2),
            Some("open transaction")
        );
        assert_eq!(
            kept_reason(false, Some("running"), true, 2),
            Some("running")
        );
        assert_eq!(kept_reason(false, None, true, 2), Some("staged edits"));
        assert_eq!(
            kept_reason(false, None, false, 1),
            Some("unsaved value edits")
        );
    }

    #[test]
    fn the_kept_notice_names_every_kept_tab() {
        assert_eq!(kept_results_notice(&[], &[]), None);
        let kept = |n: usize| {
            [
                ("A", "running"),
                ("B", "staged edits"),
                ("C", "open transaction"),
            ][..n]
                .iter()
                .map(|(t, r)| ((*t).to_owned(), *r))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            kept_results_notice(&kept(1), &[]).as_deref(),
            Some("Kept the results of A (running).")
        );
        assert_eq!(
            kept_results_notice(&kept(2), &[]).as_deref(),
            Some("Kept the results of A (running) and B (staged edits).")
        );
        assert_eq!(
            kept_results_notice(&kept(3), &[]).as_deref(),
            Some("Kept the results of A (running), B (staged edits) and C (open transaction).")
        );
    }

    #[test]
    fn the_notice_names_the_tabs_whose_open_result_was_ended() {
        let names = |n: &[&str]| n.iter().map(|t| (*t).to_owned()).collect::<Vec<_>>();
        assert_eq!(
            kept_results_notice(&[], &names(&["D"])).as_deref(),
            Some("Ended the open result of D; it reconnects on its next run.")
        );
        assert_eq!(
            kept_results_notice(&[], &names(&["D", "E", "F"])).as_deref(),
            Some("Ended the open results of D, E and F; they reconnect on their next run.")
        );
        let kept = [("A".to_owned(), "running")];
        assert_eq!(
            kept_results_notice(&kept, &names(&["D", "E"])).as_deref(),
            Some(
                "Kept the results of A (running). \
                 Ended the open results of D and E; they reconnect on their next run."
            )
        );
    }

    #[test]
    fn a_mysql_unhide_note_says_what_the_grants_give_back() {
        let detail = |engine| {
            ai_guidance_ask(engine, "my", false, Some("GRANT".to_owned()))
                .and_then(|ask| ask.detail)
                .map(|d| d.to_string())
        };
        assert_eq!(
            detail(Engine::Mysql).as_deref(),
            Some(
                "Run this SQL as an account that can grant on the table so the AI login on `my` gets the grants `ai.hidden` now allows (on MariaDB, the table stays hidden while it holds another hidden column)."
            ),
            "the MySQL unhide note"
        );
        assert_eq!(
            detail(Engine::Postgres).as_deref(),
            Some(
                "Run this SQL as the table's owner so the AI login on `my` can read the column again."
            ),
            "the Postgres unhide note"
        );
    }

    #[test]
    fn a_sql_server_note_names_the_ai_user_and_who_runs_the_sql() {
        let detail = |hidden| {
            ai_guidance_ask(Engine::Mssql, "ms", hidden, Some("GRANT".to_owned()))
                .and_then(|ask| ask.detail)
                .map(|d| d.to_string())
        };
        assert_eq!(
            detail(true).as_deref(),
            Some(
                "MCP sessions on `ms` refuse the connection until the AI user cannot read the column. Run this SQL as the table's owner or a db_owner. A later table-wide GRANT on the table undoes the DENY, and the check then refuses until the DENY is run again."
            )
        );
        assert_eq!(
            detail(false).as_deref(),
            Some(
                "Run this SQL as the table's owner or a db_owner so the AI user on `ms` can read the column again."
            )
        );
    }

    #[tokio::test]
    async fn a_database_list_that_never_answers_gives_up_at_the_cap() {
        let never = std::future::pending::<Result<Vec<String>, ()>>();
        assert_eq!(listed_within(Duration::from_millis(20), never).await, None);
    }

    #[tokio::test]
    async fn a_failed_database_list_offers_nothing_and_an_answer_is_kept() {
        let failed = async { Err::<Vec<String>, ()>(()) };
        assert_eq!(
            listed_within(Duration::from_secs(5), failed).await,
            Some(Vec::new())
        );
        let answered = async { Ok::<_, ()>(vec!["app".to_owned()]) };
        assert_eq!(
            listed_within(Duration::from_secs(5), answered).await,
            Some(vec!["app".to_owned()])
        );
    }
}
