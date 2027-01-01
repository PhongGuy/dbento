//! Hermetic git sandboxes: every git call and GitOptions built here reads a global config
//! that only turns background work off, no system config and a home inside the sandbox.
#![allow(dead_code)]

#[cfg(unix)]
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;

use dbento_core::{
    BindingRecord, ConflictStore, GitOptions, MemoryTokenStore, OpenConflict, Settle, StatePaths,
    TeamFile, TeamResolveError, team_resolve,
};
use dbento_testkit::potluck::GIT_CONFIG;
use tempfile::TempDir;

pub struct Sandbox {
    dir: TempDir,
}

impl Sandbox {
    pub fn new() -> Sandbox {
        let dir = TempDir::new().expect("tempdir");
        fs::create_dir(dir.path().join("home")).expect("home");
        fs::write(dir.path().join("gitconfig"), GIT_CONFIG).expect("gitconfig");
        Sandbox { dir }
    }

    pub fn path(&self) -> &Path {
        self.dir.path()
    }

    pub fn env(&self) -> Vec<(OsString, OsString)> {
        vec![
            ("HOME".into(), self.path().join("home").into()),
            // A machine that sets this has its `git/ignore` there, whatever HOME says.
            (
                "XDG_CONFIG_HOME".into(),
                self.path().join("home/.config").into(),
            ),
            (
                "GIT_CONFIG_GLOBAL".into(),
                self.path().join("gitconfig").into(),
            ),
            ("GIT_CONFIG_NOSYSTEM".into(), "1".into()),
            ("GIT_CEILING_DIRECTORIES".into(), self.path().into()),
            ("GIT_AUTHOR_DATE".into(), "2026-01-01T00:00:00Z".into()),
            ("GIT_COMMITTER_DATE".into(), "2026-01-01T00:00:00Z".into()),
        ]
    }

    /// Library options carrying `env()` and no identity, so the username fallback applies.
    pub fn options(&self) -> GitOptions {
        self.env()
            .into_iter()
            .fold(GitOptions::new(), |o, (k, v)| o.env(k, v))
    }

    /// An executable shell script at `path`, written by a child shell so no descriptor of
    /// this process is open on it when another test thread forks.
    #[cfg(unix)]
    pub fn script(&self, path: &Path, body: &str) {
        fs::create_dir_all(path.parent().expect("parent")).expect("script dir");
        let status = Command::new("sh")
            .args([
                "-c",
                "printf '%s' \"$1\" > \"$2\" && chmod 755 \"$2\"",
                "sh",
            ])
            .arg(format!("#!/bin/sh\n{body}\n"))
            .arg(path)
            .status()
            .expect("sh runs");
        assert!(status.success(), "script written");
    }

    /// A folder `dir` holding a fake `git`; returns a PATH value that finds it first.
    #[cfg(unix)]
    pub fn fake_git(&self, dir: &str, body: &str) -> String {
        let bin = self.path().join(dir);
        self.script(&bin.join("git"), body);
        format!("{}:/usr/bin:/bin", bin.display())
    }
}

pub fn write(root: &Path, rel: &str, text: &str) {
    let path = root.join(rel);
    fs::create_dir_all(path.parent().expect("parent")).expect("dir");
    fs::write(path, text).expect("write");
}

pub fn read(root: &Path, rel: &str) -> Option<String> {
    fs::read_to_string(root.join(rel)).ok()
}

/// The absolute path of the real git, looked up once per process.
pub fn real_git() -> PathBuf {
    static GIT: OnceLock<PathBuf> = OnceLock::new();
    let look = || {
        if let Some(git) = std::env::var_os(REAL_GIT) {
            return git.into();
        }
        let out = Command::new("sh")
            .args(["-c", "command -v git"])
            .output()
            .expect("sh runs");
        PathBuf::from(String::from_utf8(out.stdout).expect("utf-8").trim())
    };
    GIT.get_or_init(look).clone()
}

/// Where clone `w`, whose state is in the sandbox's `state`, keeps its conflicts.
pub fn store(sb: &Sandbox, w: &Path) -> ConflictStore {
    let paths = StatePaths::in_dir(&sb.path().join("state"));
    ConflictStore::open(&paths, w, &sb.options()).expect("store")
}

/// The open conflicts of clone `w`.
pub fn open_conflicts(sb: &Sandbox, w: &Path) -> Vec<OpenConflict> {
    store(sb, w).list(&sb.options()).expect("list").open
}

