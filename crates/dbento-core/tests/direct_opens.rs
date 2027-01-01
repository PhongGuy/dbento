//! The places where the product's own code names one of [`OPENS`], and why each may.
//!
//! It counts those names per file, so it sees no alias, and no open inside a dependency, such as
//! `pem_file_iter(cert_path)` in postgres.rs, which reads a certificate the config names.
//!
//! On Unix, closing a file drops this process's locks on it, a SQLite or DuckDB session's too.
//! So a path that may be such a session's file is read through `file_look::Look`, and an engine
//! opens one under an `EngineHold`.
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

const CRATES: [&str; 5] = [
    "dbento-app",
    "dbento-cli",
    "dbento-core",
    "dbento-mcp",
    "dbento-workspace",
];

const OPENS: [&str; 12] = [
    "File::open",
    "File::create",
    "File::create_new",
    "File::options",
    "OpenOptions::new",
    "fs::read",
    "fs::read_to_string",
    "fs::write",
    "fs::copy",
    "tokio::fs",
    "Connection::open",
    "Connection::open_with_flags",
];

const STATE: &str = "Dbento's own state file";
const LOCK: &str = "Dbento's own lock file";
const TOML: &str = "a workspace's dbento.toml";
const KEY: &str = "a certificate or key the config names";
const SSH: &str = "an SSH config, key or known_hosts file";
const SOURCE: &str = "another client's settings file, at a fixed name";
const UPDATE: &str = "an update's own file";
const HELD: &str = "the engine's own open, under a hold";

