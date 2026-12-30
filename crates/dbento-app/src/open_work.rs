//! What is open or running in a window beside its tabs and would be lost with it: the dialogs
//! someone types into, a running import and a file still being written. Whoever starts such work
//! holds an entry for as long as it lasts, and the shell asks about the entries at risk.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::{Rc, Weak};

use async_channel::{Receiver, Sender};
use gpui_kit::component::WindowExt as _;
use gpui_kit::component::dialog::{Dialog, DialogId};
use gpui_kit::{App, Global, SharedString, Window, WindowId};

/// How far an import has come while closing would still undo it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImportStage {
    /// Rows are on their way to the table.
    Loading,
    /// Every row landed in a transaction that waits for Commit or Roll back.
    Waiting,
}

/// One piece of work, by what a question calls it. Never the text typed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Work {
    /// A dialog that asks for one line of text, by its title.
    Name(SharedString),
    /// The query parameters dialog.
    Params,
    /// The New index dialog.
    NewIndex,
    /// An import that is not committed.
    Import {
        /// The table it fills.
        table: String,
        /// Whether it loads or waits for Commit.
        stage: ImportStage,
    },
    /// An export of loaded rows to this file, still writing.
    LoadedExport(String),
    /// A value being saved from the value panel to this file.
    ValueFile(String),
}

impl Work {
    /// Whether this is a dialog, which can be closed, rather than a task that runs on.
    pub fn is_dialog(&self) -> bool {
        match self {
            Work::Name(_) | Work::Params | Work::NewIndex => true,
            Work::Import { .. } | Work::LoadedExport(_) | Work::ValueFile(_) => false,
        }
    }
}

#[derive(Clone, Copy, Default)]
enum Place {
    #[default]
    Waiting,
    Open(DialogId),
    Closed,
}

/// Where one dialog is on its window's stack, so its owner closes that dialog and never the one
/// above it. Clones share the place.
#[derive(Clone, Default)]
pub struct DialogSlot(Rc<Cell<Place>>);

impl DialogSlot {
    /// Opens the dialog `build` makes, unless `close` came first; whether it opened.
    pub fn open(
        &self,
        window: &mut Window,
        cx: &mut App,
        build: impl Fn(Dialog, &mut Window, &mut App) -> Dialog + 'static,
    ) -> bool {
        if matches!(self.0.get(), Place::Closed) {
            return false;
        }
        self.0.set(Place::Open(window.open_dialog(cx, build)));
        true
    }

    /// Closes the dialog wherever it is on the stack; one that has not opened yet never will.
    pub fn close(&self, window: &mut Window, cx: &mut App) {
        if let Place::Open(id) = self.0.replace(Place::Closed) {
            window.close_dialog_by_id(id, cx);
        }
    }

    fn closed(&self) -> bool {
        matches!(self.0.get(), Place::Closed)
    }
}

struct Entry {
    id: u64,
    work: RefCell<Work>,
    at_risk: Box<dyn Fn(&App) -> bool>,
    dialog: DialogSlot,
    // How its Commit ended, once that was sent; until then None.
    sent: RefCell<Option<Receiver<bool>>>,
}

/// Keeps one entry on its window's list; dropping it takes the entry off.
pub struct Hold(Rc<Entry>);

impl Hold {
    /// Opens the dialog this entry stands for; the entry lasts as long as the dialog is mounted.
    pub fn open(
        self,
        window: &mut Window,
        cx: &mut App,
        build: impl Fn(Dialog, &mut Window, &mut App) -> Dialog + 'static,
    ) -> bool {
        self.dialog().open(window, cx, move |dialog, window, cx| {
            let _held = &self;
            build(dialog, window, cx)
        })
    }

    /// Names the work anew; it stays the same entry, so agreeing to lose it still counts.
    pub fn set_work(&self, work: Work) {
        self.0.work.replace(work);
    }

