//! A rename that would put a file where the team still has another: it is refused until a sync has
//! settled what becomes of that one, as no question could tell the two apart later.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use dbento_core::{FolderSyncError, StatePaths, SyncError, team_carry_private};

use crate::deletes::{asks, has, origin, sync, synced};
use crate::gone::repository;
use crate::moved::{EXCLUDE, force};
use crate::private::renamed::{carry, plan_of, rename_from};
use crate::private::{RULES, bare, bind, held, ruled, stays};
use crate::support::{Sandbox, read, write};

const TWO: &str = "dbento = 1\n\n[connections.a]\nengine = \"sqlite\"\npath = \"a.db\"\n\n\
                   [connections.b]\nengine = \"sqlite\"\npath = \"b.db\"\n";
const A: &str = "queries/a/q.sql";
const B: &str = "queries/b/q.sql";
const C: &str = "queries/c/q.sql";

/// A synced workspace of the connections `a` and `b` with the rules `rules` and `files`, each of
/// which holds its own path.
fn two(sb: &Sandbox, rules: &str, files: &[&str]) -> PathBuf {
    let w = ruled(sb, rules);
    write(&w, "dbento.toml", TWO);
    for path in files {
        write(&w, path, &text(path));
    }
    synced(sb, &w);
    w
}

fn text(path: &str) -> String {
    format!("from {path}\n")
}

/// Every file below `root` with its content, and every folder.
fn disk(root: &Path) -> BTreeMap<PathBuf, Option<Vec<u8>>> {
    let (mut all, mut folders) = (BTreeMap::new(), vec![root.to_owned()]);
    while let Some(folder) = folders.pop() {
        for entry in fs::read_dir(folder).unwrap() {
            let entry = entry.unwrap();
            let is_folder = entry.file_type().unwrap().is_dir();
            let content = (!is_folder).then(|| fs::read(entry.path()).unwrap());
            if is_folder {
                folders.push(entry.path());
            }
            all.insert(entry.path(), content);
        }
    }
    all
}

/// The rename of `old` to `new` is refused for the team's files `paths`, and nothing has changed.
#[track_caller]
fn refused(sb: &Sandbox, w: &Path, old: &str, new: &str, paths: &[&str]) {
    refused_as("write", sb, w, (old, new), paths);
}

/// [`refused`] for a member with `role`.
#[track_caller]
fn refused_as(role: &str, sb: &Sandbox, w: &Path, (old, new): (&str, &str), paths: &[&str]) {
    let plan = plan_of(w, old, new);
    let state = bind(sb, w, role);
    let before = disk(w);
    let got = team_carry_private(&state, &plan, &sb.options());
    let Err(FolderSyncError::Sync(e @ SyncError::TakesPlace { .. })) = got else {
        panic!("{old} to {new} was not refused: {got:?}");
    };
    let said = e.to_string();
    let SyncError::TakesPlace {
        paths: taken, from, ..
    } = e
    else {
        unreachable!()
    };
    assert_eq!(taken, paths, "{said}");
    assert_eq!(from, format!("queries/{old}/"), "{said}");
    assert!(disk(w) == before, "something has changed");
}

#[test]
fn a_swap_through_a_hidden_name_costs_the_team_no_file_unasked() {
    for share in [false, true] {
        let sb = Sandbox::new();
        let w = two(&sb, "queries/c/\n", &[A, B]);
        rename_from(&sb, &w, "a", "c");
        let asked = asks(&sb, &w, &sb.options(), &[A]);
        for _ in 0..2 {
            refused(&sb, &w, "b", "a", &[A]);
            asks(&sb, &w, &sb.options(), &[A]);
            assert_eq!(sb.origin_show(A), Some(text(A)));
            assert_eq!(sb.origin_show(B), Some(text(B)));
        }
        if share {
            sb.git(&w, &["add", "-f", C]);
            synced(&sb, &w);
        } else {
            sync(&sb, &w, &sb.options().delete_for_everyone(asked)).unwrap();
        }
        assert!(!has(&sb, &[A]));
        // Now that it is answered, the same rename goes through, and so does the last one.
        for (old, new) in [("b", "a"), ("c", "b")] {
            rename_from(&sb, &w, old, new);
            synced(&sb, &w);
        }
        assert_eq!(sb.origin_show(A), Some(text(B)));
        assert_eq!(sb.origin_show(B), share.then(|| text(A)), "shared {share}");
        assert_eq!(read(&w, B), Some(text(A)));
    }
}

