//! The approvals dialog: one MCP write at a time, shown in full, answered only by its buttons.

use std::borrow::Cow;
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::{Duration, Instant, SystemTime};

use dbento_core::{
    ApprovalRequest, ApprovalStore, ApprovalTarget, Color, ConnectionConfig, Decision, Engine,
    GrantState, TargetMatch, Unguarded, Verdict, Workspace, Writes, display_sql,
    has_hidden_sql_chars, statement_label,
};
use futures_util::future::{Either, select};
use gpui_kit::base::ElementExt as _;
use gpui_kit::component::button::{Button, ButtonCustomVariant, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::scroll::ScrollbarAxis;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Placement, WindowExt, h_flex, v_flex,
};
use gpui_kit::{
    App, AppContext as _, Bounds, ClickEvent, DispatchPhase, Div, FocusHandle, InteractiveElement,
    MouseButton, MouseDownEvent, ParentElement, Pixels, ScrollHandle, SharedString,
    StatefulInteractiveElement, Styled, TestSupportExt, Window, canvas, div, point, px,
};

use crate::confirm::{DIALOG_WIDTH, HIDDEN_NOTE, capped, capped_top, footer, frame, title_row};
use crate::import_data::one_line;
use crate::row_color::tag_mark;
use crate::scroll::ScrollArea as _;
use crate::ui::{Notice, NoticeKind};
use crate::{theme, ui};

/// How often the app looks for new approval requests.
pub const APPROVAL_POLL: Duration = Duration::from_secs(1);

/// How far the folder label's hover area reaches below its text. The path tooltip centres on
/// that area, so it sits half this lower: its shadow clears the headline and the tooltip stays
/// clear of the SQL box, where only its soft shadow tail may reach the top padding.
pub const FOLDER_TIP_DROP: f32 = 6.;

/// How long the answers wait after the dialog opens, its buttons move or a warning appears, so a
/// click meant for what was there before answers nothing.
pub const ANSWER_HOLD: Duration = Duration::from_millis(500);

/// What the dialog says when the connection now resolves to another target than the request's.
pub const CHANGED_NOTE: &str = "This connection, or what it points at, changed after the AI asked. Approving can only ever run against the target the AI asked for.";

/// What the dialog says when [`Shown::approved_elsewhere`] is true.
pub const AGAIN_NOTE: &str = "The same statement was approved earlier, but for another target or other settings of this connection, even if the target below looks the same. That approval does not cover this request.";

/// One request as the dialog shows it, with its connection's tag read from its own workspace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Shown {
    /// The request as filed.
    pub request: ApprovalRequest,
    /// The connection and what the request runs, as [`headline`] reads them. Raw text.
    pub headline: String,
    /// The connection's engine, which reads the SQL; None when unknown or changed.
    pub engine: Option<Engine>,
    /// The connection's effective tag; None when unknown or changed.
    pub color: Option<Color>,
    /// Whether the connection is tagged production; true when unknown or changed.
    pub production: bool,
    /// Whether the name no longer resolves in its workspace, or the workspace will not open.
    pub unknown: bool,
    /// The connection resolves, but to another target than the request's.
    pub changed: bool,
    /// The settings are the request's, but only a session can tell what they reach now.
    pub needs_session: bool,
    /// Whether the connection is read-only now, which refuses the call whatever its target.
    pub read_only: bool,
    /// What became of the approval, once one was given.
    pub grant: GrantState,
    /// The same call was approved for another target, with that approval given or used within the
    /// hour.
    pub approved_elsewhere: bool,
}

/// Where a request's connection stands against the target its approval covers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Standing {
    /// It still is that target.
    Same,
    /// It is another target now, or has other settings.
    Changed,
    /// It cannot be found, or its workspace cannot be opened.
    Gone,
    /// It is read-only now, so no write may run on it.
    ReadOnly,
    /// Its settings are the same, and only a session can tell what it reaches.
    NeedsSession,
}

impl Shown {
    /// Where the connection stood at this reading. A used approval ran on the target it was for,
    /// so what the connection became since says nothing about it.
    pub fn standing(&self) -> Standing {
        let ran = matches!(self.grant, GrantState::Ran | GrantState::Failed);
        // A call that only took the approval has yet to open the session that settles it.
        let taken = self.grant == GrantState::Started && !self.needs_session;
        if ran || taken {
            Standing::Same
        } else if self.unknown {
            Standing::Gone
        } else if self.read_only {
            Standing::ReadOnly
        } else if self.changed {
            Standing::Changed
        } else if self.needs_session {
            Standing::NeedsSession
        } else {
            Standing::Same
        }
    }
}

