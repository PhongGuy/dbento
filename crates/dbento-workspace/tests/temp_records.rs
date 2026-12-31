//! A recorded landing: its record lives as long as its temporary file.
use dbento_workspace::{LandError, Landing, Over, TempRecords};
use std::fs;
use std::io::Write as _;
use std::path::PathBuf;

struct Place {
    dir: tempfile::TempDir,
    records: TempRecords,
}

fn place() -> Place {
    let dir = tempfile::tempdir().unwrap();
    fs::create_dir(dir.path().join("user")).unwrap();
    Place {
        records: TempRecords::new(dir.path().join("state")),
        dir,
    }
}

impl Place {
    fn dest(&self) -> PathBuf {
        self.dir.path().join("user").join("a.csv")
    }

    fn begin(&self, over: Over) -> Result<Landing, LandError> {
        Landing::begin_recorded(&self.dest(), over, false, Some(&self.records))
    }

    fn count(&self, folder: &str) -> usize {
        fs::read_dir(self.dir.path().join(folder)).map_or(0, Iterator::count)
    }
}

#[test]
fn a_record_lives_until_the_file_lands() {
    let place = place();
    let landing = place.begin(Over::Nothing).unwrap();
    assert_eq!(place.count("state"), 1);
    landing.file().write_all(b"new").unwrap();
    let swept = place.records.sweep();
    assert_eq!((swept.removed, swept.kept.len()), (0, 0));
    landing.land().unwrap();
    assert_eq!(fs::read(place.dest()).unwrap(), b"new");
    assert_eq!((place.count("user"), place.count("state")), (1, 0));
}

#[test]
fn a_landing_dropped_or_refused_takes_its_record_along() {
    let place = place();
    drop(place.begin(Over::Nothing).unwrap());
    assert_eq!((place.count("user"), place.count("state")), (0, 0));
    let landing = place.begin(Over::Nothing).unwrap();
    assert_eq!(place.count("state"), 1);
    fs::write(place.dest(), "mine").unwrap();
    assert!(matches!(landing.land(), Err(LandError::Exists { .. })));
    assert_eq!((place.count("user"), place.count("state")), (1, 0));
}

#[test]
fn a_missing_folder_is_named_and_leaves_no_record() {
    let place = place();
    let dest = place.dir.path().join("none").join("a.csv");
    let begun = Landing::begin_recorded(&dest, Over::Nothing, false, Some(&place.records));
    assert!(matches!(begun, Err(LandError::NoFolder { .. })));
    assert_eq!(place.count("state"), 0);
}

#[test]
fn a_records_folder_that_cannot_be_made_does_not_stop_the_file() {
    let place = place();
    fs::write(place.dir.path().join("state"), "a file").unwrap();
    let landing = place.begin(Over::Nothing).unwrap();
    landing.file().write_all(b"new").unwrap();
    landing.land().unwrap();
    assert_eq!(fs::read(place.dest()).unwrap(), b"new");
}

#[cfg(unix)]
#[test]
fn a_recorded_file_is_as_open_as_one_that_is_not() {
    use std::os::unix::fs::PermissionsExt as _;
    let place = place();
    let mode = |path: &std::path::Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
    for private in [false, true] {
        let with = |records| {
            let landing = Landing::begin_recorded(&place.dest(), Over::Nothing, private, records);
            mode(landing.unwrap().temp_path())
        };
        assert_eq!(with(Some(&place.records)), with(None), "private: {private}");
    }
}

#[test]
fn a_panic_takes_the_file_and_its_record_along() {
    let place = place();
    let begun = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _landing = place.begin(Over::Nothing).unwrap();
        assert_eq!((place.count("user"), place.count("state")), (1, 1));
        // Unlike panic!, this prints nothing.
        std::panic::resume_unwind(Box::new(()));
    }));
    assert!(begun.is_err(), "no panic");
    assert_eq!((place.count("user"), place.count("state")), (0, 0));
}

// The empty folder is the mount point that is left when a disk is unplugged.
#[cfg(unix)]
#[test]
fn a_disk_pulled_halfway_is_swept_once_it_is_back() {
    for land in [false, true] {
        let place = place();
        let (user, away) = (place.dir.path().join("user"), place.dir.path().join("away"));
        let landing = place.begin(Over::Nothing).unwrap();
        landing.file().write_all(b"rows").unwrap();
        fs::rename(&user, &away).unwrap();
        fs::create_dir(&user).unwrap();
        if land {
            landing.land().unwrap_err();
        } else {
            drop(landing);
        }
        assert_eq!(place.records.sweep().removed, 0);
        assert_eq!(place.count("away"), 1);
        fs::remove_dir(&user).unwrap();
        fs::rename(&away, &user).unwrap();
        assert_eq!(place.records.sweep().removed, 1, "land: {land}");
        assert_eq!((place.count("user"), place.count("state")), (0, 0));
    }
}