/// Each file with direct opens, how many, and why none of them can cost a session its locks.
const ALLOWED: &[(&str, usize, &str)] = &[
    (
        "dbento-app/src/bench.rs",
        2,
        "the bench's config and report",
    ),
    ("dbento-app/src/drafts.rs", 2, STATE),
    ("dbento-app/src/file_lock.rs", 2, LOCK),
    ("dbento-app/src/keymap.rs", 1, STATE),
    ("dbento-app/src/persist.rs", 1, STATE),
    ("dbento-app/src/session_share.rs", 1, STATE),
    (
        "dbento-app/src/team.rs",
        1,
        "Dbento's own saved copy of a conflict",
    ),
    ("dbento-app/src/user_keymap.rs", 2, STATE),
    ("dbento-app/src/workspace_reload.rs", 1, TOML),
    (
        "dbento-cli/src/main.rs",
        1,
        "the script of `run`, read before it connects",
    ),
    ("dbento-core/src/ai_policy.rs", 2, STATE),
    ("dbento-core/src/approval.rs", 4, STATE),
    ("dbento-core/src/approval/key.rs", 1, STATE),
    (
        "dbento-core/src/bin/dbento-test-bridge.rs",
        1,
        "a test helper with no session",
    ),
    ("dbento-core/src/ca.rs", 1, KEY),
    ("dbento-core/src/crash/file.rs", 2, STATE),
    ("dbento-core/src/duckdb/registry.rs", 1, HELD),
    ("dbento-core/src/env_targets.rs", 2, STATE),
    ("dbento-core/src/file_open.rs", 1, HELD),
    (
        "dbento-core/src/git/clone.rs",
        3,
        "a new clone's .gitignore and git exclude file",
    ),
    (
        "dbento-core/src/git/commit.rs",
        3,
        "git's own index file, copied to a new folder, and a list of paths in a new file",
    ),
    (
        "dbento-core/src/git/land.rs",
        2,
        "a new copy in a new folder of the git dir, and the folder that holds those",
    ),
    (
        "dbento-core/src/git/left_out.rs",
        6,
        "the exclude file in the git dir, the user's global one, a .gitignore, and a new file in a new folder",
    ),
    ("dbento-core/src/git/lock.rs", 1, LOCK),
    (
        "dbento-core/src/git/private.rs",
        4,
        "the note in the git dir, its new copy and the folder, and a list of paths in a new file",
    ),
    (
        "dbento-core/src/git/rules.rs",
        3,
        "a .gitignore, and new files in a new folder",
    ),
    ("dbento-core/src/history.rs", 1, STATE),
    ("dbento-core/src/import/beekeeper/crypto.rs", 1, SOURCE),
    ("dbento-core/src/import/beekeeper/db.rs", 1, HELD),
    ("dbento-core/src/import/datagrip/xml.rs", 1, SOURCE),
    ("dbento-core/src/import/dbeaver/credentials.rs", 1, SOURCE),
    ("dbento-core/src/import/dbeaver/project.rs", 1, SOURCE),
    (
        "dbento-core/src/import/plan.rs",
        2,
        "dbento.toml and query files that are new",
    ),
    ("dbento-core/src/postgres.rs", 1, KEY),
    (
        "dbento-core/src/s3/download.rs",
        1,
        "a download's own temporary file",
    ),
    ("dbento-core/src/secrets.rs", 1, KEY),
    ("dbento-core/src/sqlite.rs", 1, HELD),
    ("dbento-core/src/ssh/auth.rs", 1, SSH),
    ("dbento-core/src/ssh/config_read.rs", 1, SSH),
    ("dbento-core/src/ssh/known_hosts.rs", 2, SSH),
    ("dbento-core/src/ssh/link.rs", 1, SSH),
    (
        "dbento-core/src/team/conflicts.rs",
        7,
        "Dbento's own files of a saved conflict",
    ),
    (
        "dbento-core/src/team/settle.rs",
        1,
        "a saved copy, over a path checked for a database",
    ),
    ("dbento-core/src/team/team_file.rs", 2, STATE),
    ("dbento-core/src/update/bundle.rs", 2, UPDATE),
    ("dbento-core/src/update/fetch.rs", 1, UPDATE),
    ("dbento-core/src/update/staged.rs", 1, UPDATE),
    (
        "dbento-core/src/update/sweep.rs",
        1,
        "the folder the app is in",
    ),
    (
        "dbento-core/src/update/work.rs",
        1,
        "the folder the app is in",
    ),
    (
        "dbento-core/src/write.rs",
        3,
        "dbento.toml, its new text and its folder",
    ),
    ("dbento-mcp/src/export/folder.rs", 1, "a new probe file"),
    (
        "dbento-workspace/src/file_look.rs",
        2,
        "the look on Windows, where a close drops no lock",
    ),
    (
        "dbento-workspace/src/file_look/table.rs",
        1,
        "the look on Unix, which keeps what it opens",
    ),
    (
        "dbento-workspace/src/landing.rs",
        1,
        "a landing's own new temporary file",
    ),
    (
        "dbento-workspace/src/temp_records.rs",
        3,
        "Dbento's own records of temporary files, and their folder",
    ),
    (
        "dbento-workspace/src/workspace.rs",
        3,
        "dbento.toml and the folder of a saved script",
    ),
];

#[test]
fn every_direct_open_is_listed_with_its_reason() {
    let found: Vec<(String, usize)> = product_code(&CRATES)
        .into_iter()
        .map(|(path, text)| (path, opens_in(&text)))
        .filter(|(_, n)| *n > 0)
        .collect();
    let listed: Vec<_> = ALLOWED
        .iter()
        .map(|(path, n, _)| ((*path).to_owned(), *n))
        .collect();
    let new: Vec<_> = found.iter().filter(|f| !listed.contains(f)).collect();
    let gone: Vec<_> = listed.iter().filter(|l| !found.contains(l)).collect();
    assert!(
        new.is_empty() && gone.is_empty(),
        "found but not listed: {new:#?}\nlisted but not found: {gone:#?}\n\
         Closing a file drops a SQLite or DuckDB session's locks on it. Read a path that may be \
         a database with file_look::Look; list an open that never is one, with the reason."
    );
}

/// Every source file of `crates` as its path below `crates/` and its text, both in path order and
/// without comments or anything only a test build has.
pub(crate) fn product_code(crates: &[&str]) -> Vec<(String, String)> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let mut code = BTreeMap::new();
    let mut tests = BTreeSet::new();
    for name in crates {
        read_sources(&root.join(name).join("src"), &mut code, &mut tests);
    }
    code.into_iter()
        .filter(|(path, _)| !is_test_file(path, &tests))
        .map(|(path, text)| (shown(&path, root), text))
        .collect()
}

