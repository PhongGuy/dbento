use super::{KeptTemp, KeptWhy, Record, Step, Swept, System, TempRecords};
use crate::{LandError, Landing, Over};
use std::cell::{Cell, RefCell};
use std::fs::{self, File, Metadata, TryLockError};
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::{Duration, SystemTime};

const SECOND: Duration = Duration::from_secs(1);
const DAY: Duration = Duration::from_secs(24 * 60 * 60);
const RECORD: &str = "0123456789abcDEF.rec";
const TEMP: &str = ".dbento-export-0123456789abcDEF";

type OnStep = Box<dyn Fn(Step, &Path) -> io::Result<()>>;

thread_local! {
    static ON_STEP: RefCell<Option<OnStep>> = const { RefCell::new(None) };
}

/// Called by the product's own code as each step starts; an error makes the step fail.
pub(crate) fn step(step: Step, path: &Path) -> io::Result<()> {
    ON_STEP.with_borrow(|on_step| on_step.as_ref().map_or(Ok(()), |f| f(step, path)))
}

/// Lands `landing` with `f` called at each step.
fn land_watched(
    landing: Landing,
    f: impl Fn(Step, &Path) -> io::Result<()> + 'static,
) -> Result<(), LandError> {
    ON_STEP.set(Some(Box::new(f)));
    let landed = landing.land();
    ON_STEP.set(None);
    landed
}

/// A records folder and, beside it, a folder of the user's.
struct Place {
    _dir: tempfile::TempDir,
    state: PathBuf,
    user: PathBuf,
    records: TempRecords,
}

fn place() -> Place {
    let dir = tempfile::tempdir().unwrap();
    // macOS has its temporary folder behind a link.
    let root = fs::canonicalize(dir.path()).unwrap();
    let (state, user) = (root.join("temp-files"), root.join("user"));
    fs::create_dir(&state).unwrap();
    fs::create_dir(&user).unwrap();
    Place {
        records: TempRecords::new(&state),
        _dir: dir,
        state,
        user,
    }
}

impl Place {
    /// A record with `content`, as a run cut off `age` ago left it.
    fn left(&self, content: &str, age: Duration) -> PathBuf {
        let path = self.state.join(RECORD);
        fs::write(&path, content).unwrap();
        set_time(&path, SystemTime::now() - age);
        path
    }

    /// A temporary file and its record, as a run cut off a minute ago left them.
    fn leftover(&self) -> (PathBuf, PathBuf) {
        let temp = self.user.join(TEMP);
        fs::write(&temp, "rows").unwrap();
        let record = self.left(&content(&temp), 60 * SECOND);
        (temp, record)
    }
}

/// A recorded landing at `a.csv` in the user's folder with "rows" written, and that path.
fn landing(place: &Place, over: Over) -> (Landing, PathBuf) {
    let to = place.user.join("a.csv");
    let landing = Landing::begin_recorded(&to, over, false, Some(&place.records)).unwrap();
    landing.file().write_all(b"rows").unwrap();
    (landing, to)
}

/// The path of the only record there is.
fn only_record(place: &Place) -> PathBuf {
    let [name] = &names(&place.state)[..] else {
        panic!("no single record");
    };
    place.state.join(name)
}

fn content(temp: &Path) -> String {
    format!("dbento-temp 1 w\n{}\n", temp.to_str().unwrap())
}

fn set_time(path: &Path, time: SystemTime) {
    let file = File::options().write(true).open(path).unwrap();
    file.set_modified(time).unwrap();
}

