#![allow(clippy::unwrap_used, clippy::expect_used)]
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use super::*;

const NAME: &str = "20251218T120000Z-lite-abababababababab.jsonl";

fn at() -> SystemTime {
    UNIX_EPOCH + Duration::from_secs(1_766_059_200)
}

fn aged(path: &Path, hours: u64) {
    let f = std::fs::File::options().write(true).open(path).unwrap();
    f.set_modified(SystemTime::now() - Duration::from_secs(hours * 3600))
        .unwrap();
}

#[test]
fn names_carry_the_stamp_the_slug_and_the_random_part() {
    let (main, cut) = file_names(Path::new("/f"), "prod/eu db", "jsonl", at(), [0xab; 8]);
    assert_eq!(
        main,
        Path::new("/f/20251218T120000Z-prod_eu_db-abababababababab.jsonl")
    );
    assert_eq!(
        cut,
        Path::new("/f/20251218T120000Z-prod_eu_db-abababababababab-truncated.jsonl")
    );
    let (long, _) = file_names(Path::new("/f"), &"c".repeat(60), "csv", at(), [1; 8]);
    let name = long.file_name().unwrap().to_str().unwrap();
    assert_eq!(
        name,
        format!("20251218T120000Z-{}-0101010101010101.csv", "c".repeat(40))
    );
    for n in [
        NAME,
        "20251218T120000Z-a-b-c-abababababababab-truncated.csv",
        name,
    ] {
        assert!(is_export_name(n), "{n}");
    }
    let too_long = format!("20251218T120000Z-{}-abababababababab.csv", "c".repeat(41));
    for n in [
        ".dbento-export-x",
        "notes.txt",
        "20251218T120000Z--abababababababab.jsonl",
        "20251218T120000Z-a-ABABABABABABABAB.jsonl",
        "20251218T120000Z-a-abababababababab.json",
        "2025121xT120000Z-a-abababababababab.csv",
        "20251218T120000Z-a.b-abababababababab.csv",
        too_long.as_str(),
    ] {
        assert!(!is_export_name(n), "{n}");
    }
}

#[test]
fn the_default_folder_is_made_per_workspace_and_a_user_folder_must_exist() {
    let state = tempfile::tempdir().unwrap();
    let base = state.path().join("cache/dbento/mcp-exports");
    let root = Path::new("/tmp/ws");
    assert!(existing_default(&base, root).is_none(), "nothing made yet");
    let f = prepare(Some(base.as_path()), None, root).unwrap();
    assert_eq!(
        (f.path.clone(), f.place),
        (
            base.join(dbento_core::paths::mcp_export_key(root)),
            Place::Default
        )
    );
    assert_eq!(existing_default(&base, root), Some(f.path.clone()));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!((mode(&base), mode(&f.path)), (0o700, 0o700));
    }
    assert!(
        std::fs::read_dir(&f.path).unwrap().next().is_none(),
        "the probe is gone"
    );
    assert!(prepare(None, None, root).is_err(), "no folder configured");
    assert!(
        prepare(Some(base.as_path()), Some(Path::new("exports")), root).is_err(),
        "relative"
    );
    assert!(
        prepare(
            Some(base.as_path()),
            Some(state.path().join("missing").as_path()),
            root
        )
        .is_err(),
        "missing"
    );
    let mine = tempfile::tempdir().unwrap();
    // A user folder passes the same mode check as the default, and a temp dir may be 0755.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(mine.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    let u = prepare(Some(base.as_path()), Some(mine.path()), root).unwrap();
    assert_eq!((u.path.as_path(), u.place), (mine.path(), Place::User));
}