/// The standing `read` finds, or `last` when it fails or `cap` ends first, as on a hung path.
pub async fn standing_after(
    read: impl Future<Output = Option<Shown>>,
    cap: impl Future<Output = ()>,
    last: Standing,
) -> Standing {
    match select(std::pin::pin!(read), std::pin::pin!(cap)).await {
        Either::Left((shown, _)) => shown.map_or(last, |s| s.standing()),
        Either::Right(_) => last,
    }
}

/// The oldest pending request under `dir` (pruning as `pending()` does), or None when there
/// is none or the folder cannot be opened. Blocking: call it off the main thread.
pub fn next_pending(dir: &Path) -> Option<Shown> {
    let store = ApprovalStore::open(dir).ok()?;
    let request = store.pending().into_iter().next()?;
    Some(shown(&store, request))
}

/// `request` as `next_pending` would show it now, whether or not it still waits; None when the
/// folder cannot be opened. Blocking: call it off the main thread.
pub fn read_again(dir: &Path, request: ApprovalRequest) -> Option<Shown> {
    Some(shown(&ApprovalStore::open(dir).ok()?, request))
}

// The one reading behind the first look and every later one, so the two cannot disagree.
fn shown(store: &ApprovalStore, request: ApprovalRequest) -> Shown {
    // The tag comes from the request's own workspace. A name it cannot resolve, a workspace that
    // will not open, or a connection now bound to another target fails closed: its current tag
    // says nothing about the target the request names, so it reads as production.
    let current = connection_of(&request);
    let request = match &current {
        Some(conn) => request.shown_for(conn),
        None => request,
    };
    let unknown = current.is_none();
    // What only a session can tell is not a known change; the run's own session settles it.
    let found = (current.as_ref()).map(|c| request.target().compare(&ApprovalTarget::of(c)));
    let needs_session = found == Some(TargetMatch::NeedsSession);
    let changed = found.is_some_and(|m| m != TargetMatch::Same) && !needs_session;
    let read_only = current.as_ref().is_some_and(|c| c.read_only());
    // Read after the connection: a grant still unused here was not used on what was read above.
    let grant = store.grant_state(request.id());
    let (engine, color, production) = match current {
        Some(c) if !changed => (Some(c.engine()), c.effective_color(), c.is_production()),
        _ => (None, None, true),
    };
    Shown {
        headline: headline(request.connection(), engine, &request),
        approved_elsewhere: store.approved_elsewhere(&request),
        request,
        engine,
        color,
        production,
        unknown,
        changed,
        needs_session,
        read_only,
        grant,
    }
}

/// Pending requests under `dir` (pruning as `pending()` does); empty when the folder cannot
/// be opened. Blocking: call it off the main thread.
pub fn pending_requests(dir: &Path) -> Vec<ApprovalRequest> {
    let Ok(store) = ApprovalStore::open(dir) else {
        return Vec::new();
    };
    let shown = |r: ApprovalRequest| match connection_of(&r) {
        Some(conn) => r.shown_for(&conn),
        None => r,
    };
    store.pending().into_iter().map(shown).collect()
}

/// The connection `request` names, as its workspace has it now.
fn connection_of(request: &ApprovalRequest) -> Option<ConnectionConfig> {
    let ws = Workspace::open(request.workspace()).ok()?;
    ws.connection(request.connection()).map(Cow::into_owned)
}

/// How many requests under `dir` are pending, or 0 when the folder cannot be opened.
/// Blocking: call it off the main thread.
pub fn pending_count(dir: &Path) -> usize {
    ApprovalStore::open(dir).map_or(0, |store| store.pending().len())
}

/// Which `dbento` the connect command names.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CliPath {
    /// `dbento`, found on the PATH.
    Bare,
    /// The app runs from an AppImage: bare `dbento`, plus a hint to install the CLI archive.
    AppImage,
    /// The CLI bundled beside the app.
    Absolute(PathBuf),
}

impl CliPath {
    /// AppImage when `env("APPIMAGE")` is non-empty; else Absolute when `exe` is absolute and
    /// a regular file `dbento` + EXE_SUFFIX sits beside it; else Bare.
    pub fn resolve(exe: Option<&Path>, env: &dyn Fn(&str) -> Option<String>) -> CliPath {
        // An AppImage's sibling lives in a mount that vanishes on exit, so it never names the CLI.
        if env("APPIMAGE").is_some_and(|v| !v.is_empty()) {
            return CliPath::AppImage;
        }
        let sibling = exe
            .filter(|e| e.is_absolute())
            .and_then(Path::parent)
            .map(|dir| dir.join(format!("dbento{}", std::env::consts::EXE_SUFFIX)))
            .filter(|cli| cli.is_file());
        sibling.map_or(CliPath::Bare, CliPath::Absolute)
    }