#[test]
fn a_private_file_never_takes_the_place_of_one_the_team_has() {
    for (at, rule) in [(RULES, "queries/b/q.sql\n"), (EXCLUDE, "queries/b/\n")] {
        let sb = Sandbox::new();
        let rules = if at == RULES { rule } else { "*.tmp\n" };
        let w = two(&sb, rules, &[A]);
        write(&w, EXCLUDE, if at == EXCLUDE { rule } else { "" });
        write(&w, B, "my own\n");
        synced(&sb, &w);
        assert!(!has(&sb, &[B]), "the set-up");
        rename_from(&sb, &w, "a", "c");
        refused(&sb, &w, "b", "a", &[A]);
        synced(&sb, &w);
        assert!(has(&sb, &[C]) && !has(&sb, &[A]));
        rename_from(&sb, &w, "b", "a");
        stays(&sb, &w, &[A]);
        assert!(!sb.stored(&bare(&sb), "my own\n"), "{at}: it was sent");
    }
}

#[test]
fn a_swap_of_files_with_other_names_goes_through() {
    for (rules, syncs) in [
        ("*.tmp\n", true),
        ("*.tmp\n", false),
        ("queries/c/\n", false),
    ] {
        let sb = Sandbox::new();
        let (one, other) = ("queries/a/one.sql", "queries/b/two.sql");
        let w = two(&sb, rules, &[one, other]);
        for (old, new) in [("a", "c"), ("b", "a"), ("c", "b")] {
            rename_from(&sb, &w, old, new);
            if syncs {
                synced(&sb, &w);
            }
        }
        synced(&sb, &w);
        assert_eq!(sb.origin_show("queries/b/one.sql"), Some(text(one)));
        assert_eq!(sb.origin_show("queries/a/two.sql"), Some(text(other)));
        assert!(!has(&sb, &[one]) && !has(&sb, &[other]));
        assert_eq!(held(&sb, &w), [""; 0]);
    }
}

#[test]
fn a_swap_of_files_with_one_name_goes_through_with_a_sync_in_between() {
    let sb = Sandbox::new();
    let w = two(&sb, "*.tmp\n", &[A, B]);
    rename_from(&sb, &w, "a", "c");
    refused(&sb, &w, "b", "a", &[A]);
    synced(&sb, &w);
    rename_from(&sb, &w, "b", "a");
    refused(&sb, &w, "c", "b", &[B]);
    synced(&sb, &w);
    rename_from(&sb, &w, "c", "b");
    synced(&sb, &w);
    assert_eq!(sb.origin_show(A), Some(text(B)));
    assert_eq!(sb.origin_show(B), Some(text(A)));
}

#[test]
fn a_connection_that_goes_there_and_back_is_never_refused() {
    for rules in ["*.tmp\n", "queries/c/\n"] {
        let sb = Sandbox::new();
        let w = two(&sb, rules, &[A, B]);
        let before = origin(&sb);
        for _ in 0..2 {
            rename_from(&sb, &w, "a", "c");
            rename_from(&sb, &w, "c", "a");
        }
        synced(&sb, &w);
        assert_eq!(origin(&sb), before);
        // Nor after a question that was left open.
        rename_from(&sb, &w, "a", "c");
        let _ = sync(&sb, &w, &sb.options());
        rename_from(&sb, &w, "c", "a");
        synced(&sb, &w);
        assert_eq!(origin(&sb), before);
    }
}

#[test]
fn another_file_at_the_name_a_team_s_file_moved_to_does_not_go_home_for_it() {
    let sb = Sandbox::new();
    let w = two(&sb, "queries/c/\n", &[A]);
    rename_from(&sb, &w, "a", "c");
    fs::remove_file(w.join(C)).unwrap();
    asks(&sb, &w, &sb.options(), &[A]);
    write(&w, C, "my own\n");
    refused(&sb, &w, "c", "a", &[A]);
    assert!(!sb.stored(&bare(&sb), "my own\n"));
}

