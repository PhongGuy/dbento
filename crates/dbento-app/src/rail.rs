//! The icon side bar: one table of entries, drawn as buttons that share one Tab stop. The shell
//! tells it what is open and acts on the entry it says was used.

pub mod card;

use gpui_kit::assets::IconName;
use gpui_kit::component::ActiveTheme as _;
use gpui_kit::component::scroll::ScrollbarAxis;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    App, Context, EventEmitter, FocusHandle, Focusable, InteractiveElement as _, IntoElement,
    KeyDownEvent, Orientation, ParentElement as _, Pixels, Render, Role, ScrollHandle,
    SharedString, StatefulInteractiveElement as _, Styled as _, Subscription, TestSupportExt as _,
    Toggled, Window, div, px,
};

use crate::keymap::{OpenQuery, OpenSettings, ToggleHistory, keys_for, plus_keys};
use crate::scroll::ScrollArea as _;
use crate::theme::{self, Appearance, CycleAppearance};
use crate::ui::{self, Icons};

/// How wide the bar is.
pub const WIDTH: Pixels = px(44.);
const PAD: Pixels = px(6.);

/// One icon of the side bar.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Entry {
    /// The connection tree's filter.
    Explorer,
    /// The saved queries.
    Queries,
    /// The statement history.
    History,
    /// The data changes an AI asks for.
    Approvals,
    /// The Settings dialog.
    Settings,
    /// The appearance choice.
    Theme,
}

impl Entry {
    /// Every entry, top to bottom; [`Entry::Settings`] starts the bottom group.
    pub const ALL: [Entry; 6] = [
        Entry::Explorer,
        Entry::Queries,
        Entry::History,
        Entry::Approvals,
        Entry::Settings,
        Entry::Theme,
    ];

    /// The element id of the entry's button.
    pub fn id(self) -> &'static str {
        match self {
            Entry::Explorer => "rail-explorer",
            Entry::Queries => "rail-queries",
            Entry::History => "history-toggle",
            Entry::Approvals => "rail-approvals",
            Entry::Settings => "rail-settings",
            Entry::Theme => "rail-appearance",
        }
    }
}

/// What the shell tells the bar.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Shows {
    /// The entry whose panel is in the dock.
    pub open: Option<Entry>,
    /// How many approval requests wait for an answer.
    pub waiting: usize,
    /// The appearance choice.
    pub appearance: Appearance,
}

/// One row of the entry table as it reads now; the only source for button, card and tree.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Face {
    /// The button's icon.
    pub icon: IconName,
    /// What the entry is called.
    pub name: SharedString,
    /// What using it does.
    pub line: &'static str,
    /// The live binding text of its shortcut, if it has one.
    pub keys: Option<SharedString>,
    /// "3 waiting", for Approvals while some wait.
    pub waiting: Option<SharedString>,
    /// Whether its panel is open, for the entries that toggle one.
    pub pressed: Option<bool>,
}

/// How `entry` reads under `shows` and the live keymap.
pub fn face(entry: Entry, shows: &Shows, cx: &App) -> Face {
    let pressed = Some(shows.open == Some(entry));
    let plain = |icon, name: &'static str, line| Face {
        icon,
        name: name.into(),
        line,
        keys: None,
        waiting: None,
        pressed: None,
    };
    match entry {
        Entry::Explorer => plain(
            Icons::Database,
            "Explorer",
            "Find a connection or table by name",
        ),
        Entry::Queries => Face {
            keys: keys_for(&OpenQuery, cx),
            ..plain(
                Icons::FileCode,
                "Saved queries",
                "Open a query saved in this workspace",
            )
        },
        Entry::History => Face {
            keys: keys_for(&ToggleHistory, cx),
            pressed,
            ..plain(
                Icons::Clock,
                "History",
                "Reopen statements you or an AI ran",
            )
        },
        Entry::Approvals => Face {
            waiting: (shows.waiting > 0).then(|| format!("{} waiting", shows.waiting).into()),
            pressed,
            ..plain(
                Icons::Bot,
                "Approvals",
                "Allow or deny data changes an AI asks for",
            )
        },
        Entry::Settings => Face {
            keys: keys_for(&OpenSettings, cx),
            ..plain(
                Icons::Settings,
                "Settings",
                "Change theme, fonts, results, keys and AI",
            )
        },
        Entry::Theme => Face {
            name: format!("Theme: {}", shows.appearance.label()).into(),
            keys: keys_for(&CycleAppearance, cx),
            ..plain(
                theme::appearance_icon(shows.appearance),
                "",
                "Click to cycle system, dark and light",
            )
        },
    }
}

/// The user used an entry, by mouse or keyboard.
pub struct Used(pub Entry);

/// The side bar. One Tab stop, which remembers the last entry; the arrows, Home and End move
/// within it, and a mouse press never moves the focus.
pub struct Rail {
    shows: Shows,
    // One handle per entry, in `Entry::ALL`'s order; only the one at `stop` is a Tab stop.
    focus: [FocusHandle; 6],
    stop: usize,
    scroll: ScrollHandle,
    _focused: [Subscription; 6],
}

impl EventEmitter<Used> for Rail {}

impl Focusable for Rail {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus[self.stop].clone()
    }
}