fn names(dir: &Path) -> Vec<String> {
    let entries = fs::read_dir(dir).unwrap();
    let mut names: Vec<_> = entries
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

fn is_locked(record: &Path) -> bool {
    let other = File::options().read(true).write(true).open(record).unwrap();
    matches!(other.try_lock(), Err(TryLockError::WouldBlock))
}

/// The one leftover that was kept, with nothing removed.
#[track_caller]
fn only_kept(swept: Swept) -> KeptTemp {
    assert_eq!(swept.removed, 0, "{swept:?}");
    let [kept] = <[KeptTemp; 1]>::try_from(swept.kept).unwrap();
    kept
}

#[track_caller]
fn did_nothing(swept: &Swept) {
    assert_eq!(swept.removed, 0, "{swept:?}");
    assert!(swept.kept.is_empty(), "{swept:?}");
}

fn open_new(path: &Path) -> io::Result<File> {
    File::options()
        .read(true)
        .write(true)
        .create_new(true)
        .open(path)
}

fn record_of(place: &Place) -> (PathBuf, Record) {
    let temp = place.user.join(TEMP);
    let record = place.records.record(&temp, &File::try_lock).unwrap();
    (temp, record)
}

// The sweep: what goes.

#[test]
fn a_leftover_and_its_record_are_removed_and_nothing_else() {
    let place = place();
    place.leftover();
    fs::write(place.user.join("notes.csv"), "mine").unwrap();
    let swept = place.records.sweep();
    assert_eq!(swept.removed, 1, "{swept:?}");
    assert!(swept.kept.is_empty(), "{swept:?}");
    assert_eq!(names(&place.user), ["notes.csv"]);
    assert_eq!(names(&place.state), [""; 0]);
}

#[test]
fn what_a_cut_off_run_wrote_is_what_a_sweep_reads() {
    let place = place();
    let tmp = place.records.make_in(&place.user, open_new).unwrap();
    let record = tmp.record.as_ref().unwrap();
    // As when the process ends: no destructor runs and the system lets go of the lock.
    record.file.unlock().unwrap();
    assert_eq!(place.records.sweep().removed, 1);
    assert!(!tmp.path().exists(), "the leftover stays");
    assert_eq!(names(&place.state), [""; 0]);
}

#[test]
fn a_missing_records_folder_has_nothing_to_sweep() {
    let place = place();
    did_nothing(&TempRecords::new(place.state.join("none")).sweep());
}

#[test]
fn the_record_is_locked_until_the_leftover_is_gone() {
    let place = place();
    let (temp, record) = place.leftover();
    let seen = Cell::new(false);
    let remove = |path: &Path| {
        assert_eq!(path, temp);
        seen.set(is_locked(&record));
        fs::remove_file(path)
    };
    let swept = place.records.sweep_with(&System {
        remove: &remove,
        ..System::real()
    });
    assert_eq!(swept.removed, 1);
    assert!(seen.get(), "the record was free while its file went");
    assert!(!record.exists(), "the record stays");
}

// The sweep: what stays.

#[test]
fn a_file_in_use_is_kept() {
    let place = place();
    let tmp = place.records.make_in(&place.user, open_new).unwrap();
    did_nothing(&place.records.sweep());
    assert!(tmp.path().exists(), "removed a live file");
    assert!(
        tmp.record.as_ref().unwrap().path.exists(),
        "removed a live record"
    );
}

#[test]
fn a_disk_without_locks_keeps_everything() {
    let place = place();
    let (temp, record) = place.leftover();
    set_time(&record, SystemTime::now() - 40 * DAY);
    let lock = |_: &File| Err(TryLockError::Error(io::ErrorKind::Unsupported.into()));
    did_nothing(&place.records.sweep_with(&System {
        lock: &lock,
        ..System::real()
    }));
    assert!(temp.exists() && record.exists(), "removed without a lock");
}

// A record given up between the open and the lock may name a file that is not Dbento's.
#[test]
fn a_record_that_went_before_it_was_locked_counts_for_nothing() {
    let place = place();
    let (temp, record) = place.leftover();
    let lock = |file: &File| {
        fs::remove_file(&record).unwrap();
        file.try_lock()
    };
    did_nothing(&place.records.sweep_with(&System {
        lock: &lock,
        ..System::real()
    }));
    assert!(temp.exists(), "removed for a record that is gone");
}

#[test]
fn a_record_of_a_newer_version_is_kept_until_it_is_old() {
    let place = place();
    let temp = place.user.join(TEMP);
    fs::write(&temp, "rows").unwrap();
    for first in [
        "dbento-temp 2",
        "dbento-temp 1",
        "dbento-temp 1 ww",
        "something",
    ] {
        let text = format!("{first}\n{}\n", temp.to_str().unwrap());
        let record = place.left(&text, DAY);
        did_nothing(&place.records.sweep());
        assert!(record.exists(), "dropped {first:?}");
        place.left(&text, 31 * DAY);
        did_nothing(&place.records.sweep());
        assert!(!record.exists(), "kept {first:?}");
        assert!(temp.exists(), "removed the file of {first:?}");
    }
}

#[test]
fn a_record_cut_off_halfway_goes_after_a_minute_and_its_file_stays() {
    let place = place();
    let temp = place.user.join(TEMP);
    fs::write(&temp, "rows").unwrap();
    let whole = content(&temp);
    for text in [
        "",
        "dbento",
        "dbento-temp 1",
        "dbento-temp 1 ",
        "dbento-temp 1 w",
        "dbento-temp 1 w\n",
        whole.trim_end(),
    ] {
        let record = place.left(text, 50 * SECOND);
        did_nothing(&place.records.sweep());
        assert!(record.exists(), "dropped {text:?} at once");
        place.left(text, 61 * SECOND);
        did_nothing(&place.records.sweep());
        assert!(!record.exists(), "kept {text:?}");
        assert!(temp.exists(), "removed the file of {text:?}");
    }
}

#[test]
fn a_record_too_long_to_read_is_kept() {
    let place = place();
    let long = place.user.join("x".repeat(70 * 1024)).join(TEMP);
    let record = place.left(&content(&long), DAY);
    did_nothing(&place.records.sweep());
    assert!(record.exists(), "taken for one cut off halfway");
}

#[test]
fn a_file_without_exactly_our_name_is_kept() {
    for name in [
        "notes.csv",
        ".dbento-export-",
        ".dbento-export-0123456789abcDE",
        ".dbento-export-0123456789abcDEFa",
        ".dbento-export-0123456789abcDE_",
        ".dbento-export-0123456789abcD\u{e9}",
        ".dbento-export-0123456789abcDEF.csv",
        ".Dbento-export-0123456789abcDEF",
        "a.dbento-export-0123456789abcDEF",
    ] {
        let place = place();
        let temp = place.user.join(name);
        fs::write(&temp, "mine").unwrap();
        let record = place.left(&content(&temp), DAY);
        did_nothing(&place.records.sweep());
        assert!(temp.exists(), "removed {name}");
        assert!(record.exists(), "dropped the record of {name}");
    }
}

#[test]
fn a_folder_with_our_name_is_kept() {
    let place = place();
    let temp = place.user.join(TEMP);
    fs::create_dir(&temp).unwrap();
    let record = place.left(&content(&temp), DAY);
    did_nothing(&place.records.sweep());
    assert!(temp.exists() && record.exists(), "a folder is no leftover");
}

#[test]
fn a_file_of_another_user_is_kept_and_listed_until_the_user_knows() {
    let place = place();
    let (temp, record) = place.leftover();
    set_time(&record, SystemTime::now() - 31 * DAY);
    let owner = |path: &Path, _: &Metadata| u32::from(path == temp);
    let sweep = || {
        let system = System {
            owner: &owner,
            ..System::real()
        };
        place.records.sweep_with(&system)
    };
    only_kept(sweep());
    let kept = only_kept(sweep());
    assert_eq!(kept.path, temp);
    assert!(matches!(kept.why, KeptWhy::OtherOwner), "{kept:?}");
    place.records.told(&kept);
    assert!(!record.exists(), "listed for ever");
    did_nothing(&sweep());
    assert_eq!(fs::read(&temp).unwrap(), b"rows", "another user's file");
}

// Landing over another user's file gives the new one to them, so theirs may be a whole export too.
#[test]
fn a_file_of_another_user_is_never_removed_and_told_by_how_far_it_is() {
    for (state, links) in [("w", 1), ("f", 1), ("w", 2), ("f", 2)] {
        if links == 2 && cfg!(not(unix)) {
            continue;
        }
        let place = place();
        let (temp, record) = place.leftover();
        let text = content(&temp).replacen(" w\n", &format!(" {state}\n"), 1);
        fs::write(&record, text).unwrap();
        if links == 2 {
            fs::hard_link(&temp, place.user.join("theirs.csv")).unwrap();
        }
        let owner = |path: &Path, _: &Metadata| u32::from(path == temp);
        let kept = only_kept(place.records.sweep_with(&System {
            owner: &owner,
            ..System::real()
        }));
        let right = match kept.why {
            KeptWhy::Finished => state == "f",
            KeptWhy::OtherOwner => state == "w",
            KeptWhy::Failed(_) => false,
        };
        assert!(right, "{state}, {links} links: {kept:?}");
        assert_eq!(fs::read(&temp).unwrap(), b"rows", "{state}, {links} links");
        assert!(record.exists(), "{state}, {links} links: not told yet");
    }
}

#[test]
fn telling_drops_only_a_free_record_of_the_same_file() {
    let place = place();
    let (temp, record) = place.leftover();
    let owner = |path: &Path, _: &Metadata| u32::from(path == temp);
    let kept = only_kept(place.records.sweep_with(&System {
        owner: &owner,
        ..System::real()
    }));
    let other = File::options()
        .read(true)
        .write(true)
        .open(&record)
        .unwrap();
    other.lock().unwrap();
    place.records.told(&kept);
    assert!(record.exists(), "dropped a record in use");
    other.unlock().unwrap();
    let another = place.user.join(".dbento-export-another89abcDEF0");
    for text in [
        content(&another),
        "dbento-temp 9\nx\n".into(),
        String::new(),
    ] {
        fs::write(&record, &text).unwrap();
        place.records.told(&kept);
        assert!(record.exists(), "dropped {text:?}");
    }
    fs::write(&record, content(&temp)).unwrap();
    place.records.told(&kept);
    assert!(!record.exists(), "kept its own");
    // Nothing is there any more.
    place.records.told(&kept);
    assert!(temp.exists(), "telling removed a file");
}

#[test]
fn a_leftover_another_program_has_open_is_kept_without_a_word() {
    let place = place();
    let (temp, record) = place.leftover();
    let mut errors = vec![io::Error::from(io::ErrorKind::ResourceBusy)];
    if cfg!(windows) {
        errors.push(io::Error::from_raw_os_error(32));
    }
    for error in errors {
        let error = Cell::new(Some(error));
        let remove = |_: &Path| Err(error.take().unwrap());
        did_nothing(&place.records.sweep_with(&System {
            remove: &remove,
            ..System::real()
        }));
        assert!(temp.exists() && record.exists(), "the next sweep has none");
    }
}

#[test]
fn a_missing_file_keeps_its_record_for_thirty_days() {
    let place = place();
    let temp = place.user.join(TEMP);
    let record = place.left(&content(&temp), 29 * DAY);
    did_nothing(&place.records.sweep());
    assert!(record.exists(), "its disk may only be unplugged");
    place.left(&content(&temp), 31 * DAY);
    did_nothing(&place.records.sweep());
    assert!(!record.exists(), "kept for ever");
}

// The free lock proves the run is gone, whatever the clock said then or says now.
#[test]
fn a_leftover_goes_even_if_the_clock_was_set_back() {
    let place = place();
    let (temp, record) = place.leftover();
    set_time(&record, SystemTime::now() + DAY);
    assert_eq!(place.records.sweep().removed, 1);
    assert!(!temp.exists() && !record.exists(), "waited for the clock");
}

#[test]
fn a_record_from_the_future_is_not_old() {
    let place = place();
    let missing = content(&place.user.join(TEMP));
    for text in ["", "dbento-temp 2\n", &missing] {
        let record = place.left(text, Duration::ZERO);
        set_time(&record, SystemTime::now() + DAY);
        did_nothing(&place.records.sweep());
        assert!(record.exists(), "dropped {text:?}");
    }
}

#[test]
fn other_files_in_the_records_folder_are_kept() {
    let place = place();
    let others = ["0123456789abcDEF.txt", "notes.rec", "0123456789abcDEF"];
    for name in others {
        let path = place.state.join(name);
        fs::write(&path, "").unwrap();
        set_time(&path, SystemTime::now() - 40 * DAY);
    }
    did_nothing(&place.records.sweep());
    assert_eq!(names(&place.state).len(), others.len());
}

#[test]
fn a_file_that_cannot_be_removed_is_listed_and_keeps_its_record() {
    let place = place();
    let (temp, record) = place.leftover();
    let sweep = |kind: io::ErrorKind| {
        let remove = move |_: &Path| Err(kind.into());
        place.records.sweep_with(&System {
            remove: &remove,
            ..System::real()
        })
    };
    let kept = only_kept(sweep(io::ErrorKind::PermissionDenied));
    assert_eq!(kept.path, temp);
    let KeptWhy::Failed(e) = &kept.why else {
        panic!("{kept:?}");
    };
    assert_eq!(e.kind(), io::ErrorKind::PermissionDenied);
    place.records.told(&kept);
    assert!(record.exists(), "the next sweep cannot try again");
    did_nothing(&sweep(io::ErrorKind::NotFound));
    did_nothing(&sweep(io::ErrorKind::NotADirectory));
}

#[cfg(unix)]
mod unix {
    use super::*;
    use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _, symlink};

    #[test]
    fn a_link_with_our_name_is_kept_and_not_followed() {
        let place = place();
        let (own, temp) = (place.user.join("own.csv"), place.user.join(TEMP));
        fs::write(&own, "mine").unwrap();
        symlink(&own, &temp).unwrap();
        let record = place.left(&content(&temp), DAY);
        did_nothing(&place.records.sweep());
        assert!(fs::symlink_metadata(&temp).is_ok(), "removed the link");
        assert!(own.exists() && record.exists(), "followed the link");
    }

    #[test]
    fn a_folder_that_became_a_link_is_not_followed() {
        let place = place();
        let (temp, record) = place.leftover();
        let moved = place.user.with_file_name("moved");
        fs::rename(&place.user, &moved).unwrap();
        symlink(&moved, &place.user).unwrap();
        did_nothing(&place.records.sweep());
        assert!(temp.exists() && record.exists(), "went through a link");
    }

    #[test]
    fn a_relative_path_is_kept() {
        let place = place();
        let (temp, _) = place.leftover();
        let depth = std::env::current_dir().unwrap().components().count() - 1;
        let path = Path::new(&"../".repeat(depth)).join(temp.strip_prefix("/").unwrap());
        assert!(path.exists(), "{path:?}");
        let record = place.left(&content(&path), DAY);
        did_nothing(&place.records.sweep());
        assert!(temp.exists() && record.exists(), "took a relative path");
    }

    #[test]
    fn a_link_among_the_records_is_not_read() {
        let place = place();
        let (temp, record) = place.leftover();
        let elsewhere = place.user.join("record");
        fs::rename(&record, &elsewhere).unwrap();
        symlink(&elsewhere, &record).unwrap();
        did_nothing(&place.records.sweep());
        assert!(temp.exists() && elsewhere.exists(), "read through a link");
    }

    #[test]
    fn a_folder_that_cannot_be_entered_is_told() {
        let place = place();
        let (temp, record) = place.leftover();
        let mode = |mode| fs::set_permissions(&place.user, fs::Permissions::from_mode(mode));
        mode(0o600).unwrap();
        let root = fs::symlink_metadata(&temp).is_ok();
        let swept = (!root).then(|| place.records.sweep());
        mode(0o700).unwrap();
        // Root may enter any folder, so there is nothing to see as root.
        let Some(swept) = swept else { return };
        assert_eq!(only_kept(swept).path, temp);
        assert!(temp.exists() && record.exists(), "removed unseen");
    }

    #[test]
    fn a_folder_replaced_by_a_file_is_not_told() {
        let place = place();
        let (_, record) = place.leftover();
        fs::remove_dir_all(&place.user).unwrap();
        fs::write(&place.user, "a file").unwrap();
        did_nothing(&place.records.sweep());
        assert!(record.exists(), "dropped too early");
    }

    #[test]
    fn the_real_sweep_asks_the_system_who_owns_a_file() {
        let place = place();
        let (temp, _) = place.leftover();
        let meta = fs::metadata(&temp).unwrap();
        assert_eq!((System::real().owner)(&temp, &meta), meta.uid());
    }

    #[test]
    fn records_are_private() {
        let place = place();
        let dir = place.state.join("new");
        let temp = place.user.join(TEMP);
        let record = TempRecords::new(&dir)
            .record(&temp, &File::try_lock)
            .unwrap();
        let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&dir), 0o700);
        assert_eq!(mode(&record.path), 0o600);
    }

    #[test]
    fn a_record_that_may_not_reach_the_disk_is_given_up() {
        let place = place();
        let mode = |mode| fs::set_permissions(&place.state, fs::Permissions::from_mode(mode));
        // Files can be made in it and removed, but it cannot be opened for the sync.
        mode(0o300).unwrap();
        let root = fs::read_dir(&place.state).is_ok();
        let record = place
            .records
            .record(&place.user.join(TEMP), &File::try_lock);
        mode(0o700).unwrap();
        // Root may open any folder, so there is nothing to see as root.
        if !root {
            assert!(record.is_none(), "counted on a record that may be lost");
            assert_eq!(names(&place.state), [""; 0]);
        }
    }

    #[test]
    fn a_hidden_second_name_goes_and_the_export_stays_whole() {
        let place = place();
        let (landing, to) = landing(&place, Over::Nothing);
        let temp = land_with_second_name(landing, &to);
        let file = |path: &Path| {
            let meta = fs::symlink_metadata(path).unwrap();
            (meta.ino(), meta.nlink())
        };
        let (inode, _) = file(&to);
        assert_eq!((file(&to), file(&temp)), ((inode, 2), (inode, 2)));
        let swept = place.records.sweep();
        assert_eq!((swept.removed, swept.kept.len()), (1, 0), "{swept:?}");
        assert_eq!(names(&place.user), ["a.csv"]);
        assert_eq!(file(&to), (inode, 1));
        assert_eq!(fs::read(&to).unwrap(), b"rows");
        assert_eq!(names(&place.state), [""; 0]);
    }

    #[test]
    fn a_hidden_name_that_cannot_be_looked_for_keeps_its_record() {
        let place = place();
        let (landing, _) = landing(&place, Over::Nothing);
        let user = place.user.clone();
        let mode = |path: &Path, mode| fs::set_permissions(path, fs::Permissions::from_mode(mode));
        let landed = land_watched(landing, move |step, _| {
            if step == Step::FolderSync {
                mode(&user, 0o600)?;
            }
            Ok(())
        });
        landed.unwrap();
        let root = fs::symlink_metadata(place.user.join("a.csv")).is_ok();
        mode(&place.user, 0o700).unwrap();
        // Root may enter any folder, so there is nothing to see as root.
        if !root {
            assert_eq!(names(&place.state).len(), 1, "took no answer for gone");
        }
    }

    #[test]
    fn a_folder_with_a_line_break_in_its_name_is_recorded_whole() {
        let place = place();
        let folder = place.user.join("a\nb\n");
        fs::create_dir(&folder).unwrap();
        let made = place.records.make_in(&folder, open_new);
        let tmp = made.unwrap();
        tmp.record.as_ref().unwrap().file.unlock().unwrap();
        assert_eq!(place.records.sweep().removed, 1);
        assert!(!tmp.path().exists(), "the leftover stays");
    }

    // macOS takes no such name.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_folder_whose_name_is_not_unicode_is_recorded_whole() {
        use std::os::unix::ffi::OsStrExt as _;
        let place = place();
        let folder = place.user.join(std::ffi::OsStr::from_bytes(b"\xff"));
        fs::create_dir(&folder).unwrap();
        let made = place.records.make_in(&folder, open_new);
        let tmp = made.unwrap();
        tmp.record.as_ref().unwrap().file.unlock().unwrap();
        assert_eq!(place.records.sweep().removed, 1);
        assert!(!tmp.path().exists(), "the leftover stays");
    }
}

