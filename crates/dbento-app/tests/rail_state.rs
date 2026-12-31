//! The side bar's one card, as events in and card out, without a window.
use dbento_app::rail::Entry::{self, History, Queries, Settings};
use dbento_app::rail::card::{Card, HOVER_DELAY, Owner, SWITCH_WINDOW};
use std::time::{Duration, Instant};

fn shown(card: &Card) -> Option<(Entry, Owner)> {
    card.shown()
}

// A card up on `entry` after its delay, the pointer still there.
fn hovered(entry: Entry, now: Instant) -> Card {
    let mut card = Card::default();
    let ticket = card.pointer(Some(entry), now).expect("a cold hover waits");
    assert_eq!(shown(&card), None, "nothing before the delay");
    assert!(card.due(ticket), "the delay's end brings the card");
    assert_eq!(
        shown(&card),
        Some((entry, Owner::Hover)),
        "and a hover owns it"
    );
    card
}

#[test]
fn a_shown_card_switches_at_once_and_a_late_return_waits_again() {
    let t = Instant::now();
    let mut card = hovered(History, t);
    assert_eq!(card.pointer(Some(Queries), t), None, "no second wait");
    assert_eq!(shown(&card), Some((Queries, Owner::Hover)));
    card.pointer(None, t);
    assert_eq!(shown(&card), None, "leaving hides at once");
    assert_eq!(card.pointer(Some(History), t + SWITCH_WINDOW), None);
    assert_eq!(shown(&card), Some((History, Owner::Hover)));
    let left = t + SWITCH_WINDOW;
    card.pointer(None, left);
    let late = left + SWITCH_WINDOW + Duration::from_millis(1);
    assert!(card.pointer(Some(History), late).is_some());
    assert_eq!(shown(&card), None);
}

#[test]
fn crossing_icons_before_the_delay_shows_only_the_last() {
    let t = Instant::now();
    let mut card = Card::default();
    let first = card.pointer(Some(Queries), t).unwrap();
    let second = card.pointer(Some(History), t + HOVER_DELAY / 2).unwrap();
    assert!(!card.due(first), "the first icon's timer is void");
    assert_eq!(shown(&card), None);
    assert!(card.due(second));
    assert_eq!(shown(&card), Some((History, Owner::Hover)));
    assert!(!card.due(second), "a ticket is good once");
}

#[test]
fn a_press_mutes_its_icon_until_the_pointer_left_it() {
    let t = Instant::now();
    let mut card = hovered(History, t);
    card.press(Some(History));
    assert_eq!(shown(&card), None);
    assert_eq!(card.pointer(Some(History), t), None, "still on it");
    card.pointer(None, t);
    let again = card
        .pointer(Some(History), t)
        .expect("left, so it may return");
    assert!(card.due(again));
}

#[test]
fn a_press_voids_a_running_wait() {
    let mut card = Card::default();
    let ticket = card.pointer(Some(History), Instant::now()).unwrap();
    card.press(Some(History));
    assert!(!card.due(ticket));
    assert_eq!(shown(&card), None);
}

#[test]
fn a_key_hides_a_hover_card_or_its_wait_and_never_a_focus_card() {
    let t = Instant::now();
    let mut card = hovered(History, t);
    card.key();
    assert_eq!(shown(&card), None);
    assert_eq!(card.pointer(Some(History), t), None, "not back on a nudge");

    let mut card = Card::default();
    let ticket = card.pointer(Some(History), t).unwrap();
    card.key();
    assert!(!card.due(ticket));

    let mut card = Card::default();
    card.focused(Settings);
    card.key();
    assert_eq!(shown(&card), Some((Settings, Owner::Focus)));
}

#[test]
fn escape_answers_only_for_a_focus_card() {
    let mut card = hovered(History, Instant::now());
    assert!(!card.escape(), "the key goes on to do its work");
    assert_eq!(shown(&card), None);
    card.focused(History);
    assert!(card.escape());
    assert_eq!(shown(&card), None);
    assert!(!card.escape(), "a second Escape is someone else's");
}

