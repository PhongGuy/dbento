//! Renames found between a stored connection list and today's, neither showing a login.
use std::path::Path;

use dbento_core::{RenameMatch, SecretRename, Workspace, closed_renames};
use dbento_testkit::{canary_fields, canary_toml, holds_canary};
use dbento_workspace::{WITHHELD, login_field_keys, withheld_text};

/// A port nothing here dials.
const PORT: u16 = 9;

fn text(body: &str) -> String {
    format!("dbento = 1\n{body}")
}

fn ws(body: &str) -> Workspace {
    let text = text(body);
    Workspace::from_text("/w".into(), Path::new("/w/dbento.toml"), &text)
        .unwrap_or_else(|e| panic!("{text}: {e}"))
}

/// Postgres connection `name` on host `h` as `user` reading `db`, with `extra` lines.
fn pg(name: &str, user: &str, db: &str, extra: &str) -> String {
    format!(
        "[connections.{name}]\nengine = \"postgres\"\nhost = \"h\"\ndatabase = \"{db}\"\nuser = \"{user}\"\n{extra}\n"
    )
}

fn renames(old: &str, new: &str) -> Vec<SecretRename> {
    closed_renames(&text(old), &ws(new))
        .expect("the stored list reads")
        .renames
}

/// Each pair as (from, to), in the order returned.
fn names(renames: &[SecretRename]) -> Vec<(&str, &str)> {
    renames
        .iter()
        .map(|r| (r.from.as_str(), r.to.as_str()))
        .collect()
}

#[test]
fn every_judged_key_is_withheld_and_still_validates() {
    let fields = canary_fields(PORT);
    for key in login_field_keys() {
        let field = fields
            .iter()
            .find(|f| f.key == key)
            .unwrap_or_else(|| panic!("no canary holds {key}"));
        let masked = withheld_text(&text(&format!("[connections.c]\n{}\n", field.body))).unwrap();
        assert!(!holds_canary(&masked), "{key}: {masked}");
        // A folder says nothing about a session, so it is left out instead.
        assert_eq!(
            masked.contains(WITHHELD),
            key != "folder",
            "{key}: {masked}"
        );
        let read = Workspace::from_text("/w".into(), Path::new("/w/dbento.toml"), &masked);
        assert!(read.is_ok(), "{key}: {:?}: {masked}", read.err());
    }
    let all = withheld_text(&canary_toml(PORT)).unwrap();
    assert!(!holds_canary(&all), "{all}");
}

#[test]
fn two_withheld_users_pair_as_withheld() {
    let found = closed_renames(
        &text(&pg("a", "u:p", "d", "")),
        &ws(&pg("b", "v:q", "d", "")),
    );
    let found = found.unwrap();
    assert_eq!(names(&found.renames), [("a", "b")]);
    let r = &found.renames[0];
    assert_eq!(r.matched, RenameMatch::Withheld { login: true });
    assert!(r.changed.is_empty() && r.password, "{r:?}");
    assert_eq!(r.from_target, "(withheld)@h:5432/d");
    assert_eq!(found.old.declared("a").unwrap().user(), Some(WITHHELD));
}

#[test]
fn an_unflagged_rename_is_exact_as_before() {
    let found = renames(
        &pg("a", "u", "d", ""),
        &pg("b", "u", "d", "color = \"red\"\nfolder = \"team\""),
    );
    assert_eq!(names(&found), [("a", "b")]);
    assert_eq!(found[0].matched, RenameMatch::Exact);
}

#[test]
fn a_corrected_field_does_not_pair_as_withheld() {
    let ssh = |user: &str| format!("ssh = {{ host = \"s\", user = \"{user}\" }}");
    let found = renames(
        &pg("a", "u", "d", &ssh("u:p")),
        &pg("b", "u", "d", &ssh("dev")),
    );
    assert_eq!(names(&found), [("a", "b")]);
    assert_eq!(found[0].matched, RenameMatch::SameLogin);
    assert_eq!(found[0].changed, ["ssh"]);
}