#[cfg(windows)]
#[test]
fn a_folder_whose_name_is_not_unicode_is_not_recorded() {
    use std::os::windows::ffi::OsStringExt as _;
    let place = place();
    let folder = place.user.join(std::ffi::OsString::from_wide(&[0xd800]));
    fs::create_dir(&folder).unwrap();
    let made = place.records.make_in(&folder, open_new);
    assert!(made.is_none(), "recorded a path that cannot be read back");
    assert_eq!(names(&place.state), [""; 0]);
}

// Writing a record.

#[test]
fn the_record_is_whole_and_locked_before_the_file_is_made() {
    let place = place();
    let seen = Cell::new(0);
    let open = |path: &Path| {
        assert!(!path.exists(), "the file came first");
        let [name] = &names(&place.state)[..] else {
            panic!("no single record");
        };
        let record = place.state.join(name);
        assert!(is_locked(&record), "the record is free");
        let text = content(&place.user.join(path.file_name().unwrap()));
        // Windows lets nobody read a locked file.
        if cfg!(unix) {
            assert_eq!(fs::read_to_string(&record).unwrap(), text);
        }
        assert_eq!(fs::metadata(&record).unwrap().len(), text.len() as u64);
        seen.set(seen.get() + 1);
        open_new(path)
    };
    let made = place.records.make_in(&place.user, open);
    let tmp = made.unwrap();
    assert_eq!(seen.get(), 1);
    assert!(tmp.path().exists() && tmp.record.is_some(), "not made");
}

