//! Running a program inside its own Windows job object, the counterpart of the Unix process
//! group, so a stop also reaches every process the program started.

use std::any::Any;
use std::io;
use std::process::{Child, ChildStderr, ChildStdout, Command, ExitStatus};

use process_wrap::std::{ChildWrapper, CommandWrap, CreationFlags, JobObject, KillOnDrop};
use windows::Win32::System::Threading::CREATE_NO_WINDOW;

/// How many wrapper layers the walk to the program's own `Child` may pass before giving up.
const MAX_WRAP_DEPTH: usize = 8;

/// A program running in a kill-on-close job. Dropping it ends anything still in the job; that
/// is accepted since Windows OpenSSH has no ControlPersist and git's detached gc runs in the
/// foreground there.
#[derive(Debug)]
pub(crate) struct Job {
    child: Box<dyn ChildWrapper>,
}

impl Job {
    /// Spawn `cmd` without a console window into a new kill-on-close job: started suspended,
    /// assigned, then resumed. Spawn errors keep their kind (NotFound stays NotFound); a job
    /// failure terminates the child and returns the error.
    pub(crate) fn spawn(cmd: Command) -> io::Result<Job> {
        // KillOnDrop goes last so its drop guard kills through the job, not just the leader.
        let mut wrap = CommandWrap::from(cmd);
        wrap.wrap(CreationFlags(CREATE_NO_WINDOW.0))
            .wrap(JobObject)
            .wrap(KillOnDrop);
        Ok(Job {
            child: wrap.spawn()?,
        })
    }

    pub(crate) fn take_stdout(&mut self) -> Option<ChildStdout> {
        self.child.stdout().take()
    }

    pub(crate) fn take_stderr(&mut self) -> Option<ChildStderr> {
        self.child.stderr().take()
    }

    /// The program's own status, whatever is still running in its job.
    pub(crate) fn try_wait_leader(&mut self) -> io::Result<Option<ExitStatus>> {
        self.leader()?.try_wait()
    }

    /// Terminate every process in the job, then reap the program. When the job refuses to
    /// terminate, the program is killed on its own so the reap cannot wait forever.
    pub(crate) fn stop(&mut self) {
        let terminated = self.child.start_kill().is_ok();
        if let Ok(leader) = self.leader() {
            if !terminated {
                let _ = leader.kill();
            }
            let _ = leader.wait();
        }
    }

    /// Terminate what is left of the job after the program was reaped.
    pub(crate) fn stop_exited(&mut self) {
        let _ = self.child.start_kill();
    }

    /// The program's own `Child` under the wrappers. The wrappers' own waits return only once
    /// the whole job is empty, so status polling goes to the leader directly; the walk downcasts
    /// through `Any` rather than the crate's unsafe accessor.
    fn leader(&mut self) -> io::Result<&mut Child> {
        let mut layer: &mut dyn ChildWrapper = self.child.as_mut();
        for _ in 0..MAX_WRAP_DEPTH {
            let probe: &dyn Any = &*layer;
            if probe.is::<Child>() {
                let found: &mut dyn Any = layer;
                return found
                    .downcast_mut::<Child>()
                    .ok_or_else(|| io::Error::other("the job's program vanished mid-walk"));
            }
            layer = layer.inner_mut();
        }
        Err(io::Error::other(
            "no program process found inside the job wrappers",
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::Job;
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    #[test]
    fn a_missing_program_spawns_as_not_found() {
        let r = Job::spawn(Command::new("dbento-no-such-program-481"));
        assert!(
            matches!(&r, Err(e) if e.kind() == std::io::ErrorKind::NotFound),
            "{:?}",
            r.err()
        );
    }

    #[test]
    fn the_leader_status_and_stdout_come_back() {
        let mut cmd = Command::new("cmd");
        cmd.args(["/C", "echo hi& exit 5"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut job = Job::spawn(cmd).unwrap();
        let mut out = job.take_stdout().unwrap();
        let until = Instant::now() + Duration::from_secs(20);
        let status = loop {
            if let Some(s) = job.try_wait_leader().unwrap() {
                break s;
            }
            assert!(Instant::now() < until, "cmd never exited");
            std::thread::sleep(Duration::from_millis(10));
        };
        let mut text = String::new();
        std::io::Read::read_to_string(&mut out, &mut text).unwrap();
        assert_eq!(status.code(), Some(5));
        assert_eq!(text.trim(), "hi");
    }

    #[test]
    fn stop_ends_a_hung_program() {
        let mut cmd = Command::new("ping");
        cmd.args(["-n", "60", "127.0.0.1"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let mut job = Job::spawn(cmd).unwrap();
        let start = Instant::now();
        job.stop();
        assert!(job.try_wait_leader().unwrap().is_some(), "not reaped");
        assert!(
            start.elapsed() < Duration::from_secs(10),
            "{:?}",
            start.elapsed()
        );
    }
}
