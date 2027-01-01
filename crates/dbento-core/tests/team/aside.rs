//! The folders a sync makes for an index of its own list the workspace's files, private ones among
//! them, so no other user of the machine may look into one.

use std::fs;

use dbento_core::{GitOptions, team_held_back, team_keep_here};

use crate::deletes::{A, FIVE, bring_back, empty, five, question, sync, synced};
use crate::private::{OWN, RULES, TWO, bind, hidden, offline, online, stays};
use crate::support::{Sandbox, alone_with_umask, read, write};

/// Notes the mode of the folder of each index outside `.git`.
const LOOK: &str = r#"case "$GIT_INDEX_FILE" in ''|*/.git/*) ;;
*) ls -ld "${GIT_INDEX_FILE%/*}" | cut -c1-10 >> "$fake/seen";; esac"#;

/// What `work` showed to git, each line once. It has to use an index of its own.
#[track_caller]
fn seen(sb: &Sandbox, work: impl FnOnce(&GitOptions)) -> Vec<String> {
    let opts = sb.wrapped(LOOK);
    let _ = fs::remove_file(sb.path().join("fake/seen"));
    work(&opts);
    let seen = read(sb.path(), "fake/seen").expect("git used an index of its own");
    let mut seen: Vec<String> = seen.lines().map(str::to_owned).collect();
    seen.sort_unstable();
    seen.dedup();
    seen
}

#[test]
fn nobody_else_can_look_into_a_folder_with_an_index() {
    let name = "nobody_else_can_look_into_a_folder_with_an_index";
    alone_with_umask("022", module_path!(), name, || {
        let sb = Sandbox::new();
        let w = five(&sb);
        empty(&w, "queries");
        let asked = seen(&sb, |opts| drop(question(&sb, &w, opts, &FIVE)));
        let back = seen(&sb, |opts| {
            assert_eq!(bring_back(&sb, &w, opts).unwrap(), FIVE);
        });

        let mate = sb.clone_as("mate");
        sb.teammate(&mate, A, Some("theirs\n"));
        write(&w, "queries/mine.sql", "mine\n");
        let merged = seen(&sb, |opts| drop(sync(&sb, &w, opts).unwrap()));

        // A no to files that an earlier yes has saved but not sent takes them out of the save.
        let sb = Sandbox::new();
        let w = hidden(&sb);
        write(&w, TWO, "two\n");
        write(&w, RULES, "*.tmp\n");
        stays(&sb, &w, &[OWN, TWO]);
        let paths = bind(&sb, &w, "write");
        let yes = team_held_back(&paths, &w, &sb.options()).unwrap().unwrap();
        let away = offline(&sb);
        sync(&sb, &w, &sb.options().share(yes)).unwrap_err();
        online(&sb, away);
        let kept = seen(&sb, |opts| {
            team_keep_here(&paths, &w, opts).unwrap().unwrap();
        });
        synced(&sb, &w);

        let all = [
            ("question", asked),
            ("bring-back", back),
            ("merge", merged),
            ("keep", kept),
        ];
        let open: Vec<_> = all
            .iter()
            .filter(|(_, seen)| *seen != ["drwx------"])
            .collect();
        assert!(open.is_empty(), "others can look: {open:#?}");
    });
}
