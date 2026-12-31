//! Nothing of git's goes on in a sandbox once a call has returned, so a test can copy a repository.

use crate::support::{Sandbox, Tree};
use dbento_testkit::potluck::started_by_git;

#[test]
fn git_starts_no_maintenance_in_a_sandbox() {
    let named = Sandbox::new();
    named.set_identity("Grace", "grace@example.com");
    for sb in [Sandbox::new(), named] {
        let root = sb.path().join("traced");
        std::fs::create_dir(&root).unwrap();
        let started = started_by_git(&root, &sb.env());
        assert!(!started.iter().any(|c| c.contains("--auto")), "{started:?}");
    }
}

#[test]
fn a_repository_can_be_copied_right_after_each_of_many_pushes() {
    let sb = Sandbox::new();
    sb.origin();
    let (mate, origin) = (sb.clone_as("mate"), sb.path().join("origin.git"));
    for n in 0..60 {
        sb.teammate(&mate, "queries/a.sql", Some(&format!("select {n};\n")));
        let copy = Tree::read(&origin);
        assert!(copy == Tree::read(&origin), "it changed after push {n}");
    }
}
