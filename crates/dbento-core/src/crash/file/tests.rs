use std::path::{Path, PathBuf};
use std::time::Duration;

use super::*;

fn report() -> Report {
    Report::new(ThreadKind::Main, Place::new("crates/a.rs", 1, 2))
}
fn earlier() -> Earlier {
    let place = Place::new("crates/b.rs", 3, 4);
    Earlier::new(ThreadKind::Background, place, Duration::from_millis(3))
}
fn names(n: usize) -> Vec<String> {
    (0..n).map(|i| format!("a::step_{i}")).collect()
}
/// Names as runs have them.
const RUN: &str = "18d5a0b1c2d3e4f5-1f-0";
const OTHER: &str = "18d5a0b1c2d3e4f5-1f-1";
fn at(dir: &Path, run: &str) -> PathBuf {
    dir.join(format!("{run}.json"))
}
fn file(dir: &Path) -> PathBuf {
    at(&dir.join("crashes"), RUN)
}

#[test]
fn a_report_comes_back_from_its_file() {
    let dir = tempfile::tempdir().unwrap();
    let r = report()
        .with_stack(names(5))
        .with_earlier(earlier().with_stack(names(2)));
    write(&dir.path().join("crashes"), RUN, &report()).unwrap();
    write(&dir.path().join("crashes"), RUN, &r).unwrap();
    assert_eq!(read(&file(dir.path())), Some(r));
    let left = std::fs::read_dir(dir.path().join("crashes")).unwrap();
    assert_eq!(left.count(), 1, "no temporary file stays");
}

#[cfg(unix)]
#[test]
fn a_report_is_for_this_user_only() {
    use std::os::unix::fs::PermissionsExt as _;
    let dir = tempfile::tempdir().unwrap();
    write(&dir.path().join("crashes"), RUN, &report()).unwrap();
    let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&dir.path().join("crashes")), 0o700);
    assert_eq!(mode(&file(dir.path())), 0o600);
}

#[test]
fn the_largest_report_fits_its_file() {
    let dir = tempfile::tempdir().unwrap();
    // Quotes double in JSON.
    let wide: Vec<String> = (0..64)
        .map(|_| format!("a::{}", "\"".repeat(200)))
        .collect();
    let r = report()
        .with_stack(wide.clone())
        .with_earlier(earlier().with_stack(wide));
    write(&dir.path().join("crashes"), RUN, &r).unwrap();
    assert!(std::fs::metadata(file(dir.path())).unwrap().len() <= 16 * 1024);
    assert!(read(&file(dir.path())).is_some());
}

#[test]
fn a_run_cannot_name_a_file_elsewhere() {
    let dir = tempfile::tempdir().unwrap();
    for run in ["", "../a", "a/b", "A", "a.b", &"a".repeat(65)] {
        let e = write(dir.path(), run, &report()).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::InvalidInput, "{run}");
    }
}

#[test]
fn only_a_name_that_a_run_makes_is_one() {
    let (nanos, pid, count) = ("f".repeat(32), "f".repeat(8), "f".repeat(16));
    let longest = format!("{nanos}-{pid}-{count}");
    for run in [RUN, OTHER, &longest] {
        assert!(valid_run(run), "{run}");
    }
    // Names other programs give their files, and near misses.
    let foreign = [
        "package",
        "a",
        "tsconfig-base",
        "2026-12-31",
        "20261231-12-31",
        "18d5a0b1c2d3e4f5",
        "18d5a0b1c2d3e4f5-1f",
        "18d5a0b1c2d3e4f5-1f-0-0",
        "18d5a0b1c2d3e4f5--0",
        "18d5a0b1c2d3e4f5-1f-",
        "18d5a0b1c2d3e4f5-1g-0",
        "18D5A0B1C2D3E4F5-1f-0",
        "18d5a0b1c2d3e4f5-123456789-0",
        "0b7e2c1a-5d1f-4c3e-9a77-1f2e3d4c5b6a",
    ];
    for run in foreign {
        assert!(!valid_run(run), "{run}");
    }
}

#[test]
fn a_changed_file_shows_nothing_but_what_a_report_may_say() {
    let dir = tempfile::tempdir().unwrap();
    let at = at(dir.path(), RUN);
    let put = |v: &serde_json::Value| std::fs::write(&at, v.to_string()).unwrap();
    let good = serde_json::json!({
        "version": "0.10.0", "os": "linux", "arch": "x86_64", "thread": "main",
        "place": { "file": "/home/canary/a.rs", "line": 1, "column": 2 },
        "stack": ["canary secret", "a::b", "a::\u{e9}canary"],
        "message": "canary",
    });
    put(&good);
    let text = read(&at).expect("a report").text();
    assert!(!text.contains("canary"), "{text}");
    assert!(
        text.contains("Where: (path left out):1:2 (main thread)"),
        "{text}"
    );
    assert!(
        text.contains("  (native code)\n  a::b\n  (native code)"),
        "{text}"
    );
    std::fs::write(&at, " ".repeat(17 * 1024) + &good.to_string()).unwrap();
    assert_eq!(read(&at), None, "too large");
    std::fs::write(&at, "{").unwrap();
    assert_eq!(read(&at), None);
    assert_eq!(read(&dir.path().join("none.json")), None);
    assert_eq!(read(dir.path()), None, "a folder");
}