#[test]
fn a_name_that_is_taken_loses_its_record_and_another_is_tried() {
    let place = place();
    let stranger = RefCell::new(None);
    let open = |path: &Path| {
        if stranger.borrow().is_none() {
            fs::write(path, "mine").unwrap();
            *stranger.borrow_mut() = Some(path.to_owned());
        }
        open_new(path)
    };
    let made = place.records.make_in(&place.user, open);
    let tmp = made.unwrap();
    let record = tmp.record.as_ref().unwrap();
    let stranger = stranger.into_inner().unwrap();
    assert_ne!(tmp.path(), stranger);
    assert_eq!(names(&place.state).len(), 1, "the first record stays");
    record.file.unlock().unwrap();
    place.records.sweep();
    assert_eq!(fs::read_to_string(&stranger).unwrap(), "mine");
}

#[test]
fn a_file_that_cannot_be_made_leaves_no_record() {
    let place = place();
    let open = |_: &Path| Err(io::ErrorKind::PermissionDenied.into());
    let made = place.records.make_in(&place.user, open);
    assert!(made.is_none(), "{made:?}");
    assert_eq!(names(&place.state), [""; 0]);
}

// Even if the record itself cannot be removed, or a sweep has it open already.
#[test]
fn a_record_given_up_no_longer_names_the_file() {
    let place = place();
    let (temp, record) = record_of(&place);
    fs::write(&temp, "mine").unwrap();
    let copy = record.file.try_clone().unwrap();
    assert!(copy.metadata().unwrap().len() > 0, "nothing was written");
    record.discard();
    assert_eq!(copy.metadata().unwrap().len(), 0);
    assert_eq!(names(&place.state), [""; 0]);
    assert!(temp.exists(), "removed a file that is not ours");
}

