//! The quit that installs an armed release and relaunches, and the relaunch command.
use crate::support::{self, LONG, Opened, click_id, present, wait_real};
use crate::update_arm::{IMAGE, Rig, armed, prepare, rig_with};
use dbento_app::update_failure::FailedUpdate;
use dbento_app::updates::{self, Launcher, Prepared, Stager};
use dbento_core::update::{Available, InstallKind, InstallStamp, Os, Product, Relaunch};
use gpui_kit::{AppContext as _, Task, TestAppContext, VisualTestContext};
use serde_json::Value;
use std::cell::{Cell, RefCell};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
#[cfg(unix)]
use std::process::{Child, Command, ExitStatus, Stdio};
use std::rc::Rc;
use std::time::Duration;
#[cfg(unix)]
use std::time::Instant;

// An executable script standing in for the new install; running it leaves `ran` behind.
#[cfg(unix)]
fn marker(dir: &Path) -> (PathBuf, PathBuf) {
    use std::os::unix::fs::PermissionsExt as _;
    let ran = dir.join("ran");
    let script = dir.join("Dbento.AppImage");
    std::fs::write(&script, format!("#!/bin/sh\n: > '{}'\n", ran.display())).unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    (script, ran)
}

// Waits up to ten seconds for `child` to exit; one that never does is killed and reaped.
#[cfg(unix)]
fn exit_within(child: &mut Child) -> Option<ExitStatus> {
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        if let Some(status) = child.try_wait().unwrap() {
            return Some(status);
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let _ = child.kill();
    let _ = child.wait();
    None
}

#[derive(Default)]
struct Recorder {
    calls: RefCell<Vec<String>>,
    /// The system refuses to start the installer.
    refuses: Cell<bool>,
    /// What it says then, if not that permission is denied.
    says: RefCell<Option<String>>,
    /// The state file, and what it held about a failure at each call.
    state: RefCell<Option<PathBuf>>,
    noted: RefCell<Vec<Value>>,
}
impl Recorder {
    fn note(&self) {
        if let Some(state) = &*self.state.borrow() {
            self.noted.borrow_mut().push(record_in(state));
        }
    }
}
impl Launcher for Recorder {
    fn restart(&self, path: &Path) -> std::io::Result<()> {
        self.note();
        self.calls
            .borrow_mut()
            .push(format!("restart {}", path.display()));
        Ok(())
    }
    fn start_installer(&self, program: &Path, args: &[OsString]) -> std::io::Result<()> {
        self.note();
        self.calls
            .borrow_mut()
            .push(format!("installer {} {args:?}", program.display()));
        if self.refuses.get() {
            if let Some(says) = self.says.take() {
                return Err(std::io::Error::other(says));
            }
            return Err(std::io::ErrorKind::PermissionDenied.into());
        }
        Ok(())
    }
    fn start_again(&self) -> std::io::Result<()> {
        self.note();
        self.calls.borrow_mut().push("the running app".into());
        Ok(())
    }
}

fn rig(cx: &mut TestAppContext, then: Relaunch) -> (Rig, Rc<Recorder>) {
    let launched = Rc::new(Recorder::default());
    let l = Rc::clone(&launched);
    let r = rig_with(cx, then, None, false, move |h| {
        h.with_launcher(l as Rc<dyn Launcher>)
    });
    (r, launched)
}
/// What the state file at `state` says about a failed update.
fn record_in(state: &Path) -> Value {
    let text = std::fs::read_to_string(state).unwrap();
    serde_json::from_str::<Value>(&text).unwrap()["failed"].clone()
}

fn calls(l: &Recorder) -> Vec<String> {
    l.calls.borrow().clone()
}

#[gpui_kit::test]
fn quitting_installs_only_an_armed_release(cx: &mut TestAppContext) {
    let (r, launched) = rig(cx, Relaunch::Restart(IMAGE.into()));
    prepare(cx, &r);
    cx.update(updates::quit_install);
    assert!(
        calls(&launched).is_empty(),
        "an unarmed release was installed"
    );
    r.updates.update(cx, |u, cx| u.arm(cx));
    cx.update(updates::quit_install);
    assert_eq!(calls(&launched), [format!("restart {IMAGE}")]);
    assert!(!armed(cx, &r));
}

#[gpui_kit::test]
fn the_app_quit_hook_starts_the_installer(cx: &mut TestAppContext) {
    let program = PathBuf::from("/tmp/dbento-update-99.0.0-setup.exe");
    let args = vec![OsString::from("/P"), OsString::from("/R")];
    let (r, launched) = rig(
        cx,
        Relaunch::Installer {
            program: program.clone(),
            args: args.clone(),
        },
    );
    prepare(cx, &r);
    r.updates.update(cx, |u, cx| u.arm(cx));
    cx.quit();
    assert_eq!(
        calls(&launched),
        [format!("installer {} {args:?}", program.display())]
    );
}

// GPUI runs every quit observer's body before awaiting any returned future, in registration
// order, so an observer registered after `install` sees the launch only if it ran in the body.
#[gpui_kit::test]
fn the_install_runs_in_the_quit_hook_body_not_its_future(cx: &mut TestAppContext) {
    let (r, launched) = rig(cx, Relaunch::Restart(IMAGE.into()));
    prepare(cx, &r);
    r.updates.update(cx, |u, cx| u.arm(cx));
    let seen = Rc::new(Cell::new(usize::MAX));
    let (sink, watched) = (Rc::clone(&seen), Rc::clone(&launched));
    let _later = cx.update(|cx| {
        cx.on_app_quit(move |_| {
            sink.set(watched.calls.borrow().len());
            async {}
        })
    });
    cx.quit();
    assert_eq!(
        seen.get(),
        1,
        "the install ran in the returned future, past the 200 ms cap"
    );
}

#[gpui_kit::test]
fn download_and_restart_arms_then_closes_the_window(cx: &mut TestAppContext) {
    let (r, launched) = rig(cx, Relaunch::Restart(IMAGE.into()));
    let files = tempfile::tempdir().unwrap();
    let (win, shell) = support::start(cx, support::services(files.path()), None).unwrap();
    cx.run_until_parked();
    cx.update(|cx| {
        win.update(cx, |_, window, cx| {
            updates::download_and_restart(&shell, window, cx)
        })
    })
    .unwrap();
    cx.run_until_parked();
    assert!(
        cx.update(|cx| cx.windows().is_empty()),
        "the window stayed open"
    );
    assert!(armed(cx, &r));
    cx.quit();
    assert_eq!(calls(&launched), [format!("restart {IMAGE}")]);
}

#[test]
fn the_relaunch_waits_for_this_process_then_starts_the_new_install() {
    let args = |c: &std::process::Command| -> Vec<String> {
        c.get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect()
    };
    let linux =
        updates::relaunch_command(Path::new(IMAGE), 4242, Os::Linux, Duration::from_secs(30))
            .unwrap();
    assert_eq!(linux.get_program(), "/bin/sh");
    let a = args(&linux);
    assert_eq!(a[0], "-c");
    assert!(
        a[1].contains("kill -0") && a[1].contains("exec \"$1\"") && a[1].contains("\"$2\""),
        "{}",
        a[1]
    );
    assert!(
        !a[1].contains("4242") && !a[1].contains(IMAGE),
        "the script interpolates its arguments: {}",
        a[1]
    );
    assert_eq!(a[2..], ["4242", IMAGE, "300"]);
    let mac = updates::relaunch_command(
        Path::new("/Applications/Dbento.app"),
        7,
        Os::Macos,
        Duration::from_millis(250),
    )
    .unwrap();
    let m = args(&mac);
    assert!(m[1].contains("exec /usr/bin/open \"$1\""), "{}", m[1]);
    assert_eq!(m[2..], ["7", "/Applications/Dbento.app", "3"]);
    assert!(
        updates::relaunch_command(Path::new("C:/x"), 7, Os::Windows, Duration::from_secs(30))
            .is_none(),
        "Windows relaunches through its installer"
    );
}

// A process that outlives the wait is left alone: the shell says so and never starts the install.
#[cfg(unix)]
#[test]
fn the_relaunch_gives_up_on_a_process_that_outlives_the_wait() {
    use std::io::Read as _;
    let dir = tempfile::tempdir().unwrap();
    let (target, ran) = marker(dir.path());
    let mut hung = Command::new("sleep").arg("30").spawn().unwrap();
    let mut shell =
        updates::relaunch_command(&target, hung.id(), Os::Linux, Duration::from_millis(300))
            .unwrap();
    let mut child = shell
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let status = exit_within(&mut child);
    let _ = hung.kill();
    let _ = hung.wait();
    let mut err = String::new();
    child
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut err)
        .unwrap();
    assert_eq!(status.and_then(|s| s.code()), Some(1), "stderr: {err}");
    assert!(err.contains("gave up"), "stderr: {err}");
    assert!(
        !ran.exists(),
        "the relaunch started the install beside a live process"
    );
}