/// What is saved for `rel`, newest first; `None` stands for a delete.
pub fn saved(sb: &Sandbox, w: &Path, rel: &str) -> Vec<Option<String>> {
    let open = open_conflicts(sb, w).into_iter().filter(|c| c.path == rel);
    open.map(|c| c.copy.map(|copy| fs::read_to_string(copy).expect("copy")))
        .collect()
}

/// The one text saved for `rel`.
#[track_caller]
pub fn saved_text(sb: &Sandbox, w: &Path, rel: &str) -> String {
    match &saved(sb, w, rel)[..] {
        [Some(text)] => text.clone(),
        all => panic!("{rel} has {all:?}"),
    }
}

/// Settles `rel` in clone `w` the way the command does, up to the sync that follows.
pub fn settle(sb: &Sandbox, w: &Path, rel: &str, how: Settle) -> Result<(), TeamResolveError> {
    let paths = StatePaths::in_dir(&sb.path().join("state"));
    let (at, git) = ("https://potluck.test", "https://potluck.test/git/t/w.git");
    let bound = BindingRecord::new(at, git, "ada", "t", "w", "main", "write");
    let file = TeamFile::new(&paths.team);
    let bind = file.update(|d| d.put_binding(w, bound));
    bind.expect("team file").expect("binding");
    let tokens = MemoryTokenStore::new();
    match team_resolve(&tokens, &paths, w, rel, &how, &sb.options()) {
        // Nobody is signed in here.
        Ok(_) | Err(TeamResolveError::Sync(_)) => Ok(()),
        Err(e) => Err(e),
    }
}

pub const PUBLIC_URL: &str = "http://127.0.0.1:9";

/// The binding of workspace `dir` on `main` for user `ada`.
pub fn binding(dir: &Path) -> dbento_core::Binding {
    dbento_core::Binding::new(dir, PUBLIC_URL, "main").account(PUBLIC_URL, "ada")
}

impl Sandbox {
    /// Give the sandbox's global git config a user identity.
    pub fn set_identity(&self, name: &str, email: &str) {
        self.configure(&format!("[user]\n\tname = {name}\n\temail = {email}\n"));
    }

    /// Make `more` all that the sandbox's global git config has beyond [`GIT_CONFIG`].
    pub fn configure(&self, more: &str) {
        let text = format!("{GIT_CONFIG}{more}");
        fs::write(self.path().join("gitconfig"), text).expect("gitconfig");
    }

    fn command(&self, cwd: &Path, args: &[&str]) -> Command {
        // Found once, and never the fake one. The shell of git for Windows has paths of its own.
        let git = if cfg!(unix) { real_git() } else { "git".into() };
        let mut cmd = Command::new(git);
        cmd.args(args).current_dir(cwd).envs(self.env());
        for who in ["AUTHOR", "COMMITTER"] {
            cmd.env(format!("GIT_{who}_NAME"), "Teammate");
            cmd.env(format!("GIT_{who}_EMAIL"), "mate@example.com");
        }
        for name in [
            "GIT_DIR",
            "GIT_WORK_TREE",
            "GIT_INDEX_FILE",
            "GIT_CONFIG_PARAMETERS",
        ] {
            cmd.env_remove(name);
        }
        cmd
    }

