//! Launch arguments: at most one absolute workspace directory or database file.

use dbento_pilot::{file_arg, workspace_arg};

#[test]
fn no_args_open_nothing() {
    assert_eq!(workspace_arg(&[]).unwrap(), None);
}

#[test]
fn an_absolute_dir_is_the_workspace() {
    let d = tempfile::tempdir().unwrap();
    assert_eq!(
        workspace_arg(&[d.path().to_str().unwrap().to_owned()]).unwrap(),
        Some(d.path().to_path_buf())
    );
}

#[test]
fn a_relative_path_is_refused() {
    let e = workspace_arg(&["ws".into()]).unwrap_err();
    assert!(e.to_string().contains("must be absolute"), "{e}");
}

#[test]
fn a_missing_dir_is_refused() {
    let e = workspace_arg(&["/nonexistent/dbento-ws".into()]).unwrap_err();
    assert!(e.to_string().contains("is not a directory"), "{e}");
}

#[test]
fn two_paths_are_refused() {
    let e = workspace_arg(&["/a".into(), "/b".into()]).unwrap_err();
    assert!(e.to_string().contains("at most one workspace"), "{e}");
}

#[test]
fn an_absolute_file_is_the_file_to_open() {
    let f = tempfile::NamedTempFile::new().unwrap();
    let arg = f.path().to_str().unwrap().to_owned();
    assert_eq!(file_arg(&[arg]).unwrap(), Some(f.path().to_path_buf()));
}

#[test]
fn a_dir_or_no_argument_is_no_file() {
    let d = tempfile::tempdir().unwrap();
    assert_eq!(
        file_arg(&[d.path().to_str().unwrap().to_owned()]).unwrap(),
        None
    );
    assert_eq!(file_arg(&[]).unwrap(), None);
}

#[test]
fn a_relative_file_is_refused() {
    let e = file_arg(&["app.sqlite".into()]).unwrap_err();
    assert!(e.to_string().contains("must be absolute"), "{e}");
}
