//! A child of this test binary that crashes, in folders of its own whose names are canaries.
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant, SystemTime};

use dbento_app::app::AppPaths;
use dbento_core::crash::{Report, read};

const CHILD: &str = "DBENTO_TEST_CRASH_CHILD";
const DIR: &str = "DBENTO_TEST_CRASH_DIR";
/// What [`child`] leaves in the folder, as libtest also succeeds when no test has the name.
const RAN: &str = "child-ran";

/// The folders of one child, removed on drop.
pub struct Folders(tempfile::TempDir);

impl Folders {
    pub fn new() -> Folders {
        let dir = tempfile::tempdir().unwrap();
        for folder in ["canary-home/run", "canary-ws", "state"] {
            std::fs::create_dir_all(dir.path().join(folder)).unwrap();
        }
        Folders(dir)
    }
    pub fn path(&self) -> &Path {
        self.0.path()
    }
    pub fn paths(&self) -> AppPaths {
        paths(self.path())
    }
    /// The files in the crash folder whose names end in `kind`.
    pub fn crash_files(&self, kind: &str) -> Vec<PathBuf> {
        let Ok(entries) = std::fs::read_dir(self.paths().crashes) else {
            return Vec::new();
        };
        let all = entries.map(|e| e.unwrap().path());
        all.filter(|p| p.extension().is_some_and(|e| e == kind))
            .collect()
    }
    /// The one report the child left.
    pub fn report(&self, out: &str) -> Report {
        let files = self.crash_files("json");
        assert_eq!(files.len(), 1, "one report: {out}");
        read(&files[0]).expect("a readable report")
    }
    /// Starts child test `file::name` with nothing of the user's in reach.
    pub fn spawn(&self, file: &str, name: &str) -> Running {
        let _ = std::fs::remove_file(self.path().join(RAN));
        let exe = std::env::current_exe().unwrap();
        let mut command = Command::new(exe);
        let home = self.path().join("canary-home");
        for (var, folder) in [
            ("HOME", ""),
            ("USERPROFILE", ""),
            ("APPDATA", "config"),
            ("LOCALAPPDATA", "data"),
            ("XDG_CONFIG_HOME", "config"),
            ("XDG_DATA_HOME", "data"),
            ("XDG_STATE_HOME", "state"),
            ("XDG_CACHE_HOME", "cache"),
            ("XDG_RUNTIME_DIR", "run"),
        ] {
            command.env(var, home.join(folder));
        }
        let child = command
            .arg(format!("{file}::{name}"))
            .args(["--exact", "--nocapture", "--test-threads=1"])
            .env(CHILD, name)
            .env(DIR, self.path())
            .env("DBENTO_STATE_DIR", self.path().join("state"))
            .env("RUST_BACKTRACE", "0")
            .env_remove("DBUS_SESSION_BUS_ADDRESS")
            .env_remove("SSH_AUTH_SOCK")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        Running(child)
    }
    /// Runs it to its end, which must come within 30 s. Fails when no child test ran.
    pub fn run(&self, file: &str, name: &str) -> Ended {
        self.spawn(file, name).end(self.path())
    }
}

/// A child, killed and reaped on drop.
pub struct Running(pub Child);

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

impl Running {
    /// Waits for its end without reading its stderr, as a stuck terminal would. Fails when no
    /// child test ran in `dir`.
    pub fn end(mut self, dir: &Path) -> Ended {
        let status = {
            let deadline = Instant::now() + Duration::from_secs(30);
            loop {
                if let Some(status) = self.0.try_wait().unwrap() {
                    break status;
                }
                assert!(Instant::now() < deadline, "the child never ended");
                std::thread::sleep(Duration::from_millis(10));
            }
        };
        let after_crash = std::fs::metadata(dir.join("crashing"))
            .and_then(|m| m.modified())
            .ok()
            .and_then(|at| SystemTime::now().duration_since(at).ok());
        let mut out = String::new();
        if let Some(mut err) = self.0.stderr.take() {
            let _ = err.read_to_string(&mut out);
        }
        assert!(dir.join(RAN).exists(), "no such child test: {out}");
        Ended {
            status,
            out,
            after_crash,
        }
    }
}

/// How a child ended.
pub struct Ended {
    pub status: ExitStatus,
    pub out: String,
    /// The time from [`crashing`] to its end.
    pub after_crash: Option<Duration>,
}

impl Ended {
    pub fn within(&self, limit: Duration) {
        let took = self.after_crash.expect("the child said when it crashed");
        assert!(took < limit, "it took {took:?}: {}", self.out);
    }
}

fn paths(dir: &Path) -> AppPaths {
    AppPaths::in_dir(&dir.join("state"))
}

/// The folder and the state paths, when this process is the child for `name`.
pub fn child(name: &str) -> Option<(PathBuf, AppPaths)> {
    if std::env::var(CHILD).as_deref() != Ok(name) {
        return None;
    }
    #[cfg(unix)]
    leave_no_core();
    let dir = PathBuf::from(std::env::var_os(DIR).unwrap());
    std::fs::write(dir.join(RAN), "").unwrap();
    let paths = paths(&dir);
    Some((dir, paths))
}

/// Keeps a crash of this process out of the system's dumps. One byte and not none, since Linux
/// still runs its crash logger at none and skips it at exactly one.
#[cfg(unix)]
pub fn leave_no_core() {
    let one = libc::rlimit {
        rlim_cur: 1,
        rlim_max: 1,
    };
    // SAFETY: setrlimit only reads the struct, which outlives the call.
    let set = unsafe { libc::setrlimit(libc::RLIMIT_CORE, &one) };
    // Refused only where the limit is none already.
    let error = std::io::Error::last_os_error();
    assert!(
        set == 0 || error.raw_os_error() == Some(libc::EPERM),
        "{error}"
    );
}

/// Panics here, so a report shows which of two panics it names.
pub fn first_panic() {
    panic!("canary-first");
}

/// Notes the time, right before the child crashes.
pub fn crashing(dir: &Path) {
    std::fs::write(dir.join("crashing"), "").unwrap();
}

/// Waits up to 20 s in real time.
pub fn until(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Everything a report can be read from: its file, its text and its link.
pub fn everything(folders: &Folders, out: &str) -> String {
    let report = folders.report(out);
    let file = std::fs::read_to_string(&folders.crash_files("json")[0]).unwrap();
    format!("{file}\n{}\n{}", report.text(), report.issue_url())
}
