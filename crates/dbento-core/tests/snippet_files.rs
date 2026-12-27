//! Snippet files of a workspace: what loads, each limit, and every refusal.
use dbento_core::Engine;
use dbento_core::snippet::{
    SnippetFileError as E, SnippetOrigin, SnippetSyntaxError, WorkspaceSnippets,
};
use std::path::PathBuf;

const NONE: [(Option<&str>, &E); 0] = [];

struct Ws(tempfile::TempDir);

impl Ws {
    fn new(files: &[(&str, &str)]) -> Ws {
        let ws = Ws(tempfile::tempdir().unwrap());
        std::fs::create_dir(ws.at("")).unwrap();
        for (name, text) in files {
            ws.put(name, text.as_bytes());
        }
        ws
    }
    fn at(&self, name: &str) -> PathBuf {
        self.0.path().join("snippets").join(name)
    }
    fn put(&self, name: &str, bytes: &[u8]) {
        std::fs::write(self.at(name), bytes).unwrap();
    }
    fn load(&self) -> WorkspaceSnippets {
        WorkspaceSnippets::load(self.0.path())
    }
}
/// The bodies the workspace offers for `word` on `engine`.
fn bodies(loaded: &WorkspaceSnippets, engine: Engine, word: &str) -> Vec<String> {
    let offers = loaded.set().offers(engine, word, true);
    let files = offers
        .iter()
        .filter(|s| s.origin() == SnippetOrigin::Workspace);
    files.map(|s| s.body().text().to_owned()).collect()
}
fn problems(loaded: &WorkspaceSnippets) -> Vec<(Option<&str>, &E)> {
    let all = loaded.problems().iter();
    all.map(|p| (p.file(), p.error())).collect()
}
/// The one problem of a folder holding `name` with `bytes`; a good file beside it still loads.
fn refusal(name: &str, bytes: &[u8]) -> E {
    let ws = Ws::new(&[("good.sql", "fine")]);
    ws.put(name, bytes);
    let loaded = ws.load();
    assert_eq!(bodies(&loaded, Engine::Sqlite, "good"), ["fine"], "{name}");
    let [problem] = loaded.problems() else {
        panic!("{name}: {:?}", loaded.problems());
    };
    assert_eq!(problem.file(), Some(name), "the file is named");
    problem.error().clone()
}

#[test]
fn a_workspace_without_the_folder_has_the_built_ins_and_no_problem() {
    let dir = tempfile::tempdir().unwrap();
    let loaded = WorkspaceSnippets::load(dir.path());
    assert!(loaded.problems().is_empty());
    assert_eq!(loaded.set().offers(Engine::Sqlite, "selw", true).len(), 1);
    assert!(
        !dir.path().join("snippets").exists(),
        "a load makes nothing"
    );
}

#[test]
fn a_name_says_the_word_and_the_engine() {
    let ws = Ws::new(&[
        ("rec.sql", "all"),
        ("rec.Postgres.SQL", "pg"),
        ("notes.txt", "x"),
        ("rec.sql~", "x"),
        (".rec.sql", "x"),
        (".#rec.sql", "x"),
        ("ab.sql", "short"),
    ]);
    let long = "a".repeat(32);
    ws.put(&format!("{long}.sql"), b"long");
    let loaded = ws.load();
    assert_eq!(problems(&loaded), NONE);
    assert_eq!(bodies(&loaded, Engine::Postgres, "rec"), ["pg"]);
    assert_eq!(bodies(&loaded, Engine::Mysql, "rec"), ["all"]);
    assert_eq!(bodies(&loaded, Engine::Mysql, "ab"), ["short"]);
    assert_eq!(bodies(&loaded, Engine::Mysql, &long), ["long"]);
    for engine in [
        Engine::Postgres,
        Engine::Sqlite,
        Engine::Libsql,
        Engine::Mysql,
        Engine::Mssql,
        Engine::Duckdb,
    ] {
        let ws = Ws::new(&[]);
        ws.put(&format!("one.{}.sql", engine.name()), b"x");
        assert_eq!(bodies(&ws.load(), engine, "one"), ["x"], "{engine:?}");
    }
}

