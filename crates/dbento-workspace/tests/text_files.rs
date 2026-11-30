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
