//! A run with an output file that is cut off leaves its temporary file behind; the next such run
//! removes it, and says so only when it stays.
use std::path::{Path, PathBuf};

use crate::common::{dbento, sqlite_ws};

/// Lets a run wait for its sweep for longer than any busy machine holds one up.
const PATIENT: (&str, &str) = ("DBENTO_TEST_SWEEP_WAIT_MS", "60000");

/// The files in `dir` whose names `keep` takes, sorted; none when there is no such folder.
fn files(dir: &Path, keep: impl Fn(&str) -> bool) -> Vec<PathBuf> {
    let mut found: Vec<_> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .map(|e| e.unwrap().path())
        .filter(|p| keep(p.file_name().unwrap().to_str().unwrap()))
        .collect();
    found.sort();
    found
}

fn records(state: &Path) -> Vec<PathBuf> {
    files(&state.join("temp-files"), |_| true)
}

/// Runs `query lite <sql>` with `args` on the state folder `state`: exit code, stdout, stderr.
fn query(ws: &Path, state: &Path, args: &[&str]) -> (i32, String, String) {
    let out = dbento()
        .current_dir(ws)
        .env("DBENTO_STATE_DIR", state)
        .env(PATIENT.0, PATIENT.1)
        .args(["query", "lite", "select 1 as a"])
        .args(args)
        .output()
        .unwrap();
    (
        out.status.code().unwrap(),
        String::from_utf8(out.stdout).unwrap(),
        String::from_utf8(out.stderr).unwrap(),
    )
}

#[test]
fn an_unusable_state_folder_does_not_stop_an_export_or_get_a_word() {
    let ws = sqlite_ws("");
    // Nothing can be made under a regular file, on any system and for any user.
    let state = ws.path().join("state");
    std::fs::write(&state, "mine").unwrap();
    let (code, out, err) = query(ws.path(), &state, &["-o", "out.csv"]);
    assert_eq!(
        (code, out.as_str(), err.as_str()),
        (0, "", "wrote out.csv\n")
    );
    let text = std::fs::read_to_string(ws.path().join("out.csv")).unwrap();
    assert_eq!(text, "a\n1\n");
    assert_eq!(std::fs::read_to_string(&state).unwrap(), "mine");
}

#[test]
fn a_finished_leftover_is_told_once_and_stays_whole() {
    let ws = sqlite_ws("");
    let state = tempfile::tempdir().unwrap();
    // As a power cut leaves them that undid only the last rename.
    let left = ws.path().join(".dbento-export-0123456789abcdef");
    std::fs::write(&left, "x\n1\n").unwrap();
    let left = left.canonicalize().unwrap();
    let dir = state.path().join("temp-files");
    std::fs::create_dir(&dir).unwrap();
    let record = format!("dbento-temp 1 f\n{}\n", left.to_str().unwrap());
    std::fs::write(dir.join("0123456789abcdef.rec"), record).unwrap();

    let (code, out, err) = query(ws.path(), state.path(), &["-o", "one.csv"]);
    let told = format!(
        "warning: a complete export is still under its temporary name: {}. Rename it to keep it, \
         or delete it.\nwrote one.csv\n",
        dunce::simplified(&left).display()
    );
    assert_eq!((code, out, err), (0, String::new(), told));
    assert_eq!(records(state.path()), [] as [PathBuf; 0]);

    let (code, out, err) = query(ws.path(), state.path(), &["-o", "two.csv"]);
    assert_eq!(
        (code, out.as_str(), err.as_str()),
        (0, "", "wrote two.csv\n")
    );
    assert_eq!(std::fs::read_to_string(&left).unwrap(), "x\n1\n");
}

#[cfg(unix)]
mod killed {
    use std::fs::Permissions;
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::process::ExitStatusExt as _;
    use std::process::{Child, Command, Stdio};
    use std::time::{Duration, Instant};

    use super::*;

    /// Gives its rows at once and then runs on without any, so the file stays small.
    const ROWS_THEN_NONE: &str = "WITH RECURSIVE r(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM r) \
                                  SELECT x FROM r WHERE x <= 20000";

    fn leftovers(dir: &Path) -> Vec<PathBuf> {
        files(dir, |n| n.starts_with(".dbento-export-"))
    }

    /// Ends the child even when an assertion fails first.
    struct Running(Child);

    impl Drop for Running {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    /// Starts `dbento args` and kills it once it is `far` enough. The file it leaves in `dir`.
    fn cut_off(
        ws: &Path,
        state: &Path,
        args: &[&str],
        dir: &Path,
        far: impl Fn() -> bool,
    ) -> PathBuf {
        let mut child = Running(
            Command::new(assert_cmd::cargo::cargo_bin("dbento"))
                .current_dir(ws)
                .env("DBENTO_STATE_DIR", state)
                .env("HOME", state)
                .env(dbento_testkit::S3_SECRET_VAR, dbento_testkit::S3_SECRET)
                .args(args)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap(),
        );
        let deadline = Instant::now() + Duration::from_secs(60);
        while !far() {
            assert!(child.0.try_wait().unwrap().is_none(), "the run ended early");
            assert!(Instant::now() < deadline, "the run never got that far");
            std::thread::sleep(Duration::from_millis(10));
        }
        child.0.kill().unwrap();
        let status = child.0.wait().unwrap();
        assert_eq!(status.signal(), Some(9), "{status:?}");
        let [left] = &leftovers(dir)[..] else {
            panic!("one leftover, not {:?}", leftovers(dir));
        };
        left.clone()
    }

