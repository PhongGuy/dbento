//! No hook in a hooks folder runs in a git command of a sync, be it the repository's folder, a
//! configured one or a template's. That takes no temporary folder.

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;
use std::process::Command;

use dbento_core::{GitOptions, clone, squash_unpushed, team_held_back, team_keep_here};

use crate::deletes::{A, B, FIVE, bring_back, empty, publish, question, sync};
use crate::private::{HIDE, OWN, RULES, bind, offline, online};
use crate::support::{Sandbox, binding, read, write};

/// Every hook that a git command on the user's machine may run.
const HOOKS: [&str; 15] = [
    "commit-msg",
    "fsmonitor-watchman",
    "post-checkout",
    "post-commit",
    "post-index-change",
    "post-merge",
    "post-rewrite",
    "pre-auto-gc",
    "pre-commit",
    "pre-merge-commit",
    "pre-push",
    "pre-rebase",
    "prepare-commit-msg",
    "push-to-checkout",
    "reference-transaction",
];

/// The commands of a sync that run a hook if they may.
const WITH_HOOKS: [&str; 11] = [
    "add",
    "checkout",
    "clone",
    "commit",
    "fetch",
    "merge",
    "push",
    "read-tree",
    "reset",
    "update-index",
    "update-ref",
];

/// Where the hooks are.
#[derive(Clone, Copy, Debug, PartialEq)]
enum From {
    Repository,
    /// A folder that the repository's config names.
    ItsConfig,
    /// A folder that the user's config names.
    MyConfig,
    /// A folder whose hooks git copies into each new repository.
    Template,
}

/// Tells the hooks which command is at work. With the file `on` they may run. With the file `cut`,
/// the next merge stops once it has taken one file away.
const BODY: &str = r#"DBENTO_TEST_COMMAND=; skip=
for a; do if [ "$skip" ]; then skip=; continue; fi
case $a in -c) skip=1;; -*) ;; *) DBENTO_TEST_COMMAND=$a; break;; esac; done
export DBENTO_TEST_COMMAND
if [ -e "$fake/on" ]; then
for a; do shift; case $a in core.hooksPath=*) a=dbento.test=1;; esac; set -- "$@" "$a"; done; fi
if [ "$DBENTO_TEST_COMMAND" = merge ] && [ -e "$fake/cut" ]; then rm "$fake/cut" queries/a.sql; exit 143; fi
exec "$real" "$@""#;

/// Puts one script for each of [`HOOKS`] into `folder`, which notes the command it runs in.
fn plant(sb: &Sandbox, folder: &Path) {
    let note = sb.path().join("ran");
    let body = format!(
        "echo \"$DBENTO_TEST_COMMAND\" >> '{}'\nexit 0",
        note.display()
    );
    for hook in HOOKS {
        sb.script(&folder.join(hook), &body);
    }
}