#[test]
fn bad_names_are_refused() {
    let long = format!("{}.sql", "a".repeat(33));
    for name in [
        "a.sql",
        "1ab.sql",
        "_ab.sql",
        "a-b.sql",
        "a b.sql",
        "ab .sql",
        "é2.sql",
        "ab..sql",
        "a.postgres.sql",
        &long,
    ] {
        assert_eq!(refusal(name, b"x"), E::BadName, "{name}");
    }
    let unknown = |engine: &str, suggestion| E::UnknownEngine {
        engine: engine.to_owned(),
        suggestion,
    };
    for (name, want) in [
        ("ab.oracle.sql", unknown("oracle", None)),
        ("ab.x.postgres.sql", unknown("x.postgres", None)),
        ("ab.MariaDB.sql", unknown("MariaDB", Some("mysql"))),
        ("ab.sqlserver.sql", unknown("sqlserver", Some("mssql"))),
        ("ab.turso.sql", unknown("turso", Some("libsql"))),
        (
            "ab.redis.sql",
            E::NotSqlEngine {
                engine: Engine::Redis,
            },
        ),
        (
            "ab.valkey.sql",
            E::NotSqlEngine {
                engine: Engine::Redis,
            },
        ),
        (
            "ab.surrealdb.sql",
            E::NotSqlEngine {
                engine: Engine::Surrealdb,
            },
        ),
    ] {
        assert_eq!(refusal(name, b"x"), want, "{name}");
    }
}

// Windows itself cannot make these files.
#[cfg(not(windows))]
#[test]
fn names_windows_reserves_are_refused_everywhere() {
    for name in ["con.sql", "NUL.sql", "com1.postgres.sql", "Lpt9.sql"] {
        assert_eq!(refusal(name, b"x"), E::DeviceName, "{name}");
    }
}

#[cfg(target_os = "linux")]
#[test]
fn files_that_differ_only_in_case_are_all_refused() {
    let ws = Ws::new(&[
        ("rec.sql", "a"),
        ("Rec.sql", "b"),
        ("rec.postgres.sql", "c"),
        ("rec.Postgres.sql", "d"),
        ("rec.sqlite.sql", "e"),
    ]);
    let loaded = ws.load();
    let same = |file, other: &str| (file, other.to_owned());
    let found: Vec<_> = loaded
        .problems()
        .iter()
        .map(|p| {
            let E::SameName { other } = p.error() else {
                panic!("{p}")
            };
            (p.file().unwrap(), other.clone())
        })
        .collect();
    assert_eq!(
        found,
        [
            same("Rec.sql", "rec.sql"),
            same("rec.Postgres.sql", "rec.postgres.sql"),
            same("rec.postgres.sql", "rec.Postgres.sql"),
            same("rec.sql", "Rec.sql"),
        ]
    );
    assert_eq!(bodies(&loaded, Engine::Sqlite, "rec"), ["e"]);
    assert!(bodies(&loaded, Engine::Postgres, "rec").is_empty());
}

#[test]
fn forty_eight_files_load_and_forty_nine_do_not() {
    let ws = Ws::new(&[]);
    for n in 0..48 {
        ws.put(&format!("s{n:02}.sql"), b"x");
    }
    let loaded = ws.load();
    assert_eq!(problems(&loaded), NONE);
    assert_eq!(bodies(&loaded, Engine::Sqlite, "s").len(), 48);
    // A file that would be refused counts too: names are counted before they are judged.
    ws.put("-.sql", b"x");
    let loaded = ws.load();
    assert_eq!(problems(&loaded), [(None, &E::TooMany)]);
    assert!(bodies(&loaded, Engine::Sqlite, "s").is_empty());
    assert_eq!(loaded.set().offers(Engine::Sqlite, "selw", true).len(), 1);
}

#[test]
fn a_thousand_entries_load_and_one_more_does_not() {
    let ws = Ws::new(&[("rec.sql", "x")]);
    for n in 0..999 {
        ws.put(&format!("{n}.txt"), b"");
    }
    assert_eq!(problems(&ws.load()), NONE);
    ws.put("last.txt", b"");
    assert_eq!(problems(&ws.load()), [(None, &E::TooMany)]);
}

#[test]
fn a_hostile_name_is_escaped_and_cut() {
    let ws = Ws::new(&[]);
    ws.put("de\u{202e}lw.sql", b"x");
    assert_eq!(
        problems(&ws.load()),
        [(Some(r"de\u{202e}lw.sql"), &E::BadName)]
    );
    let ws = Ws::new(&[]);
    ws.put(&format!("{}.sql", "-".repeat(200)), b"x");
    let loaded = ws.load();
    let shown = loaded.problems()[0].file().unwrap();
    assert_eq!(shown.chars().count(), 80);
    assert!(shown.ends_with('\u{2026}'), "{shown}");
    let ws = Ws::new(&[]);
    ws.put(&format!("ab.{}.sql", "\u{202e}".repeat(60)), b"x");
    let text = ws.load().problems()[0].to_string();
    assert!(!text.contains('\u{202e}'), "the engine word is escaped too");
}

#[cfg(unix)]
#[test]
fn line_ends_in_a_name_are_escaped() {
    let ws = Ws::new(&[]);
    ws.put("a\nb\t\r\nc.sql", b"x");
    assert_eq!(
        problems(&ws.load()),
        [(Some(r"a\u{a}b\u{9}\u{d}\u{a}c.sql"), &E::BadName)]
    );
}