    /// Moves an import from [`held`] to [`commits`], since its Commit is on its way and closing
    /// no longer undoes it. Send whether the rows were saved; dropping the sender counts as no.
    pub fn commit_sent(&self) -> Sender<bool> {
        let (tx, rx) = async_channel::bounded(1);
        self.0.sent.replace(Some(rx));
        tx
    }

    /// The place of the dialog that [`open`](Self::open) opens.
    pub fn dialog(&self) -> DialogSlot {
        self.0.dialog.clone()
    }
}

#[derive(Default)]
struct OpenWork {
    windows: HashMap<WindowId, Vec<Weak<Entry>>>,
    last: u64,
}

impl Global for OpenWork {}

/// Puts `work` on `window`'s list until the returned hold drops. `at_risk` says whether closing
/// now would lose anything, so a dialog nobody typed into answers false.
pub fn hold(
    work: Work,
    at_risk: impl Fn(&App) -> bool + 'static,
    window: &Window,
    cx: &mut App,
) -> Hold {
    let open = cx.default_global::<OpenWork>();
    open.last += 1;
    let entry = Rc::new(Entry {
        id: open.last,
        work: RefCell::new(work),
        at_risk: Box::new(at_risk),
        dialog: DialogSlot::default(),
        sent: RefCell::default(),
    });
    // Windows and work that are gone leave the list here, so it never outgrows what is open.
    open.windows.retain(|_, list| {
        list.retain(|e| e.strong_count() > 0);
        !list.is_empty()
    });
    let id = window.window_handle().window_id();
    let list = open.windows.entry(id).or_default();
    list.push(Rc::downgrade(&entry));
    Hold(entry)
}

/// One entry at risk.
#[derive(Clone)]
pub struct Held {
    /// Tells this entry from every other of the app's life.
    pub id: u64,
    /// What it is.
    pub work: Work,
    /// Its dialog, when it is one.
    pub dialog: DialogSlot,
}

// The entries of `window`, oldest first.
fn entries(window: &Window, cx: &App) -> Vec<Rc<Entry>> {
    let id = window.window_handle().window_id();
    cx.try_global::<OpenWork>()
        .and_then(|open| open.windows.get(&id))
        .map(|list| list.iter().filter_map(Weak::upgrade).collect())
        .unwrap_or_default()
}

/// An import whose Commit was sent and has not been answered.
pub struct Commit {
    /// The import's entry, as [`Held::id`].
    pub id: u64,
    /// The table it fills.
    pub table: String,
    /// Gets whether the rows were saved; closed without a word when that is unknown.
    pub ended: Receiver<bool>,
}

/// The imports of `window` whose Commit is on its way, oldest first.
pub fn commits(window: &Window, cx: &App) -> Vec<Commit> {
    let sent = |e: Rc<Entry>| {
        let ended = e.sent.borrow().clone()?;
        let Work::Import { table, .. } = &*e.work.borrow() else {
            return None;
        };
        let (id, table) = (e.id, table.clone());
        Some(Commit { id, table, ended })
    };
    entries(window, cx).into_iter().filter_map(sent).collect()
}

/// The work of `window` that closing it now would lose, oldest first.
pub fn held(window: &mut Window, cx: &mut App) -> Vec<Held> {
    let entries = entries(window, cx);
    // A closed dialog stays mounted, and holds its entry, until it has left the screen. Asked
    // only beside a dialog's entry: a window still being built has no dialogs to ask about.
    let dialogs =
        entries.iter().any(|e| e.work.borrow().is_dialog()) && window.has_active_dialog(cx);
    entries
        .into_iter()
        .filter(|e| e.sent.borrow().is_none())
        .filter(|e| !e.work.borrow().is_dialog() || (dialogs && !e.dialog.closed()))
        .filter(|e| (e.at_risk)(cx))
        .map(|e| Held {
            id: e.id,
            work: e.work.borrow().clone(),
            dialog: e.dialog.clone(),
        })
        .collect()
}
