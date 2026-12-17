//! `dbento completions <shell>`: a script for every supported shell, printed to stdout.

use crate::common::dbento;

fn completions(shell: &str) -> std::process::Output {
    dbento().args(["completions", shell]).output().unwrap()
}

#[test]
fn every_shell_prints_a_script() {
    for shell in ["bash", "zsh", "fish", "powershell", "elvish"] {
        let out = completions(shell);
        assert_eq!(
            out.status.code(),
            Some(0),
            "{shell}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let script = String::from_utf8(out.stdout).unwrap();
        assert!(
            script.contains("dbento"),
            "{shell} printed no dbento script"
        );
    }
}

#[test]
fn an_unknown_shell_is_a_usage_error_listing_the_valid_ones() {
    let out = completions("tcsh");
    assert_eq!(out.status.code(), Some(3));
    assert!(out.stdout.is_empty());
    let err = String::from_utf8(out.stderr).unwrap();
    for shell in ["bash", "zsh", "fish", "powershell", "elvish"] {
        assert!(err.contains(shell), "stderr lacks `{shell}`: {err}");
    }
}
