//! The icon side bar: one table of entries, drawn as buttons that share one Tab stop. The shell
//! tells it what is open and acts on the entry it says was used.

pub mod card;

use std::cell::RefCell;
use std::rc::Rc;

use gpui_kit::assets::IconName;
use gpui_kit::base::{Align, Placement, Positioner};
use gpui_kit::component::scroll::ScrollbarAxis;
use gpui_kit::component::{ActiveTheme as _, WindowExt as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, AvailableSpace, Context, Entity, EventEmitter, FocusHandle, Focusable,
    FontWeight, Hitbox, HitboxBehavior, InteractiveElement as _, IntoElement, KeyDownEvent,
    KeystrokeEvent, MouseDownEvent, MouseExitEvent, MouseMoveEvent, Orientation,
    ParentElement as _, Pixels, Point, Render, Role, ScrollEvent, ScrollHandle, SharedString,
    StatefulInteractiveElement as _, Styled, Subscription, Task, TestSupportExt as _, Toggled,
    Window, canvas, deferred, div, point, px, size,
};

use self::card::{Card, HOVER_DELAY};
use crate::keymap::{
    OpenSettings, ToggleHistory, ToggleSavedQueries, chip_keys, keys_for, plus_keys,
};
use crate::scroll::ScrollArea as _;
use crate::shell::content_size;
use crate::theme::{self, Appearance, CycleAppearance};
use crate::ui::{self, Icons};

/// How wide the bar is.
pub const WIDTH: Pixels = px(44.);
const PAD: Pixels = px(6.);
// The widest the card may be, how far it stands off its icon and how far inside the window.
const CARD_WIDTH: Pixels = px(280.);
const CARD_OFFSET: Pixels = px(8.);
const CARD_MARGIN: Pixels = px(4.);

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
            keys: keys_for(&ToggleSavedQueries, cx),
            pressed,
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

// Where each button is in the frame being drawn, filled at prepaint.
type Spots = Rc<RefCell<Vec<(Entry, Hitbox)>>>;

// Asks for the hitbox at `position`: `is_hovered` answers false after a key press.
fn entry_at(spots: &Spots, position: Point<Pixels>, window: &Window) -> Option<Entry> {
    let spots = spots.borrow();
    let mut spots = spots.iter();
    spots
        .find(|(_, hitbox)| hitbox.is_hovered_at(position, window))
        .map(|(entry, _)| *entry)
}