#[test]
fn no_file_is_made_when_no_record_can_be_written() {
    let place = place();
    let blocked = place.state.join("a-file");
    fs::write(&blocked, "").unwrap();
    let made = TempRecords::new(&blocked).make_in(&place.user, open_new);
    assert!(made.is_none(), "{made:?}");
    assert_eq!(names(&place.user), [""; 0]);
}

#[test]
fn a_disk_without_locks_gets_no_record() {
    let place = place();
    let lock = |_: &File| Err(TryLockError::Error(io::ErrorKind::Unsupported.into()));
    let temp = place.user.join(TEMP);
    assert!(place.records.record(&temp, &lock).is_none());
    assert_eq!(names(&place.state), [""; 0]);
}

#[test]
fn a_record_a_sweep_looks_at_is_left_for_another_name() {
    let place = place();
    let temp = place.user.join(TEMP);
    for (busy, made) in [(7, true), (8, false)] {
        let tries = Cell::new(0);
        let lock = |file: &File| {
            tries.set(tries.get() + 1);
            if tries.get() <= busy {
                return Err(TryLockError::WouldBlock);
            }
            file.try_lock()
        };
        let record = place.records.record(&temp, &lock);
        assert_eq!(record.is_some(), made, "after {busy}");
        assert_eq!(tries.get(), 8);
        assert_eq!(names(&place.state).len(), usize::from(made));
        if let Some(record) = record {
            record.release();
        }
    }
}

