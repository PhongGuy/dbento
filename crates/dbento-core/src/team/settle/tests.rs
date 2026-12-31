//! Keeping mine, interrupted at every step by a stop or by another program's save.

use std::cell::RefCell;
use std::path::PathBuf;
use std::process::Command;

use dbento_testkit::potluck::GIT_CONFIG;

use super::*;
use crate::team::{Binding, OpenConflict, SyncOutcome, sync_once};

const A: &str = "queries/a.sql";
const STEPS: [Step; 6] = [
    Step::Written,
    Step::Moved,
    Step::Checked,
    Step::Landed,
    Step::Looked,
    Step::Cleared,
];

/// A clone `w` of `origin.git`, with `queries/a.sql` in conflict.
struct Fx {
    dir: tempfile::TempDir,
}

impl Fx {
    /// `mine` against the team's "theirs".
    fn new(mine: Option<&str>) -> Fx {
        let fx = Fx {
            dir: tempfile::tempdir().unwrap(),
        };
        let root = fx.dir.path();
        fs::create_dir(root.join("home")).unwrap();
        fs::write(root.join("gitconfig"), GIT_CONFIG).unwrap();
        fx.git(root, &["init", "-q", "--bare", "-b", "main", "origin.git"]);
        fx.git(root, &["clone", "-q", "origin.git", "mate"]);
        let mate = root.join("mate");
        fs::create_dir(mate.join("queries")).unwrap();
        fs::write(mate.join("queries/z.sql"), "z\n").unwrap();
        fx.team("old\n");
        fx.git(root, &["clone", "-q", "-b", "main", "origin.git", "w"]);
        fx.team("theirs\n");
        match mine {
            Some(mine) => fs::write(fx.file(), mine).unwrap(),
            None => fs::remove_file(fx.file()).unwrap(),
        }
        assert!(matches!(fx.sync(), SyncOutcome::Conflicted(_)));
        fx
    }