/// The side bar. One Tab stop, which remembers the last entry; the arrows, Home and End move
/// within it, and a mouse press never moves the focus.
pub struct Rail {
    shows: Shows,
    // One handle per entry, in `Entry::ALL`'s order; only the one at `stop` is a Tab stop.
    focus: [FocusHandle; 6],
    stop: usize,
    scroll: ScrollHandle,
    card: Card,
    // Ends the wait of the newest hover.
    timer: Option<Task<()>>,
    // The entry that had the focus as the window became active, until gpui tells of it again.
    returning: Option<usize>,
    _activation: Subscription,
    _focused: [[Subscription; 2]; 6],
    _keys: Subscription,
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
            let entry = Entry::ALL[ix];
            let on = cx.on_focus(&focus[ix], window, move |this, window, cx| {
                this.stop = ix;
                let moved = this.returning.take() != Some(ix);
                if moved && window.last_input_was_keyboard() {
                    this.card.focused(entry);
                }
                // The space between the groups is a child of the column too.
                let below = ix >= Entry::Settings as usize;
                this.scroll.scroll_to_item(ix + usize::from(below));
                Self::redraw(cx);
            });
            let off = cx.on_blur(&focus[ix], window, move |this, _, cx| {
                this.change_card(cx, |card| card.blurred(entry));
            });
            [on, off]
        });
        // Interceptors hear the keys of every window, and before any binding takes them.
        let (view, home) = (cx.weak_entity(), window.window_handle());
        let keys = cx.intercept_keystrokes(move |event, window, cx| {
            if window.window_handle() != home {
                return;
            }
            let dialog = window.has_active_dialog(cx);
            view.update(cx, |this, cx| {
                // The focus may have moved before gpui told of it, so any key ends the return.
                this.returning = None;
                if !dialog {
                    this.key_went_down(event, cx);
                }
            })
            .ok();
        });
        let activation = cx.observe_window_activation(window, |this, window, cx| {
            if window.is_window_active() {
                this.returning = this.focus.iter().position(|focus| focus.is_focused(window));
            } else {
                this.change_card(cx, |card| {
                    card.hide();
                    card.lose_pointer();
                });
            }
        });
        Self {
            shows: Shows::default(),
            focus,
            stop: 0,
            scroll: ScrollHandle::new(),
            card: Card::default(),
            timer: None,
            returning: None,
            _activation: activation,
            _focused: focused,
            _keys: keys,
        }
    }

    /// Takes over what the bar shows.
    pub fn show(&mut self, shows: Shows, cx: &mut Context<Self>) {
        if self.shows != shows {
            self.shows = shows;
            cx.notify();
        }
    }

    /// Hides the card, whether hover or focus put it up. For the moment a panel opens.
    pub fn hide_card(&mut self, cx: &mut Context<Self>) {
        self.change_card(cx, Card::hide);
    }

    // Every event reaches the card through here, so the bar redraws only when the card changed.
    fn change_card<R>(&mut self, cx: &mut Context<Self>, event: impl FnOnce(&mut Card) -> R) -> R {
        let before = self.card.shown();
        let answer = event(&mut self.card);
        if self.card.shown() != before {
            Self::redraw(cx);
        }
        answer
    }

    // Deferred, since gpui calls focus listeners while it still draws and ignores a notify then.
    fn redraw(cx: &mut Context<Self>) {
        let rail = cx.entity_id();
        cx.defer(move |cx| cx.notify(rail));
    }

    fn key_went_down(&mut self, event: &KeystrokeEvent, cx: &mut Context<Self>) {
        let key = &event.keystroke;
        if key.key != "escape" || key.modifiers.modified() {
            self.change_card(cx, Card::key);
        } else if self.change_card(cx, Card::escape) {
            cx.stop_propagation();
        }
    }

    fn pointer_on(&mut self, over: Option<Entry>, cx: &mut Context<Self>) {
        let now = cx.background_executor().now();
        if let Some(ticket) = self.change_card(cx, |card| card.pointer(over, now)) {
            self.timer = Some(cx.spawn(async move |this, cx| {
                cx.background_executor().timer(HOVER_DELAY).await;
                this.update(cx, |this, cx| {
                    this.change_card(cx, |card| card.due(ticket));
                })
                .ok();
            }));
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
        spots: &Spots,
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
        let spots = Rc::clone(spots);
        let spot = canvas(
            move |bounds, window, _| {
                let hitbox = window.insert_hitbox(bounds, HitboxBehavior::Normal);
                spots.borrow_mut().push((entry, hitbox));
            },
            |_, (), _, _| {},
        );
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
            .on_click(cx.listener(move |_, _, _, cx| cx.emit(Used(entry))))
            .child(spot.absolute().inset_0())
    }
}

impl Render for Rail {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // An approval opens its dialog by itself, under a still pointer.
        if window.has_active_dialog(cx) {
            self.card.hide();
            self.card.lose_pointer();
        }
        let spots = Spots::default();
        let moved = cx.listener({
            let spots = Rc::clone(&spots);
            move |this, event: &MouseMoveEvent, window, cx| {
                if event.pressed_button.is_none() {
                    this.pointer_on(entry_at(&spots, event.position, window), cx);
                }
            }
        });
        let left = cx.listener(|this, _: &MouseExitEvent, _, cx| this.pointer_on(None, cx));
        let scrolled = cx.listener(|this, _: &ScrollEvent, _, cx| this.hide_card(cx));
        let pressed = cx.listener({
            let spots = Rc::clone(&spots);
            move |this, event: &MouseDownEvent, window, cx| {
                // Before any button's own focus listener, so the caret stays where it was.
                window.prevent_default();
                let on = entry_at(&spots, event.position, window);
                this.change_card(cx, |card| card.press(on));
            }
        });
        let listen = canvas(
            |bounds, window, _| window.insert_hitbox(bounds, HitboxBehavior::Normal),
            move |_, bar, window, _| {
                window.on_mouse_event(move |event: &MouseExitEvent, phase, window, cx| {
                    if phase.capture() {
                        left(event, window, cx);
                    }
                });
                window.on_mouse_event(move |event: &ScrollEvent, phase, window, cx| {
                    if phase.capture() && bar.should_handle_scroll(window) {
                        scrolled(event, window, cx);
                    }
                });
                window.on_mouse_event(move |event: &MouseMoveEvent, phase, window, cx| {
                    if phase.capture() {
                        moved(event, window, cx);
                    }
                });
            },
        );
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
            column = column.child(self.button(ix, entry, &spots, window, cx));
        }
        let shown = self.card.shown();
        let body = shown.map(|(entry, _)| card_body(face(entry, &self.shows, cx), cx));
        div()
            .id("rail")
            .role(Role::Toolbar)
            .aria_label("Side bar")
            .aria_orientation(Orientation::Vertical)
            .test_support()
            .flex_none()
            .w(WIDTH)
            .h_full()
            .capture_any_mouse_down(pressed)
            .on_key_down(cx.listener(Self::walk))
            // First, so its listeners run before those of the scrolled column.
            .child(listen.absolute().inset_0())
            .child(column.scrolls_with(ScrollbarAxis::Vertical, &self.scroll))
            .child(card_beside(body, spots, cx.entity()))
    }
}