// A process that stood still for a minute may find that a sweep took its empty record.
#[test]
fn a_record_that_went_before_its_lock_is_made_again() {
    let place = place();
    let temp = place.user.join(TEMP);
    let tries = Cell::new(0);
    let lock = |file: &File| {
        tries.set(tries.get() + 1);
        if tries.get() == 1 {
            let [name] = &names(&place.state)[..] else {
                panic!("no single record");
            };
            fs::remove_file(place.state.join(name)).unwrap();
        }
        file.try_lock()
    };
    let record = place.records.record(&temp, &lock).unwrap();
    assert_eq!(tries.get(), 2);
    assert!(record.path.exists(), "locked a record that is gone");
}

// Letting go of a record.

#[test]
fn a_record_goes_when_its_file_is_deleted_or_moved() {
    let place = place();
    let make = || {
        let made = place.records.make_in(&place.user, open_new);
        made.unwrap()
    };
    let temp = make();
    assert_eq!(names(&place.state).len(), 1);
    drop(temp);
    assert_eq!(names(&place.state), [""; 0]);
    let (to, busy) = (place.user.join("a.csv"), place.user.join("busy"));
    make().persist(&to, false).unwrap();
    assert_eq!(names(&place.state), [""; 0]);
    fs::create_dir(&busy).unwrap();
    make().persist(&busy, true).unwrap_err();
    assert_eq!(names(&place.state), [""; 0], "the file was deleted");
    assert_eq!(names(&place.user), ["a.csv", "busy"]);
}

