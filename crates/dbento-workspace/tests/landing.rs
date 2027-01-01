//! Replacing a file at a chosen path: what is refused, and what the new file keeps.
use dbento_workspace::{LandError, Landing, Over, refuse_database};
use std::fs;
use std::io::Write as _;
use std::path::Path;

const LITE: &[u8] = b"SQLite format 3\0 and pages";
const DUCK: &[u8] = b"checksumDUCK and blocks";
const EVERY: [Over; 3] = [Over::Nothing, Over::Writable, Over::Anything];

/// A folder holding `files`.
fn folder(files: &[(&str, &[u8])]) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    for (name, bytes) in files {
        fs::write(dir.path().join(name), bytes).unwrap();
    }
    dir
}

fn names(dir: &Path) -> Vec<String> {
    let mut names: Vec<_> = fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

/// Writes "new" to `dest` in one go.
fn put(dest: &Path, over: Over) -> Result<(), LandError> {
    let landing = Landing::begin(dest, over, false)?;
    landing.file().write_all(b"new").unwrap();
    landing.land()
}

/// The error's variant, without its fields.
fn kind(e: &LandError) -> String {
    let text = format!("{e:?}");
    text.split([' ', '{']).next().unwrap().to_owned()
}

fn said(result: Result<(), LandError>) -> String {
    result.map_or_else(|e| kind(&e), |()| "landed".to_owned())
}

#[test]
fn a_database_and_its_working_files_are_never_replaced() {
    type Files = &'static [(&'static str, &'static [u8])];
    let cases: [(&str, Files, &str); 17] = [
        ("shop.db", &[("shop.db", LITE)], "Database"),
        ("notes.csv", &[("notes.csv", LITE)], "Database"),
        ("shop.duckdb", &[("shop.duckdb", DUCK)], "Database"),
        ("new.db", &[("new.db", b"")], "EmptyDatabase"),
        ("NEW.SQLite3", &[("NEW.SQLite3", b"")], "EmptyDatabase"),
        ("new.db3", &[("new.db3", b"")], "EmptyDatabase"),
        ("new.sqlite", &[("new.sqlite", b"")], "EmptyDatabase"),
        ("new.duckdb", &[("new.duckdb", b"")], "EmptyDatabase"),
        ("app", &[("app", b""), ("app-journal", b"j")], "InUse"),
        ("app", &[("app", b"x"), ("app-wal", b"w")], "InUse"),
        ("app", &[("app", b"x"), ("app-shm", b"s")], "InUse"),
        ("app", &[("app", b"x"), ("app.wal", b"w")], "InUse"),
        (
            "x.db-wal",
            &[("x.db", LITE), ("x.db-wal", b"w")],
            "DatabasePart",
        ),
        ("x.db-shm", &[("x.db", LITE)], "DatabasePart"),
        ("x.db-JOURNAL", &[("x.db", LITE)], "DatabasePart"),
        ("x.duckdb.wal", &[("x.duckdb", DUCK)], "DatabasePart"),
        // A creation under way: the pages are still in the journal.
        (
            "app-journal",
            &[("app", b""), ("app-journal", b"j")],
            "DatabasePart",
        ),
    ];
    for (dest, files, expected) in cases {
        let dir = folder(files);
        let dest = dir.path().join(dest);
        let before = names(dir.path());
        for over in EVERY {
            assert_eq!(said(put(&dest, over)), expected, "{dest:?} {over:?}");
        }
        assert_eq!(said(refuse_database(&dest)), expected, "{dest:?} delete");
        assert_eq!(names(dir.path()), before, "{dest:?}: nothing made or left");
        for (name, bytes) in files {
            assert_eq!(&fs::read(dir.path().join(name)).unwrap(), bytes, "{name}");
        }
    }
}

#[test]
fn a_name_that_only_looks_like_a_database_is_written() {
    type Files = &'static [(&'static str, &'static [u8])];
    let cases: [(&str, Files); 8] = [
        ("notes.wal", &[("notes.wal", b"old")]),
        ("notes.wal", &[("notes", b"text"), ("notes.wal", b"old")]),
        ("-wal", &[]),
        (".wal", &[]),
        ("new.db", &[]),
        (
            "gone.db",
            &[("gone.db-wal", b"w"), ("gone.db-journal", b"j")],
        ),
        ("text.db", &[("text.db", b"plain text")]),
        ("empty.csv", &[("empty.csv", b"")]),
    ];
    for (dest, files) in cases {
        let dir = folder(files);
        let dest = dir.path().join(dest);
        refuse_database(&dest).unwrap();
        put(&dest, Over::Writable).unwrap();
        assert_eq!(fs::read(&dest).unwrap(), b"new", "{dest:?}");
    }
}

#[test]
fn a_folder_named_like_a_database_or_its_working_file_is_neither() {
    let dir = folder(&[("notes", b"old")]);
    fs::create_dir(dir.path().join("notes.wal")).unwrap();
    fs::create_dir(dir.path().join("x.db")).unwrap();
    for name in ["notes", "x.db-wal"] {
        let dest = dir.path().join(name);
        assert_eq!(said(put(&dest, Over::Writable)), "landed", "{name}");
        assert_eq!(fs::read(&dest).unwrap(), b"new", "{name}");
    }
}

#[test]
fn the_messages_name_the_file_and_what_to_do() {
    let dir = folder(&[
        ("shop.db", LITE),
        ("a.csv", b"x"),
        ("a.csv-wal", b"w"),
        ("new.db", b""),
    ]);
    let says = |name: &str| {
        put(&dir.path().join(name), Over::Anything)
            .unwrap_err()
            .to_string()
    };
    assert_eq!(
        says("shop.db"),
        "shop.db is a database file; choose another name"
    );
    assert_eq!(
        says("new.db"),
        "new.db is empty and may be a new database; choose another name"
    );
    assert_eq!(
        says("shop.db-wal"),
        "shop.db-wal belongs to the database shop.db; choose another name"
    );
    assert_eq!(
        says("a.csv"),
        "a.csv has a database's working file beside it (a.csv-wal) and may be in use; choose \
         another name"
    );
}

#[test]
fn an_existing_file_is_replaced_only_when_asked() {
    let dir = folder(&[("a.csv", b"old")]);
    let dest = dir.path().join("a.csv");
    assert_eq!(said(put(&dest, Over::Nothing)), "Exists");
    assert_eq!(fs::read(&dest).unwrap(), b"old");
    put(&dest, Over::Writable).unwrap();
    assert_eq!(fs::read(&dest).unwrap(), b"new");
    assert_eq!(names(dir.path()), ["a.csv"]);
}

#[test]
fn a_file_that_appears_meanwhile_is_kept_when_the_file_must_be_new() {
    let dir = folder(&[]);
    let dest = dir.path().join("a.csv");
    let landing = Landing::begin(&dest, Over::Nothing, false).unwrap();
    fs::write(&dest, "theirs").unwrap();
    assert_eq!(said(landing.land()), "Exists");
    assert_eq!(fs::read(&dest).unwrap(), b"theirs");
    assert_eq!(names(dir.path()), ["a.csv"], "no temporary file is left");
}

#[test]
fn the_old_file_can_be_moved_aside_first_and_a_new_one_in_its_place_is_kept() {
    for meanwhile in [None, Some("typed")] {
        let dir = folder(&[("a.csv", b"old")]);
        let away = tempfile::tempdir_in(dir.path().parent().unwrap()).unwrap();
        let (dest, aside) = (dir.path().join("a.csv"), away.path().join("a.csv"));
        let mut landing = Landing::begin_unfollowed(&dest, Over::Writable).unwrap();
        landing.file().write_all(b"new").unwrap();
        assert!(landing.move_aside(&aside).unwrap());
        assert_eq!(
            names(dir.path()).len(),
            1,
            "only the temporary file is there"
        );
        assert_eq!(fs::read(&aside).unwrap(), b"old");
        if let Some(text) = meanwhile {
            fs::write(&dest, text).unwrap();
            assert_eq!(said(landing.land()), "Exists");
            assert_eq!(fs::read_to_string(&dest).unwrap(), text);
        } else {
            landing.land().unwrap();
            assert_eq!(fs::read(&dest).unwrap(), b"new");
        }
        assert_eq!(names(dir.path()), ["a.csv"]);
    }
}

#[test]
fn a_file_that_is_gone_or_became_a_database_is_not_moved_aside() {
    let dir = folder(&[("a.csv", b"old")]);
    let (dest, aside) = (dir.path().join("a.csv"), dir.path().join("aside"));
    let mut landing = Landing::begin_unfollowed(&dest, Over::Writable).unwrap();
    fs::write(&dest, LITE).unwrap();
    let got = landing.move_aside(&aside).map(drop);
    assert_eq!(said(got), "Database");
    assert_eq!(fs::read(&dest).unwrap(), LITE);
    fs::remove_file(&dest).unwrap();
    assert!(!landing.move_aside(&aside).unwrap(), "nothing was there");
    assert!(!aside.exists());
    landing.land().unwrap();
}

#[test]
fn a_target_that_becomes_a_database_meanwhile_is_kept() {
    for begin in [
        (|p| Landing::begin(p, Over::Anything, false)) as fn(&Path) -> _,
        |p| Landing::begin_unfollowed(p, Over::Anything),
    ] {
        let dir = folder(&[("a.csv", b"old")]);
        let dest = dir.path().join("a.csv");
        let landing = begin(&dest).unwrap();
        fs::write(&dest, LITE).unwrap();
        assert_eq!(said(landing.land()), "Database");
        assert_eq!(fs::read(&dest).unwrap(), LITE);
        assert_eq!(names(dir.path()), ["a.csv"], "no temporary file is left");
    }
}

#[test]
fn a_missing_target_that_a_database_with_a_journal_takes_meanwhile_is_kept() {
    let dir = folder(&[("a-journal", b"j")]);
    let dest = dir.path().join("a");
    let landing = Landing::begin(&dest, Over::Anything, false).unwrap();
    fs::write(&dest, "").unwrap();
    assert_eq!(said(landing.land()), "InUse");
}

#[test]
fn landing_elsewhere_checks_that_name_too() {
    let dir = folder(&[("cut.csv", LITE)]);
    let at = |n: &str| dir.path().join(n);
    let landing = Landing::begin(&at("a.csv"), Over::Writable, false).unwrap();
    assert_eq!(said(landing.land_at(&at("cut.csv"))), "Database");
    let landing = Landing::begin(&at("a.csv"), Over::Nothing, false).unwrap();
    landing.file().write_all(b"new").unwrap();
    landing.land_at(&at("other.csv")).unwrap();
    assert_eq!(names(dir.path()), ["cut.csv", "other.csv"]);
}

#[test]
fn the_temporary_file_sits_beside_the_target_and_goes_when_dropped() {
    let dir = folder(&[]);
    let landing = Landing::begin(&dir.path().join("a.csv"), Over::Nothing, false).unwrap();
    assert_eq!(landing.folder(), dir.path());
    let temp = landing.temp_path().to_owned();
    assert_eq!(temp.parent(), Some(dir.path()));
    let name = temp.file_name().unwrap().to_str().unwrap();
    let random = name.strip_prefix(".dbento-export-").unwrap();
    // A longer name would be too long in a folder where this one just fits.
    assert_eq!(random.len(), 6, "{name}");
    drop(landing);
    assert_eq!(names(dir.path()), [""; 0]);
}

#[test]
fn a_name_that_ends_as_a_folder_is_refused_before_the_work_starts() {
    let dir = folder(&[("old.csv", b"old")]);
    for end in ["new.csv/", "new.csv/.", "new.csv/..", "old.csv/"] {
        for over in EVERY {
            let dest = dir.path().join(end);
            let e = Landing::begin(&dest, over, false).unwrap_err();
            assert_eq!(kind(&e), "FolderName", "{end}");
        }
    }
    let e = Landing::begin(&dir.path().join("new.csv/"), Over::Nothing, false).unwrap_err();
    assert_eq!(
        e.to_string(),
        "new.csv/ names a folder; leave out the slash, or add a file name"
    );
    let e = Landing::begin(&dir.path().join("./"), Over::Nothing, false).unwrap_err();
    assert_eq!(kind(&e), "NotAFile", "a folder that is there");
    assert_eq!(names(dir.path()), ["old.csv"]);
}

#[test]
fn a_folder_is_refused_and_a_missing_folder_is_named() {
    let dir = folder(&[]);
    fs::create_dir(dir.path().join("sub.csv")).unwrap();
    for over in EVERY {
        assert_eq!(said(put(&dir.path().join("sub.csv"), over)), "NotAFile");
    }
    let gone = dir.path().join("gone");
    let e = put(&gone.join("a.csv"), Over::Writable).unwrap_err();
    assert_eq!(kind(&e), "NoFolder");
    assert_eq!(
        e.to_string(),
        format!(
            "the folder `{}` does not exist; create it first, or choose another",
            gone.display()
        )
    );
}

/// A disk with `room` bytes left.
struct Disk<'a>(&'a fs::File, usize);