#[test]
fn a_focus_card_moves_with_the_focus_in_either_order_of_events() {
    let mut card = Card::default();
    card.focused(Queries);
    card.focused(History);
    card.blurred(Queries);
    assert_eq!(shown(&card), Some((History, Owner::Focus)));
    card.blurred(History);
    assert_eq!(shown(&card), None);
}

#[test]
fn hover_takes_over_from_focus_after_its_delay_and_gives_nothing_back() {
    let t = Instant::now();
    let mut card = Card::default();
    card.focused(Queries);
    let ticket = card.pointer(Some(History), t).expect("it waits");
    assert_eq!(shown(&card), Some((Queries, Owner::Focus)));
    assert!(card.due(ticket));
    assert_eq!(shown(&card), Some((History, Owner::Hover)));
    card.blurred(Queries);
    assert_eq!(shown(&card), Some((History, Owner::Hover)));
    card.pointer(None, t);
    assert_eq!(shown(&card), None, "the focused icon gets none back");
    card.focused(Settings);
    assert_eq!(shown(&card), Some((Settings, Owner::Focus)));
}

#[test]
fn a_focus_card_ends_a_wait_and_the_quick_switch() {
    let t = Instant::now();
    let mut card = Card::default();
    let ticket = card.pointer(Some(History), t).unwrap();
    card.focused(Queries);
    assert!(!card.due(ticket));
    assert_eq!(shown(&card), Some((Queries, Owner::Focus)));

    let mut card = hovered(History, t);
    card.pointer(None, t);
    card.focused(Queries);
    assert!(card.pointer(Some(Settings), t).is_some(), "it waits");
}

#[test]
fn hiding_keeps_a_press_muted_and_losing_the_pointer_forgets_it() {
    let t = Instant::now();
    let mut card = hovered(History, t);
    card.press(Some(History));
    card.hide();
    assert_eq!(card.pointer(Some(History), t), None, "still muted");
    card.lose_pointer();
    assert!(card.pointer(Some(History), t).is_some());
}

#[test]
fn an_icon_moving_away_takes_a_hover_card_and_leaves_a_focus_card() {
    let mut card = hovered(History, Instant::now());
    assert_eq!(card.hovered(), Some(History));
    card.lose_pointer();
    assert_eq!((shown(&card), card.hovered()), (None, None));
    card.focused(Settings);
    card.lose_pointer();
    assert_eq!(shown(&card), Some((Settings, Owner::Focus)));
}

#[test]
fn a_waiting_icon_counts_as_hovered_before_its_card_shows() {
    let mut card = Card::default();
    assert_eq!(card.hovered(), None);
    let ticket = card.pointer(Some(History), Instant::now()).unwrap();
    assert_eq!((shown(&card), card.hovered()), (None, Some(History)));
    assert!(card.due(ticket));
    assert_eq!(card.hovered(), Some(History));
}

#[test]
fn a_key_or_a_press_ends_the_quick_switch() {
    let t = Instant::now();
    let ends: [fn(&mut Card); 2] = [Card::key, |card| card.press(None)];
    for end in ends {
        let mut card = hovered(History, t);
        card.pointer(None, t);
        end(&mut card);
        assert!(card.pointer(Some(Queries), t).is_some(), "it waits");
        assert_eq!(shown(&card), None);
    }
}

#[test]
fn a_press_beside_the_icons_hides_any_card_and_mutes_none() {
    let t = Instant::now();
    let mut card = hovered(History, t);
    card.press(None);
    assert_eq!(shown(&card), None);
    let again = card.pointer(Some(History), t).expect("no icon is muted");
    assert!(card.due(again));
    card.focused(Settings);
    card.press(None);
    assert_eq!(shown(&card), None);
}