#[cfg(target_os = "linux")]
#[test]
fn a_name_that_is_not_utf8_is_refused() {
    use std::os::unix::ffi::OsStrExt as _;
    let ws = Ws::new(&[]);
    let name = std::ffi::OsStr::from_bytes(b"ab\xff.sql");
    std::fs::write(ws.at("").join(name), "x").unwrap();
    assert_eq!(
        problems(&ws.load()),
        [(Some("ab\u{fffd}.sql"), &E::BadName)]
    );
}

#[test]
fn a_file_holds_at_most_sixteen_kib() {
    let ws = Ws::new(&[]);
    ws.put("big.sql", &[b'x'; 16 * 1024]);
    let loaded = ws.load();
    assert_eq!(bodies(&loaded, Engine::Sqlite, "big")[0].len(), 16 * 1024);
    assert_eq!(refusal("big.sql", &[b'x'; 16 * 1024 + 1]), E::TooBig);
    // A byte order mark is dropped from the text, but its three bytes count.
    let marked = |len| [b"\xef\xbb\xbf".as_slice(), &vec![b'x'; len]].concat();
    ws.put("big.sql", &marked(16381));
    let loaded = ws.load();
    assert_eq!(problems(&loaded), NONE);
    assert_eq!(bodies(&loaded, Engine::Sqlite, "big")[0].len(), 16381);
    assert_eq!(refusal("big.sql", &marked(16382)), E::TooBig);
}

#[test]
fn a_mark_and_foreign_line_ends_are_taken_off() {
    for (source, want) in [
        ("\u{feff}SELECT 1\n", "SELECT 1"),
        ("a\r\nb\r\n", "a\nb"),
        ("a\r\r\nb", "a\nb"),
        ("a -- c\rb", "a -- c\nb"),
        ("a\tb", "a\tb"),
    ] {
        let loaded = Ws::new(&[("rec.sql", source)]).load();
        assert_eq!(bodies(&loaded, Engine::Sqlite, "rec"), [want], "{source:?}");
    }
}

#[test]
fn bad_contents_are_refused_with_their_place_and_never_quoted() {
    let hidden = |ch, line, column| E::Hidden { ch, line, column };
    let unclosed = SnippetSyntaxError::Unclosed { line: 2, column: 1 };
    for (bytes, want) in [
        (&b""[..], E::Syntax(SnippetSyntaxError::Empty)),
        (b"\r\n\n", E::Syntax(SnippetSyntaxError::Empty)),
        (b"hunter2\r\n${1", E::Syntax(unclosed)),
        (b"hunter2\xff", E::NotUtf8),
        (
            "hunter2\r\n  \u{202e}x".as_bytes(),
            hidden('\u{202e}', 2, 3),
        ),
        ("é\u{a0}hunter2".as_bytes(), hidden('\u{a0}', 1, 2)),
        ("\u{feff}\u{feff}x".as_bytes(), hidden('\u{feff}', 1, 1)),
        (b"x\0", hidden('\0', 1, 2)),
        // The hidden character is named even when the body is malformed too.
        ("${1\u{200b}".as_bytes(), hidden('\u{200b}', 1, 4)),
    ] {
        let found = refusal("bad.sql", bytes);
        assert_eq!(found, want, "{bytes:?}");
        assert!(!found.to_string().contains("hunter2"), "{found}");
    }
}

#[test]
fn the_folder_and_its_files_must_be_real() {
    let ws = Ws::new(&[("good.sql", "fine")]);
    std::fs::create_dir(ws.at("dir.sql")).unwrap();
    let loaded = ws.load();
    assert_eq!(problems(&loaded), [(Some("dir.sql"), &E::NotAFile)]);
    assert_eq!(bodies(&loaded, Engine::Sqlite, "good"), ["fine"]);
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("snippets"), "x").unwrap();
    let loaded = WorkspaceSnippets::load(dir.path());
    assert_eq!(problems(&loaded), [(None, &E::NotAFolder)]);
}

#[cfg(unix)]
#[test]
fn links_are_refused_for_the_folder_and_for_a_file() {
    use std::os::unix::fs::symlink;
    let ws = Ws::new(&[("good.sql", "fine")]);
    let secret = ws.0.path().join("secret");
    std::fs::write(&secret, "hunter2").unwrap();
    symlink(&secret, ws.at("link.sql")).unwrap();
    symlink("nowhere", ws.at("dead.sql")).unwrap();
    let want = [
        (Some("dead.sql"), &E::NotAFile),
        (Some("link.sql"), &E::NotAFile),
    ];
    assert_eq!(problems(&ws.load()), want);
    let dir = tempfile::tempdir().unwrap();
    symlink(ws.at(""), dir.path().join("snippets")).unwrap();
    let loaded = WorkspaceSnippets::load(dir.path());
    assert_eq!(problems(&loaded), [(None, &E::NotAFolder)]);
    assert!(bodies(&loaded, Engine::Sqlite, "good").is_empty());
}