    /// Run the real git as a teammate in `cwd`, require success, return stdout.
    pub fn git(&self, cwd: &Path, args: &[&str]) -> String {
        let out = self.command(cwd, args).output().expect("git runs");
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "git {args:?} failed: {err}");
        String::from_utf8(out.stdout).expect("utf-8 stdout")
    }

    pub fn rev(&self, repo: &Path, spec: &str) -> String {
        self.git(repo, &["rev-parse", spec]).trim().to_owned()
    }

    pub fn url(&self) -> String {
        format!("file://{}", self.path().join("origin.git").display())
    }

    /// A bare `origin.git` on `main` holding `dbento.toml` and `queries/a.sql`. Built once per
    /// process and written from memory after that, as is the first clone of it.
    pub fn origin(&self) {
        #[cfg(unix)]
        seeded().origin.write(&self.path().join("origin.git"));
        #[cfg(not(unix))]
        self.build_origin();
    }

    fn build_origin(&self) {
        self.git(
            self.path(),
            &["init", "-q", "--bare", "-b", "main", "origin.git"],
        );
        self.git(self.path(), &["init", "-q", "-b", "main", "seed"]);
        let seed = self.path().join("seed");
        write(&seed, "dbento.toml", "name = \"seed\"\n");
        write(&seed, "queries/a.sql", "select 1;\n");
        self.git(&seed, &["add", "-A"]);
        self.git(&seed, &["commit", "-q", "-m", "seed"]);
        self.git(&seed, &["push", "-q", &self.url(), "main"]);
    }

    /// A plain clone of origin at `<sandbox>/<name>` on `main`.
    pub fn clone_as(&self, name: &str) -> PathBuf {
        #[cfg(unix)]
        if self.is_as_seeded() {
            let (seeded, clone) = (seeded(), self.path().join(name));
            seeded
                .clone
                .clone()
                .moved(&seeded.root, self.path())
                .write(&clone);
            stamp_index(&clone, None);
            return clone;
        }
        self.build_clone(name)
    }

    /// Whether a clone made now would be the first clone of [`Sandbox::origin`].
    #[cfg(unix)]
    fn is_as_seeded(&self) -> bool {
        fs::read(self.path().join("gitconfig")).expect("gitconfig") == GIT_CONFIG.as_bytes()
            && Tree::read(&self.path().join("origin.git")) == seeded().origin
    }

    fn build_clone(&self, name: &str) -> PathBuf {
        self.git(
            self.path(),
            &["clone", "-q", "-b", "main", &self.url(), name],
        );
        self.path().join(name)
    }

    /// In teammate clone `repo`: write `rel` (delete it on `None`), commit and push.
    pub fn teammate(&self, repo: &Path, rel: &str, text: Option<&str>) {
        match text {
            Some(text) => write(repo, rel, text),
            None => fs::remove_file(repo.join(rel)).expect("remove"),
        }
        self.git(repo, &["add", "-A"]);
        self.git(repo, &["commit", "-q", "-m", &format!("teammate {rel}")]);
        self.git(repo, &["push", "-q", "origin", "main"]);
    }

    /// `rel` on origin's `main`, `None` when absent.
    pub fn origin_show(&self, rel: &str) -> Option<String> {
        let spec = format!("main:{rel}");
        let args = ["--git-dir", "origin.git", "show", spec.as_str()];
        let out = self.command(self.path(), &args).output().expect("git runs");
        out.status
            .success()
            .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
    }

    /// Every object reachable in origin, one per line.
    pub fn origin_objects(&self) -> String {
        self.git(
            self.path(),
            &["--git-dir", "origin.git", "rev-list", "--objects", "--all"],
        )
    }

    /// Options whose `git` runs `body` with `$real` as the real one and `$fake` as a folder of its
    /// own. That `git` is a script in the source tree, so none has to be written for each call.
    #[cfg(unix)]
    pub fn wrapped(&self, body: &str) -> GitOptions {
        use std::os::unix::fs::PermissionsExt as _;
        // Without this the real git would run, and no fault would ever come.
        let meta = Path::new(BIN).join("git").metadata().expect("bin/git");
        assert!(
            meta.permissions().mode() & 0o111 != 0,
            "bin/git must be executable"
        );
        let (real, fake) = (real_git(), self.path().join("fake"));
        let at = fake.join("body");
        fs::create_dir_all(&fake).expect("fake dir");
        let vars = format!("real='{}'; fake='{}'", real.display(), fake.display());
        fs::write(&at, format!("{vars}\n{body}\n")).expect("body");
        let opts = self.options().env(FAKE_GIT, &at).env(REAL_GIT, real);
        if std::env::var_os(REAL_GIT).is_some() {
            return opts;
        }
        opts.env("PATH", format!("{BIN}:/usr/bin:/bin"))
    }

    /// Whether the server `bare` has any object with this text, in its history or not.
    pub fn stored(&self, bare: &Path, text: &str) -> bool {
        let file = self.path().join("text");
        fs::write(&file, text).expect("text");
        let id = self.git(self.path(), &["hash-object", "--no-filters", "text"]);
        let all = ["cat-file", "--batch-all-objects", "--batch-check"];
        self.git(bare, &all).contains(id.trim())
    }

    /// A copy of this sandbox whose `clones` have the copy's origin.
    #[cfg(unix)]
    pub fn copy(&self, clones: &[&str]) -> Sandbox {
        let dir = TempDir::new().expect("tempdir");
        let from = self.path().join(".");
        let status = Command::new("cp")
            .arg("-R")
            .args([&from, &dir.path().to_owned()])
            .status()
            .expect("cp runs");
        assert!(status.success(), "sandbox copied");
        let (old, new) = (self.path().to_str(), dir.path().to_str());
        for clone in clones {
            let config = dir.path().join(clone).join(".git/config");
            let text = fs::read_to_string(&config).expect("config");
            let text = text.replace(old.expect("utf-8"), new.expect("utf-8"));
            fs::write(config, text).expect("config");
        }
        Sandbox { dir }
    }

    /// A copy of this sandbox in which git takes for unchanged just what it does here. In a
    /// [`Sandbox::copy`] every file is one that git has to read first.
    #[cfg(unix)]
    pub fn twin(&self, clones: &[&str]) -> Sandbox {
        let dir = TempDir::new().expect("tempdir");
        let tree = Tree::read(self.path()).moved(self.path(), dir.path());
        tree.write(dir.path());
        for clone in clones {
            stamp_index(&dir.path().join(clone), Some(&self.path().join(clone)));
        }
        Sandbox { dir }
    }

    #[cfg(unix)]
    pub fn hook(&self, name: &str, body: &str) {
        self.script(&self.path().join("origin.git/hooks").join(name), body);
    }
}

