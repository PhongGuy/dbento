//! Every package registers exactly the extensions dbento-core lists: macOS and Linux all of
//! them, the Windows installer those that need no DuckDB, which its build lacks.
use std::collections::BTreeSet;

use dbento_core::ASSOCIATED_EXTENSIONS;

/// A committed file under crates/dbento-app/packaging.
fn packaging(name: &str) -> String {
    let path = xtask::workspace_root()
        .join("crates/dbento-app/packaging")
        .join(name);
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

/// The core list, without the DuckDB-only extensions unless `duckdb`.
fn extensions(duckdb: bool) -> BTreeSet<String> {
    ASSOCIATED_EXTENSIONS
        .iter()
        .filter(|e| duckdb || !e.needs_duckdb)
        .map(|e| e.extension.to_owned())
        .collect()
}

// One plist dict's keys paired with their values: a string's text, an array's strings.
fn plist_pairs(dict: roxmltree::Node<'_, '_>) -> Vec<(String, Vec<String>)> {
    let children: Vec<_> = dict
        .children()
        .filter(roxmltree::Node::is_element)
        .collect();
    children
        .chunks(2)
        .map(|pair| {
            let key = pair[0].text().unwrap_or_default().to_owned();
            let value = match pair[1].tag_name().name() {
                "array" => pair[1]
                    .children()
                    .filter(roxmltree::Node::is_element)
                    .map(|s| s.text().unwrap_or_default().to_owned())
                    .collect(),
                _ => vec![pair[1].text().unwrap_or_default().to_owned()],
            };
            (key, value)
        })
        .collect()
}

/// Each CFBundleDocumentTypes entry as (role, rank, extensions).
fn document_types() -> Vec<(String, String, Vec<String>)> {
    let text = packaging("macos-document-types.plist");
    let doc = roxmltree::Document::parse_with_options(
        &text,
        roxmltree::ParsingOptions {
            allow_dtd: true,
            ..Default::default()
        },
    )
    .expect("the plist is well-formed XML");
    let key = doc
        .descendants()
        .find(|n| n.has_tag_name("key") && n.text() == Some("CFBundleDocumentTypes"))
        .expect("the plist declares CFBundleDocumentTypes");
    let array = key
        .next_sibling_element()
        .expect("an array follows the key");
    array
        .children()
        .filter(|n| n.has_tag_name("dict"))
        .map(|dict| {
            let pairs = plist_pairs(dict);
            let one = |k: &str| {
                pairs
                    .iter()
                    .find(|(key, _)| key == k)
                    .map(|(_, v)| v.clone())
                    .unwrap_or_default()
            };
            let role = one("CFBundleTypeRole").concat();
            let rank = one("LSHandlerRank").concat();
            (role, rank, one("CFBundleTypeExtensions"))
        })
        .collect()
}

#[test]
fn the_mac_bundle_lists_every_extension_once() {
    let mut seen = Vec::new();
    for (_, _, exts) in document_types() {
        seen.extend(exts);
    }
    let set: BTreeSet<String> = seen.iter().cloned().collect();
    assert_eq!(
        seen.len(),
        set.len(),
        "an extension is listed twice: {seen:?}"
    );
    assert_eq!(set, extensions(true));
}

#[test]
fn the_mac_bundle_is_an_editor_that_never_owns_a_type() {
    let mut ranks = std::collections::BTreeMap::new();
    for (role, rank, exts) in document_types() {
        assert_eq!(role, "Editor", "{exts:?}");
        assert_ne!(rank, "Owner", "{exts:?}");
        for e in exts {
            ranks.insert(e, rank.clone());
        }
    }
    for (e, want) in [
        ("sqlite", "Default"),
        ("sqlite3", "Default"),
        ("duckdb", "Default"),
        ("db", "Alternate"),
        ("db3", "Alternate"),
        ("sql", "Alternate"),
    ] {
        assert_eq!(ranks.get(e).map(String::as_str), Some(want), "{e}");
    }
}