    /// `resolve` over `std::env::current_exe()` and the process environment.
    pub fn current() -> CliPath {
        let exe = std::env::current_exe().ok();
        CliPath::resolve(exe.as_deref(), &|k| std::env::var(k).ok())
    }
}

/// How a command line quotes its arguments.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Quoting {
    /// Single quotes around any token with a byte outside `[A-Za-z0-9_./-]`.
    Posix,
    /// Double quotes around any token holding a space or tab.
    Windows,
}

impl Quoting {
    /// Windows on Windows, else Posix.
    pub fn native() -> Quoting {
        if cfg!(windows) {
            Quoting::Windows
        } else {
            Quoting::Posix
        }
    }

    fn quote(self, token: &str) -> String {
        match self {
            Quoting::Posix => {
                let plain = token
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"_./-".contains(&b));
                if plain {
                    token.to_owned()
                } else {
                    format!("'{}'", token.replace('\'', "'\\''"))
                }
            }
            Quoting::Windows if token.contains([' ', '\t']) => format!("\"{token}\""),
            Quoting::Windows => token.to_owned(),
        }
    }
}

/// The hint shown under the command inside an AppImage.
pub const APPIMAGE_HINT: &str = "Install the dbento CLI archive to put dbento on your PATH.";

/// `<cli> --workspace <dir> mcp`, quoted for this OS.
pub fn connect_command(cli: &CliPath, dir: &Path) -> String {
    connect_command_with(cli, dir, Quoting::native())
}

/// `connect_command` with explicit quoting.
pub fn connect_command_with(cli: &CliPath, dir: &Path, quoting: Quoting) -> String {
    let program = match cli {
        CliPath::Absolute(path) => quoting.quote(&path.to_string_lossy()),
        CliPath::Bare | CliPath::AppImage => "dbento".to_owned(),
    };
    let dir = quoting.quote(&dir.to_string_lossy());
    format!("{program} --workspace {dir} mcp")
}

/// APPIMAGE_HINT for AppImage, else None.
pub fn cli_hint(cli: &CliPath) -> Option<&'static str> {
    matches!(cli, CliPath::AppImage).then_some(APPIMAGE_HINT)
}

/// The connection and what the request runs, "shop · UPDATE" or "shop · deleteMany", read as
/// `engine` reads it; "shop · statement" when that is not certain, and without an engine.
pub fn headline(connection: &str, engine: Option<Engine>, request: &ApprovalRequest) -> String {
    let what = engine.map_or_else(
        || "statement".to_owned(),
        |engine| statement_label(engine, request.sql(), request.writes(), request.unguarded()),
    );
    format!("{connection} · {what}")
}

/// None for a parsed write or read with nothing unguarded; otherwise "may write (not parsed)"
/// for an unparsed write and each unguarded change ("UPDATE without WHERE", "DROP", ...),
/// joined by " · ".
pub fn class_label(writes: Writes, unguarded: &[Unguarded]) -> Option<String> {
    // A classification this build does not know reads as unparsed, the cautious side.
    let unparsed = !matches!(writes, Writes::Yes | Writes::No);
    let unparsed = unparsed.then_some("may write (not parsed)");
    let parts: Vec<&str> = unparsed
        .into_iter()
        .chain(unguarded.iter().map(|u| u.label()))
        .collect();
    (!parts.is_empty()).then(|| parts.join(" · "))
}

/// Whether Approve is drawn red: the connection is production or the write is unguarded.
pub fn approve_is_danger(production: bool, unguarded: &[Unguarded]) -> bool {
    production || !unguarded.is_empty()
}

/// The notice shown once an Approve is recorded: what a waiting call does with it, given where the
/// connection stands, and when the AI has to ask or try again.
pub fn approved_notice(standing: Standing) -> Notice {
    approval_notice("Approved", standing)
}

// `lead` says who approved; the rest follows from the standing alone.
fn approval_notice(lead: &str, standing: Standing) -> Notice {
    let (rest, kind) = match standing {
        Standing::Same => (
            ". A waiting AI call runs it now; otherwise ask your AI to retry the same call.",
            NoticeKind::Success,
        ),
        Standing::NeedsSession => (
            ". A waiting AI call runs it only if the connection still reaches the target you approved. If no call is waiting, ask your AI to retry the same call.",
            NoticeKind::Success,
        ),
        Standing::ReadOnly => (
            ", but the connection is read-only now, so the AI cannot write to it.",
            NoticeKind::Warning,
        ),
        Standing::Changed => (
            ", but the connection has changed since the AI asked, and the approval does not cover it as it is now. The AI has to ask again.",
            NoticeKind::Warning,
        ),
        Standing::Gone => (
            ", but the connection cannot be found or its workspace cannot be opened, so the AI cannot run this now.",
            NoticeKind::Warning,
        ),
    };
    Notice {
        text: format!("{lead}{rest}"),
        kind,
    }
}