#[cfg(unix)]
#[test]
fn the_relaunch_starts_the_install_once_the_process_is_gone() {
    let dir = tempfile::tempdir().unwrap();
    let (target, ran) = marker(dir.path());
    let mut gone = Command::new("true").spawn().unwrap();
    let pid = gone.id();
    gone.wait().unwrap();
    let mut shell =
        updates::relaunch_command(&target, pid, Os::Linux, Duration::from_secs(5)).unwrap();
    let mut child = shell
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let status = exit_within(&mut child);
    assert!(status.is_some_and(|s| s.success()), "{status:?}");
    assert!(ran.exists(), "the new install never started");
}

/// 99.0.0 with `body` as its artifact, served once from a server of its own.
pub(crate) fn served(body: Vec<u8>, format: &str) -> (Available, std::thread::JoinHandle<()>) {
    use dbento_core::update::{build_config_with, evaluate, target_id};
    use sha2::Digest as _;
    use std::io::{Read as _, Write as _};
    let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/a", server.local_addr().unwrap());
    let sha256: String = sha2::Sha256::digest(&body)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let entry = serde_json::json!({
        "url": url, "format": format, "size": body.len(), "sha256": sha256,
    });
    let id = target_id(Product::App).unwrap();
    let manifest = serde_json::json!({"version": "99.0.0", "targets": {id: entry}});
    let page = Some("https://example.com/download");
    let cfg = build_config_with(Product::App, Some(&url), page, "unused", "0.0.1").unwrap();
    let release = evaluate(manifest.to_string().as_bytes(), &cfg)
        .unwrap()
        .unwrap();
    let thread = std::thread::spawn(move || {
        let (mut peer, _) = server.accept().unwrap();
        let mut request = Vec::new();
        while !request.ends_with(b"\r\n\r\n") {
            let mut byte = [0];
            peer.read_exact(&mut byte).unwrap();
            request.push(byte[0]);
        }
        let head = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        peer.write_all(&[head.as_bytes(), &body].concat()).unwrap();
    });
    (release, thread)
}

pub(crate) fn block_on<T>(work: impl Future<Output = T>) -> T {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .unwrap()
        .block_on(work)
}

pub(crate) const NEW: &[u8] = b"new image";