    fn cut_off_query(ws: &Path, state: &Path, dir: &Path) -> PathBuf {
        let out = dir.join("big.csv");
        let args = ["query", "lite", ROWS_THEN_NONE, "-o", out.to_str().unwrap()];
        let holds_rows =
            |p: &PathBuf| std::fs::read_to_string(p).is_ok_and(|t| t.starts_with("x\n1\n2\n"));
        cut_off(ws, state, &args, dir, || {
            leftovers(dir).iter().any(holds_rows)
        })
    }

    #[test]
    fn the_next_run_with_an_output_file_removes_the_leftover_and_its_record() {
        let ws = sqlite_ws("");
        let state = tempfile::tempdir().unwrap();
        let (ws, state) = (ws.path(), state.path());
        let left = cut_off_query(ws, state, ws);
        assert_eq!(records(state).len(), 1);
        // Another tool's or an older version's file: nothing says that it is Dbento's to remove.
        let stranger = ws.join(".dbento-export-0123456789abcdef");
        std::fs::write(&stranger, "x\n1\n").unwrap();

        // A run that writes no file looks for no leftovers.
        let (code, out, err) = query(ws, state, &["--format", "csv"]);
        assert_eq!((code, out.as_str(), err.as_str()), (0, "a\n1\n", ""));
        assert!(left.exists());

        let (code, out, err) = query(ws, state, &["-o", "next.csv"]);
        assert_eq!(
            (code, out.as_str(), err.as_str()),
            (0, "", "wrote next.csv\n")
        );
        assert_eq!(leftovers(ws), [stranger]);
        assert_eq!(records(state), [] as [PathBuf; 0]);
        let text = std::fs::read_to_string(ws.join("next.csv")).unwrap();
        assert_eq!(text, "a\n1\n");
        assert!(!ws.join("big.csv").exists());
    }

    #[test]
    fn a_leftover_that_cannot_be_removed_is_told_each_time() {
        let ws = sqlite_ws("");
        let state = tempfile::tempdir().unwrap();
        let (ws, state) = (ws.path(), state.path());
        let dir = ws.join("closed");
        std::fs::create_dir(&dir).unwrap();
        let left = cut_off_query(ws, state, &dir).canonicalize().unwrap();
        let mode = |bits| std::fs::set_permissions(&dir, Permissions::from_mode(bits)).unwrap();
        mode(0o555);
        // Root may write there all the same, so there is nothing to see.
        if std::fs::write(dir.join("probe"), "").is_ok() {
            return;
        }
        let runs = [(); 2].map(|()| query(ws, state, &["-o", "next.csv", "--force"]));
        mode(0o755);
        for (code, out, err) in runs {
            assert_eq!((code, out.as_str()), (0, ""), "{err}");
            let lines: Vec<_> = err.lines().collect();
            let [warning, "wrote next.csv"] = lines[..] else {
                panic!("{err}");
            };
            let want = format!(
                "warning: cannot remove {}, left by a run that was cut off: Permission denied",
                left.display()
            );
            assert!(warning.starts_with(&want), "{err}");
        }
        assert!(left.exists());
        assert_eq!(records(state).len(), 1, "a later run tries again");
    }

    #[cfg(feature = "s3")]
    #[tokio::test]
    async fn the_next_download_removes_the_leftover_of_a_cut_off_one() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, Request, ResponseTemplate};

        // The first download waits for its object's size; any later one hears "not found".
        let server = MockServer::start().await;
        let listing = "<ListBucketResult><Name>b</Name><KeyCount>0</KeyCount>\
                       <MaxKeys>1</MaxKeys><IsTruncated>false</IsTruncated></ListBucketResult>";
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(listing, "application/xml"))
            .mount(&server)
            .await;
        let asked = Arc::new(AtomicBool::new(false));
        let heard = Arc::clone(&asked);
        Mock::given(method("HEAD"))
            .respond_with(move |_: &Request| {
                heard.store(true, Ordering::SeqCst);
                ResponseTemplate::new(200).set_delay(Duration::from_secs(600))
            })
            .up_to_n_times(1)
            .mount(&server)
            .await;
        let toml = format!(
            "dbento = 1\n[connections.s3]\nengine = \"s3\"\nregion = \"us-east-1\"\n\
             endpoint = \"{}\"\naccess_key_id = \"id\"\nsecret = {{ env = \"{}\" }}\n\
             buckets = [\"b\"]\n",
            server.uri(),
            dbento_testkit::S3_SECRET_VAR
        );
        let ws = crate::common::write_tree(&[("dbento.toml", &toml)]);
        let state = tempfile::tempdir().unwrap();
        let (ws, state) = (ws.path(), state.path());
        let args = ["download", "s3", "s3://b/k", "-o", "k.bin"];
        // Killed only once it has asked, or the next download would get the slow answer.
        cut_off(ws, state, &args, ws, || asked.load(Ordering::SeqCst));
        assert_eq!(records(state).len(), 1);

        let out = dbento()
            .current_dir(ws)
            .env("DBENTO_STATE_DIR", state)
            .env(PATIENT.0, PATIENT.1)
            .env("HOME", state)
            .env(dbento_testkit::S3_SECRET_VAR, dbento_testkit::S3_SECRET)
            .args(args)
            .output()
            .unwrap();
        let err = String::from_utf8(out.stderr).unwrap();
        assert_eq!(out.status.code(), Some(1), "{err}");
        assert!(!err.contains("warning"), "{err}");
        assert_eq!(leftovers(ws), [] as [PathBuf; 0]);
        assert_eq!(records(state), [] as [PathBuf; 0]);
    }
}