/// The notice shown once a Deny is recorded: a waiting call learns of it, and of any reason, at
/// once; otherwise the AI does on its next call.
pub fn denied_notice(reason_given: bool) -> Notice {
    let text = if reason_given {
        "Denied. Your AI gets your reason now, or on its next try."
    } else {
        "Denied. Your AI is told no now, or on its next try."
    };
    Notice {
        text: text.to_owned(),
        kind: NoticeKind::Info,
    }
}

/// The notice for a request another window answered first. It names a side only when the
/// store recorded one, so it never says approved for a denial or the reverse. Only an approval
/// speaks of the connection, by its `standing`.
pub fn answered_elsewhere_notice(verdict: Verdict, standing: Standing) -> Notice {
    let (text, kind) = match verdict {
        Verdict::Approved => {
            return approval_notice("Already approved in another window", standing);
        }
        Verdict::Denied => ("Already denied in another window.", NoticeKind::Info),
        Verdict::Withdrawn => (
            "The AI stopped waiting, so the request closed. If it asks again, a new request appears.",
            NoticeKind::Info,
        ),
        Verdict::Unknown | _ => ("Already answered in another window.", NoticeKind::Info),
    };
    Notice {
        text: text.to_owned(),
        kind,
    }
}

/// The notice for an answer that lost to the AI giving up: the request had already closed.
pub fn too_late_notice() -> Notice {
    Notice {
        text: "Too late: the AI stopped waiting and the request closed.".to_owned(),
        kind: NoticeKind::Info,
    }
}

/// What the countdown reads once the waiting call's deadline has passed.
pub const CLOSING: &str = "Closing...";

/// How long a waiting AI call has left, as the dialog and panel show it.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Countdown {
    /// Time left as `m:ss`, rounded up so a call never reads 0:00 while it still waits.
    Left(String),
    /// The deadline has passed; the request closes on the AI's side.
    Done,
}

/// The time left from `now` until `until`; a deadline at or before `now` is `Done`.
pub fn countdown(until: SystemTime, now: SystemTime) -> Countdown {
    let left = until.duration_since(now).unwrap_or_default();
    if left.is_zero() {
        return Countdown::Done;
    }
    let secs = left.as_millis().div_ceil(1000);
    Countdown::Left(format!("{}:{:02}", secs / 60, secs % 60))
}

/// "The AI is waiting for your answer: m:ss", or `CLOSING` once done.
pub fn countdown_line(c: &Countdown) -> String {
    match c {
        Countdown::Left(left) => format!("The AI is waiting for your answer: {left}"),
        Countdown::Done => CLOSING.to_owned(),
    }
}

/// Whether this filing of the request (its id and its time) still waits under `dir`;
/// None when the folder cannot be opened. Blocking: call it off the main thread.
pub fn still_pending(dir: &Path, request: &ApprovalRequest) -> Option<bool> {
    let store = ApprovalStore::open(dir).ok()?;
    Some(
        store
            .pending()
            .iter()
            .any(|r| r.id() == request.id() && r.time() == request.time()),
    )
}

/// `ApprovalStore::waiting_until` under `dir`; None when the folder cannot be opened.
/// Blocking: call it off the main thread.
pub fn waiting_until(dir: &Path, id: &str) -> Option<SystemTime> {
    ApprovalStore::open(dir).ok()?.waiting_until(id)
}

/// The recorded answer to `request` under `dir`, Unknown when none can be read.
/// Blocking: call it off the main thread.
pub fn verdict_of(dir: &Path, request: &ApprovalRequest) -> Verdict {
    ApprovalStore::open(dir).map_or(Verdict::Unknown, |store| store.verdict(request))
}

/// The user's answer in the dialog: a decision and, for a denial, the reason typed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Answer {
    /// Approve or Deny.
    pub decision: Decision,
    /// The trimmed reason for a denial; None when blank or when approving.
    pub reason: Option<String>,
}

/// An open approval dialog: its answer, and a way to close it when another window answered.
pub struct Asked {
    /// Yields the user's answer once.
    pub answer: async_channel::Receiver<Answer>,
    focus: FocusHandle,
}

impl Asked {
    /// Closes the dialog while focus is inside it. Focus elsewhere means it has closed or
    /// another dialog sits on top, and closing then would take the wrong one.
    pub fn close(&self, window: &mut Window, cx: &mut App) {
        if self.focus.contains_focused(window, cx) {
            window.close_dialog(cx);
        }
    }
}