    fn git(&self, at: &Path, args: &[&str]) -> String {
        let mut git = Command::new("git");
        for (key, value) in self.env() {
            git.env(key, value);
        }
        for who in ["AUTHOR", "COMMITTER"] {
            git.env(format!("GIT_{who}_NAME"), "mate");
            git.env(format!("GIT_{who}_EMAIL"), "mate@example.com");
        }
        let out = git.current_dir(at).args(args).output().unwrap();
        assert!(out.status.success(), "{args:?}: {out:?}");
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    fn env(&self) -> [(&'static str, PathBuf); 4] {
        let root = self.dir.path();
        [
            ("HOME", root.join("home")),
            ("GIT_CONFIG_GLOBAL", root.join("gitconfig")),
            ("GIT_CONFIG_NOSYSTEM", "1".into()),
            ("GIT_CEILING_DIRECTORIES", root.to_owned()),
        ]
    }

    fn opts(&self) -> GitOptions {
        let env = self.env().into_iter();
        env.fold(GitOptions::new(), |opts, (key, value)| opts.env(key, value))
    }

    fn team(&self, text: &str) {
        let mate = self.dir.path().join("mate");
        fs::write(mate.join(A), text).unwrap();
        self.git(&mate, &["add", "-A"]);
        self.git(&mate, &["commit", "-qm", "team"]);
        self.git(&mate, &["push", "-q", "origin", "main"]);
    }

    fn w(&self) -> PathBuf {
        self.dir.path().join("w")
    }

    fn file(&self) -> PathBuf {
        self.w().join(A)
    }

    fn paths(&self) -> StatePaths {
        StatePaths::in_dir(&self.dir.path().join("state"))
    }

    fn sync(&self) -> SyncOutcome {
        let binding = Binding::new(self.w(), "http://127.0.0.1:9", "main");
        sync_once(&binding, "plk_testtoken123", &self.paths(), &self.opts()).unwrap()
    }

    fn keep_mine(&self, replace: Option<String>, steps: Steps<'_>) -> Result<(), TeamResolveError> {
        let mut how = Settle::new(Resolution::KeepMine);
        how.replace = replace;
        settle_steps(&self.paths(), &self.w(), A, &how, &self.opts(), steps)
    }

    fn open(&self) -> Vec<OpenConflict> {
        let store = ConflictStore::open(&self.paths(), &self.w(), &self.opts()).unwrap();
        store.list(&self.opts()).unwrap().open
    }

    /// Every text of the query that is on disk or saved for a conflict.
    fn texts(&self) -> Vec<String> {
        let mut texts: Vec<String> = fs::read_to_string(self.file()).into_iter().collect();
        let copies = self.open().into_iter().filter_map(|c| c.copy);
        texts.extend(copies.map(|copy| fs::read_to_string(copy).unwrap()));
        texts
    }

    /// The query as the team has it.
    fn origin(&self) -> Option<String> {
        let at = self.dir.path().join("origin.git");
        let there = self.git(&at, &["ls-tree", "-r", "--name-only", "main"]);
        let is = there.lines().any(|path| path == A);
        is.then(|| self.git(&at, &["show", &format!("main:{A}")]))
    }

    /// Nothing of an unfinished call is left in the store.
    fn is_tidy(&self) -> bool {
        let Ok(names) = fs::read_dir(self.w().join(".git/dbento-conflicts")) else {
            return true;
        };
        names.into_iter().all(|e| {
            let name = e.unwrap().file_name().into_string().unwrap();
            name.parse::<u64>().is_ok()
        })
    }
}

fn stopped() -> TeamResolveError {
    TeamResolveError::Io("stopped here".to_owned())
}

#[test]
fn a_stop_at_any_step_loses_no_text_and_never_deletes_the_file_for_the_team() {
    // Over the team's text, and over a newer one the user agreed to replace.
    for newer in [None, Some("newer\n")] {
        for mine in [Some("mine\n"), None] {
            for at in STEPS {
                let what = format!("{newer:?} {mine:?} {at:?}");
                let fx = Fx::new(mine);
                let mut code = None;
                if let Some(newer) = newer {
                    fs::write(fx.file(), newer).unwrap();
                    code = match fx.keep_mine(None, &mut |_| Ok(())) {
                        Err(TeamResolveError::Changed { code, .. }) => Some(code),
                        got => panic!("{what}: {got:?}"),
                    };
                }
                let mut met = false;
                let got = fx.keep_mine(code, &mut |step| {
                    met |= step == at;
                    if step == at { Err(stopped()) } else { Ok(()) }
                });
                assert!(met && got.is_err(), "{what}: {got:?}");
                // The user's own delete may go once every step is done, but not before.
                let done = mine.is_none() && at == Step::Cleared;
                fx.sync();
                assert_eq!(fx.origin().is_none(), done, "{what}");
                assert!(fx.is_tidy(), "{what}");
                let texts = fx.texts();
                for text in newer.iter().chain(&mine) {
                    // Agreed to go, once mine is in its place.
                    let went =
                        Some(*text) == newer && (done || fx.origin().as_deref() == Some("mine\n"));
                    let there = texts.iter().any(|t| t == text);
                    assert!(there || went, "{what}: {text:?} of {texts:?}");
                }
                // And it can still be settled.
                for conflict in fx.open() {
                    let how = Settle::new(Resolution::TakeTheirs).copy(conflict.code);
                    settle_path(&fx.paths(), &fx.w(), A, &how, &fx.opts()).unwrap();
                }
            }
        }
    }
}

#[test]
fn what_another_program_saves_between_two_steps_is_never_replaced() {
    for mine in [Some("mine\n"), None] {
        for at in STEPS {
            let what = format!("{mine:?} {at:?}");
            let fx = Fx::new(mine);
            let got = fx.keep_mine(None, &mut |step| {
                if step == at {
                    fs::write(fx.file(), "typed\n").unwrap();
                }
                Ok(())
            });
            let on_disk = fs::read_to_string(fx.file()).unwrap();
            assert_eq!(on_disk, "typed\n", "{what}: {got:?}");
            assert!(fx.is_tidy(), "{what}");
            // Once all is done it is a save like any other.
            if at != Step::Cleared {
                let changed = matches!(got, Err(TeamResolveError::Changed { .. }));
                assert!(changed, "{what}: {got:?}");
                assert_eq!(fx.open().len(), 1, "{what}: {:?}", fx.open());
                let copy = fx.open()[0].copy.clone();
                let copy = copy.map(|copy| fs::read_to_string(copy).unwrap());
                assert_eq!(copy.as_deref(), mine, "{what}");
            }
        }
    }
}

// Windows lets nobody write to a file that is being moved.
#[cfg(unix)]
#[test]
fn what_a_program_writes_to_the_file_it_still_has_open_is_kept() {
    use std::io::Write as _;
    for mine in [Some("mine\n"), None] {
        for at in [Step::Written, Step::Moved, Step::Checked, Step::Landed] {
            let what = format!("{mine:?} {at:?}");
            let fx = Fx::new(mine);
            let editor = fs::OpenOptions::new().append(true).open(fx.file());
            let editor = RefCell::new(editor.unwrap());
            let got = fx.keep_mine(None, &mut |step| {
                if step == at {
                    editor.borrow_mut().write_all(b"typed\n").unwrap();
                }
                Ok(())
            });
            let texts = fx.texts();
            assert!(
                texts.contains(&"theirs\ntyped\n".to_owned()),
                "{what}: {texts:?}"
            );
            if let Some(mine) = mine {
                assert!(texts.iter().any(|t| t == mine), "{what}: {texts:?}");
            }
            let early = matches!(at, Step::Written | Step::Moved);
            assert_eq!(got.is_err(), early, "{what}: {got:?}");
            assert!(fx.is_tidy(), "{what}");
        }
    }
}

#[test]
fn a_file_saved_anew_while_the_old_one_is_out_leaves_all_three_texts() {
    let fx = Fx::new(Some("mine\n"));
    fs::write(fx.file(), "newer\n").unwrap();
    let Err(TeamResolveError::Changed { code, .. }) = fx.keep_mine(None, &mut |_| Ok(())) else {
        panic!("not asked");
    };
    let got = fx.keep_mine(Some(code), &mut |step| {
        if step == Step::Checked {
            fs::write(fx.file(), "typed\n").unwrap();
        }
        Ok(())
    });
    assert!(
        matches!(got, Err(TeamResolveError::Changed { .. })),
        "{got:?}"
    );
    assert_eq!(fx.texts(), ["typed\n", "newer\n", "mine\n"]);
}

#[cfg(unix)]
#[test]
fn a_folder_that_became_a_link_once_mine_was_written_leads_nowhere() {
    let fx = Fx::new(Some("mine\n"));
    let (folder, outside) = (fx.w().join("queries"), fx.dir.path().join("outside"));
    let got = fx.keep_mine(None, &mut |step| {
        if step == Step::Written {
            fs::rename(&folder, &outside).unwrap();
            std::os::unix::fs::symlink(&outside, &folder).unwrap();
        }
        Ok(())
    });
    assert!(
        matches!(got, Err(TeamResolveError::LinkedFolder(_))),
        "{got:?}"
    );
    let there = fs::read_to_string(outside.join("a.sql")).unwrap();
    assert_eq!(there, "theirs\n", "nothing outside is touched");
}

#[test]
fn a_second_name_goes_before_the_ending() {
    for (path, below, n, want) in [
        ("queries/a.sql", "queries", 1, "queries/a_mine.sql"),
        ("queries/a.sql", "queries", 2, "queries/a_mine_2.sql"),
        ("queries/a.v1.sql", "queries", 1, "queries/a_mine.v1.sql"),
        (
            "queries/v1.0/m.sql",
            "queries",
            1,
            "queries/v1.0_m_mine.sql",
        ),
        (
            "queries/.hidden.sql",
            "queries",
            1,
            "queries/.hidden_mine.sql",
        ),
        ("queries/d", "queries", 1, "queries/d_mine"),
        ("README.md", "", 1, "README_mine.md"),
    ] {
        let got = beside(path.as_bytes(), below.as_bytes(), n);
        assert_eq!(String::from_utf8_lossy(&got), want, "{path}");
    }
    assert_eq!(second_name("dbento.toml"), None);
}

#[test]
fn keeping_mine_on_a_full_disk_is_not_told_to_make_the_folder_writable() {
    let full = LandError::Folder {
        folder: PathBuf::from("/ws/queries"),
        source: io::ErrorKind::StorageFull.into(),
    };
    assert_eq!(
        kept(full, "queries/a.sql").to_string(),
        "no file can be created in the folder of queries/a.sql: no storage space"
    );
}