#[test]
fn a_private_file_written_at_the_new_name_does_not_go_home_for_the_team_s() {
    for rules in ["*.tmp\n", "queries/c/\n"] {
        let sb = Sandbox::new();
        let w = two(&sb, rules, &[A]);
        rename_from(&sb, &w, "a", "c");
        fs::remove_file(w.join(C)).unwrap();
        write(&w, C, "my own\n");
        refused(&sb, &w, "c", "a", &[A]);
        assert_eq!(sb.origin_show(A), Some(text(A)));
    }
}

#[test]
fn an_edited_file_goes_home_once_a_sync_has_settled_its_old_name() {
    for (rules, hides) in [("*.tmp\n", false), ("queries/c/\n", true)] {
        let sb = Sandbox::new();
        let w = two(&sb, rules, &[A, "queries/a/other.sql"]);
        rename_from(&sb, &w, "a", "c");
        write(&w, C, "edited\n");
        refused(&sb, &w, "c", "a", &[A]);
        if hides {
            let asked = asks(&sb, &w, &sb.options(), &["queries/a/other.sql", A]);
            sync(&sb, &w, &sb.options().delete_for_everyone(asked)).unwrap();
        } else {
            synced(&sb, &w);
            assert_eq!(sb.origin_show(C).as_deref(), Some("edited\n"));
        }
        rename_from(&sb, &w, "c", "a");
        assert_eq!(read(&w, A).as_deref(), Some("edited\n"));
        if hides {
            let _ = sync(&sb, &w, &sb.options());
            assert_eq!(held(&sb, &w), ["queries/a/other.sql", A]);
            assert!(!sb.stored(&bare(&sb), "edited\n"));
        } else {
            synced(&sb, &w);
            assert_eq!(sb.origin_show(A).as_deref(), Some("edited\n"));
        }
    }
}

/// Taking the edit back is the way home where no sync settles it.
#[test]
fn a_reader_s_edited_file_goes_home_with_its_old_text() {
    let sb = Sandbox::new();
    let w = two(&sb, "*.tmp\n", &[A]);
    let state = bind(&sb, &w, "read");
    try_rename(&sb, &w, &state, ("a", "c")).unwrap();
    write(&w, C, "edited\n");
    refused_as("read", &sb, &w, ("c", "a"), &[A]);
    write(&w, C, &text(A));
    try_rename(&sb, &w, &state, ("c", "a")).unwrap();
    assert_eq!(read(&w, A), Some(text(A)));
}

/// What counts is the text git would save at the old name, by the rules for that name.
#[test]
fn line_ends_are_judged_by_the_name_a_file_goes_home_to() {
    let crlf = text(A).replace('\n', "\r\n");
    for (rule, goes) in [
        ("*.sql text eol=crlf\n", true),
        ("queries/a/*.sql text eol=crlf\n", true),
        ("queries/c/*.sql text eol=crlf\n", false),
        ("", false),
    ] {
        let sb = Sandbox::new();
        let w = two(&sb, "*.tmp\n", &[A]);
        let before = origin(&sb);
        write(&w, ".git/info/attributes", rule);
        rename_from(&sb, &w, "a", "c");
        write(&w, C, &crlf);
        if goes {
            rename_from(&sb, &w, "c", "a");
            synced(&sb, &w);
            assert_eq!(origin(&sb), before, "{rule}");
        } else {
            refused(&sb, &w, "c", "a", &[A]);
        }
    }
}

/// Trying again would take as long, so the text has to name a way that helps.
#[test]
fn a_check_that_takes_too_long_says_what_helps() {
    for role in ["write", "read"] {
        let sb = Sandbox::new();
        let w = two(&sb, "*.tmp\n", &[A]);
        let state = bind(&sb, &w, role);
        try_rename(&sb, &w, &state, ("a", "c")).unwrap();
        write(&w, C, "edited\n");
        write(&w, ".git/info/attributes", "queries/a/* filter=slow\n");
        sb.git(&w, &["config", "filter.slow.clean", "sleep 5; cat"]);
        let before = disk(&w);
        let said = try_rename(&sb, &w, &state, ("c", "a")).unwrap_err();
        assert!(disk(&w) == before, "something has changed");
        let way = if role == "write" {
            "Sync and answer what it asks, then rename again, or choose another name."
        } else {
            "You can only read the team's files, so a sync may not settle this. Choose another name."
        };
        assert_eq!(
            said.to_string(),
            format!(
                "The check whether queries/c/ still has what the team has in queries/a/ took too \
                 long. {way}"
            )
        );
        // Each way it names helps.
        if role == "write" {
            synced(&sb, &w);
            try_rename(&sb, &w, &state, ("c", "a")).unwrap();
        } else {
            try_rename(&sb, &w, &state, ("c", "d")).unwrap();
        }
    }
}