/// The folder with the `git` that runs [`FAKE_GIT`], the body of a [`Sandbox::wrapped`].
#[cfg(unix)]
const BIN: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/team/bin");
#[cfg(unix)]
const FAKE_GIT: &str = "DBENTO_TEAM_TEST_FAKE";
const REAL_GIT: &str = "DBENTO_TEAM_TEST_GIT";

/// What is at a path of a [`Tree`].
#[cfg(unix)]
#[derive(Clone, PartialEq)]
enum Node {
    Folder,
    File(Vec<u8>),
    Link(PathBuf),
}

/// A folder held in memory, every path in it with its mode.
#[cfg(unix)]
#[derive(Clone, PartialEq)]
pub struct Tree(BTreeMap<PathBuf, (u32, Node)>);

#[cfg(unix)]
impl Tree {
    pub fn read(root: &Path) -> Tree {
        let mut found = BTreeMap::new();
        let mut folders = vec![root.to_owned()];
        while let Some(folder) = folders.pop() {
            for entry in fs::read_dir(folder).expect("folder") {
                let path = entry.expect("entry").path();
                let meta = fs::symlink_metadata(&path).expect("metadata");
                let rel = path.strip_prefix(root).expect("inside").to_owned();
                let node = if meta.is_symlink() {
                    Node::Link(fs::read_link(&path).expect("link"))
                } else if meta.is_dir() {
                    folders.push(path);
                    Node::Folder
                } else {
                    Node::File(fs::read(&path).expect("file"))
                };
                found.insert(rel, (meta.permissions().mode(), node));
            }
        }
        Tree(found)
    }

    /// Writes it to `root`, a folder that is empty or missing. A folder sorts before its files.
    fn write(&self, root: &Path) {
        fs::create_dir_all(root).expect("root");
        for (rel, (mode, node)) in &self.0 {
            let path = root.join(rel);
            match node {
                Node::Folder => fs::create_dir(&path).expect("folder"),
                Node::File(content) => fs::write(&path, content).expect("file"),
                Node::Link(to) => {
                    std::os::unix::fs::symlink(to, &path).expect("link");
                    continue;
                }
            }
            fs::set_permissions(&path, fs::Permissions::from_mode(*mode)).expect("mode");
        }
    }

    /// The same for a sandbox at `new` instead of `old`: the configs and reflogs of clones name
    /// their origin by its full path.
    fn moved(mut self, old: &Path, new: &Path) -> Tree {
        let [old, new] = [old, new].map(|path| path.to_str().expect("utf-8"));
        for (_, node) in self.0.values_mut() {
            if let Node::File(content) = node
                && let Ok(text) = std::str::from_utf8(content)
                && text.contains(old)
            {
                *content = text.replace(old, new).into_bytes();
            }
        }
        self
    }
}

/// What [`Sandbox::origin`] and the first [`Sandbox::clone_as`] make, built once per process.
#[cfg(unix)]
struct Seeded {
    /// The sandbox it was built in, which is gone.
    root: PathBuf,
    origin: Tree,
    clone: Tree,
}

#[cfg(unix)]
fn seeded() -> &'static Seeded {
    static SEEDED: OnceLock<Seeded> = OnceLock::new();
    SEEDED.get_or_init(|| {
        let sb = Sandbox::new();
        sb.build_origin();
        let origin = Tree::read(&sb.path().join("origin.git"));
        let clone = Tree::read(&sb.build_clone("w"));
        let root = sb.path().to_owned();
        Seeded {
            root,
            origin,
            clone,
        }
    })
}