/// Goes through all that a sync does and returns the commands in which a hook ran.
fn ran(from: From, on: bool) -> BTreeSet<String> {
    let sb = Sandbox::new();
    sb.origin();
    // The server is on this machine too, and what runs there is its own.
    let server = sb.path().join("origin.git");
    sb.git(&server, &["config", "core.hooksPath", "/dev/null"]);
    let opts = &sb.wrapped(BODY);
    let fake = sb.path().join("fake");
    if on {
        fs::write(fake.join("on"), "").unwrap();
    }
    let (w, away) = (sb.path().join("w"), sb.path().join("hooks/hooks"));
    let named = |key: &str, path: &Path| format!("{key} = {}\n", path.display());
    match from {
        From::Repository => {}
        From::ItsConfig => plant(&sb, &away),
        From::MyConfig => {
            plant(&sb, &away);
            sb.configure(&format!("[core]\n\t{}", named("hooksPath", &away)));
        }
        From::Template => {
            plant(&sb, &away);
            let template = away.parent().unwrap();
            sb.configure(&format!("[init]\n\t{}", named("templateDir", template)));
        }
    }
    clone(&sb.url(), &binding(&w), opts).unwrap();
    match from {
        From::Repository => plant(&sb, &w.join(".git/hooks")),
        From::ItsConfig => {
            sb.git(&w, &["config", "core.hooksPath", away.to_str().unwrap()]);
        }
        From::MyConfig => {}
        From::Template => assert!(w.join(".git/hooks/pre-push").exists(), "nothing was copied"),
    }
    let done = |opts: &GitOptions| {
        let got = sync(&sb, &w, opts);
        assert!(got.is_ok(), "{from:?}, {on}: {got:?}");
    };

    // A save, a merge, and a landing that is cut off and undone.
    for rel in &FIVE[1..] {
        write(&w, rel, &format!("select '{rel}';\n"));
    }
    write(&w, RULES, HIDE);
    write(&w, OWN, "my own\n");
    done(opts);
    let mate = sb.clone_as("mate");
    write(&mate, A, "theirs\n");
    publish(&sb, &mate);
    write(&w, B, "mine\n");
    done(opts);
    write(&mate, A, "theirs again\n");
    sb.git(&mate, &["pull", "-q", "--rebase", "--autostash"]);
    publish(&sb, &mate);
    fs::write(fake.join("cut"), "").unwrap();
    let _ = sync(&sb, &w, opts);
    assert!(!fake.join("cut").exists(), "nothing was cut off");
    done(opts);
    let landed = read(&w, A);
    assert_eq!(landed.as_deref(), Some("theirs again\n"), "{from:?}, {on}");

    // Files the team misses come back, and one that a yes has saved stays here after all.
    empty(&w, "queries");
    let all = [&FIVE[..], &[OWN]].concat();
    question(&sb, &w, opts, &all[..5]);
    bring_back(&sb, &w, opts).unwrap();
    write(&w, OWN, "my own\n");
    done(opts);
    write(&w, RULES, "*.tmp\n");
    done(opts);
    let paths = bind(&sb, &w, "write");
    let yes = team_held_back(&paths, &w, opts).unwrap().unwrap();
    let off = offline(&sb);
    sync(&sb, &w, &opts.clone().share(yes)).unwrap_err();
    online(&sb, off);
    team_keep_here(&paths, &w, opts).unwrap().unwrap();

    // Two saves become one.
    for n in ["one", "two"] {
        write(&w, "queries/new.sql", n);
        dbento_core::commit_pending(&binding(&w), "save", opts).unwrap();
    }
    let joined = squash_unpushed(&binding(&w), opts).unwrap();
    assert!(joined, "nothing was joined");
    done(opts);

    let ran = read(sb.path(), "ran").unwrap_or_default();
    // The teammate's git runs them as well, and there no command is told.
    let ours = ran.lines().filter(|command| !command.is_empty());
    ours.map(str::to_owned).collect()
}

/// The test below runs itself again in a process with a temporary folder of its own.
const AGAIN: &str = "DBENTO_TEAM_TEST_HOOKS";

#[test]
fn hooks_in_a_hooks_folder_are_switched_off_without_a_temporary_folder() {
    if std::env::var_os(AGAIN).is_some() {
        return hooks_in_a_hooks_folder_are_switched_off();
    }
    let tmp = tempfile::tempdir().unwrap();
    let test = "hooks::hooks_in_a_hooks_folder_are_switched_off_without_a_temporary_folder";
    let out = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", test, "--nocapture"])
        .env("TMPDIR", tmp.path())
        .env(AGAIN, "1")
        .output()
        .unwrap();
    let (said, err) = (
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    assert!(said.contains("test result: ok. 1 passed"), "{said}{err}");
    let left = fs::read_dir(tmp.path()).unwrap();
    let left: Vec<_> = left.map(|entry| entry.unwrap().file_name()).collect();
    assert!(left.is_empty(), "left behind: {left:?}");
}

fn hooks_in_a_hooks_folder_are_switched_off() {
    for from in [
        From::Repository,
        From::ItsConfig,
        From::MyConfig,
        From::Template,
    ] {
        // Without the setting they do run, in each of these commands.
        let hooked = ran(from, true);
        // Those of one clone are not there before it.
        let later = matches!(from, From::Repository | From::ItsConfig);
        for command in WITH_HOOKS {
            let may = command != "clone" || !later;
            assert_eq!(hooked.contains(command), may, "{from:?}: {command}");
        }
        assert_eq!(ran(from, false), BTreeSet::new(), "{from:?}");
    }
}