impl std::io::Write for Disk<'_> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if self.1 == 0 {
            return Err(std::io::ErrorKind::StorageFull.into());
        }
        let n = self.0.write(&buf[..buf.len().min(self.1)])?;
        self.1 -= n;
        Ok(n)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.0.flush()
    }
}

#[test]
fn a_disk_that_fills_halfway_leaves_the_old_file() {
    let dir = folder(&[("a.csv", b"old")]);
    let dest = dir.path().join("a.csv");
    let before = fs::metadata(&dest).unwrap().permissions();
    let landing = Landing::begin(&dest, Over::Writable, false).unwrap();
    let written = Disk(landing.file(), 5).write_all(b"new, and longer");
    assert_eq!(written.unwrap_err().kind(), std::io::ErrorKind::StorageFull);
    assert_eq!(fs::read(landing.temp_path()).unwrap(), b"new, ");
    drop(landing);
    assert_eq!(fs::read(&dest).unwrap(), b"old");
    assert_eq!(fs::metadata(&dest).unwrap().permissions(), before);
    assert_eq!(names(dir.path()), ["a.csv"]);
}

/// Two landings on `dest` at once, each writing its own long line; how each ended.
fn both(dest: &Path, over: Over) -> [String; 2] {
    let barrier = std::sync::Barrier::new(2);
    std::thread::scope(|s| {
        let run = |text: &'static str| {
            let barrier = &barrier;
            s.spawn(move || {
                let landing = Landing::begin(dest, over, false).unwrap();
                landing
                    .file()
                    .write_all(text.repeat(9000).as_bytes())
                    .unwrap();
                barrier.wait();
                match landing.land() {
                    // Windows may deny the rename while the other writer has the file open.
                    Err(LandError::Io { source, .. })
                        if cfg!(windows)
                            && source.kind() == std::io::ErrorKind::PermissionDenied =>
                    {
                        "denied".to_owned()
                    }
                    ended => said(ended),
                }
            })
        };
        [run("a"), run("b")].map(|t| t.join().unwrap())
    })
}

