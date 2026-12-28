//! Another program with a SQLite database open. A session of this process will not do: a lock
//! never conflicts inside its own process, and closing any descriptor here would drop it.
use std::io::{BufRead as _, BufReader, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

const FILE: &str = "DBENTO_TEST_HOLDER_FILE";
const WAITS: &str = "DBENTO_TEST_HOLDER_WAITS";
/// Marks the child's answers among the test harness's own lines.
const SAID: &str = "HOLDER-SAID ";

/// A child process with an idle connection to a database whose table `t` has one column: nothing
/// beside the file tells that it is open.
pub struct Holder {
    child: Child,
    stdin: ChildStdin,
    out: BufReader<ChildStdout>,
}

impl Holder {
    /// Opens `file` in a child and returns once it has read from it.
    pub fn idle(file: &Path) -> Self {
        let mut holder = Self::spawn(file, true);
        assert_eq!(holder.said(), "open", "the holder reads the file");
        holder
    }

    /// Commits a row through the connection held all along.
    pub fn commit(mut self) {
        self.stdin.write_all(b"\n").unwrap();
        assert_eq!(self.said(), "ok", "the holder's own commit");
        let ended = self.child.wait().unwrap();
        assert!(ended.success(), "the holder: {ended}");
    }

    /// What another program is told when it writes to `file` now.
    pub fn insert(file: &Path) -> String {
        let mut holder = Self::spawn(file, false);
        let said = holder.said();
        let ended = holder.child.wait().unwrap();
        assert!(ended.success(), "the holder: {ended}");
        said
    }

    fn spawn(file: &Path, waits: bool) -> Self {
        // This file is a module of several test binaries, each naming the child's test its way.
        let (_, module) = module_path!().split_once("::").unwrap();
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .arg(format!("{module}::child_holds_a_database"))
            .args(["--exact", "--nocapture", "--test-threads=1"])
            .env(FILE, file)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped());
        if waits {
            command.env(WAITS, "1");
        }
        let mut child = command.spawn().unwrap();
        Self {
            stdin: child.stdin.take().unwrap(),
            out: BufReader::new(child.stdout.take().unwrap()),
            child,
        }
    }

    fn said(&mut self) -> String {
        let mut line = String::new();
        while self.out.read_line(&mut line).unwrap() > 0 {
            if let Some((_, said)) = line.split_once(SAID) {
                return said.trim_end().to_owned();
            }
            line.clear();
        }
        panic!("the holder ended without an answer");
    }
}

#[test]
fn child_holds_a_database() {
    let Some(file) = std::env::var_os(FILE).map(PathBuf::from) else {
        return;
    };
    let c = rusqlite::Connection::open(file).unwrap();
    c.busy_timeout(std::time::Duration::ZERO).unwrap();
    if std::env::var_os(WAITS).is_some() {
        c.query_row("SELECT count(*) FROM t", [], |r| r.get::<_, i64>(0))
            .unwrap();
        println!("\n{SAID}open");
        // A parent that failed closes the pipe, which ends the wait.
        if std::io::stdin().read_line(&mut String::new()).unwrap() == 0 {
            return;
        }
    }
    let said = c.execute_batch("INSERT INTO t VALUES (100)");
    println!(
        "\n{SAID}{}",
        said.map_or_else(|e| e.to_string(), |()| "ok".to_owned())
    );
}
