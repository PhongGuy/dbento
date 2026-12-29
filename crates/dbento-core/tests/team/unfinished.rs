//! What a sync does while git waits for the user to settle a conflict or to finish a revert or a
//! cherry-pick, and that doing what it says is enough.

use std::path::{Path, PathBuf};

use dbento_core::{
    GitOptions, Role, StatePaths, SyncError, SyncOutcome, commit_pending, sync_once,
};

use crate::support::{Sandbox, binding, read, write};

const ROLES: [Role; 2] = [Role::Write, Role::Read];
const REVERT: &str = "revert --no-edit HEAD~1";
const POP: &str = "stash pop";

fn sync(sb: &Sandbox, w: &Path, opts: &GitOptions, role: Role) -> Result<SyncOutcome, SyncError> {
    let paths = StatePaths::in_dir(&sb.path().join("state"));
    let bound = binding(w).with_role(role);
    sync_once(&bound, "plk_testtoken123", &paths, opts)
}

fn said(sb: &Sandbox, w: &Path, role: Role) -> String {
    match sync(sb, w, &sb.options(), role) {
        Ok(done) => format!("{done:?}"),
        Err(e) => e.to_string(),
    }
}

fn done(role: Role) -> &'static str {
    match role {
        Role::Read => "ReadOnly",
        _ => "Synced",
    }
}

/// Runs `git <what>`, which stops on a conflict.
fn stops(sb: &Sandbox, w: &Path, what: &str) {
    let alias = format!("alias.stops=!git {what} || true");
    sb.git(w, &["-c", &alias, "stops"]);
}

/// A clone in which `rel` went from `one` over `two` to `three`, with a stashed `mine` based on
/// `two`. The team has added another query since.
fn stashed(sb: &Sandbox, rel: &str) -> PathBuf {
    sb.origin();
    let mate = sb.clone_as("mate");
    sb.teammate(&mate, rel, Some("one\n"));
    sb.teammate(&mate, rel, Some("two\n"));
    let w = sb.clone_as("w");
    write(&w, rel, "mine\n");
    sb.git(&w, &["stash", "-q"]);
    sb.teammate(&mate, rel, Some("three\n"));
    sb.git(&w, &["pull", "-q", "--ff-only"]);
    sb.teammate(&mate, "queries/new.sql", Some("new\n"));
    w
}

fn advice(rel: &str, start: &str, role: Role) -> String {
    let said = match (start, role) {
        (POP, _) => format!(
            "{rel} still has a conflict from git. Settle it and run \"git add\" on it, or undo \
             what you started in git"
        ),
        // A commit of a reader's own would block every later update.
        (_, Role::Read) => format!(
            "{rel} still has a conflict from git, and a revert or cherry-pick is not finished. \
             You can only read here. Undo it the way \"git status\" says"
        ),
        _ => format!(
            "{rel} still has a conflict from git, and a revert or cherry-pick is not finished. \
             Finish or undo it the way \"git status\" says"
        ),
    };
    said + ", then sync again. Nothing was synced."
}