#[test]
fn a_file_that_was_not_read_is_told_from_one_that_is_no_report() {
    let dir = tempfile::tempdir().unwrap();
    let at = at(dir.path(), RUN);
    for content in ["{".to_owned(), String::new(), " ".repeat(17 * 1024)] {
        std::fs::write(&at, content).unwrap();
        assert!(matches!(try_read(&at), Ok(None)));
    }
    let missing = try_read(&dir.path().join("none.json")).unwrap_err();
    assert_eq!(missing.kind(), io::ErrorKind::NotFound);
    let folder = try_read(dir.path()).unwrap_err();
    assert_ne!(folder.kind(), io::ErrorKind::NotFound);
    #[cfg(unix)]
    {
        let link = dir.path().join("link.json");
        std::os::unix::fs::symlink(&at, &link).unwrap();
        assert!(try_read(&link).is_err(), "a link");
    }
}

#[cfg(unix)]
#[test]
fn a_wider_folder_keeps_its_mode_and_the_report_stays_private() {
    use std::os::unix::fs::PermissionsExt as _;
    let dir = tempfile::tempdir().unwrap();
    let crashes = dir.path().join("crashes");
    std::fs::create_dir(&crashes).unwrap();
    std::fs::set_permissions(&crashes, std::fs::Permissions::from_mode(0o755)).unwrap();
    write(&crashes, RUN, &report()).unwrap();
    let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&crashes), 0o755);
    assert_eq!(mode(&file(dir.path())), 0o600);
}

#[test]
fn version_system_and_processor_are_checked_when_read_back() {
    let dir = tempfile::tempdir().unwrap();
    let at = at(dir.path(), RUN);
    let with = |key: &str, value: &str| {
        let mut v = serde_json::json!({
            "version": "0.10.0", "os": "linux", "arch": "x86_64", "thread": "main",
            "place": { "file": "crates/a.rs", "line": 1, "column": 2 },
        });
        v[key] = value.into();
        std::fs::write(&at, v.to_string()).unwrap();
        read(&at).map(|r| r.text())
    };
    let (longest, longer) = ("1".repeat(40), "1".repeat(41));
    let accepted: [(&str, &[&str]); 3] = [
        ("version", &["1", "1.0.0-rc.1+Ab9", &longest]),
        ("os", &["linux", "macos", "windows", "other"]),
        ("arch", &["x86_64", "aarch64", "other"]),
    ];
    for (key, values) in accepted {
        for value in values {
            let text = with(key, value).unwrap_or_else(|| panic!("{key} {value}"));
            assert!(text.contains(value), "{text}");
        }
    }
    let refused: [(&str, &[&str]); 4] = [
        (
            "version",
            &["", &longer, "1.0\ncanary", "1.0 canary", "1_0", "1.0\u{e9}"],
        ),
        ("os", &["", "canary", "linux canary", "Linux", "freebsd"]),
        ("arch", &["", "canary", "x86_64\ncanary", "x86", "riscv64"]),
        ("thread", &["", "canary"]),
    ];
    for (key, values) in refused {
        for value in values {
            assert_eq!(with(key, value), None, "{key} {value}");
        }
    }
}

#[test]
fn the_link_is_bounded_with_every_field_at_its_longest() {
    let dir = tempfile::tempdir().unwrap();
    let at = at(dir.path(), RUN);
    // A plus takes three bytes in a link.
    let file = format!("crates/{}.rs", "+".repeat(190));
    let place = serde_json::json!({ "file": file, "line": u32::MAX, "column": u32::MAX });
    let mut v = serde_json::json!({
        "version": "+".repeat(40), "os": "windows", "arch": "aarch64", "thread": "background",
        "place": place,
        "earlier": { "thread": "background", "place": place, "age_ms": u64::MAX },
    });
    for lines in [0, 1, 40] {
        let stack = vec!["<a::B>::c".repeat(15); lines];
        v["stack"] = stack.clone().into();
        v["earlier"]["stack"] = stack.into();
        std::fs::write(&at, v.to_string()).unwrap();
        let r = read(&at).expect("a report");
        let url = r.issue_url();
        assert!(url.len() <= 2000, "{} with {lines}", url.len());
        assert!(url.contains("&version=%2B%2B"), "{url}");
        assert_eq!(r.lines_cut(), 2 * lines, "no line of a stack fits");
    }
}

#[cfg(unix)]
#[test]
fn a_link_in_place_of_a_report_is_not_followed() {
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), RUN, &report()).unwrap();
    std::os::unix::fs::symlink(at(dir.path(), RUN), at(dir.path(), OTHER)).unwrap();
    assert_eq!(read(&at(dir.path(), OTHER)), None);
}