fn card_body(face: Face, cx: &App) -> impl IntoElement + Styled + use<> {
    let theme = cx.theme();
    let keys = face.keys.map(|keys| {
        let text = SharedString::from(chip_keys(&keys));
        ui::key_chip(text.clone(), cx)
            .id("rail-card-keys")
            .aria_label(text)
            .test_support()
    });
    let title = div()
        .flex()
        .items_center()
        .justify_between()
        .gap_3()
        .child(
            div()
                .min_w_0()
                .font_weight(FontWeight::MEDIUM)
                .child(face.name.clone()),
        )
        .children(keys);
    let line = div()
        .id("rail-card-line")
        .aria_label(face.line)
        .test_support()
        .text_color(theme::dim(cx))
        .child(face.line);
    let waiting = face.waiting.map(|waiting| {
        div()
            .id("rail-card-waiting")
            .aria_label(waiting.clone())
            .test_support()
            .child(waiting)
    });
    div()
        .id("rail-card")
        .role(Role::Tooltip)
        .aria_label(face.name)
        .test_support()
        .flex()
        .flex_col()
        .gap_1()
        .px_2()
        .py_1p5()
        .rounded(theme.radius_lg)
        .border_1()
        .border_color(theme.border)
        .bg(theme.popover)
        .text_color(theme.popover_foreground)
        .text_sm()
        .shadow_md()
        .child(title)
        .child(line)
        .children(waiting)
}

// Puts the card to the right of its icon. Deferred and laid out at prepaint, when `spots` holds
// the places of this frame; there without a card too, since a wait also ends as its icon moves.
fn card_beside<B: IntoElement + Styled + 'static>(
    body: Option<B>,
    spots: Spots,
    rail: Entity<Rail>,
) -> impl IntoElement + use<B> {
    let place = move |_, window: &mut Window, cx: &mut App| {
        let spots = spots.borrow();
        let spot = |entry| {
            let (_, hitbox) = spots.iter().find(|(at, _)| *at == entry)?;
            Some(hitbox.bounds.intersect(&hitbox.content_mask.bounds))
        };
        // Windows sends no exit event, only a redraw with the window no longer hovered.
        let left = cfg!(target_os = "windows") && !window.is_window_hovered();
        let shown = rail.update(cx, |rail, _| {
            let under = rail.card.hovered().and_then(spot);
            if left || under.is_some_and(|icon| !icon.contains(&window.mouse_position())) {
                rail.card.lose_pointer();
            }
            rail.card.shown()
        });
        let ((entry, _), body) = shown.zip(body)?;
        let icon = spot(entry)?;
        // Never wider than the room beside the icon, or it would be pushed over the icon.
        let room = content_size(window).width - icon.right() - CARD_OFFSET - CARD_MARGIN;
        let wide = CARD_WIDTH.min(room);
        let mut card = Positioner::side(icon)
            .placement(Placement::Right)
            .align(Align::Center)
            .offset(CARD_OFFSET)
            .margin(CARD_MARGIN)
            .child(body.max_w(wide))
            .into_any_element();
        let space = size(AvailableSpace::Definite(wide), AvailableSpace::MinContent);
        card.prepaint_as_root(point(px(0.), px(0.)), space, window, cx);
        Some(card)
    };
    let paint = |_, card: Option<AnyElement>, window: &mut Window, cx: &mut App| {
        if let Some(mut card) = card {
            card.paint(window, cx);
        }
    };
    deferred(canvas(place, paint).absolute().size_0())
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