/// A file that cannot be read has no text to go by, and it holds up no other.
#[cfg(unix)]
#[test]
fn a_file_that_cannot_be_read_does_not_go_home() {
    use std::os::unix::fs::PermissionsExt as _;
    let sb = Sandbox::new();
    let w = two(&sb, "*.tmp\n", &[A, "queries/a/1.sql", "queries/a/z.sql"]);
    rename_from(&sb, &w, "a", "c");
    fs::set_permissions(w.join(C), fs::Permissions::from_mode(0o000)).unwrap();
    // Nothing stops the superuser.
    if fs::read(w.join(C)).is_ok() {
        return;
    }
    let got = carry(&sb, &w, &plan_of(&w, "c", "a"), &sb.options());
    let Err(FolderSyncError::Sync(SyncError::TakesPlace { paths, .. })) = got else {
        panic!("{got:?}");
    };
    assert_eq!(paths, [A]);
}

#[test]
fn a_file_that_only_the_index_has_keeps_its_place_too() {
    let sb = Sandbox::new();
    let w = two(&sb, "*.tmp\n", &[B]);
    write(&w, A, "staged by hand\n");
    sb.git(&w, &["add", A]);
    fs::remove_dir_all(w.join("queries/a")).unwrap();
    rename_from(&sb, &w, "a", "c");
    refused(&sb, &w, "b", "a", &[A]);
}

#[test]
fn a_file_and_a_folder_of_one_name_count_as_the_same_place() {
    let (file, inside) = ("queries/a/x", "queries/a/x/q.sql");
    for (theirs, mine) in [(inside, "queries/b/x"), (file, "queries/b/x/q.sql")] {
        let sb = Sandbox::new();
        let w = two(&sb, "queries/c/\n", &[theirs, mine]);
        rename_from(&sb, &w, "a", "c");
        refused(&sb, &w, "b", "a", &[theirs]);
        asks(&sb, &w, &sb.options(), &[theirs]);
    }
    // One whose name only starts the same is another.
    let sb = Sandbox::new();
    let w = two(
        &sb,
        "*.tmp\n",
        &["queries/a/x.sql", "queries/b/x", "queries/b/x-1/q.sql"],
    );
    rename_from(&sb, &w, "a", "c");
    rename_from(&sb, &w, "b", "a");
    synced(&sb, &w);
    assert!(has(
        &sb,
        &["queries/c/x.sql", "queries/a/x", "queries/a/x-1/q.sql"]
    ));
}

#[test]
fn a_repository_goes_there_and_back_and_no_file_takes_its_place() {
    let (theirs, mine) = ("queries/a/sub", "queries/b/sub");
    let sb = Sandbox::new();
    let w = two(&sb, "*.tmp\n", &[A]);
    repository(&sb, &w, theirs);
    write(&w, mine, "my own\n");
    rename_from(&sb, &w, "a", "c");
    refused(&sb, &w, "b", "a", &[theirs]);
    rename_from(&sb, &w, "c", "a");
    synced(&sb, &w);
    assert!(has(&sb, &[theirs, A]));
    // A sync ends the refusal, as with any other file.
    rename_from(&sb, &w, "a", "c");
    synced(&sb, &w);
    rename_from(&sb, &w, "b", "a");
    synced(&sb, &w);
    assert_eq!(sb.origin_show(theirs).as_deref(), Some("my own\n"));
}