#[test]
fn two_landings_at_once_leave_one_whole_file() {
    // Many rounds, as each one meets at the renames in an order of its own.
    for _ in 0..50 {
        let dir = folder(&[("over.csv", b"old")]);
        let at = |n: &str| dir.path().join(n);
        let ends = both(&at("over.csv"), Over::Writable);
        let landed = |e: &String| e == "landed" || e == "denied";
        assert!(ends.iter().all(landed), "{ends:?}");
        assert!(ends.contains(&"landed".to_owned()), "{ends:?}");
        let mut ends = both(&at("new.csv"), Over::Nothing);
        ends.sort();
        assert!(
            ends == ["Exists", "landed"] || ends == ["denied", "landed"],
            "{ends:?}"
        );
        for name in ["over.csv", "new.csv"] {
            let text = fs::read_to_string(at(name)).unwrap();
            assert!(["a", "b"].iter().any(|t| text == t.repeat(9000)), "{name}");
        }
        assert_eq!(names(dir.path()), ["new.csv", "over.csv"]);
    }
}

#[cfg(unix)]
mod unix {
    use super::*;
    use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _, symlink};

    fn chmod(path: &Path, mode: u32) {
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    }

    fn mode(path: &Path) -> u32 {
        fs::metadata(path).unwrap().permissions().mode() & 0o7777
    }

    fn is_link(path: &Path) -> bool {
        fs::symlink_metadata(path).unwrap().is_symlink()
    }

    #[test]
    fn a_link_stays_and_its_target_is_written() {
        let dir = folder(&[]);
        let real = folder(&[("real.csv", b"old")]);
        let link = dir.path().join("link.csv");
        symlink(real.path().join("real.csv"), &link).unwrap();
        assert_eq!(said(put(&link, Over::Nothing)), "Exists");
        let landing = Landing::begin(&link, Over::Writable, false).unwrap();
        assert_eq!(landing.folder(), real.path().canonicalize().unwrap());
        landing.file().write_all(b"new").unwrap();
        landing.land().unwrap();
        assert!(is_link(&link));
        assert_eq!(fs::read(real.path().join("real.csv")).unwrap(), b"new");
        assert_eq!(names(real.path()), ["real.csv"]);
    }

    #[test]
    fn a_link_to_a_database_or_its_working_file_is_refused() {
        let dir = folder(&[("shop.db", LITE), ("shop.db-wal", b"w"), ("app", b"x")]);
        fs::write(dir.path().join("app-journal"), "j").unwrap();
        for (target, expected) in [
            ("shop.db", "Database"),
            ("shop.db-wal", "DatabasePart"),
            ("app", "InUse"),
        ] {
            let link = dir.path().join(format!("{target}.link"));
            symlink(target, &link).unwrap();
            assert_eq!(said(put(&link, Over::Anything)), expected, "{target}");
            assert_eq!(said(refuse_database(&link)), expected, "{target}");
        }
        // The name given counts as well as the one it leads to.
        let elsewhere = folder(&[("w", b"w")]);
        fs::remove_file(dir.path().join("shop.db-wal")).unwrap();
        let link = dir.path().join("shop.db-wal");
        symlink(elsewhere.path().join("w"), &link).unwrap();
        assert_eq!(said(put(&link, Over::Anything)), "DatabasePart");
    }

    #[test]
    fn both_names_of_a_linked_file_are_checked() {
        let real = folder(&[("app", b"x"), ("new.db", b"")]);
        let dir = folder(&[("link-journal", b"j")]);
        let at = |n: &str| dir.path().join(n);
        symlink(real.path().join("app"), at("link")).unwrap();
        assert_eq!(said(put(&at("link"), Over::Anything)), "InUse");
        symlink(real.path().join("new.db"), at("empty")).unwrap();
        assert_eq!(said(put(&at("empty"), Over::Anything)), "EmptyDatabase");
    }

    #[test]
    fn a_link_to_nothing_and_a_loop_are_errors() {
        let dir = folder(&[]);
        let at = |n: &str| dir.path().join(n);
        symlink("gone.csv", at("dangling")).unwrap();
        symlink("b", at("a")).unwrap();
        symlink("a", at("b")).unwrap();
        for over in EVERY {
            assert_eq!(said(put(&at("dangling"), over)), "BrokenLink");
            assert_eq!(said(put(&at("a"), over)), "Io");
        }
        assert_eq!(names(dir.path()), ["a", "b", "dangling"]);
    }

    #[test]
    fn an_unfollowed_link_is_replaced_and_its_target_left_alone() {
        let dir = folder(&[("shop.db", LITE)]);
        chmod(&dir.path().join("shop.db"), 0o600);
        for target in ["shop.db", "gone"] {
            let link = dir.path().join("link.sql");
            symlink(target, &link).unwrap();
            let landing = Landing::begin_unfollowed(&link, Over::Writable).unwrap();
            landing.file().write_all(b"new").unwrap();
            landing.land().unwrap();
            assert!(!is_link(&link), "{target}");
            assert_eq!(fs::read(&link).unwrap(), b"new");
            fs::write(dir.path().join("plain"), "").unwrap();
            let umask_mode = mode(&dir.path().join("plain"));
            assert_eq!(mode(&link), umask_mode, "{target}: no mode is borrowed");
            fs::remove_file(&link).unwrap();
        }
        assert_eq!(fs::read(dir.path().join("shop.db")).unwrap(), LITE);
        // The regular files of an unfollowed path get every check.
        let db = dir.path().join("shop.db");
        let refused = Landing::begin_unfollowed(&db, Over::Anything).unwrap_err();
        assert_eq!(kind(&refused), "Database");
        symlink("gone", dir.path().join("shop.db-wal")).unwrap();
        let wal = dir.path().join("shop.db-wal");
        let refused = Landing::begin_unfollowed(&wal, Over::Anything).unwrap_err();
        assert_eq!(kind(&refused), "DatabasePart");
    }

    #[test]
    fn a_replaced_file_keeps_its_mode_and_owner() {
        let dir = folder(&[("a.csv", b"old")]);
        let dest = dir.path().join("a.csv");
        for (had, keeps) in [
            (0o640, 0o640),
            (0o600, 0o600),
            (0o666, 0o666),
            (0o4755, 0o755),
        ] {
            chmod(&dest, had);
            let before = fs::metadata(&dest).unwrap();
            put(&dest, Over::Writable).unwrap();
            assert_eq!(mode(&dest), keeps, "{had:o}");
            let after = fs::metadata(&dest).unwrap();
            assert_eq!((after.uid(), after.gid()), (before.uid(), before.gid()));
        }
    }

    #[test]
    fn the_temporary_file_has_the_old_mode_while_it_is_written() {
        let dir = folder(&[("a.csv", b"old")]);
        let dest = dir.path().join("a.csv");
        chmod(&dest, 0o640);
        let landing = Landing::begin(&dest, Over::Writable, false).unwrap();
        assert_eq!(mode(landing.temp_path()), 0o640);
    }

    #[test]
    fn a_mode_changed_meanwhile_is_the_one_kept() {
        let dir = folder(&[("a.csv", b"old")]);
        let dest = dir.path().join("a.csv");
        chmod(&dest, 0o644);
        let landing = Landing::begin(&dest, Over::Writable, false).unwrap();
        chmod(&dest, 0o600);
        landing.land().unwrap();
        assert_eq!(mode(&dest), 0o600);
    }

    #[test]
    fn a_file_made_read_only_meanwhile_is_kept() {
        let dir = folder(&[("a.csv", b"old")]);
        let dest = dir.path().join("a.csv");
        let landing = Landing::begin(&dest, Over::Writable, false).unwrap();
        chmod(&dest, 0o444);
        assert_eq!(said(landing.land()), "ReadOnly");
        assert_eq!(fs::read(&dest).unwrap(), b"old");
    }

    #[test]
    fn a_file_in_another_group_stays_in_it() {
        let dir = folder(&[("a.csv", b"old")]);
        let dest = dir.path().join("a.csv");
        let own = fs::metadata(&dest).unwrap().gid();
        let ids = std::process::Command::new("id").arg("-G").output().unwrap();
        let ids = String::from_utf8(ids.stdout).unwrap();
        let mut others = ids.split_whitespace().map(|id| id.parse().unwrap());
        // A user in one group only has no file to test with.
        let Some(other) = others.find(|id| *id != own) else {
            println!("not run: this user is in no second group");
            return;
        };
        std::os::unix::fs::chown(&dest, None, Some(other)).unwrap();
        chmod(&dest, 0o660);
        let landing = Landing::begin(&dest, Over::Writable, false).unwrap();
        assert_eq!(fs::metadata(landing.temp_path()).unwrap().gid(), other);
        landing.land().unwrap();
        assert_eq!(fs::metadata(&dest).unwrap().gid(), other);
        assert_eq!(mode(&dest), 0o660);
    }

    #[test]
    fn a_private_file_is_owner_only_whatever_it_replaces() {
        let dir = folder(&[("a.csv", b"old")]);
        chmod(&dir.path().join("a.csv"), 0o644);
        for name in ["a.csv", "new.csv"] {
            let dest = dir.path().join(name);
            let landing = Landing::begin(&dest, Over::Writable, true).unwrap();
            assert_eq!(mode(landing.temp_path()), 0o600, "{name} while written");
            landing.land().unwrap();
            assert_eq!(mode(&dest), 0o600, "{name}");
        }
    }

    #[test]
    fn a_read_only_file_is_replaced_only_over_anything() {
        let dir = folder(&[("a.csv", b"old")]);
        let dest = dir.path().join("a.csv");
        chmod(&dest, 0o444);
        assert_eq!(said(put(&dest, Over::Nothing)), "Exists");
        assert_eq!(said(put(&dest, Over::Writable)), "ReadOnly");
        assert_eq!(fs::read(&dest).unwrap(), b"old");
        put(&dest, Over::Anything).unwrap();
        assert_eq!(
            (fs::read(&dest).unwrap(), mode(&dest)),
            (b"new".to_vec(), 0o444)
        );
    }

    #[test]
    fn a_file_that_cannot_be_read_is_not_replaced() {
        let dir = folder(&[("a.csv", b"old"), ("x.db", LITE)]);
        let at = |n: &str| dir.path().join(n);
        chmod(&at("a.csv"), 0o200);
        chmod(&at("x.db"), 0o000);
        assert!(
            fs::read(at("a.csv")).is_err(),
            "run this as a user, not root"
        );
        for name in ["a.csv", "x.db", "x.db-wal"] {
            let e = put(&at(name), Over::Anything).unwrap_err();
            let denied = std::io::ErrorKind::PermissionDenied;
            assert!(
                matches!(&e, LandError::Unchecked { source, .. } if source.kind() == denied),
                "{name}: {e:?}"
            );
        }
        let says = put(&at("x.db-wal"), Over::Anything)
            .unwrap_err()
            .to_string();
        assert!(
            says.contains(": x.db, the database it may belong to, cannot be read: "),
            "{says}"
        );
        assert_eq!(names(dir.path()), ["a.csv", "x.db"]);
    }

    #[test]
    fn a_folder_that_takes_no_file_is_refused_before_the_work_starts() {
        let dir = folder(&[]);
        let shut = dir.path().join("shut");
        let dest = shut.join("a.csv");
        fs::create_dir(&shut).unwrap();
        fs::write(&dest, "old").unwrap();
        chmod(&shut, 0o555);
        let probe = fs::write(shut.join("probe"), "");
        let result = Landing::begin(&dest, Over::Writable, false);
        chmod(&shut, 0o755);
        assert!(probe.is_err(), "run this as a user, not root");
        let e = result.unwrap_err();
        let denied = std::io::ErrorKind::PermissionDenied;
        assert!(
            matches!(&e, LandError::Folder { source, .. } if source.kind() == denied),
            "{e:?}"
        );
        let shown = shut.display();
        assert_eq!(
            e.to_string(),
            format!(
                "no file can be created in {shown}, so choose another folder: permission denied"
            )
        );
        assert_eq!(fs::read(&dest).unwrap(), b"old");
        assert_eq!(names(&shut), ["a.csv"]);
    }

    #[test]
    fn a_new_file_gets_the_mode_any_new_file_gets() {
        let dir = folder(&[("plain", b"")]);
        let dest = dir.path().join("a.csv");
        put(&dest, Over::Nothing).unwrap();
        assert_eq!(mode(&dest), mode(&dir.path().join("plain")));
    }

    #[test]
    fn a_pipe_and_a_device_are_refused_without_opening_them() {
        let dir = folder(&[]);
        let pipe = dir.path().join("pipe");
        let made = std::process::Command::new("mkfifo").arg(&pipe).status();
        assert!(made.unwrap().success(), "mkfifo");
        symlink("pipe", dir.path().join("link")).unwrap();
        let paths = [pipe, dir.path().join("link"), "/dev/null".into()];
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for path in paths {
                for over in EVERY {
                    tx.send(said(put(&path, over))).unwrap();
                }
                tx.send(said(refuse_database(&path))).unwrap();
            }
        });
        for _ in 0..12 {
            let said = rx.recv_timeout(std::time::Duration::from_secs(20));
            assert_eq!(said.expect("no open waits for a writer"), "NotAFile");
        }
    }

    #[test]
    fn a_name_that_is_not_utf8_is_checked_too() {
        use std::os::unix::ffi::OsStrExt as _;
        let dir = folder(&[]);
        let at = |n: &[u8]| dir.path().join(std::ffi::OsStr::from_bytes(n));
        // Some file systems take only UTF-8 names.
        if fs::write(at(b"\xff.db"), LITE).is_err() {
            return;
        }
        assert_eq!(
            said(put(&at(b"\xff.db-wal"), Over::Anything)),
            "DatabasePart"
        );
    }
}
