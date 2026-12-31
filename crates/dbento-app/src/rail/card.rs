//! Which card the side bar shows: events in, one card out. It knows no window and starts no
//! timer, so its owner tells it the time and when a wait has ended.

use std::time::{Duration, Instant};

use super::Entry;

/// How long the pointer rests on an icon before its card shows.
pub const HOVER_DELAY: Duration = Duration::from_millis(150);
/// How soon after leaving a hover card's icon the next one shows its card without the delay.
pub const SWITCH_WINDOW: Duration = Duration::from_millis(300);

/// What put the card up, and so what takes it down.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Owner {
    /// The pointer rests on the icon.
    Hover,
    /// The keyboard put the focus on the icon.
    Focus,
}

/// The bar's one card.
#[derive(Debug, Default)]
pub struct Card {
    shown: Option<(Entry, Owner)>,
    // Where the pointer last was. Only a change acts, so a pressed icon stays mute until left.
    over: Option<Entry>,
    // The hover that waits for its delay, under the newest ticket.
    wait: Option<(u64, Entry)>,
    tickets: u64,
    // When the pointer left a hover card, for the quick switch.
    left: Option<Instant>,
}

impl Card {
    /// The entry the card is for, and what put it up.
    pub fn shown(&self) -> Option<(Entry, Owner)> {
        self.shown
    }

    /// The pointer is on `over`. With a ticket, call [`Card::due`] with it after
    /// [`HOVER_DELAY`].
    pub fn pointer(&mut self, over: Option<Entry>, now: Instant) -> Option<u64> {
        if self.over == over {
            return None;
        }
        self.over = over;
        self.wait = None;
        if self.hover_shown() {
            self.shown = None;
            self.left = Some(now);
        }
        let entry = over?;
        if self
            .left
            .is_some_and(|left| now.saturating_duration_since(left) <= SWITCH_WINDOW)
        {
            self.shown = Some((entry, Owner::Hover));
            return None;
        }
        self.tickets += 1;
        self.wait = Some((self.tickets, entry));
        Some(self.tickets)
    }

    /// The timer of `ticket` ended. Says whether the card changed.
    pub fn due(&mut self, ticket: u64) -> bool {
        let Some((_, entry)) = self.wait.take_if(|(waiting, _)| *waiting == ticket) else {
            return false;
        };
        self.shown = Some((entry, Owner::Hover));
        true
    }

    /// The keyboard put the focus on `entry`.
    pub fn focused(&mut self, entry: Entry) {
        self.hide();
        self.shown = Some((entry, Owner::Focus));
    }

    /// The focus left `entry`, which may be told after the next entry got it.
    pub fn blurred(&mut self, entry: Entry) {
        if self.shown == Some((entry, Owner::Focus)) {
            self.shown = None;
        }
    }

    /// A mouse press on an icon, or with `None` on the bar beside them.
    pub fn press(&mut self, on: Option<Entry>) {
        self.hide();
        self.over = on;
    }

    /// A key went down: a hover card or its wait ends, a focus card stays.
    pub fn key(&mut self) {
        self.end_hover();
    }

    /// Escape went down. True when it hid a focus card, and so has done the key's work.
    pub fn escape(&mut self) -> bool {
        let focus = matches!(self.shown, Some((_, Owner::Focus)));
        self.hide();
        focus
    }

    /// The bar scrolled, or a panel opened: no card, whoever owns it.
    pub fn hide(&mut self) {
        self.end_hover();
        self.shown = None;
    }

    /// The icon moved away under the pointer, or the window stopped telling where it is.
    pub fn lose_pointer(&mut self) {
        self.end_hover();
        self.over = None;
    }

    /// The icon a hover card is on or waits for.
    pub fn hovered(&self) -> Option<Entry> {
        match (self.wait, self.shown) {
            (Some((_, entry)), _) | (None, Some((entry, Owner::Hover))) => Some(entry),
            _ => None,
        }
    }

    fn hover_shown(&self) -> bool {
        matches!(self.shown, Some((_, Owner::Hover)))
    }

    // Ends the wait and the quick switch too, so the next hover starts cold.
    fn end_hover(&mut self) {
        self.wait = None;
        self.left = None;
        if self.hover_shown() {
            self.shown = None;
        }
    }
}