fn shown(path: &Path, root: &Path) -> String {
    let parts = path.strip_prefix(root).unwrap().components();
    let parts: Vec<_> = parts.map(|c| c.as_os_str().to_string_lossy()).collect();
    parts.join("/")
}

/// Reads every `.rs` file below `dir` without its tests into `code`; `tests` gets the module
/// paths that only a test build has.
fn read_sources(dir: &Path, code: &mut BTreeMap<PathBuf, String>, tests: &mut BTreeSet<PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            read_sources(&path, code, tests);
        } else if path.extension().is_some_and(|e| e == "rs") {
            let stem = path.file_stem().unwrap().to_str().unwrap();
            let modules = match stem {
                "lib" | "main" | "mod" => dir.to_owned(),
                _ => dir.join(stem),
            };
            let (text, names) = without_tests(&std::fs::read_to_string(&path).unwrap());
            tests.extend(names.iter().map(|n| modules.join(n)));
            code.insert(path, text);
        }
    }
}

fn is_test_file(path: &Path, tests: &BTreeSet<PathBuf>) -> bool {
    let module = path.with_extension("");
    module.ancestors().any(|m| tests.contains(m))
}

/// `text` without comments and the items only a test build has, and the names of the modules
/// among those. It leans on rustfmt: an item ends on a line indented like its first.
fn without_tests(text: &str) -> (String, Vec<String>) {
    let indent = |line: &str| line.len() - line.trim_start().len();
    let (mut code, mut names) = (String::new(), Vec::new());
    let mut lines = text.lines();
    while let Some(line) = lines.next() {
        let start = line.trim_start();
        if start.starts_with("//") {
            continue;
        }
        if !start.starts_with("#[cfg(test)]") && !start.starts_with("#[cfg(all(test,") {
            code.push_str(line);
            code.push('\n');
            continue;
        }
        let first = lines
            .find(|l| !l.trim_start().starts_with(['#', '/']))
            .expect("a test-only item");
        let name = first
            .split_once("mod ")
            .and_then(|(_, n)| n.strip_suffix(';'));
        names.extend(name.map(str::to_owned));
        let ends = |l: &str| {
            let at_item = !l.trim().is_empty() && indent(l) == indent(first);
            at_item && (l.trim_start().starts_with('}') || l.ends_with([';', ',', '}']))
        };
        assert!(ends(first) || lines.any(ends), "no end of {first:?}");
    }
    (code, names)
}

/// How many times `text` names one of [`OPENS`] as whole words.
fn opens_in(text: &str) -> usize {
    let word = |c: Option<char>| c.is_some_and(|c| c.is_alphanumeric() || c == '_');
    OPENS
        .iter()
        .flat_map(|open| text.match_indices(open))
        .filter(|(at, open)| {
            let before = text.get(..*at).and_then(|t| t.chars().next_back());
            let after = text.get(at + open.len()..).and_then(|t| t.chars().next());
            !word(before) && !word(after)
        })
        .count()
}

#[test]
fn the_scan_skips_tests_and_comments_only() {
    let text = "// File::open(a)\n\
                use std::fs::{self, File};\n\
                #[cfg(test)]\n\
                mod fake;\n\
                #[cfg(all(test, unix))]\n\
                #[allow(dead_code)]\n\
                fn helper(\n    a: u8,\n) {\n    fs::read(a);\n}\n\
                fn real() {\n    File::open(a);\n    fs::read_dir(a);\n    OutputFile::create(a);\n\
                \x20   items.map(fs::read_to_string);\n}\n\
                #[cfg(test)]\n\
                mod tests {\n    fn a() {\n        fs::copy(a, b);\n    }\n}\n\
                fn last() {\n    tokio::fs::write(a);\n}\n";
    let (code, names) = without_tests(text);
    assert_eq!(names, ["fake"]);
    assert!(
        !code.contains("helper") && code.contains("fn last"),
        "{code}"
    );
    // tokio's write counts as both a tokio::fs and an fs::write.
    assert_eq!(opens_in(&code), 4, "{code}");
}