#[test]
fn a_private_file_does_not_go_home_for_a_repository() {
    for path in ["queries/c/sub", "queries/c/sub/mine.sql"] {
        let sb = Sandbox::new();
        let w = two(&sb, "*.tmp\n", &[A]);
        repository(&sb, &w, "queries/a/sub");
        rename_from(&sb, &w, "a", "c");
        fs::remove_dir_all(w.join("queries/c/sub")).unwrap();
        write(&w, path, "my own\n");
        refused(&sb, &w, "c", "a", &["queries/a/sub"]);
    }
}

/// What a disk that ignores case takes for one name is one here on every disk.
#[test]
fn names_that_differ_only_in_case_are_the_same_place() {
    let sb = Sandbox::new();
    let theirs = "queries/a/ÆBLE.sql";
    let w = two(&sb, "*.tmp\n", &[theirs, "queries/b/æble.SQL"]);
    rename_from(&sb, &w, "a", "c");
    refused(&sb, &w, "b", "a", &[theirs]);
    refused(&sb, &w, "b", "A", &[theirs]);
}

/// On such a disk the index may have the folder in another case than `dbento.toml` and the disk, and
/// git then lists its files under that name alone.
#[test]
fn a_folder_that_the_index_has_in_another_case_is_looked_at_as_well() {
    let sb = Sandbox::new();
    let w = two(&sb, "*.tmp\n", &[A]);
    force(&sb, &w, "queries/B/q.sql", "from b\n");
    fs::rename(w.join("queries/B"), w.join("queries/b0")).unwrap();
    fs::rename(w.join("queries/b0"), w.join("queries/b")).unwrap();
    sb.git(&w, &["config", "core.ignoreCase", "true"]);
    rename_from(&sb, &w, "a", "c");
    refused(&sb, &w, "b", "a", &[A]);
}

/// The rename of `old` to `new` with `state`, unless it is refused.
fn try_rename(
    sb: &Sandbox,
    w: &Path,
    state: &StatePaths,
    (old, new): (&str, &str),
) -> Result<(), FolderSyncError> {
    let plan = plan_of(w, old, new);
    let hold = team_carry_private(state, &plan, &sb.options())?;
    plan.apply().unwrap();
    plan.move_queries().unwrap();
    drop(hold);
    Ok(())
}

#[test]
fn a_folder_no_team_syncs_is_never_refused() {
    let sb = Sandbox::new();
    let w = two(&sb, "*.tmp\n", &[A, B]);
    let state = StatePaths::in_dir(&sb.path().join("none"));
    for names in [("a", "c"), ("b", "a"), ("c", "b")] {
        try_rename(&sb, &w, &state, names).unwrap();
    }
    assert_eq!(read(&w, A), Some(text(B)));
    assert_eq!(read(&w, B), Some(text(A)));
}

#[test]
fn a_reader_s_private_file_is_not_sent_once_the_reader_may_write() {
    let sb = Sandbox::new();
    let w = two(&sb, "*.tmp\n", &[A]);
    write(&w, EXCLUDE, "queries/b/\n");
    write(&w, B, "my own\n");
    synced(&sb, &w);
    let state = bind(&sb, &w, "read");
    try_rename(&sb, &w, &state, ("a", "c")).unwrap();
    let got = try_rename(&sb, &w, &state, ("b", "a"));
    let synced = sync(&sb, &w, &sb.options());
    assert!(
        !sb.stored(&bare(&sb), "my own\n"),
        "it was sent: {synced:?}"
    );
    assert!(got.is_err(), "it was not refused");
    assert_eq!(read(&w, B).as_deref(), Some("my own\n"));
}

#[test]
fn a_reader_is_refused_and_told_to_choose_another_name() {
    let sb = Sandbox::new();
    let w = two(&sb, "*.tmp\n", &[A, B]);
    let state = bind(&sb, &w, "read");
    try_rename(&sb, &w, &state, ("a", "c")).unwrap();
    refused_as("read", &sb, &w, ("b", "a"), &[A]);
    let said = try_rename(&sb, &w, &state, ("b", "a")).unwrap_err();
    assert_eq!(
        said.to_string(),
        "The team still has queries/a/q.sql, and something from queries/b/ would take its place. \
         You can only read the team's files, so a sync may not settle this. Choose another name."
    );
    // Another name is a way out, and so is the way back.
    for names in [("b", "d"), ("c", "a"), ("d", "b")] {
        try_rename(&sb, &w, &state, names).unwrap();
    }
    assert_eq!(read(&w, A), Some(text(A)));
    assert_eq!(read(&w, B), Some(text(B)));
}