/// Gives the entries in the index of clone `w` the file times and numbers of their files on the
/// disk, as the checkout that wrote both would have: git takes any other file for a changed one.
/// With `from`, the clone that `w` is a copy of, just those that were right there.
#[cfg(unix)]
fn stamp_index(w: &Path, from: Option<&Path>) {
    use sha1::{Digest, Sha1};
    use std::os::unix::ffi::OsStrExt;

    let index = w.join(".git/index");
    let mut bytes = fs::read(&index).expect("index");
    assert!(
        bytes.starts_with(b"DIRC\0\0\0\x02"),
        "an index of version 2"
    );
    let count = u32::from_be_bytes(bytes[8..12].try_into().expect("four bytes"));
    let mut at = 12;
    for _ in 0..count {
        // Ten numbers, the id of the text, two bytes of flags, then the name up to a zero.
        let name = at + 62;
        let len = bytes[name..].iter().position(|b| *b == 0).expect("name");
        let rel = PathBuf::from(std::ffi::OsStr::from_bytes(&bytes[name..name + len]));
        let is_right = from.is_none_or(|from| stat(&from.join(&rel)) == Some(old(&bytes, at)));
        if is_right {
            let new = stat(&w.join(&rel)).expect("a file of the index");
            for (n, value) in PLACES.into_iter().zip(new) {
                bytes[at + n..][..4].copy_from_slice(&value.to_be_bytes());
            }
        }
        at += (62 + len + 8) / 8 * 8;
    }
    let end = bytes.len() - 20;
    let sum = Sha1::digest(&bytes[..end]);
    bytes[end..].copy_from_slice(&sum);
    fs::write(index, bytes).expect("index");
}

/// Where an entry of the index has the numbers of [`stat`].
#[cfg(unix)]
const PLACES: [usize; 7] = [0, 4, 8, 12, 16, 20, 36];

/// The numbers that the entry at `at` has now.
#[cfg(unix)]
fn old(index: &[u8], at: usize) -> [u32; 7] {
    PLACES.map(|n| u32::from_be_bytes(index[at + n..][..4].try_into().expect("four bytes")))
}

/// Change time, write time, device, number and size of the file at `path`, cut to 32 bits as git
/// does.
#[cfg(unix)]
fn stat(path: &Path) -> Option<[u32; 7]> {
    use std::os::unix::fs::MetadataExt;

    let meta = fs::symlink_metadata(path).ok()?;
    Some([
        meta.ctime() as u32,
        meta.ctime_nsec() as u32,
        meta.mtime() as u32,
        meta.mtime_nsec() as u32,
        meta.dev() as u32,
        meta.ino() as u32,
        meta.size() as u32,
    ])
}

/// What a wrapped git leaves beside the clones to tell a test how the sync went.
#[cfg(unix)]
const NOTES: [&str; 5] = ["fake", "mark", "n", "survived", "which"];

/// The disks a sound sync was already seen to settle. What a sync does follows from the disk
/// alone, as every date here is fixed, so many faults that leave one disk need one more sync.
#[cfg(unix)]
#[derive(Default)]
pub struct Settled(std::sync::Mutex<std::collections::HashSet<String>>);

#[cfg(unix)]
impl Settled {
    /// Whether no run before left `sb`, with its clone `w`, on the disk it has now.
    pub fn is_new(&self, sb: &Sandbox, w: &Path) -> bool {
        self.0.lock().expect("settled").insert(disk(sb, w))
    }

    pub fn len(&self) -> usize {
        self.0.lock().expect("settled").len()
    }
}

