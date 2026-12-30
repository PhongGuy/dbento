//! The quit that installs an armed release and relaunches, and the relaunch command.
use crate::support::{self, LONG, Opened, click_id, present, wait_real};
use crate::update_arm::{IMAGE, Rig, armed, prepare, rig_with};
use dbento_app::updates::{self, Launcher, Prepared, Stager};
use dbento_core::update::{Available, InstallKind, Os, Product, Relaunch};
use gpui_kit::{AppContext as _, Task, TestAppContext, VisualTestContext};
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
}
impl Launcher for Recorder {
    fn restart(&self, path: &Path) -> std::io::Result<()> {
        self.calls
            .borrow_mut()
            .push(format!("restart {}", path.display()));
        Ok(())
    }
    fn start_installer(&self, program: &Path, args: &[OsString]) -> std::io::Result<()> {
        self.calls
            .borrow_mut()
            .push(format!("installer {} {args:?}", program.display()));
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
    let (release, server) = served(NEW.to_vec(), format);
    let staged = block_on(dbento_core::update::download(&release, dir, |_, _| {})).unwrap();
    server.join().unwrap();
    let release = RefCell::new(Some(Prepared::new("99.0.0".into(), kind, staged)));
    Rc::new(move |_, _, _| Task::ready(Ok(release.take().unwrap())))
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
        let rig = rig_with(cx, Relaunch::Nothing, None, false, move |h| {
            h.with_stager(s).with_launcher(l as Rc<dyn Launcher>)
        });
        prepare(cx, &rig);
        rig.updates.update(cx, |u, cx| u.arm(cx));
        assert!(armed(cx, &rig), "the release is not armed");
        ArmedApp { dir, launched, rig }
    }

    fn installed(&self) -> Vec<u8> {
        std::fs::read(self.dir.path().join("Dbento.AppImage")).unwrap()
    }

    fn files(&self) -> usize {
        std::fs::read_dir(self.dir.path()).unwrap().count()
    }
}

fn open_window(cx: &mut TestAppContext) -> (tempfile::TempDir, gpui_kit::AnyWindowHandle) {
    let files = tempfile::tempdir().unwrap();
    let (win, _) = support::start(cx, support::services(files.path()), None).unwrap();
    cx.run_until_parked();
    (files, win)
}

// The Dock's Quit on macOS and a logout on Linux both look like this.
#[gpui_kit::test]
fn a_quit_with_the_window_open_installs_without_a_restart(cx: &mut TestAppContext) {
    let old = ArmedApp::armed(cx);
    let _open = open_window(cx);
    cx.quit();
    assert_eq!(old.installed(), NEW);
    assert_eq!(old.files(), 1);
    assert!(calls(&old.launched).is_empty());
    assert!(!armed(cx, &old.rig));
}

#[gpui_kit::test]
fn a_quit_after_the_window_closed_installs_and_restarts(cx: &mut TestAppContext) {
    let old = ArmedApp::armed(cx);
    let (_files, win) = open_window(cx);
    cx.update_window(win, |_, w, _| w.remove_window()).unwrap();
    cx.quit();
    assert_eq!(old.installed(), NEW);
    let image = old.dir.path().join("Dbento.AppImage");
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
    let _open = open_window(cx);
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
    let (_files, win) = open_window(cx);
    cx.update_window(win, |_, w, _| w.remove_window()).unwrap();
    cx.quit();
    let setup = old.dir.path().join("dbento-update-99.0.0-setup.exe");
    let expected = format!(r#"installer {} ["/P", "/R"]"#, setup.display());
    assert_eq!(calls(&old.launched), [expected]);
}

// Download and restart over a running statement, so the close it begins asks first.
fn asked(cx: &mut TestAppContext) -> (Rig, Rc<Recorder>, Opened) {
    let program = PathBuf::from("/tmp/dbento-update-99.0.0-setup.exe");
    let args = vec![OsString::from("/P"), OsString::from("/R")];
    let (r, launched) = rig(cx, Relaunch::Installer { program, args });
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
    click_id(cx, o.win, "update-install");
    wait_real(cx, "the close question", |cx| {
        present(cx, o.win, "confirm-dialog")
    });
    (r, launched, o)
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