#[test]
fn a_file_with_a_conflict_from_git_stays_here_until_the_user_settled_or_undid_it() {
    for start in [REVERT, POP] {
        for rel in ["queries/a.sql", "README.md"] {
            for role in ROLES {
                for settle in [true, false] {
                    if settle && start == REVERT && role == Role::Read {
                        continue;
                    }
                    let case = format!("{start}, {rel}, {role:?}, settle {settle}");
                    let sb = Sandbox::new();
                    let w = stashed(&sb, rel);
                    stops(&sb, &w, start);
                    let state = ["status", "--porcelain=v2", "--branch"];
                    let (before, text) = (sb.git(&w, &state), read(&w, rel));
                    assert!(text.as_ref().unwrap().contains("<<<<<<<"), "{case}");
                    let sent = sb.origin_objects();

                    assert_eq!(said(&sb, &w, role), advice(rel, start, role), "{case}");
                    assert_eq!(sb.git(&w, &state), before, "{case}");
                    assert_eq!(read(&w, rel), text, "{case}");
                    assert_eq!(sb.origin_objects(), sent, "{case}");

                    if settle {
                        write(&w, rel, "settled\n");
                        sb.git(&w, &["add", rel]);
                    }
                    match (start, settle) {
                        (REVERT, true) => {
                            sb.git(&w, &["-c", "core.editor=true", "revert", "--continue"])
                        }
                        (REVERT, false) => sb.git(&w, &["revert", "--abort"]),
                        (_, true) => String::new(),
                        (_, false) => sb.git(&w, &["checkout", "-q", "HEAD", "--", rel]),
                    };
                    assert_eq!(said(&sb, &w, role), done(role), "{case}");
                    let new = read(&w, "queries/new.sql");
                    assert_eq!(new.as_deref(), Some("new\n"), "{case}");
                    let here = if settle { "settled\n" } else { "three\n" };
                    assert_eq!(read(&w, rel).as_deref(), Some(here), "{case}");
                    // What is only staged goes to the team from the synced folders alone.
                    let goes = settle
                        && role == Role::Write
                        && (start == REVERT || rel == "queries/a.sql");
                    let there = if goes { "settled\n" } else { "three\n" };
                    assert_eq!(sb.origin_show(rel).as_deref(), Some(there), "{case}");
                }
            }
        }
    }
}

#[test]
fn a_revert_or_cherry_pick_without_a_conflict_left_still_waits_for_its_end() {
    for start in ["revert --no-commit HEAD", "cherry-pick -n HEAD~2 HEAD~1"] {
        for role in ROLES {
            let sb = Sandbox::new();
            let w = stashed(&sb, "queries/a.sql");
            stops(&sb, &w, start);
            sb.git(&w, &["add", "queries/a.sql"]);
            let before = sb.git(&w, &["status", "--porcelain"]);
            let help = match role {
                Role::Read => "You can only read here. Undo",
                _ => "Finish or undo",
            };
            let want = format!(
                "A revert or cherry-pick is not finished in this folder. {help} it the way \
                 \"git status\" says, then sync again. Nothing was synced."
            );
            assert_eq!(said(&sb, &w, role), want, "{start}, {role:?}");
            let after = sb.git(&w, &["status", "--porcelain"]);
            assert_eq!(after, before, "{start}, {role:?}");
            let verb = start.split(' ').next().unwrap();
            sb.git(&w, &[verb, "--abort"]);
            assert_eq!(said(&sb, &w, role), done(role), "{start}, {role:?}");
        }
    }
}

/// `add -u` marks a file as settled, so nothing would see the conflict after it.
#[cfg(unix)]
#[test]
fn a_conflict_that_appears_while_a_save_looks_around_is_not_saved() {
    let sb = Sandbox::new();
    let w = stashed(&sb, "queries/a.sql");
    write(&w, "queries/mine.sql", "mine\n");
    let body = r#"case " $* " in *" ls-files -v "*)
  [ -e "$HOME/popped" ] || { : > "$HOME/popped"; "$real" stash pop >&2; } ;;
esac
exec "$real" "$@""#;
    let opts = sb.wrapped(body).env("HOME", sb.path());
    let head = sb.rev(&w, "HEAD");
    let got = commit_pending(&binding(&w), "save", &opts).unwrap_err();
    assert_eq!(
        got.to_string(),
        advice("queries/a.sql", POP, Role::Write),
        "the stash was popped in the middle"
    );
    assert_eq!(sb.rev(&w, "HEAD"), head);
    let unmerged = sb.git(&w, &["ls-files", "-u"]);
    assert_eq!(unmerged.lines().count(), 3, "{unmerged}");
}

#[test]
fn conflict_markers_the_user_typed_are_saved_like_any_text() {
    let sb = Sandbox::new();
    let w = stashed(&sb, "queries/a.sql");
    let text = "<<<<<<< mine\nselect 1;\n=======\nselect 2;\n>>>>>>> theirs\n";
    write(&w, "queries/a.sql", text);
    assert_eq!(said(&sb, &w, Role::Write), "Synced");
    assert_eq!(sb.origin_show("queries/a.sql").as_deref(), Some(text));
}