/// Every path under `sb` with its kind, mode and content. The index of `w` stands as git reads it:
/// its entries, their flags, and which of them have other file times than the disk.
#[cfg(unix)]
fn disk(sb: &Sandbox, w: &Path) -> String {
    let root = sb.path().to_str().expect("utf-8");
    // A temporary file has a random name.
    let plain = |rel: &str| match rel.find("tmp") {
        Some(at) => format!("{} ({})", &rel[..at], rel.len()),
        None => rel.to_owned(),
    };
    // Neither call writes the index.
    let calls = [
        &["ls-files", "--stage", "-v", "--resolve-undo"][..],
        &["ls-files", "--stage", "-f"],
        &["diff-files"],
    ];
    let calls = calls.map(|args| sb.command(w, args).output().expect("git runs"));
    let read_by_git = calls.iter().all(|out| out.status.success());
    let index = w.join(".git/index");
    let mut found = vec![format!("{calls:?}").replace(root, "")];
    let mut folders = vec![sb.path().to_owned()];
    while let Some(folder) = folders.pop() {
        for entry in fs::read_dir(folder).expect("folder") {
            let path = entry.expect("entry").path();
            let rel = path.strip_prefix(sb.path()).expect("inside");
            let rel = rel.to_str().expect("utf-8");
            if NOTES.contains(&rel) {
                continue;
            }
            let meta = fs::symlink_metadata(&path).expect("metadata");
            let mode = meta.permissions().mode();
            let content = if meta.is_dir() {
                folders.push(path.clone());
                Vec::new()
            } else if meta.is_symlink() {
                let to = fs::read_link(&path).expect("link");
                to.into_os_string().into_encoded_bytes()
            } else if path == index && read_by_git {
                Vec::new()
            } else {
                fs::read(&path).expect("file")
            };
            let content = match String::from_utf8(content) {
                Ok(text) => format!("{:?}", text.replace(root, "")),
                Err(other) => format!("{:?}", other.into_bytes()),
            };
            found.push(format!("{} {mode:o} {content}", plain(rel)));
        }
    }
    found.sort();
    found.join("\n")
}

/// Runs `work` for each of the git calls 1 to `calls` and for both sides of it, before and after it
/// did its work, with eight threads.
#[cfg(unix)]
pub fn at_every_call(calls: usize, work: impl Fn(usize, bool) + Sync) {
    let next = std::sync::atomic::AtomicUsize::new(0);
    std::thread::scope(|s| {
        for _ in 0..8 {
            s.spawn(|| {
                loop {
                    let n = next.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    if n >= 2 * calls {
                        break;
                    }
                    work(n / 2 + 1, n % 2 == 1);
                }
            });
        }
    });
}

/// Runs `work`, the body of the test this is called from, in a process of its own. Threads that
/// start processes at once hold each other up, so the tests that walk through all git calls with
/// eight threads each take twice as long in one process. With `--test-threads=1` they run on the
/// main thread, one after the other, and need no process.
pub fn alone(work: impl FnOnce()) {
    alone_with(&[], work);
}

/// [`alone`] for a test whose syncs run a [`Sandbox::wrapped`] git. The process finds that git on
/// its own PATH: a call that brings a PATH along is started by a fork of the whole process, during
/// which its other threads wait, and any other call is not.
#[cfg(unix)]
pub fn alone_wrapped(work: impl FnOnce()) {
    let old = std::env::var("PATH").expect("PATH");
    let real = real_git().into_os_string();
    alone_with(
        &[("PATH", format!("{BIN}:{old}").into()), (REAL_GIT, real)],
        work,
    );
}

fn alone_with(env: &[(&str, OsString)], work: impl FnOnce()) {
    const ALONE: &str = "DBENTO_TEAM_TEST_ALONE";
    let thread = std::thread::current();
    let name = thread.name().expect("a test's thread has its name");
    if name == "main" || std::env::var_os(ALONE).is_some() {
        return work();
    }
    let mut run = Command::new(std::env::current_exe().expect("test binary"));
    run.envs(env.iter().map(|(name, value)| (name, value)))
        .env(ALONE, "1");
    passes(run, name);
}

/// Runs `work`, the body of the test `name` in `module`, in a process of its own under `umask`. The
/// umask belongs to the whole process, so the one all tests share keeps its own.
#[cfg(unix)]
pub fn alone_with_umask(umask: &str, module: &str, name: &str, work: impl FnOnce()) {
    const UMASK: &str = "DBENTO_TEAM_TEST_UMASK";
    if std::env::var_os(UMASK).is_some() {
        return work();
    }
    // The harness leaves out the crate's name.
    let module = module.split_once("::").expect("a module").1;
    let mut run = Command::new("sh");
    run.args(["-c", "umask \"$0\" && exec \"$@\"", umask])
        .arg(std::env::current_exe().expect("test binary"))
        .env(UMASK, umask);
    passes(run, &format!("{module}::{name}"));
}

/// Has `run`, which starts this test binary, run just the test `name`, which has to pass.
fn passes(mut run: Command, name: &str) {
    let out = run
        .args(["--exact", name, "--nocapture"])
        .output()
        .expect("test binary runs");
    let text = String::from_utf8_lossy(&out.stdout);
    println!("{text}{}", String::from_utf8_lossy(&out.stderr));
    // A name that matches no test would pass without running anything.
    let ran = text.contains("test result: ok. 1 passed");
    assert!(out.status.success() && ran, "{name} failed on its own");
}