// A junction needs no rights to make, unlike a symbolic link.
#[cfg(windows)]
#[test]
fn a_junction_in_place_of_the_folder_is_refused() {
    let ws = Ws::new(&[("good.sql", "fine")]);
    let dir = tempfile::tempdir().unwrap();
    let made = std::process::Command::new("cmd")
        .args(["/C", "mklink", "/J"])
        .arg(dir.path().join("snippets"))
        .arg(ws.0.path().join("snippets"))
        .status();
    assert!(made.unwrap().success(), "mklink");
    let loaded = WorkspaceSnippets::load(dir.path());
    assert_eq!(problems(&loaded), [(None, &E::NotAFolder)]);
}

#[cfg(unix)]
#[test]
fn a_fifo_is_refused_without_waiting_for_it() {
    let ws = Ws::new(&[]);
    let made = std::process::Command::new("mkfifo")
        .arg(ws.at("pipe.sql"))
        .status();
    assert!(made.unwrap().success(), "mkfifo");
    let (tx, rx) = std::sync::mpsc::channel();
    let dir = ws.0.path().to_owned();
    std::thread::spawn(move || tx.send(WorkspaceSnippets::load(&dir)));
    let loaded = rx.recv_timeout(std::time::Duration::from_secs(10));
    let loaded = loaded.expect("the load never waits");
    assert_eq!(problems(&loaded), [(Some("pipe.sql"), &E::NotAFile)]);
}

#[cfg(unix)]
#[test]
fn what_cannot_be_read_is_reported() {
    use std::os::unix::fs::PermissionsExt as _;
    let mode = |at: PathBuf, bits| {
        std::fs::set_permissions(at, std::fs::Permissions::from_mode(bits)).unwrap();
    };
    let ws = Ws::new(&[("good.sql", "fine"), ("shut.sql", "x")]);
    mode(ws.at("shut.sql"), 0o000);
    // Root reads anything, so there is nothing to see.
    if std::fs::read(ws.at("shut.sql")).is_ok() {
        return;
    }
    let loaded = ws.load();
    let [p] = loaded.problems() else {
        panic!("{:?}", loaded.problems())
    };
    assert!(matches!(p.error(), E::Unreadable { .. }), "{p}");
    assert_eq!(p.file(), Some("shut.sql"));
    assert_eq!(bodies(&loaded, Engine::Sqlite, "good"), ["fine"]);
    mode(ws.at(""), 0o000);
    let loaded = ws.load();
    mode(ws.at(""), 0o755);
    let [p] = loaded.problems() else {
        panic!("{:?}", loaded.problems())
    };
    assert!(matches!(p.error(), E::Unreadable { .. }), "{p}");
    assert_eq!(p.file(), None);
}

#[test]
fn the_lines_a_person_reads() {
    let line = |name: &str, bytes: &[u8]| {
        let ws = Ws::new(&[]);
        ws.put(name, bytes);
        ws.load().problems()[0].to_string()
    };
    assert_eq!(
        line("ab.mariadb.sql", b"x"),
        "snippets/ab.mariadb.sql is not offered: `mariadb` is not an engine snippets can name; write `mysql`"
    );
    assert_eq!(
        line("ab.redis.sql", b"x"),
        "snippets/ab.redis.sql is not offered: there are no snippets for redis"
    );
    assert_eq!(
        line("ab.sql", "\u{202e}".as_bytes()),
        "snippets/ab.sql is not offered: line 1, column 1: hidden character U+202E"
    );
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("snippets"), "x").unwrap();
    assert_eq!(
        WorkspaceSnippets::load(dir.path()).problems()[0].to_string(),
        "snippets/ was not loaded: it is a link or not a folder"
    );
}

/// The example in the format document is a file that loads, and the limits it names are ours.
#[test]
fn format_md_shows_a_snippet_that_loads() {
    let raw = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../dbento-workspace/FORMAT.md"
    ))
    .unwrap()
    .replace("\r\n", "\n");
    let (_, rest) = raw.split_once("\n## The `snippets/` folder\n").unwrap();
    let (section, _) = rest.split_once("\n## ").unwrap();
    let (_, example) = section.split_once("```sql\n").unwrap();
    let (example, _) = example.split_once("```").unwrap();
    let loaded = Ws::new(&[("recent.postgres.sql", example)]).load();
    assert_eq!(problems(&loaded), NONE);
    let offers = loaded.set().offers(Engine::Postgres, "recent", true);
    assert_eq!(offers[0].body().stops().len(), 5, "four stops and the end");
    for limit in ["48 `.sql` files", "1,000 entries", "16 KiB", "2 to 32"] {
        assert!(section.contains(limit), "{limit}");
    }
}
