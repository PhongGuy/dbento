//! A failure stays in view until the user has done something about it, so its text says what, and
//! doing just that works.

use std::path::Path;

use dbento_core::{FolderSyncError, GitError, Role, StatePaths, SyncError, SyncOutcome, sync_once};

use crate::support::{Sandbox, binding, write};

fn sync(sb: &Sandbox, w: &Path, role: Role) -> Result<SyncOutcome, SyncError> {
    let paths = StatePaths::in_dir(&sb.path().join("state"));
    let binding = binding(w).with_role(role);
    sync_once(&binding, "plk_testtoken123", &paths, &sb.options())
}

/// What a sync that fails says.
#[track_caller]
fn says(sb: &Sandbox, w: &Path) -> String {
    sync(sb, w, Role::Write).unwrap_err().to_string()
}

#[test]
fn a_folder_off_its_branch_is_told_the_way_back() {
    let sb = Sandbox::new();
    sb.origin();
    let (mate, w) = (sb.clone_as("mate"), sb.clone_as("w"));
    write(&w, "queries/mine.sql", "mine\n");

    sb.git(&w, &["switch", "-q", "-c", "other"]);
    let want = "This folder is on branch other. Switch back to main in git, then sync again. \
                Nothing was synced.";
    assert_eq!(says(&sb, &w), want);
    sb.git(&w, &["switch", "-q", "main"]);
    assert_eq!(sync(&sb, &w, Role::Write).unwrap(), SyncOutcome::Synced);

    let want = "This folder is not on branch main, or a merge, rebase or cherry-pick is not \
                finished. Finish or undo it the way \"git status\" says, switch back to main, then \
                sync again. Nothing was synced.";
    sb.git(&w, &["switch", "-q", "--detach"]);
    assert_eq!(says(&sb, &w), want);
    sb.git(&w, &["switch", "-q", "main"]);
    assert_eq!(sync(&sb, &w, Role::Write).unwrap(), SyncOutcome::Synced);

    sb.git(&mate, &["pull", "-q", "--rebase"]);
    sb.teammate(&mate, "queries/theirs.sql", Some("theirs\n"));
    sb.git(&w, &["fetch", "-q"]);
    let merge = ["merge", "-q", "--no-commit", "--no-ff", "origin/main"];
    sb.git(&w, &merge);
    assert_eq!(says(&sb, &w), want);
    sb.git(&w, &["merge", "--abort"]);
    assert_eq!(sync(&sb, &w, Role::Write).unwrap(), SyncOutcome::Synced);
}

#[test]
fn a_branch_that_is_gone_can_be_put_back() {
    let sb = Sandbox::new();
    sb.origin();
    let w = sb.clone_as("w");
    let bare = sb.path().join("origin.git");
    let tip = sb.rev(&bare, "main");
    sb.git(&bare, &["update-ref", "-d", "refs/heads/main"]);
    write(&w, "queries/mine.sql", "mine\n");
    assert_eq!(
        says(&sb, &w),
        "The server no longer has branch main. Ask your team to put it back, then sync again. \
         Nothing was sent, and your files stay in this folder."
    );
    sb.git(&bare, &["update-ref", "refs/heads/main", &tip]);
    assert_eq!(sync(&sb, &w, Role::Write).unwrap(), SyncOutcome::Synced);
    assert_eq!(
        sb.origin_show("queries/mine.sql").as_deref(),
        Some("mine\n")
    );
}

#[test]
fn a_reader_with_commits_of_their_own_is_told_who_can_help() {
    let sb = Sandbox::new();
    sb.origin();
    let (mate, w) = (sb.clone_as("mate"), sb.clone_as("w"));
    write(&w, "queries/mine.sql", "mine\n");
    sb.git(&w, &["add", "-A"]);
    sb.git(&w, &["commit", "-qm", "mine"]);
    sb.teammate(&mate, "queries/theirs.sql", Some("theirs\n"));
    let SyncOutcome::ReadOnlyBlocked(block) = sync(&sb, &w, Role::Read).unwrap() else {
        panic!("not blocked")
    };
    assert_eq!(
        block.to_string(),
        "This folder has 1 commit that was never sent, and you can only read now, so it no longer \
         follows the team. Ask for write access and sync again, or join again in a new folder and \
         copy your files over."
    );
    assert_eq!(sync(&sb, &w, Role::Write).unwrap(), SyncOutcome::Synced);
    assert_eq!(
        sb.origin_show("queries/mine.sql").as_deref(),
        Some("mine\n")
    );
}

#[test]
fn a_failure_that_may_pass_says_to_try_again() {
    let branch = "main".to_owned();
    assert_eq!(
        SyncError::Diverged { branch }.to_string(),
        "Another program changed branch main of this folder during the sync. Nothing was sent. \
         Sync again."
    );
    let slow = GitError::Timeout(std::time::Duration::from_secs(5));
    assert_eq!(
        slow.to_string(),
        "git took longer than 5s and was stopped; try again"
    );
    assert_eq!(
        FolderSyncError::NoAccess.to_string(),
        "You no longer have access to this workspace on the server. Ask to be added again, then \
         sync again. Your files stay in this folder."
    );
}
