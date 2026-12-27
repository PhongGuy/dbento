//! Text files outside any workspace: the capped reader and the atomic writer.
use dbento_workspace::{MAX_QUERY_FILE_BYTES, QueryFileError, read_text_file, write_text_atomic};
use std::fs;

#[test]
fn a_missing_file_reads_as_none() {
    let d = tempfile::tempdir().unwrap();
    assert!(matches!(
        read_text_file(&d.path().join("gone.sql")),
        Ok(None)
    ));
}

#[test]
fn text_reads_back_as_written_and_no_temporary_file_stays() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("q.sql");
    write_text_atomic(&p, "SELECT 1;\n").unwrap();
    assert_eq!(read_text_file(&p).unwrap().as_deref(), Some("SELECT 1;\n"));
    write_text_atomic(&p, "SELECT 2").unwrap();
    assert_eq!(fs::read_to_string(&p).unwrap(), "SELECT 2");
    let names: Vec<_> = fs::read_dir(d.path())
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(names, ["q.sql"]);
}

#[test]
fn bytes_that_are_not_utf8_are_refused() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("q.sql");
    fs::write(&p, [0xff, 0xfe, 0x00]).unwrap();
    assert!(matches!(
        read_text_file(&p),
        Err(QueryFileError::NotUtf8 { .. })
    ));
}

#[test]
fn an_oversized_file_is_an_io_error() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("big.sql");
    fs::File::create(&p)
        .unwrap()
        .set_len(MAX_QUERY_FILE_BYTES + 1)
        .unwrap();
    match read_text_file(&p) {
        Err(e @ QueryFileError::Io { .. }) => assert!(e.to_string().contains("larger than"), "{e}"),
        other => panic!("{other:?}"),
    }
}

