//! What is open or running in a window beside its tabs and would be lost with it: the dialogs
//! someone types into, a running import and an export still writing. Whoever starts such work
//! holds an entry for as long as it lasts, and the shell asks about the entries at risk.

use std::cell::Cell;
use std::collections::HashMap;
use std::rc::{Rc, Weak};

use gpui_kit::component::WindowExt as _;
use gpui_kit::component::dialog::{Dialog, DialogId};
use gpui_kit::{App, Global, SharedString, Window, WindowId};

/// One piece of work, by what a question calls it. Never the text typed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Work {
    /// A dialog that asks for one line of text, by its title.
    Name(SharedString),
    /// The query parameters dialog.
    Params,
    /// The New index dialog.
    NewIndex,
    /// An import into this table, running or waiting for Commit.
    Import(String),
    /// An export of loaded rows to this file, still writing.
    LoadedExport(String),
}

impl Work {
    /// Whether this is a dialog, which can be closed, rather than a task that runs on.
    pub fn is_dialog(&self) -> bool {
        match self {
            Work::Name(_) | Work::Params | Work::NewIndex => true,
            Work::Import(_) | Work::LoadedExport(_) => false,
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
    work: Work,
    at_risk: Box<dyn Fn(&App) -> bool>,
    dialog: DialogSlot,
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
        work,
        at_risk: Box::new(at_risk),
        dialog: DialogSlot::default(),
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

/// The work of `window` that closing it now would lose, oldest first.
pub fn held(window: &mut Window, cx: &mut App) -> Vec<Held> {
    let id = window.window_handle().window_id();
    let entries: Vec<Rc<Entry>> = cx
        .try_global::<OpenWork>()
        .and_then(|open| open.windows.get(&id))
        .map(|list| list.iter().filter_map(Weak::upgrade).collect())
        .unwrap_or_default();
    // A closed dialog stays mounted, and holds its entry, until it has left the screen. Asked
    // only beside a dialog's entry: a window still being built has no dialogs to ask about.
    let dialogs = entries.iter().any(|e| e.work.is_dialog()) && window.has_active_dialog(cx);
    entries
        .into_iter()
        .filter(|e| !e.work.is_dialog() || (dialogs && !e.dialog.closed()))
        .filter(|e| (e.at_risk)(cx))
        .map(|e| Held {
            id: e.id,
            work: e.work.clone(),
            dialog: e.dialog.clone(),
        })
        .collect()
}