/// A stager whose release is 99.0.0, really staged in `dir` for the install `kind`.
pub(crate) fn stages(kind: InstallKind, format: &str, dir: &Path) -> Stager {
    let stamp = InstallStamp::of(&kind);
    let (release, server) = served(NEW.to_vec(), format);
    let staged = block_on(dbento_core::update::download(&release, dir, |_, _| {})).unwrap();
    server.join().unwrap();
    let release = block_on(Prepared::new("99.0.0".into(), kind, stamp, staged)).unwrap();
    let release = RefCell::new(Some(release));
    Rc::new(move |_, _, _| Task::ready(Ok(release.take().unwrap())))
}

fn state_of(rig: &Rig) -> PathBuf {
    rig._dir.path().join("update-state.json")
}

/// An install folder with 99.0.0 armed for the quit.
struct ArmedApp {
    dir: tempfile::TempDir,
    launched: Rc<Recorder>,
    rig: Rig,
}

impl ArmedApp {
    fn armed(cx: &mut TestAppContext) -> ArmedApp {
        let dir = tempfile::tempdir().unwrap();
        let image = dir.path().join("Dbento.AppImage");
        std::fs::write(&image, "old image").unwrap();
        let s = stages(InstallKind::AppImage(image), "appimage", dir.path());
        ArmedApp::over(cx, dir, s)
    }

    fn over(cx: &mut TestAppContext, dir: tempfile::TempDir, s: Stager) -> ArmedApp {
        let launched = Rc::new(Recorder::default());
        let l = Rc::clone(&launched);
        let install = dir.path().join("Dbento.AppImage");
        let rig = rig_with(cx, Relaunch::Nothing, None, false, move |h| {
            h.with_stager(s)
                .with_launcher(l as Rc<dyn Launcher>)
                .with_install(install)
        });
        *launched.state.borrow_mut() = Some(state_of(&rig));
        prepare(cx, &rig);
        rig.updates.update(cx, |u, cx| u.arm(cx));
        assert!(armed(cx, &rig), "the release is not armed");
        ArmedApp { dir, launched, rig }
    }

    fn installed(&self) -> Vec<u8> {
        std::fs::read(self.dir.path().join("Dbento.AppImage")).unwrap()
    }

    /// What the state file says about a failed update.
    fn record(&self) -> Value {
        record_in(&state_of(&self.rig))
    }

    /// The failure the next start of the app at this place knows of, with no check at all.
    fn next_start(&self, cx: &mut TestAppContext) -> Option<FailedUpdate> {
        let hooks =
            updates::UpdateHooks::none().with_install(self.dir.path().join("Dbento.AppImage"));
        let state = state_of(&self.rig);
        let next = cx.new(|_| updates::Updates::new(Some(state), hooks));
        next.read_with(cx, |u, _| u.failure().cloned())
    }

    fn files(&self) -> usize {
        std::fs::read_dir(self.dir.path()).unwrap().count()
    }
}

fn show_window(cx: &mut TestAppContext) -> (tempfile::TempDir, gpui_kit::AnyWindowHandle) {
    let files = tempfile::tempdir().unwrap();
    let (win, _) = support::start(cx, support::services(files.path()), None).unwrap();
    cx.run_until_parked();
    (files, win)
}

// The Dock's Quit on macOS and a logout on Linux both look like this.
#[gpui_kit::test]
fn a_quit_with_the_window_open_installs_without_a_restart(cx: &mut TestAppContext) {
    let old = ArmedApp::armed(cx);
    let _open = show_window(cx);
    cx.quit();
    assert_eq!(old.installed(), NEW);
    assert_eq!(old.files(), 1);
    assert!(calls(&old.launched).is_empty());
    assert!(!armed(cx, &old.rig));
}

#[gpui_kit::test]
fn a_quit_after_the_window_closed_installs_and_restarts(cx: &mut TestAppContext) {
    let old = ArmedApp::armed(cx);
    let (_files, win) = show_window(cx);
    cx.update_window(win, |_, w, _| w.remove_window()).unwrap();
    cx.quit();
    assert_eq!(old.installed(), NEW);
    let image = old.dir.path().join("Dbento.AppImage");
    assert_eq!(
        calls(&old.launched),
        [format!("restart {}", image.display())]
    );
}

// The newer version is kept and is what starts, not the older one that waited.
#[gpui_kit::test]
fn an_app_another_copy_updated_meanwhile_is_kept_and_started(cx: &mut TestAppContext) {
    let old = ArmedApp::armed(cx);
    let image = old.dir.path().join("Dbento.AppImage");
    let other = old.dir.path().join("other");
    std::fs::write(&other, "newer still").unwrap();
    std::fs::rename(&other, &image).unwrap();
    let (_files, win) = show_window(cx);
    cx.update_window(win, |_, w, _| w.remove_window()).unwrap();
    cx.quit();
    assert_eq!(old.installed(), b"newer still");
    assert_eq!(old.files(), 1, "the older release was left behind");
    assert_eq!(
        calls(&old.launched),
        [format!("restart {}", image.display())]
    );
}

// On Windows an open window means the user is signing out, which would kill the installer.
#[gpui_kit::test]
fn the_windows_installer_is_discarded_while_a_window_is_open(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let s = stages(InstallKind::WindowsNsis, "nsis", dir.path());
    let old = ArmedApp::over(cx, dir, s);
    assert_eq!(old.files(), 1);
    let _open = show_window(cx);
    cx.quit();
    assert!(
        calls(&old.launched).is_empty(),
        "{:?}",
        calls(&old.launched)
    );
    assert_eq!(old.files(), 0, "the installer was left behind");
    assert!(!armed(cx, &old.rig));
}

