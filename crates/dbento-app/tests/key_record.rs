//! The recorder's pure key rules: which strokes record, and the string each is stored as.
use dbento_app::key_record::{
    Rejection, Verdict, context_split, context_split_ids, key_string, verdict,
};
use dbento_app::{keymap, user_keymap};
use gpui_kit::{Keystroke, Modifiers, OperatingSystem};

const LINUX: OperatingSystem = OperatingSystem::Linux;

fn k(s: &str) -> Keystroke {
    Keystroke::parse_with_os(s, LINUX).unwrap()
}
fn with_char(s: &str, c: &str) -> Keystroke {
    let mut k = k(s);
    k.key_char = Some(c.into());
    k
}
fn cmd(key: &str) -> Keystroke {
    Keystroke {
        modifiers: Modifiers {
            platform: true,
            ..Default::default()
        },
        key: key.into(),
        key_char: None,
    }
}

#[test]
fn the_host_primary_is_written_as_secondary() {
    assert_eq!(key_string(&[k("ctrl-s")], LINUX), Ok("secondary-s".into()));
    assert_eq!(
        key_string(&[k("ctrl-s")], OperatingSystem::Windows),
        Ok("secondary-s".into())
    );
    assert_eq!(
        key_string(&[cmd("s")], OperatingSystem::Mac),
        Ok("secondary-s".into())
    );
    assert_eq!(
        key_string(&[k("ctrl-s")], OperatingSystem::Mac),
        Ok("ctrl-s".into())
    );
    assert_eq!(key_string(&[cmd("s")], LINUX), Ok("super-s".into()));
    assert_eq!(
        key_string(&[k("ctrl-alt-shift-x")], LINUX),
        Ok("secondary-alt-shift-x".into())
    );
}

#[test]
fn two_strokes_make_a_chord() {
    assert_eq!(
        key_string(&[k("ctrl-k"), k("ctrl-o")], LINUX),
        Ok("secondary-k secondary-o".into())
    );
}

// The platform sets key_char for Alt+letter and shifted symbols; the parser never does.
#[test]
fn key_char_is_left_out_of_the_round_trip() {
    assert_eq!(
        key_string(&[with_char("ctrl-shift-!", "!")], LINUX),
        Ok("secondary-shift-!".into())
    );
    assert_eq!(
        key_string(&[with_char("alt-s", "ß")], LINUX),
        Ok("alt-s".into())
    );
}

#[test]
fn a_stroke_that_does_not_parse_back_is_refused() {
    // An upper-case key without Shift parses back as Shift plus the lower-case key.
    let odd = Keystroke {
        modifiers: Modifiers::control(),
        key: "A".into(),
        key_char: None,
    };
    assert_eq!(key_string(&[odd], LINUX), Err(Rejection::CantRecord));
    assert_eq!(key_string(&[], LINUX), Err(Rejection::CantRecord));
}

#[test]
fn every_written_string_loads_without_problems() {
    for strokes in [
        vec![k("ctrl-s")],
        vec![k("f5")],
        vec![k("delete")],
        vec![k("ctrl-k"), k("ctrl-o")],
        vec![with_char("ctrl-shift-!", "!")],
        vec![k("ctrl--")],
    ] {
        let s = key_string(&strokes, keymap::HOST_OS).unwrap();
        let text = serde_json::json!({ "tabs.new": [s] }).to_string();
        let parsed = user_keymap::parse(&text).unwrap();
        assert!(parsed.problems.is_empty(), "{s}: {:?}", parsed.problems);
        assert_eq!(parsed.overrides.get("tabs.new"), Some(&[s.clone()][..]));
    }
}

#[test]
fn bare_printable_shift_printable_and_tab_are_rejected() {
    for s in [
        "a",
        "shift-a",
        "1",
        "shift-1",
        "tab",
        "shift-tab",
        "space",
        "backspace",
    ] {
        assert_eq!(
            verdict(&k(s)),
            Verdict::Reject(Rejection::NeedsModifier),
            "{s}"
        );
    }
}

#[test]
fn verdicts_for_named_keys_escape_enter_and_modifiers() {
    for s in [
        "f5",
        "f12",
        "delete",
        "insert",
        "home",
        "end",
        "pageup",
        "pagedown",
        "up",
        "left",
        "shift-f5",
        "ctrl-a",
        "alt-a",
        "super-a",
        "ctrl-enter",
        "ctrl-escape",
        "ctrl-tab",
    ] {
        assert_eq!(verdict(&k(s)), Verdict::Take, "{s}");
    }
    assert_eq!(verdict(&k("escape")), Verdict::Cancel);
    assert_eq!(verdict(&k("enter")), Verdict::Save);
    assert_eq!(verdict(&k("control")), Verdict::Ignore);
    assert_eq!(verdict(&k("shift")), Verdict::Ignore);
}

#[test]
fn rejection_messages_use_the_host_names() {
    assert_eq!(Rejection::NeedsModifier.message(LINUX), "Add Ctrl or Alt");
    assert_eq!(
        Rejection::NeedsModifier.message(OperatingSystem::Mac),
        "Add Ctrl, Alt or Cmd"
    );
    assert_eq!(
        Rejection::CantRecord.message(LINUX),
        "That key can't be recorded"
    );
}

#[test]
fn only_record_commit_field_binds_different_keys_per_context() {
    let split: Vec<&str> = keymap::command_ids()
        .into_iter()
        .filter(|id| context_split(id))
        .collect();
    assert_eq!(split, ["record.commit_field"]);
    assert!(!context_split("query.format"));
    assert!(!context_split("nope.x"));
}

#[test]
fn the_split_set_agrees_with_the_per_id_check() {
    let all = context_split_ids();
    for id in keymap::command_ids() {
        assert_eq!(all.contains(id), context_split(id), "{id}");
    }
}