impl Rail {
    /// A bar with nothing open, its Tab stop on the first entry.
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let focus = Entry::ALL.map(|_| cx.focus_handle());
        // However the focus arrives, its entry becomes the Tab stop and scrolls into view.
        let focused = std::array::from_fn(|ix| {
            cx.on_focus(&focus[ix], window, move |this, _, cx| {
                this.stop = ix;
                // The space between the groups is a child of the column too.
                let below = ix >= Entry::Settings as usize;
                this.scroll.scroll_to_item(ix + usize::from(below));
                cx.notify();
            })
        });
        Self {
            shows: Shows::default(),
            focus,
            stop: 0,
            scroll: ScrollHandle::new(),
            _focused: focused,
        }
    }

    /// Takes over what the bar shows.
    pub fn show(&mut self, shows: Shows, cx: &mut Context<Self>) {
        if self.shows != shows {
            self.shows = shows;
            cx.notify();
        }
    }

    fn walk(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if event.keystroke.modifiers.modified() {
            return;
        }
        let last = Entry::ALL.len() - 1;
        let to = match event.keystroke.key.as_str() {
            "up" => self.stop.saturating_sub(1),
            "down" => (self.stop + 1).min(last),
            "home" => 0,
            "end" => last,
            _ => return,
        };
        cx.stop_propagation();
        self.focus[to].focus(window, cx);
    }

    // A 32 px button with an 18 px icon. A lit one wears the selection fill and a 2 px accent
    // bar; Explorer is always lit, since the explorer always shows.
    fn button(
        &self,
        ix: usize,
        entry: Entry,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let face = face(entry, &self.shows, cx);
        let lit = entry == Entry::Explorer || face.pressed == Some(true);
        let focus = self.focus[ix].clone().tab_stop(ix == self.stop);
        let ring = ui::shows_focus_ring(focus.is_focused(window), window.last_input_was_keyboard());
        let theme = cx.theme();
        let (fg, dim, hover) = (theme.foreground, theme::dim(cx), theme.list_hover);
        let bar = lit.then(|| {
            div()
                .absolute()
                .left(-PAD)
                .top_0()
                .w(px(2.))
                .h_full()
                .bg(theme.primary)
        });
        // Drawn over the button rather than as its border, which would shift what it holds.
        let ring = ring.then(|| {
            div()
                .absolute()
                .inset_0()
                .rounded(theme.radius)
                .border_1()
                .border_color(theme.ring)
        });
        let badge = (entry == Entry::Approvals && self.shows.waiting > 0)
            .then(|| badge(self.shows.waiting, cx));
        let description = match &face.waiting {
            Some(waiting) => format!("{waiting}. {}", face.line).into(),
            None => SharedString::from(face.line),
        };
        let id = entry.id();
        let (tip, tip_keys) = (face.name.clone(), face.keys.clone());
        div()
            .id(id)
            .role(Role::Button)
            .aria_label(face.name)
            .aria_description(description)
            .when_some(face.pressed, |d, on| d.aria_toggled(Toggled::from(on)))
            .when_some(face.keys, |d, keys| d.aria_keyshortcuts(plus_keys(&keys)))
            .test_support()
            .track_focus(&focus)
            .relative()
            .flex()
            .flex_none()
            .items_center()
            .justify_center()
            .size(px(32.))
            .rounded(theme.radius)
            .cursor_pointer()
            .when(lit, |s| s.bg(theme.list_active))
            .when(!lit, |s| s.hover(|s| s.bg(hover)))
            .children(bar)
            // The icon names itself, so a test can read which glyph the bar shows.
            .child(
                div()
                    .id(SharedString::from(format!("{id}-icon")))
                    .aria_label(format!("{:?}", face.icon))
                    .test_support()
                    .child(ui::icon(face.icon, px(18.), if lit { fg } else { dim })),
            )
            .children(badge)
            .children(ring)
            .tooltip(move |window, cx| {
                theme::tooltip_keys(tip.clone(), tip_keys.clone(), window, cx)
            })
            .on_click(cx.listener(move |_, _, _, cx| cx.emit(Used(entry))))
    }
}

impl Render for Rail {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let mut column = div()
            .id("rail-scroll")
            .size_full()
            .flex()
            .flex_col()
            .items_center()
            .py(PAD)
            .gap_1();
        for (ix, entry) in Entry::ALL.into_iter().enumerate() {
            if entry == Entry::Settings {
                column = column.child(div().flex_1());
            }
            column = column.child(self.button(ix, entry, window, cx));
        }
        div()
            .id("rail")
            .role(Role::Toolbar)
            .aria_label("Side bar")
            .aria_orientation(Orientation::Vertical)
            .test_support()
            .flex_none()
            .w(WIDTH)
            .h_full()
            // Before any button's own focus listener, so a press leaves the caret where it was.
            .capture_any_mouse_down(|_, window, _| window.prevent_default())
            .on_key_down(cx.listener(Self::walk))
            .child(column.scrolls_with(ScrollbarAxis::Vertical, &self.scroll))
    }
}

// The count of waiting requests at the button's top right: round for one digit, a pill past
// that, and capped so it stays small.
fn badge(waiting: usize, cx: &App) -> impl IntoElement + use<> {
    let theme = cx.theme();
    let count = SharedString::from(if waiting > 99 {
        "99+".to_owned()
    } else {
        waiting.to_string()
    });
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
}