// Holds the answers back for ANSWER_HOLD after anything that could put a button, or a new
// meaning, under a press already on its way. Only a press begun and ended outside a hold answers.
struct Hold {
    // The dialog's content: focus inside it is focus the user can see here.
    content: FocusHandle,
    buttons: Cell<Option<Bounds<Pixels>>>,
    since: Cell<Option<Instant>>,
    // Whether the mouse press in progress may answer.
    mouse: Cell<bool>,
    // The same for Enter and Space while down, each from its first key down to its key up. Not
    // every platform marks a repeat, so a key already in here is one.
    keys: RefCell<HashMap<String, bool>>,
    // When each key that could not answer was let go. X11 can split a repeat into an up and a
    // later down, so the key going down again soon is still the old press.
    let_go: RefCell<HashMap<String, Instant>>,
    // What the key just let go may do, for the click that follows its key up.
    released: Cell<bool>,
    // Whether the next Enter or Space is void however late it comes: after an arrival, a key held
    // elsewhere can start to repeat here only once the hold is over.
    first_void: Cell<bool>,
    focus: RefCell<Option<FocusHandle>>,
    inside: Cell<bool>,
    // Whether the focus was on something else on screen, as in a dialog on top. When that one
    // closes it covers nothing more at once, but the focus comes back only a moment later.
    outside: Cell<bool>,
    active: Cell<bool>,
}

impl Hold {
    fn new(content: FocusHandle) -> Hold {
        Hold {
            content,
            buttons: Cell::default(),
            since: Cell::default(),
            mouse: Cell::default(),
            keys: RefCell::default(),
            let_go: RefCell::default(),
            released: Cell::default(),
            first_void: Cell::default(),
            focus: RefCell::default(),
            inside: Cell::default(),
            outside: Cell::default(),
            active: Cell::default(),
        }
    }

    fn restart(&self, now: Instant) {
        self.since.set(Some(now));
        self.mouse.set(false);
        self.void_keys();
    }

    // A void key stays void until it is let go, so its next repeat starts nothing.
    fn void_keys(&self) {
        for live in self.keys.borrow_mut().values_mut() {
            *live = false;
        }
    }

    // Takes where the buttons were just laid out; the first layout counts as a move.
    fn laid_out(&self, buttons: Bounds<Pixels>, now: Instant) {
        if self.buttons.replace(Some(buttons)) != Some(buttons) {
            self.restart(now);
        }
    }

    // Takes the focus and the window's state, at each paint and before each press is judged.
    // The window becoming active, the focus coming in, or the focus leaving what was on top is
    // an arrival: the dialog must be read before anything answers it.
    fn watch(&self, window: &Window, cx: &App) {
        let (focus, active) = (window.focused(cx), window.is_window_active());
        let inside = self.content.contains_focused(window, cx);
        let was_active = self.active.replace(active);
        let entered = !self.inside.replace(inside) && inside;
        let on_screen = focus.as_ref().is_some_and(|f| f.is_rendered(window));
        let outside = on_screen && !inside;
        let uncovered = self.outside.replace(outside) && !outside;
        let moved = *self.focus.borrow() != focus;
        self.focus.replace(focus);
        let left = was_active && !active;
        if left {
            self.mouse.set(false);
        }
        if left || moved {
            self.void_keys();
        }
        if (active && !was_active) || entered || uncovered {
            self.first_void.set(true);
            self.restart(cx.background_executor().now());
        } else if inside && moved {
            // A focus the user moved within the dialog shows that they are here.
            self.first_void.set(false);
        }
    }

    fn over(&self, now: Instant) -> bool {
        self.since
            .get()
            .is_some_and(|since| now.duration_since(since) >= ANSWER_HOLD)
    }

    // A press on the buttons, by any mouse button.
    fn mouse_down(&self, button: MouseButton, now: Instant) {
        self.mouse
            .set(button == MouseButton::Left && self.over(now));
    }

    // A press anywhere in the window. Only the left button answers, so any other one going down
    // ends the press in progress.
    fn pressed(&self, button: MouseButton) {
        if button != MouseButton::Left {
            self.mouse.set(false);
        }
    }

    // `repeat` is the platform's own word that the key was already down.
    fn key_down(&self, key: &str, repeat: bool, now: Instant) {
        if !matches!(key, "enter" | "space") {
            return;
        }
        let first = self.first_void.take();
        let split =
            (self.let_go.borrow().get(key)).is_some_and(|up| now.duration_since(*up) < ANSWER_HOLD);
        let live = self.over(now) && !first && !split && !repeat;
        self.keys.borrow_mut().entry(key.to_owned()).or_insert(live);
    }

    fn key_up(&self, key: &str, now: Instant) {
        let live = self.keys.borrow_mut().remove(key) == Some(true);
        self.released.set(live);
        if !live {
            self.let_go.borrow_mut().insert(key.to_owned(), now);
        }
    }

