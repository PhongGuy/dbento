//! The text of a `dbento.toml` with its logins withheld still reads as a workspace.
use dbento_workspace::{WITHHELD, Workspace, withheld_text};
use std::path::Path;

fn masked(text: &str) -> String {
    withheld_text(text).unwrap_or_else(|| panic!("not TOML: {text}"))
}

fn workspace(text: &str) -> Workspace {
    Workspace::from_text("/w".into(), Path::new("/w/dbento.toml"), text)
        .unwrap_or_else(|e| panic!("{text}: {e}"))
}

/// Postgres connection `a` with `rest` as its last lines.
fn pg(rest: &str) -> String {
    format!(
        "dbento = 1\n[connections.a]\nengine = \"postgres\"\nhost = \"h\"\ndatabase = \"d\"\nuser = \"u\"\n{rest}\n"
    )
}

fn mongo(uri: &str) -> String {
    format!("dbento = 1\n[connections.m]\nengine = \"mongodb\"\nuri = \"{uri}\"\n")
}

#[test]
fn a_jump_host_keeps_its_address() {
    let text = pg(
        "ssh = { host = \"s\", jump = [\"u:p@h:22\", \"ssh://u:p@h:22\", \"ssh://dev@h\", \"dev@[::1]:22\"] }",
    );
    let text = masked(&text);
    let ws = workspace(&text);
    let table: toml::Table = text.parse().unwrap();
    let jump = table["connections"]["a"]["ssh"]["jump"].as_array().unwrap();
    let jump: Vec<_> = jump.iter().filter_map(|hop| hop.as_str()).collect();
    assert_eq!(
        jump,
        [
            "(withheld)@h:22",
            "ssh://(withheld)@h:22",
            "ssh://dev@h",
            "dev@[::1]:22"
        ]
    );
    let hops = ws.declared("a").unwrap().ssh().unwrap().jump().unwrap();
    assert_eq!(hops[1].user(), Some(WITHHELD));
}

#[test]
fn a_uri_with_an_encoded_at_sign_still_validates() {
    let plain = masked(&mongo("mongodb://u%3Apw1%40x@h:27018/d?ssl=true"));
    workspace(&plain);
    assert!(
        plain.contains("mongodb://(withheld)@h:27018/d?ssl=true"),
        "{plain}"
    );
    // Without any plain `@` the login stands where the hosts do, so they go with it.
    let encoded = masked(&mongo("mongodb://u%3Apw1%40h:27018/d"));
    workspace(&encoded);
    assert!(
        encoded.contains(WITHHELD) && !encoded.contains("pw1"),
        "{encoded}"
    );
}

#[test]
fn masking_twice_changes_nothing() {
    let text = format!(
        "{}[connections.m]\nengine = \"mongodb\"\nuri = \"mongodb://u%3Apw1@h/d\"\n",
        pg(
            "settings = { application_name = \"password=pw1\", search_path = \"s\" }\nssh = { host = \"u:pw1@s\", user = \"u:pw1\", jump = [\"u:pw1@h\"] }\nai = { user = \"bot:pw1\", hidden = [\"t.c\"] }"
        )
    );
    let once = masked(&text);
    assert!(once.contains(WITHHELD) && !once.contains("pw1"), "{once}");
    assert!(
        once.contains("search_path = \"s\""),
        "each setting is judged alone: {once}"
    );
    assert_eq!(masked(&once), once);
}

#[test]
fn folders_and_colours_are_left_out() {
    let text = format!(
        "{}[folders.team]\ncolor = \"blue\"\n",
        pg("folder = \"team\"\ncolor = \"red\" # a note")
    );
    let text = masked(&text);
    for gone in ["folder", "team", "color", "blue", "red", "note"] {
        assert!(!text.contains(gone), "{gone}: {text}");
    }
    assert!(workspace(&text).declared("a").is_some());
}

#[test]
fn a_value_of_another_type_is_removed() {
    let text = masked(
        "dbento = 1\n[connections.a]\nengine = \"postgres\"\nhost = [\"u:pw1@h\"]\nuser = 7\nsettings = \"pw1\"\nssh = \"pw1\"\nai = { user = [\"b:pw1\"] }\n[connections]\nb = \"pw1\"\n",
    );
    assert!(!text.contains("pw1") && !text.contains('7'), "{text}");
    let table: toml::Table = text.parse().unwrap();
    let names: Vec<_> = table["connections"].as_table().unwrap().keys().collect();
    assert_eq!(names, ["a", "b"], "every name still counts");
}

#[test]
fn text_that_is_not_toml_gives_none() {
    assert_eq!(withheld_text("dbento = 1\n[connections.\n"), None);
}