#[test]
fn login_is_true_only_for_a_key_in_the_pin() {
    let ssh = |rest: &str| pg("NAME", "u", "d", &format!("ssh = {{ {rest} }}"));
    let extra = |line: &str| pg("NAME", "u", "d", line);
    let on = |host: &str| extra("").replace("\"h\"", &format!("\"{host}\""));
    let mongo = "[connections.NAME]\nengine = \"mongodb\"\nuri = \"mongodb://u%3Ap@h/d\"\n";
    let cases = [
        ("user", pg("NAME", "u:p", "d", ""), true),
        ("host", on("u:p@h"), true),
        ("uri", mongo.to_owned(), true),
        ("ssh.host", ssh("host = \"u:p@s\""), true),
        ("ssh.user", ssh("host = \"s\", user = \"u:p\""), false),
        ("ssh.jump", ssh("host = \"s\", jump = [\"u:p@h\"]"), false),
        ("ai.user", extra("ai = { user = \"b:p\" }"), false),
        (
            "settings",
            extra("settings = { application_name = \"password=p\" }"),
            false,
        ),
    ];
    for (key, body, login) in cases {
        let found = renames(&body.replace("NAME", "a"), &body.replace("NAME", "b"));
        let matched: Vec<_> = found.iter().map(|r| &r.matched).collect();
        assert_eq!(matched, [&RenameMatch::Withheld { login }], "{key}");
    }
}

#[test]
fn a_visible_change_is_listed_beside_withheld() {
    let found = renames(&pg("a", "u:p", "d", ""), &pg("b", "u:p", "e", ""));
    assert_eq!(names(&found), [("a", "b")]);
    assert_eq!(found[0].matched, RenameMatch::Withheld { login: true });
    assert_eq!(found[0].changed, ["database"]);
}

#[test]
fn an_ambiguous_withheld_group_comes_back_whole() {
    let two = |a: &str, b: &str| format!("{}{}", pg(a, "u:p", "d", ""), pg(b, "v:q", "d", ""));
    let found = renames(&two("a", "b"), &two("c", "e"));
    assert_eq!(
        names(&found),
        [("a", "c"), ("a", "e"), ("b", "c"), ("b", "e")]
    );
    assert!(
        found
            .iter()
            .all(|r| r.matched == RenameMatch::Withheld { login: true })
    );
}

#[test]
fn any_other_ambiguous_group_is_dropped() {
    let plain = format!("{}{}", pg("a", "u", "d", ""), pg("b", "u", "d", ""));
    assert!(renames(&plain, &pg("c", "u", "d", "")).is_empty());
    // `a` pairs with `c` as withheld and `b` by its login alone.
    let flagged = "settings = { application_name = \"password=p\" }";
    let mixed = format!("{}{}", pg("a", "u", "d", flagged), pg("b", "u", "d", ""));
    assert!(renames(&mixed, &pg("c", "u", "d", flagged)).is_empty());
}

#[test]
fn a_connection_that_does_not_validate_still_counts_by_name() {
    let unread = "[connections.b]\nengine = \"tomorrow\"\n";
    let old = format!("{}{unread}{}", pg("a", "u", "d", ""), pg("c", "w", "d", ""));
    // `b` was there before, so `a` did not become it.
    let new = format!("{}{}", pg("b", "u", "d", ""), pg("e", "w", "d", ""));
    assert_eq!(names(&renames(&old, &new)), [("c", "e")]);
}

#[test]
fn a_list_that_cannot_be_read_gives_none() {
    let new = ws(&pg("b", "u", "d", ""));
    for bad in ["", "dbento = 2\n", "dbento = 1\n[connections.\n"] {
        assert!(closed_renames(bad, &new).is_none(), "{bad:?}");
    }
}

/// Old and new lists of `n` connections that look alike once masked, all of them renamed.
fn look_alikes(n: usize) -> (String, String) {
    let list = |prefix: &str| {
        (0..n)
            .map(|i| pg(&format!("{prefix}{i:02}"), &format!("u{i}:p"), "d", ""))
            .collect::<String>()
    };
    (list("a"), list("b"))
}

#[test]
fn a_group_over_the_cap_is_left_out_and_named() {
    let found = |n: usize| {
        let (old, new) = look_alikes(n);
        let elsewhere = |name: &str| pg(name, "u", "elsewhere", "").replace("\"h\"", "\"h2\"");
        closed_renames(
            &text(&format!("{old}{}", elsewhere("x"))),
            &ws(&format!("{new}{}", elsewhere("y"))),
        )
        .unwrap()
    };
    let largest = found(10);
    assert_eq!(largest.renames.len(), 101);
    assert!(largest.crowded.is_empty());
    let over = found(11);
    assert_eq!(names(&over.renames), [("x", "y")], "the others still pair");
    let old: Vec<String> = (0..11).map(|i| format!("a{i:02}")).collect();
    assert_eq!(over.crowded, old);
}