#[gpui_kit::test]
fn the_windows_installer_starts_once_the_window_is_closed(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let s = stages(InstallKind::WindowsNsis, "nsis", dir.path());
    let old = ArmedApp::over(cx, dir, s);
    let (_files, win) = show_window(cx);
    cx.update_window(win, |_, w, _| w.remove_window()).unwrap();
    cx.quit();
    let setup = old.dir.path().join("dbento-update-99.0.0-setup.exe");
    let expected = format!(r#"installer {} ["/P", "/R"]"#, setup.display());
    assert_eq!(calls(&old.launched), [expected]);
}

// An update offered over a running statement, so a close asks first; its download waits for
// `gate` if there is one.
fn busy(
    cx: &mut TestAppContext,
    gate: Option<tokio::sync::oneshot::Receiver<()>>,
) -> (Rig, Rc<Recorder>, Opened) {
    let program = PathBuf::from("/tmp/dbento-update-99.0.0-setup.exe");
    let args = vec![OsString::from("/P"), OsString::from("/R")];
    let launched = Rc::new(Recorder::default());
    let l = Rc::clone(&launched);
    let r = rig_with(
        cx,
        Relaunch::Installer { program, args },
        gate,
        false,
        move |h| h.with_launcher(l as Rc<dyn Launcher>),
    );
    support::init_tokio(cx);
    let (fx, files) = (support::fixture("", ""), tempfile::tempdir().unwrap());
    let target = Some(dbento_app::launch::Target::Workspace(fx.dir.path().into()));
    let (win, shell) = support::start(cx, support::services(files.path()), target).unwrap();
    support::open_connection_row(cx, win, "lite");
    let o = Opened {
        fx,
        files,
        win,
        shell,
    };
    let m = o.model(cx);
    o.run(cx, LONG);
    // Its SQL counts as saved, so only the statement is asked about.
    let tab = o.shell.read_with(cx, |s, _| s.tab().unwrap().clone());
    cx.update(|cx| tab.update(cx, |t, cx| t.mark_saved(cx)));
    wait_real(cx, "the running row", |cx| {
        m.read_with(cx, |m, _| m.running())
    });
    (r, launched, o)
}

fn question(cx: &mut TestAppContext, o: &Opened) {
    wait_real(cx, "the close question", |cx| {
        present(cx, o.win, "confirm-dialog")
    });
}

// Download and restart, whose close asks about the running statement.
fn asked(cx: &mut TestAppContext) -> (Rig, Rc<Recorder>, Opened) {
    let (r, launched, o) = busy(cx, None);
    click_id(cx, o.win, "update-install");
    question(cx, &o);
    (r, launched, o)
}

// The user closes the window while the release downloads, and is asked about the statement when
// the download ends.
fn closed_during_the_download(cx: &mut TestAppContext) -> (Rig, Rc<Recorder>, Opened) {
    let (go, gate) = tokio::sync::oneshot::channel();
    let (r, launched, o) = busy(cx, Some(gate));
    click_id(cx, o.win, "update-install");
    VisualTestContext::from_window(o.win, cx).simulate_close();
    question(cx, &o);
    go.send(()).unwrap();
    wait_real(cx, "the release", |cx| armed(cx, &r));
    (r, launched, o)
}

#[gpui_kit::test]
fn a_close_by_hand_during_the_download_is_not_followed_by_a_restart(cx: &mut TestAppContext) {
    let (_r, launched, o) = closed_during_the_download(cx);
    click_id(cx, o.win, "discard-close");
    wait_real(cx, "the window to close", closed);
    cx.quit();
    let expected = format!(r#"{SETUP} ["/P"]"#);
    assert_eq!(calls(&launched), [expected], "it would start again");
}

#[gpui_kit::test]
fn a_window_gone_before_the_download_ends_is_not_followed_by_a_restart(cx: &mut TestAppContext) {
    let (go, gate) = tokio::sync::oneshot::channel();
    let (r, launched, o) = busy(cx, Some(gate));
    click_id(cx, o.win, "update-install");
    cx.update_window(o.win, |_, w, _| w.remove_window())
        .unwrap();
    go.send(()).unwrap();
    wait_real(cx, "the release", |cx| armed(cx, &r));
    cx.quit();
    let expected = format!(r#"{SETUP} ["/P"]"#);
    assert_eq!(calls(&launched), [expected], "it would start again");
}

// Once the user kept the window open, their close is over and Download and restart goes on.
#[gpui_kit::test]
fn a_close_taken_back_during_the_download_leaves_the_restart(cx: &mut TestAppContext) {
    let (go, gate) = tokio::sync::oneshot::channel();
    let (_r, launched, o) = busy(cx, Some(gate));
    click_id(cx, o.win, "update-install");
    VisualTestContext::from_window(o.win, cx).simulate_close();
    question(cx, &o);
    click_id(cx, o.win, "discard-keep");
    o.model(cx).update(cx, |m, _| m.cancel());
    o.idle(cx);
    go.send(()).unwrap();
    wait_real(cx, "the window to close", closed);
    cx.quit();
    assert_eq!(calls(&launched), [format!(r#"{SETUP} ["/P", "/R"]"#)]);
}

// Takes away the staged file, so the install fails and the installed app is left alone.
fn spoil(old: &ArmedApp) {
    for entry in std::fs::read_dir(old.dir.path()).unwrap() {
        let path = entry.unwrap().path();
        if path
            .file_name()
            .is_some_and(|n| n.to_string_lossy().starts_with("dbento-update-"))
        {
            std::fs::remove_file(path).unwrap();
        }
    }
}

fn close_window(cx: &mut TestAppContext) {
    let (_files, win) = show_window(cx);
    cx.update_window(win, |_, w, _| w.remove_window()).unwrap();
}

#[gpui_kit::test]
fn a_failed_install_after_download_and_restart_starts_the_old_app(cx: &mut TestAppContext) {
    let old = ArmedApp::armed(cx);
    spoil(&old);
    close_window(cx);
    cx.quit();
    assert_eq!(old.installed(), b"old image");
    let image = old.dir.path().join("Dbento.AppImage");
    let expected = format!("restart {}", image.display());
    assert_eq!(calls(&old.launched), [expected]);
    // What starts then only offers the release again: it prepares, arms and launches nothing.
    let state = old.rig._dir.path().join("update-state.json");
    let checker: updates::Checker =
        Rc::new(|_| Task::ready(Ok(crate::update_arm::available("99.0.0"))));
    let (stager, staged) = crate::update_arm::stager(Relaunch::Nothing, None, false);
    let hooks = updates::UpdateHooks::checking(checker)
        .with_stager(stager)
        .with_sweeper(Rc::new(|_| Task::ready(false)));
    let next = cx.new(|_| updates::Updates::new(Some(state), hooks));
    next.update(cx, |u, cx| {
        u.sweep_unfinished(cx);
        u.check_if_due(true, std::time::SystemTime::now(), cx);
    });
    cx.run_until_parked();
    let (offered, armed) = next.read_with(cx, |u, _| (u.offer().is_some(), u.armed()));
    assert_eq!((offered, armed, staged.get()), (true, false, 0));
}

fn armed_installer(cx: &mut TestAppContext) -> ArmedApp {
    let dir = tempfile::tempdir().unwrap();
    let s = stages(InstallKind::WindowsNsis, "nsis", dir.path());
    ArmedApp::over(cx, dir, s)
}

#[gpui_kit::test]
fn a_refused_installer_after_download_and_restart_starts_the_app_again(cx: &mut TestAppContext) {
    let old = armed_installer(cx);
    old.launched.refuses.set(true);
    close_window(cx);
    cx.quit();
    let calls = calls(&old.launched);
    assert_eq!(calls.len(), 2, "{calls:?}");
    assert!(calls[0].starts_with("installer "), "{calls:?}");
    assert_eq!(calls[1], "the running app");
}

// As when a virus scanner takes the installer away after the download.
#[gpui_kit::test]
fn a_missing_installer_after_download_and_restart_starts_the_app_again(cx: &mut TestAppContext) {
    let old = armed_installer(cx);
    spoil(&old);
    close_window(cx);
    cx.quit();
    assert_eq!(calls(&old.launched), ["the running app"]);
}

#[gpui_kit::test]
fn a_refused_installer_after_a_close_by_hand_starts_nothing(cx: &mut TestAppContext) {
    let old = armed_installer(cx);
    old.launched.refuses.set(true);
    cx.update(updates::closing_by_hand);
    cx.quit();
    let calls = calls(&old.launched);
    assert_eq!(calls.len(), 1, "{calls:?}");
    assert!(calls[0].starts_with("installer "), "{calls:?}");
}

#[gpui_kit::test]
fn a_failed_install_after_another_quit_starts_nothing(cx: &mut TestAppContext) {
    let old = ArmedApp::armed(cx);
    spoil(&old);
    cx.update(updates::closing_by_hand);
    cx.quit();
    assert_eq!(old.installed(), b"old image");
    assert!(
        calls(&old.launched).is_empty(),
        "{:?}",
        calls(&old.launched)
    );
}

#[gpui_kit::test]
fn a_failed_install_with_the_window_open_starts_nothing(cx: &mut TestAppContext) {
    let old = ArmedApp::armed(cx);
    spoil(&old);
    let _open = show_window(cx);
    cx.quit();
    assert!(
        calls(&old.launched).is_empty(),
        "{:?}",
        calls(&old.launched)
    );
}

#[gpui_kit::test]
fn an_app_that_is_gone_is_not_started(cx: &mut TestAppContext) {
    let old = ArmedApp::armed(cx);
    spoil(&old);
    std::fs::remove_file(old.dir.path().join("Dbento.AppImage")).unwrap();
    cx.quit();
    assert!(
        calls(&old.launched).is_empty(),
        "{:?}",
        calls(&old.launched)
    );
}

/// The child: quits as Windows does at a sign-out, with a window open and an installer armed.
#[cfg(unix)]
#[gpui_kit::test]
fn child_that_discards_an_installer(cx: &mut TestAppContext) {
    if crate::exit_stop::child_dir("child_that_discards_an_installer").is_none() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let s = stages(InstallKind::WindowsNsis, "nsis", dir.path());
    let _old = ArmedApp::over(cx, dir, s);
    let _open = show_window(cx);
    cx.quit();
}

#[cfg(unix)]
#[test]
fn an_installer_discarded_at_a_sign_out_is_reported() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("home/run")).unwrap();
    let name = "child_that_discards_an_installer";
    let mut child = crate::exit_stop::spawn_child_of("update_quit", name, dir.path());
    let (_, out) = crate::exit_stop::finish(&mut child, Duration::from_secs(30));
    let line = "dbento: update 99.0.0 was not installed, since the window was still open; \
                the next check offers it again";
    assert!(out.contains(line), "{out}");
}

#[gpui_kit::test]
fn a_failed_install_says_why_at_the_next_start(cx: &mut TestAppContext) {
    let old = ArmedApp::armed(cx);
    spoil(&old);
    close_window(cx);
    cx.quit();
    let known = old.next_start(cx).expect("the next start knows nothing");
    assert_eq!(known.version, "99.0.0");
    let gone = "the downloaded update is no longer there";
    assert_eq!(known.reason.as_deref(), Some(gone));
    // It was there already when the old app was started again.
    let noted = old.launched.noted.borrow();
    assert_eq!(noted.len(), 1);
    assert_eq!(noted[0]["reason"], gone);
}

#[gpui_kit::test]
fn an_app_another_copy_updated_says_so_in_the_record(cx: &mut TestAppContext) {
    let old = ArmedApp::armed(cx);
    std::fs::write(old.dir.path().join("Dbento.AppImage"), "newer still").unwrap();
    cx.quit();
    assert_eq!(
        old.record()["reason"],
        "it was changed while the update waited"
    );
}

// The app starts again at once, so what it is to say must be on disk before that.
#[gpui_kit::test]
fn a_refused_installer_is_recorded_before_the_app_starts_again(cx: &mut TestAppContext) {
    let old = armed_installer(cx);
    old.launched.refuses.set(true);
    close_window(cx);
    cx.quit();
    assert_eq!(calls(&old.launched).len(), 2);
    let noted = old.launched.noted.borrow();
    assert_eq!(noted[0]["version"], "99.0.0", "{noted:?}");
    assert!(noted[0]["reason"].is_null(), "{noted:?}");
    let why = "the installer could not be started: permission denied";
    assert_eq!(noted[1]["reason"], why, "{noted:?}");
}

#[gpui_kit::test]
fn a_missing_installer_is_recorded_before_the_app_starts_again(cx: &mut TestAppContext) {
    let old = armed_installer(cx);
    spoil(&old);
    close_window(cx);
    cx.quit();
    assert_eq!(calls(&old.launched), ["the running app"]);
    let noted = old.launched.noted.borrow();
    let gone = "the downloaded update is no longer there";
    assert_eq!(noted[0]["reason"], gone, "{noted:?}");
}

// The installer never reports back, so all a next start of the old version can say is that.
#[gpui_kit::test]
fn an_installer_that_never_reports_back_did_not_finish(cx: &mut TestAppContext) {
    let old = armed_installer(cx);
    close_window(cx);
    cx.quit();
    let known = old.next_start(cx).expect("the next start knows nothing");
    assert_eq!((known.version.as_str(), known.reason), ("99.0.0", None));
}

#[gpui_kit::test]
fn a_sign_out_with_an_armed_installer_leaves_no_record(cx: &mut TestAppContext) {
    let old = armed_installer(cx);
    let _open = show_window(cx);
    cx.quit();
    assert!(calls(&old.launched).is_empty());
    assert!(old.record().is_null(), "{}", old.record());
}

#[gpui_kit::test]
fn a_very_long_reason_is_cut_before_it_is_saved(cx: &mut TestAppContext) {
    let old = armed_installer(cx);
    old.launched.refuses.set(true);
    *old.launched.says.borrow_mut() = Some("\u{e9}".repeat(5000));
    close_window(cx);
    cx.quit();
    let reason = old.record()["reason"].as_str().map(|r| r.chars().count());
    assert_eq!(reason, Some(300));
}

// The file is JSON, which holds only Unicode; the rest of the state must be saved all the same.
#[cfg(unix)]
#[gpui_kit::test]
fn an_install_whose_path_is_no_unicode_is_recorded(cx: &mut TestAppContext) {
    use std::os::unix::ffi::OsStringExt as _;
    let install = PathBuf::from(OsString::from_vec(b"/apps/\xff/Dbento.AppImage".to_vec()));
    let same = install.clone();
    let rig = rig_with(cx, Relaunch::Nothing, None, false, move |h| {
        h.with_install(same)
    });
    prepare(cx, &rig);
    rig.updates.update(cx, |u, cx| u.arm(cx));
    cx.quit();
    let state = state_of(&rig);
    assert_eq!(record_in(&state)["version"], "99.0.0");
    let hooks = updates::UpdateHooks::none().with_install(install);
    let next = cx.new(|_| updates::Updates::new(Some(state), hooks));
    assert!(next.read_with(cx, |u, _| u.failure().is_some()));
}

fn closed(cx: &mut TestAppContext) -> bool {
    cx.update(|cx| cx.windows().is_empty())
}

const SETUP: &str = "installer /tmp/dbento-update-99.0.0-setup.exe";

#[gpui_kit::test]
fn the_close_that_download_and_restart_began_restarts(cx: &mut TestAppContext) {
    let (_r, launched, o) = asked(cx);
    click_id(cx, o.win, "discard-close");
    wait_real(cx, "the window to close", closed);
    cx.quit();
    assert_eq!(calls(&launched), [format!(r#"{SETUP} ["/P", "/R"]"#)]);
}

// Keep open ends what Download and restart began; `close` is the user's own, later.
fn kept_then(cx: &mut TestAppContext, close: impl FnOnce(&mut TestAppContext, &Opened)) {
    let (r, launched, o) = asked(cx);
    click_id(cx, o.win, "discard-keep");
    assert!(armed(cx, &r), "Keep open disarmed it");
    o.model(cx).update(cx, |m, _| m.cancel());
    o.idle(cx);
    close(cx, &o);
    wait_real(cx, "the window to close", closed);
    cx.quit();
    let expected = format!(r#"{SETUP} ["/P"]"#);
    assert_eq!(calls(&launched), [expected], "it would start again");
}

#[gpui_kit::test]
fn a_later_close_by_the_system_installs_without_a_restart(cx: &mut TestAppContext) {
    kept_then(cx, |cx, o| {
        VisualTestContext::from_window(o.win, cx).simulate_close();
    });
}

// Windows acts on the button itself and closes as in the test above; no click reaches Dbento.
#[cfg(not(windows))]
#[gpui_kit::test]
fn a_later_close_by_the_title_bar_installs_without_a_restart(cx: &mut TestAppContext) {
    use gpui_kit::{Decorations, Tiling};
    kept_then(cx, |cx, o| {
        // Only a client-decorated window draws the close button.
        let tiling = Tiling::default();
        cx.simulate_window_decorations_change(o.win, Decorations::Client { tiling });
        click_id(cx, o.win, "window-close");
    });
}

// Sends this process a TERM and waits until the app has seen it.
#[cfg(unix)]
fn signal_myself() {
    let me = std::process::id().to_string();
    let sent = Command::new("kill").args(["-TERM", &me]).status().unwrap();
    assert!(sent.success(), "the signal was not sent");
    while dbento_app::exit::signalled().is_none() {
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// The child: quits with a release armed and a signal before the install or, with a file
/// `during` in its folder, in the middle of it. It must be done before the backstop ends it.
#[cfg(unix)]
#[gpui_kit::test]
fn child_signalled_around_the_install(cx: &mut TestAppContext) {
    static INSTALLS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    fn count() {
        INSTALLS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }
    let Some(dir) = crate::exit_stop::child_dir("child_signalled_around_the_install") else {
        return;
    };
    let during = dir.join("during").exists();
    let s: Stager = Rc::new(move |_, version, _| {
        let release = Prepared::relaunch_only(version, Relaunch::Restart(IMAGE.into()));
        Task::ready(Ok(release.with_install_step(if during {
            || {
                signal_myself();
                count();
            }
        } else {
            count
        })))
    });
    let launched = Rc::new(Recorder::default());
    let l = Rc::clone(&launched);
    let r = rig_with(cx, Relaunch::Nothing, None, false, move |h| {
        h.with_stager(s).with_launcher(l as Rc<dyn Launcher>)
    });
    prepare(cx, &r);
    r.updates.update(cx, |u, cx| u.arm(cx));
    dbento_app::exit::watch_signals(|| {}).unwrap();
    if !during {
        signal_myself();
    }
    cx.update(updates::quit_install);
    let installs = INSTALLS.load(std::sync::atomic::Ordering::SeqCst);
    let said = format!("installs {installs}, launches {:?}", calls(&launched));
    std::fs::write(dir.join("said"), said).unwrap();
}

#[cfg(unix)]
#[test]
fn a_signal_before_or_during_the_install_leaves_out_the_restart() {
    for during in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("home/run")).unwrap();
        if during {
            std::fs::write(dir.path().join("during"), "").unwrap();
        }
        let mut child = crate::exit_stop::spawn_child_of(
            "update_quit",
            "child_signalled_around_the_install",
            dir.path(),
        );
        let (_, out) = crate::exit_stop::finish(&mut child, Duration::from_secs(30));
        let said = std::fs::read_to_string(dir.path().join("said")).unwrap_or_default();
        assert_eq!(said, "installs 1, launches []", "during: {during}: {out}");
    }
}

#[test]
fn a_release_packaged_for_another_install_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let kind = InstallKind::AppImage(dir.path().join("Dbento.AppImage"));
    let stamp = InstallStamp::of(&kind);
    let (release, _server) = served(NEW.to_vec(), "app");
    let refused = block_on(updates::stage(kind, stamp, release, Box::new(|_, _| {}))).unwrap_err();
    assert_eq!(refused, "the release is not packaged for this install");
}

#[test]
fn an_app_another_copy_updated_is_refused_before_the_download() {
    let dir = tempfile::tempdir().unwrap();
    let image = dir.path().join("Dbento.AppImage");
    std::fs::write(&image, "old image").unwrap();
    let kind = InstallKind::AppImage(image.clone());
    let stamp = InstallStamp::of(&kind);
    std::fs::write(&image, "newer still").unwrap();
    let (release, server) = served(NEW.to_vec(), "appimage");
    let refused = block_on(updates::stage(kind, stamp, release, Box::new(|_, _| {}))).unwrap_err();
    let says = "Dbento was changed since it started. Close it and start it again.";
    assert_eq!(refused, says);
    assert!(!server.is_finished(), "the release was downloaded");
}

#[test]
fn staging_a_release_first_removes_what_an_earlier_one_left() {
    let dir = tempfile::tempdir().unwrap();
    let image = dir.path().join("Dbento.AppImage");
    std::fs::write(&image, "old image").unwrap();
    let stale = dir
        .path()
        .join("dbento-update-98.0.0-42-1a2b-0.AppImage.part");
    let file = std::fs::File::create(&stale).unwrap();
    file.set_modified(std::time::SystemTime::now() - Duration::from_secs(120))
        .unwrap();
    drop(file);
    let (release, _server) = served(NEW.to_vec(), "appimage");
    let kind = InstallKind::AppImage(image);
    let stamp = InstallStamp::of(&kind);
    let ready = block_on(updates::stage(kind, stamp, release, Box::new(|_, _| {}))).unwrap();
    assert_eq!(ready.version(), "99.0.0");
    assert!(!stale.exists(), "the stale download is still there");
}

/// The macOS side, which runs the same code on any Unix.
#[cfg(unix)]
mod bundle {
    use super::{ArmedApp, armed, block_on, calls, served, show_window};
    use crate::update_arm::{phase, prepare, rig_with};
    use dbento_app::updates::{self, InstallPhase, Stager};
    use dbento_core::update::{InstallKind, InstallStamp, Relaunch};
    use gpui_kit::{Task, TestAppContext};
    use std::cell::RefCell;
    use std::os::unix::fs::PermissionsExt as _;
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::rc::Rc;

    fn app(at: &Path, says: &str) {
        std::fs::create_dir_all(at.join("Contents/MacOS")).unwrap();
        std::fs::write(at.join("Contents/Info.plist"), "plist").unwrap();
        std::fs::write(at.join("Contents/MacOS/dbento-app"), says).unwrap();
    }

    fn says(app: &Path) -> String {
        std::fs::read_to_string(app.join("Contents/MacOS/dbento-app")).unwrap()
    }

    /// A folder with an old app in it.
    fn old_app() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let bundle = dir.path().join("Dbento.app");
        app(&bundle, "old app");
        (dir, bundle)
    }

    fn archive() -> Vec<u8> {
        let dir = tempfile::tempdir().unwrap();
        app(&dir.path().join("Dbento.app"), "new app");
        let made = Command::new("tar")
            .args(["-czf", "a.tar.gz", "Dbento.app"])
            .current_dir(dir.path())
            .status()
            .unwrap();
        assert!(made.success(), "tar failed");
        std::fs::read(dir.path().join("a.tar.gz")).unwrap()
    }

    fn names(dir: &Path) -> Vec<String> {
        std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect()
    }

    fn stages(bundle: &Path, body: Vec<u8>) -> Stager {
        let (release, _server) = served(body, "app");
        let kind = InstallKind::MacApp(bundle.to_path_buf());
        let stamp = InstallStamp::of(&kind);
        let staged = block_on(updates::stage(kind, stamp, release, Box::new(|_, _| {})));
        let staged = RefCell::new(Some(staged));
        Rc::new(move |_, _, _| Task::ready(staged.take().unwrap()))
    }

    // What takes long is done before the quit, which only swaps the two apps.
    #[gpui_kit::test]
    fn a_ready_release_is_unpacked_and_the_quit_swaps_it_in(cx: &mut TestAppContext) {
        let (dir, bundle) = old_app();
        let s = stages(&bundle, archive());
        let there = names(dir.path());
        assert!(
            there.iter().any(|n| n.starts_with(".dbento-update-")),
            "it is not unpacked: {there:?}"
        );
        assert_eq!(there.len(), 2, "the archive is still there: {there:?}");
        assert_eq!(says(&bundle), "old app");
        let armed_app = ArmedApp::over(cx, dir, s);
        let _open = show_window(cx);
        cx.quit();
        assert_eq!(says(&bundle), "new app");
        assert!(calls(&armed_app.launched).is_empty(), "it started again");
        assert_eq!(names(armed_app.dir.path()), ["Dbento.app"]);
    }

    #[gpui_kit::test]
    fn skipping_an_unpacked_release_removes_it(cx: &mut TestAppContext) {
        let (dir, bundle) = old_app();
        let s = stages(&bundle, archive());
        let armed_app = ArmedApp::over(cx, dir, s);
        armed_app.rig.updates.update(cx, |u, cx| u.skip(cx));
        cx.run_until_parked();
        assert_eq!(names(armed_app.dir.path()), ["Dbento.app"]);
        assert_eq!(says(&bundle), "old app");
    }

    // The failure is shown while Dbento still runs, not only logged at the quit.
    #[gpui_kit::test]
    fn a_release_that_does_not_unpack_fails_while_preparing(cx: &mut TestAppContext) {
        let (dir, bundle) = old_app();
        let s = stages(&bundle, b"no archive".to_vec());
        let r = rig_with(cx, Relaunch::Nothing, None, false, |h| h.with_stager(s));
        let done = prepare(cx, &r);
        assert_eq!(done.get(), Some(false));
        let shown = phase(cx, &r);
        assert!(
            matches!(&shown, InstallPhase::Failed(m) if m.starts_with("could not install ")),
            "{shown:?}"
        );
        r.updates.update(cx, |u, cx| u.arm(cx));
        assert!(!armed(cx, &r), "a release that failed was armed");
        assert_eq!(names(dir.path()), ["Dbento.app"]);
        assert_eq!(says(&bundle), "old app");
    }

    #[gpui_kit::test]
    fn an_app_that_refuses_the_swap_at_the_quit_is_started_again(cx: &mut TestAppContext) {
        let (dir, bundle) = old_app();
        let s = stages(&bundle, archive());
        let armed_app = ArmedApp::over(cx, dir, s);
        std::fs::set_permissions(&bundle, std::fs::Permissions::from_mode(0o555)).unwrap();
        // Root may write anywhere, so nothing is refused.
        let root = std::fs::write(bundle.join("probe"), "").is_ok();
        cx.quit();
        std::fs::set_permissions(&bundle, std::fs::Permissions::from_mode(0o755)).unwrap();
        if root {
            return;
        }
        assert_eq!(says(&bundle), "old app");
        let expected = format!("restart {}", bundle.display());
        assert_eq!(calls(&armed_app.launched), [expected]);
    }

    #[test]
    fn an_app_that_cannot_be_replaced_is_refused_before_the_download() {
        let (_dir, bundle) = old_app();
        std::fs::set_permissions(&bundle, std::fs::Permissions::from_mode(0o555)).unwrap();
        // Root may write anywhere, so there is nothing to refuse.
        let root = std::fs::write(bundle.join("probe"), "").is_ok();
        let (release, server) = served(archive(), "app");
        let kind = InstallKind::MacApp(bundle.clone());
        let stamp = InstallStamp::of(&kind);
        let staged = block_on(updates::stage(kind, stamp, release, Box::new(|_, _| {})));
        std::fs::set_permissions(&bundle, std::fs::Permissions::from_mode(0o755)).unwrap();
        if root {
            return;
        }
        let expected = format!("cannot write the update into {}", bundle.display());
        assert_eq!(staged.unwrap_err(), expected);
        assert!(!server.is_finished(), "the release was downloaded");
    }
}