#[test]
fn a_folder_is_not_a_text_file() {
    let d = tempfile::tempdir().unwrap();
    match read_text_file(d.path()) {
        Err(e @ QueryFileError::Io { .. }) => {
            assert!(e.to_string().contains("not a regular file"), "{e}")
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn writing_into_a_missing_folder_fails_and_creates_nothing() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("gone/q.sql");
    assert!(matches!(
        write_text_atomic(&p, "x"),
        Err(QueryFileError::Io { .. })
    ));
    assert!(!d.path().join("gone").exists());
}

#[cfg(unix)]
#[test]
fn a_rewrite_keeps_the_mode() {
    use std::os::unix::fs::PermissionsExt as _;
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("q.sql");
    fs::write(&p, "a").unwrap();
    fs::set_permissions(&p, fs::Permissions::from_mode(0o600)).unwrap();
    write_text_atomic(&p, "b").unwrap();
    assert_eq!(
        fs::metadata(&p).unwrap().permissions().mode() & 0o777,
        0o600
    );
}

#[test]
fn a_database_is_never_replaced_by_text() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("notes.sql");
    fs::write(&p, b"SQLite format 3\0pages").unwrap();
    match write_text_atomic(&p, "SELECT 1") {
        Err(QueryFileError::Refused { path, reason }) => {
            assert_eq!(path, p);
            assert_eq!(reason, "notes.sql is a database file; choose another name");
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(fs::read(&p).unwrap(), b"SQLite format 3\0pages");
}

#[cfg(unix)]
#[test]
fn text_goes_through_a_link_and_over_a_read_only_file() {
    use std::os::unix::fs::PermissionsExt as _;
    let d = tempfile::tempdir().unwrap();
    let (real, link) = (d.path().join("real.sql"), d.path().join("link.sql"));
    fs::write(&real, "old").unwrap();
    fs::set_permissions(&real, fs::Permissions::from_mode(0o444)).unwrap();
    std::os::unix::fs::symlink("real.sql", &link).unwrap();
    write_text_atomic(&link, "new").unwrap();
    assert!(fs::symlink_metadata(&link).unwrap().is_symlink());
    assert_eq!(fs::read_to_string(&real).unwrap(), "new");
}

#[cfg(unix)]
#[test]
fn new_text_follows_the_umask_and_a_shared_file_keeps_its_mode() {
    use std::os::unix::fs::PermissionsExt as _;
    let d = tempfile::tempdir().unwrap();
    let (plain, p) = (d.path().join("plain"), d.path().join("q.sql"));
    let mode = |p| fs::metadata(p).unwrap().permissions().mode() & 0o777;
    fs::write(&plain, "").unwrap();
    write_text_atomic(&p, "a").unwrap();
    assert_eq!(mode(&p), mode(&plain));
    fs::set_permissions(&p, fs::Permissions::from_mode(0o640)).unwrap();
    write_text_atomic(&p, "b").unwrap();
    assert_eq!(mode(&p), 0o640);
}

#[cfg(unix)]
#[test]
fn text_for_a_folder_that_takes_no_file_names_the_folder() {
    use std::os::unix::fs::PermissionsExt as _;
    let d = tempfile::tempdir().unwrap();
    let shut = d.path().join("shut");
    let p = shut.join("q.sql");
    fs::create_dir(&shut).unwrap();
    fs::write(&p, "old").unwrap();
    fs::set_permissions(&shut, fs::Permissions::from_mode(0o555)).unwrap();
    let probe = fs::write(shut.join("probe"), "");
    let result = write_text_atomic(&p, "new");
    fs::set_permissions(&shut, fs::Permissions::from_mode(0o755)).unwrap();
    assert!(probe.is_err(), "run this as a user, not root");
    assert_eq!(
        result.unwrap_err().to_string(),
        format!(
            "cannot access {}: permission denied; choose another folder",
            shut.display()
        )
    );
    assert_eq!(fs::read_to_string(&p).unwrap(), "old");
}

// A file size limit stops the write halfway, as a full disk does. It holds for a whole process,
// so the write runs in a child that ignores the signal sent along with the error.
#[cfg(target_os = "linux")]
#[test]
fn a_write_that_fails_halfway_leaves_the_old_text() {
    use std::os::unix::fs::PermissionsExt as _;
    const NAME: &str = "text_files::a_write_that_fails_halfway_leaves_the_old_text";
    const DIR: &str = "DBENTO_FULL_DISK_CHILD";
    if let Some(dir) = std::env::var_os(DIR) {
        let p = std::path::Path::new(&dir).join("q.sql");
        let text = "x".repeat(1024 * 1024);
        match write_text_atomic(&p, &text) {
            Err(QueryFileError::Io { path, .. }) => assert_eq!(path, p),
            other => panic!("{other:?}"),
        }
        return;
    }
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("q.sql");
    fs::write(&p, "old").unwrap();
    fs::set_permissions(&p, fs::Permissions::from_mode(0o640)).unwrap();
    let out = std::process::Command::new("sh")
        .arg("-c")
        .arg("trap '' XFSZ; ulimit -f 64 && exec \"$0\" --exact \"$1\"")
        .arg(std::env::current_exe().unwrap())
        .arg(NAME)
        .env(DIR, d.path())
        .output()
        .unwrap();
    let said = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success() && said.contains("1 passed"), "{said}");
    assert_eq!(fs::read_to_string(&p).unwrap(), "old");
    assert_eq!(
        fs::metadata(&p).unwrap().permissions().mode() & 0o777,
        0o640
    );
    assert_eq!(fs::read_dir(d.path()).unwrap().count(), 1, "no leftover");
}

#[test]
fn two_texts_written_at_once_leave_one_of_them_whole() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("q.sql");
    let texts = ["a".repeat(9000), "b".repeat(9000)];
    for _ in 0..50 {
        let barrier = std::sync::Barrier::new(2);
        std::thread::scope(|s| {
            for text in &texts {
                s.spawn(|| {
                    barrier.wait();
                    // Windows may deny the rename while the other writer has the file open.
                    match write_text_atomic(&p, text) {
                        Err(QueryFileError::Io { message, .. })
                            if cfg!(windows) && message.to_lowercase().contains("denied") => {}
                        ended => ended.unwrap(),
                    }
                });
            }
        });
        assert!(texts.contains(&fs::read_to_string(&p).unwrap()), "torn");
    }
    assert_eq!(fs::read_dir(d.path()).unwrap().count(), 1, "no leftover");
}
