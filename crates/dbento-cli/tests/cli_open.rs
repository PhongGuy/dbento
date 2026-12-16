//! `dbento <path>` error exits. None of these reaches the launch step, so no app starts.

use crate::common::{dbento, write_tree};

fn stderr(out: &std::process::Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

#[test]
fn a_missing_word_suggests_the_nearest_subcommand() {
    let dir = write_tree(&[]);
    let out = dbento()
        .current_dir(dir.path())
        .arg("qurey")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(3), "{}", stderr(&out));
    let err = stderr(&out);
    assert!(err.contains("no such file or command 'qurey'"), "{err}");
    assert!(err.contains("did you mean 'query'?"), "{err}");
}

#[test]
fn a_second_path_is_refused() {
    let dir = write_tree(&[("a.sql", "select 1"), ("b.sql", "select 2")]);
    let out = dbento()
        .current_dir(dir.path())
        .args(["a.sql", "b.sql"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(3), "{}", stderr(&out));
    let err = stderr(&out);
    assert!(err.contains("exactly one path, got 1 more"), "{err}");
    assert!(!err.contains("b.sql"), "{err}");
}

#[test]
fn a_mistyped_subcommand_keeps_the_hint_and_never_echoes_later_words() {
    let dir = write_tree(&[]);
    let out = dbento()
        .current_dir(dir.path())
        .args(["qurey", "app", "select 1"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(3), "{}", stderr(&out));
    let err = stderr(&out);
    assert!(err.contains("did you mean 'query'?"), "{err}");
    assert!(!err.contains("app"), "{err}");
    assert!(!err.contains("select 1"), "{err}");
}

#[test]
fn a_mistyped_secret_command_does_not_print_the_secret() {
    let dir = write_tree(&[]);
    let out = dbento()
        .current_dir(dir.path())
        .args(["secrte", "set", "app", "hunter2"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(3), "{}", stderr(&out));
    let err = stderr(&out);
    assert!(err.contains("did you mean 'secret'?"), "{err}");
    assert!(!err.contains("hunter2"), "{err}");
}

#[test]
fn workspace_with_a_path_is_refused() {
    let dir = write_tree(&[("a.sql", "select 1")]);
    for args in [
        &["--workspace", ".", "a.sql"][..],
        &["--workspace", ".", "open", "a.sql"][..],
    ] {
        let out = dbento()
            .current_dir(dir.path())
            .args(args)
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(3), "{args:?}: {}", stderr(&out));
        assert!(
            stderr(&out).contains("--workspace"),
            "{args:?}: {}",
            stderr(&out)
        );
    }
}

#[cfg(unix)]
#[test]
fn a_non_utf8_path_after_workspace_is_a_usage_error_not_a_panic() {
    use std::os::unix::ffi::OsStrExt;
    let dir = write_tree(&[]);
    let name = std::ffi::OsStr::from_bytes(b"caf\xe9.sql");
    let out = dbento()
        .current_dir(dir.path())
        .args(["--workspace", "."])
        .arg(name)
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(3), "{}", stderr(&out));
}