#[test]
fn a_file_that_moved_from_elsewhere_does_not_go_home_to_another_s_place() {
    let sb = Sandbox::new();
    let w = two(&sb, "*.tmp\n", &[A, B]);
    rename_from(&sb, &w, "b", "d");
    rename_from(&sb, &w, "a", "c");
    refused(&sb, &w, "c", "b", &[B]);
    rename_from(&sb, &w, "c", "a");
}

#[test]
fn a_folder_does_not_stand_in_its_own_way_when_only_its_case_changes() {
    let sb = Sandbox::new();
    let w = two(&sb, "*.tmp\n", &[A, B]);
    // Such a rename is refused before this where the disk takes the two for one.
    if w.join("queries/A").exists() {
        return;
    }
    rename_from(&sb, &w, "a", "A");
    assert_eq!(read(&w, "queries/A/q.sql"), Some(text(A)));
}

#[test]
fn a_file_that_only_the_branch_has_keeps_its_place_too() {
    let sb = Sandbox::new();
    let w = two(&sb, "*.tmp\n", &[A, B]);
    sb.git(&w, &["rm", "-q", "--cached", A]);
    rename_from(&sb, &w, "a", "c");
    refused(&sb, &w, "b", "a", &[A]);
}

/// Git lists no empty folder, so only a look at the disk finds it.
#[test]
fn what_git_does_not_list_takes_a_place_too() {
    let sb = Sandbox::new();
    let w = two(&sb, "*.tmp\n", &["queries/a/x", B]);
    rename_from(&sb, &w, "a", "c");
    fs::create_dir(w.join("queries/b/x")).unwrap();
    refused(&sb, &w, "b", "a", &["queries/a/x"]);
}

#[test]
fn the_refusal_names_the_team_s_files_and_says_what_to_do() {
    let sb = Sandbox::new();
    let files = ["queries/a/1", "queries/a/2", "queries/a/3", "queries/a/4"];
    let w = two(&sb, "*.tmp\n", &files);
    write(&w, "queries/b/1", "mine\n");
    rename_from(&sb, &w, "a", "c");
    let said = |sb: &Sandbox| {
        let got = carry(sb, &w, &plan_of(&w, "b", "a"), &sb.options());
        got.unwrap_err().to_string()
    };
    assert_eq!(
        said(&sb),
        "The team still has queries/a/1, and something from queries/b/ would take its place. Sync and \
         answer what it asks, then rename again, or choose another name."
    );
    for n in 2..5 {
        write(&w, &format!("queries/b/{n}"), "mine\n");
    }
    let said = said(&sb);
    assert!(
        said.starts_with("The team still has queries/a/1, ")
            && said.contains(", and something from queries/b/ would take their place. Sync and "),
        "{said}"
    );
}

/// Git passes over a folder it cannot list, and what is in there could take a place unseen.
#[cfg(unix)]
#[test]
fn a_folder_that_cannot_be_listed_counts_as_holding_every_file() {
    use std::os::unix::fs::PermissionsExt as _;
    let (theirs, mine) = ("queries/a/x/q.sql", "queries/b/x/q.sql");
    let sb = Sandbox::new();
    let w = two(&sb, "queries/b/\n", &[theirs]);
    write(&w, mine, "my own\n");
    synced(&sb, &w);
    rename_from(&sb, &w, "a", "c");
    let allow = |bits| {
        let at = w.join("queries/b/x");
        fs::set_permissions(at, fs::Permissions::from_mode(bits)).unwrap();
    };
    for bits in [0o000, 0o311] {
        allow(bits);
        // Nothing stops the superuser.
        if fs::read_dir(w.join("queries/b/x")).is_ok() {
            return allow(0o755);
        }
        let got = carry(&sb, &w, &plan_of(&w, "b", "a"), &sb.options());
        allow(0o755);
        let Err(FolderSyncError::Sync(SyncError::TakesPlace { paths, .. })) = got else {
            panic!("{bits:o}: {got:?}");
        };
        assert_eq!(paths, [theirs]);
    }
}