    fn lets_answer(&self, click: &ClickEvent, now: Instant) -> bool {
        let live = match click {
            // The button that came up may not be the one that went down.
            ClickEvent::Mouse(_) => self.mouse.take() && click.standard_click(),
            ClickEvent::Keyboard(_) => self.released.take(),
            // A tap has no press to judge.
            ClickEvent::Touch(_) => false,
        };
        live && self.over(now)
    }
}

/// Opens the modal; `answer` yields the user's decision once. `shown`, `queued` (the pending
/// requests, this one included) and `deadline` (when a waiting AI call gives up) are read at every
/// paint, so later readings show. Past the deadline the answers are disabled, and for
/// [`ANSWER_HOLD`] after a move, or after the window or the focus arrives here, they are ignored.
pub fn ask_approval(
    shown: Rc<RefCell<Shown>>,
    queued: impl Fn(&App) -> usize + 'static,
    deadline: Rc<Cell<Option<SystemTime>>>,
    window: &mut Window,
    cx: &mut App,
) -> Asked {
    let (tx, rx) = async_channel::bounded(1);
    // The content's own focus keeps the keys inside the dialog, away from any button, so no
    // key can answer it; the dialog itself ignores Enter, Escape and the backdrop.
    let focus = cx.focus_handle();
    let asked = Asked {
        answer: rx,
        focus: focus.clone(),
    };
    let focused = Rc::new(Cell::new(false));
    // One input for the dialog's life: the builder runs every frame and must not reset it.
    let reason_input =
        cx.new(|cx| InputState::new(window, cx).placeholder("Reason for denying (optional)"));
    let r = shown.borrow().request.clone();
    // Display only: the request keeps the raw SQL its id is bound to and that runs.
    let sql: SharedString = display_sql(r.sql()).into();
    let hidden = has_hidden_sql_chars(r.sql());
    let lines: SharedString = line_caption(&sql).into();
    let class: Option<SharedString> = class_label(r.writes(), r.unguarded()).map(Into::into);
    // The folder name reads at a glance; the full path stays in the tooltip.
    let path: SharedString = one_line(&r.workspace().display().to_string()).into();
    let target: SharedString = one_line(r.target().display()).into();
    let workspace: SharedString = r
        .workspace()
        .file_name()
        .map_or(path.clone(), |n| one_line(&n.to_string_lossy()).into());
    let content_focus = focus.clone();
    let hold = Rc::new(Hold::new(focus.clone()));
    let body = ScrollHandle::new();
    let warned_before = Cell::new([false; 3]);
    // Built once and shared, since the frame takes a fresh content builder at every paint.
    let content = Rc::new(
        move |column: Div, window: &mut Window, cx: &mut App| -> Div {
            let now = shown.borrow();
            let (color, production, unknown) = (now.color, now.production, now.unknown);
            let (changed, again) = (now.changed, now.approved_elsewhere);
            // The connection's name comes from the request, so it can carry hidden characters too.
            let connection: SharedString = one_line(&now.headline).into();
            drop(now);
            hold.watch(window, cx);
            // A warning that appears must be seen before the next answer, so it comes into view.
            let warned = [production, changed || unknown, again];
            let before = warned_before.replace(warned);
            if warned != before {
                hold.restart(cx.background_executor().now());
            }
            if warned
                .iter()
                .zip(before)
                .any(|(now, before)| *now && !before)
            {
                body.set_offset(point(px(0.), px(0.)));
            }
            // Red warns but never disables: only an answer makes the AI's server look at the
            // connection again, and an approval covers no target but the one asked for.
            let danger = approve_is_danger(production, r.unguarded());
            let left = deadline
                .get()
                .map(|until| countdown(until, SystemTime::now()));
            let done = left == Some(Countdown::Done);
            // Only a denial carries the typed reason; an approval needs none. Past the waiting
            // call's deadline the answers are disabled, and a click the kit still delivers to a
            // disabled button rechecks the deadline and answers nothing.
            let answer = |id: &'static str, decision: Decision| {
                let (tx, input) = (tx.clone(), reason_input.clone());
                let (deadline, hold) = (Rc::clone(&deadline), Rc::clone(&hold));
                Button::new(id)
                    .accessibility_id(id)
                    .h(px(32.))
                    .disabled(done)
                    .on_click(move |click, window, cx| {
                        hold.watch(window, cx);
                        if !hold.lets_answer(click, cx.background_executor().now()) {
                            return;
                        }
                        let now = SystemTime::now();
                        if deadline
                            .get()
                            .is_some_and(|u| countdown(u, now) == Countdown::Done)
                        {
                            return;
                        }
                        let typed = input.read(cx).value().trim().to_owned();
                        let reason =
                            (decision == Decision::Deny && !typed.is_empty()).then_some(typed);
                        let _ = tx.try_send(Answer { decision, reason });
                        window.close_dialog(cx);
                    })
            };
            let [mouse, pressed, key_down, key_up, layout] = [(); 5].map(|()| Rc::clone(&hold));
            let queued = queued(cx);
            let queue: Option<SharedString> = (queued > 1).then(|| format!("1 of {queued}").into());
            let theme = cx.theme();
            let (warning, border, radius) = (theme.warning, theme::code_edge(cx), theme.radius);
            let (mono, mono_size) = (theme.mono_font_family.clone(), theme.mono_font_size);
            let (dim, transparent) = (theme::dim(cx), theme.transparent);
            // The folder button lays its label out like the plain text lines around it.
            let line_height = window.text_style().line_height;
            let text = |id: &'static str, label: SharedString| {
                div()
                    .id(id)
                    .aria_label(label.clone())
                    .test_support()
                    .child(label)
            };
            let chip = production.then(|| {
                h_flex()
                    .gap_1()
                    .child(
                        ui::production_chip(cx)
                            .id("approval-production")
                            .aria_label("Production")
                            .test_support(),
                    )
                    .children(unknown.then(|| {
                        ui::chip_base(cx)
                            .id("approval-unknown")
                            .aria_label("Unknown connection")
                            .test_support()
                            .child("Unknown connection")
                    }))
            });
            let dot = color.map(|c| tag_mark(Some(c)));
            // The title and the buttons stay put; what lies between scrolls in a short window.
            column.child(
                v_flex()
                    .id("approval-dialog")
                    .test_support()
                    .track_focus(&content_focus)
                    // Over the whole dialog, so a key held before the focus reached a button is
                    // known when it repeats there.
                    .capture_key_down(move |event, window, cx| {
                        key_down.watch(window, cx);
                        let now = cx.background_executor().now();
                        key_down.key_down(&event.keystroke.key, event.is_held, now);
                    })
                    .capture_key_up(move |event, window, cx| {
                        key_up.watch(window, cx);
                        let now = cx.background_executor().now();
                        key_up.key_up(&event.keystroke.key, now);
                    })
                    // Takes no space; its paint listens for presses in the whole window.
                    .child(
                        canvas(
                            |_, _, _| {},
                            move |_, (), window, _| {
                                let pressed = Rc::clone(&pressed);
                                window.on_mouse_event(
                                    move |event: &MouseDownEvent, phase, _, _| {
                                        if phase == DispatchPhase::Capture {
                                            pressed.pressed(event.button);
                                        }
                                    },
                                );
                            },
                        )
                        .absolute()
                        .size_0(),
                    )
                    .flex_1()
                    .min_h_0()
                    .child(
                        title_row(Some((ui::Icons::Bot, warning)), "Approve an AI write?", cx)
                            .flex_none(),
                    )
                    .child(
                        v_flex()
                            .id("approval-body")
                            .test_support()
                            .flex_1()
                            .min_h_0()
                            // One child that keeps its height, so nothing in it is squeezed.
                            .child(
                                v_flex()
                                    .flex_none()
                                    .gap_2()
                                    .px_4()
                                    .pt_2()
                                    .pb_4()
                                    .text_sm()
                                    .text_color(dim)
                                    .children(chip)
                                    .children(changed.then(|| {
                                        text("approval-changed", CHANGED_NOTE.into())
                                            .text_color(warning)
                                    }))
                                    .children(again.then(|| {
                                        text("approval-again", AGAIN_NOTE.into())
                                            .text_color(warning)
                                    }))
                                    .children(hidden.then(|| {
                                        text("approval-hidden", HIDDEN_NOTE.into())
                                            .text_color(warning)
                                    }))
                                    .child(
                                        h_flex()
                                            .gap_2()
                                            .children(dot)
                                            .child(text("approval-connection", connection)),
                                    )
                                    // The target wraps rather than truncates: it is what will run.
                                    .child(text("approval-target", target.clone()))
                                    .children(class.clone().map(|c| text("approval-class", c)))
                                    // Muted like the lines around it: a deadline, not an alarm.
                                    .children(left.map(|left| {
                                        let id = match left {
                                            Countdown::Done => "approval-countdown-done",
                                            Countdown::Left(_) => "approval-countdown",
                                        };
                                        text(id, countdown_line(&left).into())
                                    }))
                                    // A plain-looking kit button, for the one tooltip that can sit
                                    // beside its line: below it the path would cover the SQL. Its
                                    // hover area reaches down into the gap so the tooltip sits lower.
                                    .child(
                                        h_flex().child(
                                            Button::new("approval-workspace")
                                                .accessibility_id("approval-workspace")
                                                .custom(
                                                    ButtonCustomVariant::new(cx)
                                                        .color(transparent)
                                                        .foreground(dim)
                                                        .hover(transparent)
                                                        .active(transparent),
                                                )
                                                .label(workspace.clone())
                                                .accessibility_label(workspace.clone())
                                                .tab_stop(false)
                                                .h_auto()
                                                .p_0()
                                                .pb(px(FOLDER_TIP_DROP))
                                                .mb(px(-FOLDER_TIP_DROP))
                                                .text_sm()
                                                .line_height(line_height)
                                                .tooltip(path.clone())
                                                .tooltip_placement(Placement::Right),
                                        ),
                                    )
                                    // A long statement scrolls inside a capped box; the text never
                                    // shrinks, so every line stays reachable.
                                    .child(
                                        div()
                                            .id("approval-sql-scroll")
                                            .test_support()
                                            .max_h(px(240.))
                                            .mt_1()
                                            .p_2()
                                            .rounded(radius)
                                            .border_1()
                                            .border_color(border)
                                            .bg(theme::editor_fill(cx))
                                            .child(
                                                text("approval-sql", sql.clone())
                                                    .flex_none()
                                                    .text_color(cx.theme().foreground)
                                                    .font_family(mono)
                                                    .text_size(mono_size),
                                            )
                                            .scrolls(ScrollbarAxis::Vertical),
                                    )
                                    .child(
                                        text("approval-sql-lines", lines.clone()).text_color(dim),
                                    )
                                    // Enter here reaches the dialog's on_ok, which answers nothing.
                                    .child(
                                        div()
                                            .id("approval-reason")
                                            .test_support()
                                            .mt_1()
                                            .child(Input::new(&reason_input)),
                                    ),
                            )
                            .scrolls_with(ScrollbarAxis::Vertical, &body)
                            .always_shown(),
                    )
                    .child(
                        footer(cx)
                            .children(queue.map(|q| text("approval-queue", q)))
                            .child(div().flex_1())
                            .child(
                                h_flex()
                                    .relative()
                                    .flex_none()
                                    .gap_2()
                                    .capture_any_mouse_down(move |event, window, cx| {
                                        mouse.watch(window, cx);
                                        let now = cx.background_executor().now();
                                        mouse.mouse_down(event.button, now);
                                    })
                                    .child(
                                        ui::secondary(answer("approval-deny", Decision::Deny))
                                            .label("Deny"),
                                    )
                                    .child({
                                        let approve = answer("approval-approve", Decision::Approve);
                                        if danger {
                                            approve.danger()
                                        } else {
                                            approve.primary()
                                        }
                                        .label("Approve")
                                    })
                                    .on_prepaint(move |bounds, _, cx| {
                                        layout.laid_out(bounds, cx.background_executor().now());
                                    }),
                            ),
                    ),
            )
        },
    );
    window.defer(cx, move |window, cx| {
        window.open_dialog(cx, move |dialog, window, cx| {
            if !focused.replace(true) {
                window.focus(&focus, cx);
            }
            let content = Rc::clone(&content);
            // A warning edge and title mark an AI asking, not the user's own risky write.
            let edge = cx.theme().warning;
            let dialog = frame(dialog, DIALOG_WIDTH, Some(edge), cx)
                .keyboard(false)
                .overlay_closable(false)
                .on_ok(|_, _, _| false)
                .on_cancel(|_, _, _| false);
            capped(
                dialog,
                capped_top(window),
                window,
                move |column, window, cx| content(column, window, cx),
            )
        });
    });
    asked
}