// After a power cut an unsynced rename may be undone, and a record that came back too would
// then name the finished file.
#[test]
fn a_rename_is_synced_before_the_record_goes() {
    for (over, fails) in [
        (Over::Nothing, false),
        (Over::Writable, false),
        (Over::Nothing, true),
    ] {
        let place = place();
        if over == Over::Writable {
            fs::write(place.user.join("a.csv"), "old").unwrap();
        }
        let (landing, to) = landing(&place, over);
        let temp = landing.temp_path().to_owned();
        let record = only_record(&place);
        let seen = Rc::new(RefCell::new(Vec::new()));
        let (note, target) = (Rc::clone(&seen), to.clone());
        let landed = land_watched(landing, move |step, folder| {
            if step != Step::FolderSync {
                return Ok(());
            }
            let whole = fs::read(&target).is_ok_and(|b| b == b"rows");
            let held = record.exists() && is_locked(&record);
            let now = (folder.to_owned(), whole, temp.exists(), held);
            note.borrow_mut().push(now);
            if fails {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
            Ok(())
        });
        landed.unwrap();
        // One sync of the user's folder: the file moved, its old name gone, the record held.
        assert_eq!(*seen.borrow(), [(place.user.clone(), true, false, true)]);
        assert_eq!(
            names(&place.state),
            [""; 0],
            "{over:?}, sync fails: {fails}"
        );
        assert_eq!(fs::read(&to).unwrap(), b"rows");
    }
}

#[test]
fn a_landing_without_a_record_syncs_no_folder() {
    let place = place();
    let to = place.user.join("a.csv");
    let landing = Landing::begin(&to, Over::Nothing, false).unwrap();
    let seen = Rc::new(RefCell::new(Vec::new()));
    let note = Rc::clone(&seen);
    let landed = land_watched(landing, move |step, _| {
        note.borrow_mut().push(step);
        Ok(())
    });
    landed.unwrap();
    assert_eq!(*seen.borrow(), [Step::TempSync, Step::Check, Step::Rename]);
}

#[test]
fn the_steps_of_a_landing_keep_their_order() {
    let place = place();
    let (landing, _) = landing(&place, Over::Nothing);
    let seen = Rc::new(RefCell::new(Vec::new()));
    let note = Rc::clone(&seen);
    let landed = land_watched(landing, move |step, _| {
        note.borrow_mut().push(step);
        Ok(())
    });
    landed.unwrap();
    let order = [
        Step::TempSync,
        Step::Mark,
        Step::MarkSync,
        Step::Check,
        Step::Rename,
        Step::FolderSync,
        Step::Release,
    ];
    assert_eq!(*seen.borrow(), order);
}

/// Lands `landing` so that its hidden name is there again after the rename, as a second hard link:
/// what is left when a disk has no rename that replaces nothing and does not remove the old name.
fn land_with_second_name(landing: Landing, to: &Path) -> PathBuf {
    let temp = landing.temp_path().to_owned();
    let (from, name) = (to.to_owned(), temp.clone());
    let landed = land_watched(landing, move |step, _| {
        if step == Step::FolderSync {
            fs::hard_link(&from, &name)?;
        }
        Ok(())
    });
    landed.unwrap();
    temp
}

#[test]
fn a_hidden_name_that_outlives_the_landing_keeps_its_record() {
    let place = place();
    let (landing, to) = landing(&place, Over::Nothing);
    let temp = land_with_second_name(landing, &to);
    assert!(temp.exists() && to.exists(), "not two names");
    let record = only_record(&place);
    assert!(!is_locked(&record), "no sweep can look at it");
}

/// Lands and then undoes the rename and the removal of the record, as a power cut may. Returns the
/// temporary name, which has the finished file again, and the record.
fn land_and_lose_power(place: &Place, landing: Landing, to: &Path) -> (PathBuf, PathBuf) {
    let (temp, record) = (landing.temp_path().to_owned(), only_record(place));
    let saved = place.user.with_file_name("saved");
    let (from, name) = (record.clone(), saved.clone());
    let landed = land_watched(landing, move |step, _| {
        if step == Step::Release {
            fs::hard_link(&from, &name)?;
        }
        Ok(())
    });
    landed.unwrap();
    fs::rename(to, &temp).unwrap();
    fs::rename(&saved, &record).unwrap();
    (temp, record)
}

#[test]
fn a_finished_export_that_a_power_cut_hides_again_is_kept_whole() {
    let place = place();
    let (landing, to) = landing(&place, Over::Nothing);
    let (temp, record) = land_and_lose_power(&place, landing, &to);
    for age in [Duration::ZERO, 31 * DAY, 400 * DAY] {
        set_time(&record, SystemTime::now() - age);
        let kept = only_kept(place.records.sweep());
        assert_eq!(kept.path, temp);
        assert!(matches!(kept.why, KeptWhy::Finished), "{kept:?}");
        assert_eq!(fs::read(&temp).unwrap(), b"rows", "after {age:?}");
    }
    let kept = only_kept(place.records.sweep());
    place.records.told(&kept);
    did_nothing(&place.records.sweep());
    assert_eq!(names(&place.state), [""; 0], "listed for ever");
    assert_eq!(fs::read(&temp).unwrap(), b"rows", "telling removed it");
}

#[test]
fn only_the_mark_of_a_file_in_writing_lets_it_go() {
    let mark = "dbento-temp 1 ".len();
    for (state, goes) in [
        (b'w', true),
        (b'f', false),
        (b'W', false),
        (b' ', false),
        (b'\n', false),
        (0, false),
        (0xff, false),
    ] {
        let place = place();
        let (landing, to) = landing(&place, Over::Nothing);
        let (temp, record) = land_and_lose_power(&place, landing, &to);
        let mut text = fs::read(&record).unwrap();
        text[mark] = state;
        fs::write(&record, text).unwrap();
        let swept = place.records.sweep();
        assert_eq!(swept.removed, usize::from(goes), "{state}: {swept:?}");
        assert_eq!(temp.exists(), !goes, "{state}");
        if !goes {
            assert!(matches!(only_kept(swept).why, KeptWhy::Finished), "{state}");
        }
    }
}

// The record could then only say that the finished file is a cut-off one.
#[test]
fn a_record_that_cannot_be_marked_goes_before_the_file_lands() {
    for fails in [Step::Mark, Step::MarkSync] {
        let place = place();
        let (landing, to) = landing(&place, Over::Nothing);
        let record = only_record(&place);
        let copy = place.user.with_file_name("same-record");
        fs::hard_link(&record, &copy).unwrap();
        let seen = Rc::new(RefCell::new(Vec::new()));
        let note = Rc::clone(&seen);
        let landed = land_watched(landing, move |step, path| {
            if step == fails {
                return Err(io::ErrorKind::StorageFull.into());
            }
            if matches!(step, Step::Rename | Step::FolderSync) {
                note.borrow_mut()
                    .push((step, path.to_owned(), record.exists()));
            }
            Ok(())
        });
        landed.unwrap();
        // Without a record nothing but the sync keeps the finished file from being hidden again.
        let steps = [
            (Step::Rename, to.clone(), false),
            (Step::FolderSync, place.user.clone(), false),
        ];
        assert_eq!(*seen.borrow(), steps, "{fails:?}");
        assert_eq!(fs::read(&to).unwrap(), b"rows");
        assert_eq!(names(&place.user), ["a.csv"]);
        assert_eq!(names(&place.state), [""; 0], "{fails:?}");
        assert_eq!(fs::read(&copy).unwrap(), b"", "it still names the file");
    }
}

#[test]
fn a_landing_refused_after_the_mark_leaves_nothing() {
    let place = place();
    let (landing, to) = landing(&place, Over::Nothing);
    let target = to.clone();
    let landed = land_watched(landing, move |step, _| {
        if step == Step::MarkSync {
            fs::write(&target, "mine")?;
        }
        Ok(())
    });
    assert!(
        matches!(landed, Err(LandError::Exists { .. })),
        "{landed:?}"
    );
    assert_eq!(names(&place.user), ["a.csv"]);
    assert_eq!(names(&place.state), [""; 0]);
    assert_eq!(fs::read(&to).unwrap(), b"mine");
}

#[test]
fn a_finished_file_that_is_out_of_reach_ages_out() {
    let place = place();
    let temp = place.user.join(TEMP);
    let text = content(&temp).replacen(" w\n", " f\n", 1);
    let record = place.left(&text, 29 * DAY);
    did_nothing(&place.records.sweep());
    assert!(record.exists(), "its disk may only be unplugged");
    place.left(&text, 31 * DAY);
    did_nothing(&place.records.sweep());
    assert!(!record.exists(), "kept for ever");
}

// Windows does not say how many names a file has, so there the hidden one is kept and told.
#[cfg(not(unix))]
#[test]
fn a_finished_file_with_a_second_name_is_kept() {
    let place = place();
    let (landing, to) = landing(&place, Over::Nothing);
    let temp = land_with_second_name(landing, &to);
    let kept = only_kept(place.records.sweep());
    assert_eq!(kept.path, temp);
    assert_eq!(fs::read(&to).unwrap(), b"rows");
}

// An unplugged disk looks just like this, and the file is back when it is.
#[test]
fn a_file_that_is_not_found_keeps_its_record() {
    let place = place();
    for (n, land) in [(1, false), (2, true)] {
        let made = place.records.make_in(&place.user, open_new);
        let temp = made.unwrap();
        fs::remove_file(temp.path()).unwrap();
        if land {
            temp.persist(&place.user.join("a.csv"), true).unwrap_err();
        } else {
            drop(temp);
        }
        assert_eq!(names(&place.state).len(), n, "land: {land}");
    }
}

#[test]
fn a_record_whose_file_is_still_there_is_left_for_a_sweep() {
    let place = place();
    let (temp, record) = record_of(&place);
    fs::write(&temp, "rows").unwrap();
    drop(record);
    assert_eq!(names(&place.state).len(), 1, "the file is lost track of");
    assert_eq!(place.records.sweep().removed, 1);
    assert!(!temp.exists(), "the leftover stays");
}

// A program being started has a copy of every handle until it runs.
#[test]
fn a_copy_of_the_handle_does_not_keep_the_lock() {
    let place = place();
    let (temp, record) = record_of(&place);
    fs::write(&temp, "rows").unwrap();
    let copy = record.file.try_clone().unwrap();
    drop(record);
    assert_eq!(place.records.sweep().removed, 1);
    drop(copy);
}