#[cfg(unix)]
#[test]
fn an_unsafe_folder_is_refused_and_never_repaired() {
    use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
    let state = tempfile::tempdir().unwrap();
    let open = state.path().join("open");
    std::fs::create_dir(&open).unwrap();
    std::fs::set_permissions(&open, std::fs::Permissions::from_mode(0o755)).unwrap();
    let refused = prepare(Some(open.as_path()), None, Path::new("/tmp/ws")).unwrap_err();
    assert!(refused.contains("chmod 700"), "{refused}");
    assert_eq!(
        std::fs::metadata(&open).unwrap().permissions().mode() & 0o777,
        0o755
    );
    let target = tempfile::tempdir().unwrap();
    let link = state.path().join("link");
    std::os::unix::fs::symlink(target.path(), &link).unwrap();
    assert!(prepare(Some(link.as_path()), None, Path::new("/tmp/ws")).is_err());
    assert!(
        prepare(
            Some(state.path().join("b").as_path()),
            Some(link.as_path()),
            Path::new("/tmp/ws")
        )
        .is_err(),
        "a user folder too"
    );
    let mine = tempfile::tempdir().unwrap();
    let uid = std::fs::metadata(mine.path()).unwrap().uid();
    assert!(check_owner(mine.path(), uid).is_ok());
    assert!(
        check_owner(mine.path(), uid.wrapping_add(1)).is_err(),
        "another owner"
    );
    assert!(
        std::fs::read_dir(mine.path()).unwrap().next().is_none(),
        "the probe is removed either way"
    );
}

#[test]
fn the_sweep_takes_only_old_exports_and_stale_temps_and_the_quota_counts_both() {
    let dir = tempfile::tempdir().unwrap();
    let write = |name: &str, len: usize, hours: u64| {
        let p = dir.path().join(name);
        std::fs::write(&p, vec![b'x'; len]).unwrap();
        if hours > 0 {
            aged(&p, hours);
        }
        p
    };
    let old = write("20250101T000000Z-lite-0123456789abcdef.jsonl", 10, 48);
    let young = write(NAME, 20, 1);
    let stale_temp = write(".dbento-export-aaaa", 30, 25);
    let live_temp = write(".dbento-export-bbbb", 40, 0);
    let stale_probe = write(".dbento-probe-0123456789abcdef", 0, 25);
    let foreign = write("notes.txt", 50, 100);
    assert_eq!(used_bytes(dir.path()), 10 + 20 + 30 + 40);
    #[cfg(unix)]
    let link = {
        let outside = tempfile::tempdir().unwrap();
        let target = outside.path().join("t");
        std::fs::write(&target, "keep").unwrap();
        aged(&target, 100);
        let link = dir
            .path()
            .join("20250101T000000Z-lite-fedcba9876543210.csv");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        (outside, target, link)
    };
    sweep(
        dir.path(),
        Duration::from_secs(24 * 3600),
        SystemTime::now(),
    );
    assert!(!old.exists() && !stale_temp.exists() && !stale_probe.exists());
    assert!(young.exists() && live_temp.exists() && foreign.exists());
    #[cfg(unix)]
    {
        let (_outside, target, link) = link;
        assert!(
            link.symlink_metadata().is_ok() && target.exists(),
            "symlinks are never touched"
        );
    }
    assert_eq!(used_bytes(dir.path()), 20 + 40);
}

#[test]
fn a_temporary_file_stays_as_long_as_an_export_and_a_day_at_least() {
    let dir = tempfile::tempdir().unwrap();
    let write = |name: &str, hours| {
        let path = dir.path().join(name);
        std::fs::write(&path, "x").unwrap();
        aged(&path, hours);
        path
    };
    let hours = |n: u64| Duration::from_secs(n * 3600);
    let temp = write(".dbento-export-0123456789abcdef", 30);
    let probe = write(".dbento-probe-0123456789abcdef", 30);
    sweep(dir.path(), hours(168), SystemTime::now());
    assert!(temp.exists(), "it may be a finished export");
    assert!(!probe.exists(), "a probe holds nothing");
    aged(&temp, 20);
    sweep(dir.path(), hours(1), SystemTime::now());
    assert!(temp.exists(), "it may be in use");
    aged(&temp, 169);
    sweep(dir.path(), hours(168), SystemTime::now());
    assert!(!temp.exists());
}