// "1 line" or "N lines" for the SQL as shown; empty SQL still reads as one line.
fn line_caption(shown: &str) -> String {
    match shown.lines().count().max(1) {
        1 => "1 line".to_owned(),
        n => format!("{n} lines"),
    }
}

#[cfg(test)]
mod tests {
    use super::{ClickEvent, Hold, line_caption};
    use gpui_kit::{TestAppContext, TouchClickEvent};

    // No platform sends a tap yet, so it cannot come through a window.
    #[gpui_kit::test]
    fn a_tap_answers_nothing(cx: &mut TestAppContext) {
        let hold = Hold::new(cx.update(|cx| cx.focus_handle()));
        let now = cx.executor().now();
        hold.since.set(now.checked_sub(super::ANSWER_HOLD));
        hold.mouse.set(true);
        let tap = ClickEvent::Touch(TouchClickEvent::default());
        assert!(!hold.lets_answer(&tap, now), "a tap has no press to judge");
    }

    #[test]
    fn a_trailing_newline_adds_no_line() {
        assert_eq!(line_caption("SELECT 1;\n"), "1 line", "one line then LF");
    }

    #[test]
    fn crlf_breaks_count_once() {
        assert_eq!(line_caption("a\r\nb\r\n"), "2 lines", "two CRLF lines");
    }

    #[test]
    fn empty_sql_still_reads_one_line() {
        assert_eq!(line_caption(""), "1 line", "never zero lines");
    }
}
