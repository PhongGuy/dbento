//! `install`: the file swaps, the NSIS hand-off, the bundle path and the kinds left alone.
//! Permission bits, links and the bundle are Unix-only; the rest also runs on Windows.
#![cfg(feature = "update")]

#[cfg(unix)]
use crate::update_support::ModeGuard;
use crate::update_support::{leftovers, offer_as};
use dbento_core::update::{
    self, Format, InstallError, InstallKind, InstallStamp, Reason, Relaunch, Staged,
    check_replaceable, download, staging_dir, sweep, unpack,
};
use std::ffi::OsString;
#[cfg(unix)]
use std::io::Write as _;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};
use wiremock::MockServer;

const NEW: &[u8] = b"new build";

/// `update::install` for an install nobody else touches.
fn install(kind: &InstallKind, staged: Staged) -> Result<Relaunch, InstallError> {
    update::install(kind, staged, &InstallStamp::of(kind))
}

async fn staged(dir: &Path, format: &str, body: &[u8]) -> (MockServer, Staged) {
    let s = MockServer::start().await;
    let a = offer_as(&s, format, body).await;
    let st = download(&a, dir, |_, _| {}).await.unwrap();
    (s, st)
}

fn executable(dir: &Path, name: &str) -> PathBuf {
    let target = dir.join(name);
    std::fs::write(&target, b"old").unwrap();
    #[cfg(unix)]
    std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o755)).unwrap();
    target
}

#[cfg(unix)]
fn mode(p: &Path) -> u32 {
    std::fs::metadata(p).unwrap().permissions().mode() & 0o7777
}

#[test]
fn staging_is_beside_the_install_and_formats_must_fit() {
    let image = InstallKind::AppImage("/opt/apps/Dbento.AppImage".into());
    let bundle = InstallKind::MacApp("/Applications/Dbento.app".into());
    let cli = InstallKind::Standalone("/home/u/.local/bin/dbento".into());
    assert_eq!(staging_dir(&image), Ok(PathBuf::from("/opt/apps")));
    assert_eq!(staging_dir(&bundle), Ok(PathBuf::from("/Applications")));
    assert_eq!(staging_dir(&cli), Ok(PathBuf::from("/home/u/.local/bin")));
    assert_eq!(
        staging_dir(&InstallKind::WindowsNsis),
        Ok(std::env::temp_dir())
    );
    assert_eq!(
        staging_dir(&InstallKind::NotOwned(Reason::SystemPackage)),
        Err(InstallError::NotOwned(Reason::SystemPackage))
    );
    assert!(image.accepts(Format::AppImage) && !image.accepts(Format::Binary));
    assert!(bundle.accepts(Format::App) && !bundle.accepts(Format::AppImage));
    assert!(InstallKind::WindowsNsis.accepts(Format::Nsis));
    assert!(cli.accepts(Format::Binary) && !cli.accepts(Format::Nsis));
    assert!(!InstallKind::NotOwned(Reason::SourceBuild).accepts(Format::Binary));
}

#[tokio::test]
async fn a_standalone_binary_is_swapped_and_keeps_its_mode() {
    let dir = tempfile::tempdir().unwrap();
    let target = executable(dir.path(), "dbento");
    let (_s, st) = staged(dir.path(), "binary", NEW).await;
    assert_eq!(
        install(&InstallKind::Standalone(target.clone()), st),
        Ok(Relaunch::Nothing)
    );
    assert_eq!(std::fs::read(&target).unwrap(), NEW);
    #[cfg(unix)]
    assert_eq!(mode(&target), 0o755);
    assert_eq!(leftovers(dir.path()), ["dbento"]);
}

#[tokio::test]
async fn an_appimage_is_swapped_and_restarted() {
    let dir = tempfile::tempdir().unwrap();
    let target = executable(dir.path(), "Dbento.AppImage");
    let (_s, st) = staged(dir.path(), "appimage", NEW).await;
    assert_eq!(
        install(&InstallKind::AppImage(target.clone()), st),
        Ok(Relaunch::Restart(target.clone()))
    );
    assert_eq!(std::fs::read(&target).unwrap(), NEW);
    #[cfg(unix)]
    assert_eq!(mode(&target), 0o755);
    assert_eq!(leftovers(dir.path()), ["Dbento.AppImage"]);
}

#[cfg(unix)]
#[tokio::test]
async fn the_swap_drops_setuid_setgid_and_sticky_bits() {
    let dir = tempfile::tempdir().unwrap();
    let target = executable(dir.path(), "dbento");
    std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o7755)).unwrap();
    let (_s, st) = staged(dir.path(), "binary", NEW).await;
    install(&InstallKind::Standalone(target.clone()), st).unwrap();
    assert_eq!(mode(&target), 0o755);
}

#[cfg(unix)]
#[tokio::test]
async fn a_read_only_directory_keeps_the_original() {
    let dir = tempfile::tempdir().unwrap();
    let target = executable(dir.path(), "dbento");
    let (_s, st) = staged(dir.path(), "binary", NEW).await;
    let guard = ModeGuard::set(dir.path(), 0o555);
    if std::fs::write(dir.path().join("probe"), b"").is_ok() {
        return; // running as root, which ignores directory permissions
    }
    let got = install(&InstallKind::Standalone(target.clone()), st);
    drop(guard);
    assert_eq!(
        got,
        Err(InstallError::NotWritable(dir.path().to_path_buf()))
    );
    assert_eq!(std::fs::read(&target).unwrap(), b"old");
}

// Windows moves a directory aside like a file, so this rename failure is Unix-only.
#[cfg(unix)]
#[tokio::test]
async fn a_failed_swap_keeps_the_original_and_removes_the_staged_file() {
    let dir = tempfile::tempdir().unwrap();
    // A non-empty directory where the binary belongs makes the rename fail with an I/O error.
    let blocked = dir.path().join("blocked");
    std::fs::create_dir_all(blocked.join("inside")).unwrap();
    let (_s, st) = staged(dir.path(), "binary", NEW).await;
    let got = install(&InstallKind::Standalone(blocked.clone()), st);
    assert!(matches!(got, Err(InstallError::Io { .. })), "{got:?}");
    assert!(blocked.join("inside").is_dir());
    assert_eq!(leftovers(dir.path()), ["blocked"]);
}

#[tokio::test]
async fn a_file_staged_elsewhere_is_refused() {
    let (dir, other) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let target = executable(dir.path(), "dbento");
    let (_s, st) = staged(other.path(), "binary", NEW).await;
    let got = install(&InstallKind::Standalone(target.clone()), st);
    assert!(matches!(got, Err(InstallError::Io { .. })), "{got:?}");
    assert_eq!(std::fs::read(&target).unwrap(), b"old");
    assert!(leftovers(other.path()).is_empty());
}

#[tokio::test]
async fn the_nsis_installer_is_handed_back_passive_with_relaunch() {
    let dir = tempfile::tempdir().unwrap();
    let (_s, st) = staged(dir.path(), "nsis", NEW).await;
    let program = dir.path().join("dbento-update-99.0.0-setup.exe");
    let args = vec![OsString::from("/P"), OsString::from("/R")];
    assert_eq!(
        install(&InstallKind::WindowsNsis, st),
        Ok(Relaunch::Installer {
            program: program.clone(),
            args
        })
    );
    assert_eq!(std::fs::read(&program).unwrap(), NEW);
    assert_eq!(leftovers(dir.path()), ["dbento-update-99.0.0-setup.exe"]);
}

#[cfg(unix)]
#[tokio::test]
async fn a_staged_link_is_refused_for_nsis_and_only_the_link_is_removed() {
    let dir = tempfile::tempdir().unwrap();
    let (_s, st) = staged(dir.path(), "nsis", NEW).await;
    let elsewhere = dir.path().join("elsewhere");
    std::fs::write(&elsewhere, b"keep").unwrap();
    std::fs::remove_file(st.path()).unwrap();
    std::os::unix::fs::symlink(&elsewhere, st.path()).unwrap();
    let got = install(&InstallKind::WindowsNsis, st);
    assert!(matches!(got, Err(InstallError::Io { .. })), "{got:?}");
    assert_eq!(std::fs::read(&elsewhere).unwrap(), b"keep");
    assert_eq!(leftovers(dir.path()), ["elsewhere"]);
}

#[tokio::test]
async fn kinds_left_alone_are_refused_and_cleaned_up() {
    let dir = tempfile::tempdir().unwrap();
    for reason in [
        Reason::SystemPackage,
        Reason::SourceBuild,
        Reason::Translocated,
    ] {
        let (_s, st) = staged(dir.path(), "binary", NEW).await;
        assert_eq!(
            install(&InstallKind::NotOwned(reason), st),
            Err(InstallError::NotOwned(reason))
        );
        assert!(leftovers(dir.path()).is_empty(), "{reason:?}");
    }
}

#[test]
fn a_relaunch_can_be_told_not_to_start_the_app() {
    let installer = |args: &[&str]| Relaunch::Installer {
        program: "/t/setup.exe".into(),
        args: args.iter().map(OsString::from).collect(),
    };
    assert_eq!(
        installer(&["/P", "/R"]).without_restart(),
        installer(&["/P"])
    );
    let restart = Relaunch::Restart("/a/Dbento.AppImage".into());
    assert_eq!(restart.without_restart(), Relaunch::Nothing);
    assert_eq!(Relaunch::Nothing.without_restart(), Relaunch::Nothing);
}

/// Sweeps the files of an AppImage installed in `dir`.
fn sweep_files(dir: &Path) {
    sweep(&InstallKind::AppImage(dir.join("Dbento.AppImage")));
}

#[cfg(unix)]
#[test]
fn stale_staged_files_are_swept_and_nothing_else() {
    let (dir, outside) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let kept = outside.path().join("kept");
    std::fs::write(&kept, b"keep").unwrap();
    for name in [
        "dbento-update-98.0.0",
        "dbento-update-98.0.0.AppImage.part",
        "Dbento.AppImage",
        "dbento-update-notes.txt",
        "notes.txt",
    ] {
        let path = dir.path().join(name);
        std::fs::write(&path, b"x").unwrap();
        set_mtime(&path, an_hour(-1) - Duration::from_secs(24 * 60 * 60));
    }
    std::os::unix::fs::symlink(&kept, dir.path().join("dbento-update-link")).unwrap();
    std::fs::create_dir(dir.path().join("dbento-update-dir")).unwrap();
    sweep_files(dir.path());
    assert_eq!(
        leftovers(dir.path()),
        [
            "Dbento.AppImage",
            "dbento-update-dir",
            "dbento-update-link",
            "dbento-update-notes.txt",
            "notes.txt"
        ]
    );
    assert_eq!(std::fs::read(&kept).unwrap(), b"keep");
}

#[cfg(unix)]
fn bundle_tarball(exe: &[u8]) -> Vec<u8> {
    let mut b = tar::Builder::new(Vec::new());
    for d in [
        "Dbento.app/",
        "Dbento.app/Contents/",
        "Dbento.app/Contents/MacOS/",
    ] {
        let mut h = tar::Header::new_gnu();
        h.set_entry_type(tar::EntryType::Directory);
        h.set_mode(0o755);
        h.set_size(0);
        b.append_data(&mut h, d, std::io::empty()).unwrap();
    }
    let mut h = tar::Header::new_gnu();
    h.set_mode(0o755);
    h.set_size(exe.len() as u64);
    b.append_data(&mut h, "Dbento.app/Contents/MacOS/dbento-app", exe)
        .unwrap();
    let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    gz.write_all(&b.into_inner().unwrap()).unwrap();
    gz.finish().unwrap()
}

#[cfg(unix)]
#[tokio::test]
async fn a_mac_app_is_installed_from_its_tarball_and_restarted() {
    let dir = tempfile::tempdir().unwrap();
    let bundle = dir.path().join("Dbento.app");
    std::fs::create_dir_all(bundle.join("Contents/MacOS")).unwrap();
    std::fs::write(bundle.join("Contents/MacOS/dbento-app"), b"old exe").unwrap();
    let (_s, st) = staged(dir.path(), "app", &bundle_tarball(b"new exe")).await;
    assert_eq!(
        install(&InstallKind::MacApp(bundle.clone()), st),
        Ok(Relaunch::Restart(bundle.clone()))
    );
    assert_eq!(
        std::fs::read(bundle.join("Contents/MacOS/dbento-app")).unwrap(),
        b"new exe"
    );
    assert_eq!(leftovers(dir.path()), ["Dbento.app"]);
}

// An installed app in `dir`, and the kind that names it.
#[cfg(unix)]
fn mac_app(dir: &Path) -> (PathBuf, InstallKind) {
    let bundle = dir.join("Dbento.app");
    std::fs::create_dir_all(bundle.join("Contents/MacOS")).unwrap();
    std::fs::write(bundle.join("Contents/MacOS/dbento-app"), b"old exe").unwrap();
    (bundle.clone(), InstallKind::MacApp(bundle))
}

#[cfg(unix)]
fn exe(bundle: &Path) -> Vec<u8> {
    std::fs::read(bundle.join("Contents/MacOS/dbento-app")).unwrap()
}

#[cfg(unix)]
#[tokio::test]
async fn an_unpacked_app_waits_beside_the_old_one_until_installed() {
    let dir = tempfile::tempdir().unwrap();
    let (bundle, kind) = mac_app(dir.path());
    let (_s, st) = staged(dir.path(), "app", &bundle_tarball(b"new exe")).await;
    let st = unpack(&kind, st).await.unwrap();
    assert_eq!(st.version(), "99.0.0");
    assert_eq!(exe(&bundle), b"old exe");
    assert_eq!(exe(st.path()), b"new exe");
    let names = leftovers(dir.path());
    assert_eq!(names.len(), 2, "the archive is gone: {names:?}");
    let work = names.iter().find(|n| *n != "Dbento.app").unwrap();
    assert!(work.starts_with(".dbento-update-99.0.0-"), "{work}");
    assert_eq!(mode(&dir.path().join(work)) & 0o777, 0o700);
    let st = unpack(&kind, st).await.unwrap();
    assert_eq!(install(&kind, st), Ok(Relaunch::Restart(bundle.clone())));
    assert_eq!(exe(&bundle), b"new exe");
    assert_eq!(leftovers(dir.path()), ["Dbento.app"]);
}

#[cfg(unix)]
#[tokio::test]
async fn a_discarded_or_dropped_release_leaves_only_the_app() {
    let dir = tempfile::tempdir().unwrap();
    let (bundle, kind) = mac_app(dir.path());
    for how in ["packed", "unpacked", "dropped"] {
        let (_s, st) = staged(dir.path(), "app", &bundle_tarball(b"new exe")).await;
        if how == "packed" {
            st.discard();
        } else {
            let st = unpack(&kind, st).await.unwrap();
            assert!(st.path().is_dir(), "{how}");
            if how == "unpacked" {
                st.discard();
            }
        }
        assert_eq!(leftovers(dir.path()), ["Dbento.app"], "{how}");
        assert_eq!(exe(&bundle), b"old exe", "{how}");
    }
}

// The banner can be closed while the release is being unpacked. The one thread for such work
// is kept busy, so the unpack cannot end before it is dropped.
#[cfg(unix)]
#[test]
fn an_unpack_that_is_dropped_halfway_cleans_up_after_itself() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(1)
        .build()
        .unwrap();
    runtime.block_on(drop_an_unpack_halfway());
}

#[cfg(unix)]
async fn drop_an_unpack_halfway() {
    let dir = tempfile::tempdir().unwrap();
    let (bundle, kind) = mac_app(dir.path());
    let (_s, st) = staged(dir.path(), "app", &bundle_tarball(b"new exe")).await;
    let (go, wait) = std::sync::mpsc::channel::<()>();
    let busy = tokio::task::spawn_blocking(move || wait.recv());
    {
        let mut unpacking = std::pin::pin!(unpack(&kind, st));
        let first = std::future::poll_fn(|cx| {
            std::task::Poll::Ready(unpacking.as_mut().poll(cx).is_pending())
        })
        .await;
        assert!(first, "unpacking waits for another thread");
    }
    go.send(()).unwrap();
    busy.await.unwrap().unwrap();
    for _ in 0..500 {
        if leftovers(dir.path()) == ["Dbento.app"] {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(leftovers(dir.path()), ["Dbento.app"], "cleaned up");
    assert_eq!(exe(&bundle), b"old exe", "the app is not touched");
}

#[tokio::test]
async fn only_an_app_bundle_is_unpacked() {
    let dir = tempfile::tempdir().unwrap();
    let kind = InstallKind::AppImage(executable(dir.path(), "Dbento.AppImage"));
    let (_s, st) = staged(dir.path(), "appimage", NEW).await;
    let path = st.path().to_path_buf();
    let st = unpack(&kind, st).await.unwrap();
    assert_eq!(st.path(), path);
    assert_eq!(std::fs::metadata(&path).unwrap().len(), NEW.len() as u64);
    // The file is still locked, and Windows lets nobody read a locked file.
    #[cfg(unix)]
    assert_eq!(std::fs::read(&path).unwrap(), NEW);
    st.discard();
    assert_eq!(leftovers(dir.path()), ["Dbento.AppImage"]);
}

#[cfg(unix)]
#[tokio::test]
async fn an_app_that_cannot_be_replaced_is_refused_before_anything_is_unpacked() {
    let dir = tempfile::tempdir().unwrap();
    let (bundle, kind) = mac_app(dir.path());
    assert_eq!(check_replaceable(&kind, &InstallStamp::of(&kind)), Ok(()));
    let (_s, st) = staged(dir.path(), "app", &bundle_tarball(b"new exe")).await;
    let guard = ModeGuard::set(&bundle, 0o555);
    if std::fs::write(bundle.join("probe"), b"").is_ok() {
        return; // running as root, which ignores directory permissions
    }
    let refused = InstallError::NotWritable(bundle.clone());
    assert_eq!(
        check_replaceable(&kind, &InstallStamp::of(&kind)),
        Err(refused.clone())
    );
    assert_eq!(unpack(&kind, st).await.err(), Some(refused));
    drop(guard);
    assert_eq!(leftovers(dir.path()), ["Dbento.app"]);
    assert_eq!(exe(&bundle), b"old exe");

    let guard = ModeGuard::set(dir.path(), 0o555);
    let got = check_replaceable(&kind, &InstallStamp::of(&kind));
    drop(guard);
    let parent = dir.path().to_path_buf();
    assert_eq!(got, Err(InstallError::NotWritable(parent)));
}

#[test]
fn a_missing_app_cannot_be_replaced_and_other_kinds_are_not_judged() {
    let dir = tempfile::tempdir().unwrap();
    let gone = dir.path().join("Dbento.app");
    let kind = InstallKind::MacApp(gone.clone());
    let got = check_replaceable(&kind, &InstallStamp::of(&kind));
    assert!(matches!(got, Err(InstallError::Io { .. })), "{got:?}");
    for kind in [
        InstallKind::AppImage(gone.clone()),
        InstallKind::Standalone(gone),
        InstallKind::WindowsNsis,
        InstallKind::NotOwned(Reason::SystemPackage),
    ] {
        assert_eq!(
            check_replaceable(&kind, &InstallStamp::of(&kind)),
            Ok(()),
            "{kind:?}"
        );
    }
}

// A cleaner may remove the download, or the app unpacked from it, before the quit.
#[cfg(unix)]
#[tokio::test]
async fn a_download_that_is_gone_is_said_to_be_gone() {
    let dir = tempfile::tempdir().unwrap();
    let target = executable(dir.path(), "dbento");
    let (bundle, app) = mac_app(dir.path());
    let archive = bundle_tarball(b"new exe");
    for (kind, format, body, unpacked) in [
        (
            InstallKind::Standalone(target.clone()),
            "binary",
            NEW,
            false,
        ),
        (InstallKind::WindowsNsis, "nsis", NEW, false),
        (app.clone(), "app", &archive[..], false),
        (app, "app", &archive[..], true),
    ] {
        let (_s, mut st) = staged(dir.path(), format, body).await;
        if unpacked {
            st = unpack(&kind, st).await.unwrap();
            std::fs::remove_dir_all(st.path()).unwrap();
        } else {
            std::fs::remove_file(st.path()).unwrap();
        }
        let got = install(&kind, st).unwrap_err();
        let InstallError::Io { message, .. } = got else {
            panic!("{got:?}")
        };
        let gone = "the downloaded update is no longer there";
        assert_eq!(message, gone, "{format}, unpacked: {unpacked}");
        assert_eq!(std::fs::read(&target).unwrap(), b"old");
        assert_eq!(exe(&bundle), b"old exe");
        assert_eq!(leftovers(dir.path()), ["Dbento.app", "dbento"]);
    }
}

/// Puts `body` at `path` the way another copy's update does: a new file renamed over it.
fn replaced(path: &Path, body: &[u8]) {
    let other = path.with_extension("other");
    std::fs::write(&other, body).unwrap();
    std::fs::rename(&other, path).unwrap();
}

// Another window installed a newer version while this one's download waited for the quit.
#[tokio::test]
async fn an_install_another_copy_updated_is_left_alone() {
    let dir = tempfile::tempdir().unwrap();
    for (kind, name, format) in [
        (
            InstallKind::Standalone as fn(PathBuf) -> InstallKind,
            "dbento",
            "binary",
        ),
        (InstallKind::AppImage, "Dbento.AppImage", "appimage"),
    ] {
        let target = executable(dir.path(), name);
        let kind = kind(target.clone());
        let stamp = InstallStamp::of(&kind);
        assert_eq!(check_replaceable(&kind, &stamp), Ok(()), "{name}");
        let (_s, st) = staged(dir.path(), format, NEW).await;
        replaced(&target, b"newer still");
        let refused = Err(InstallError::Replaced(target.clone()));
        assert_eq!(check_replaceable(&kind, &stamp), refused, "{name}");
        let got = update::install(&kind, st, &stamp);
        assert_eq!(got.unwrap_err(), InstallError::Replaced(target.clone()));
        assert_eq!(std::fs::read(&target).unwrap(), b"newer still", "{name}");
        assert_eq!(leftovers(dir.path()), [name]);
        std::fs::remove_file(&target).unwrap();
    }
}

// Same length and time, so only the file's own identity tells.
#[cfg(unix)]
#[test]
fn a_swapped_file_that_looks_the_same_is_noticed() {
    let dir = tempfile::tempdir().unwrap();
    let target = executable(dir.path(), "dbento");
    let kind = InstallKind::Standalone(target.clone());
    let stamp = InstallStamp::of(&kind);
    let modified = std::fs::metadata(&target).unwrap().modified().unwrap();
    replaced(&target, b"alt");
    set_mtime(&target, modified);
    assert_eq!(
        check_replaceable(&kind, &stamp),
        Err(InstallError::Replaced(target))
    );
}

#[cfg(unix)]
#[tokio::test]
async fn an_app_another_copy_updated_is_left_alone() {
    for unpacked in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let (bundle, kind) = mac_app(dir.path());
        let plist = bundle.join("Contents/Info.plist");
        std::fs::write(&plist, b"old plist").unwrap();
        let stamp = InstallStamp::of(&kind);
        let (_s, mut st) = staged(dir.path(), "app", &bundle_tarball(b"new exe")).await;
        if unpacked {
            st = unpack(&kind, st).await.unwrap();
        }
        std::fs::remove_dir_all(&bundle).unwrap();
        mac_app(dir.path());
        std::fs::write(bundle.join("Contents/MacOS/dbento-app"), b"newer still").unwrap();
        // A copy that is still being made has no property list yet, and is not ours either.
        for listed in [false, true] {
            if listed {
                std::fs::write(&plist, b"newer plist").unwrap();
            }
            let refused = Err(InstallError::Replaced(bundle.clone()));
            assert_eq!(check_replaceable(&kind, &stamp), refused, "{listed}");
        }
        let got = update::install(&kind, st, &stamp);
        assert_eq!(got, Err(InstallError::Replaced(bundle.clone())));
        assert_eq!(exe(&bundle), b"newer still");
        assert_eq!(leftovers(dir.path()), ["Dbento.app"], "{unpacked}");
    }
}

// Nothing newer is there to protect, so the swap says what is wrong as it always did.
#[cfg(unix)]
#[tokio::test]
async fn an_install_that_is_gone_is_not_called_changed() {
    let dir = tempfile::tempdir().unwrap();
    let target = executable(dir.path(), "dbento");
    let kind = InstallKind::Standalone(target.clone());
    let stamp = InstallStamp::of(&kind);
    let (_s, st) = staged(dir.path(), "binary", NEW).await;
    std::fs::remove_file(&target).unwrap();
    assert_eq!(check_replaceable(&kind, &stamp), Ok(()));
    let got = update::install(&kind, st, &stamp);
    assert!(matches!(got, Err(InstallError::Io { .. })), "{got:?}");
    assert!(leftovers(dir.path()).is_empty(), "the download is removed");
}

/// Set only in the copy that `a_running_cli_replaces_itself` starts.
const REPLACE_SELF: &str = "DBENTO_TEST_REPLACE_SELF";

/// The copy's half: installs a release over its own running executable, staged where the CLI
/// stages it. On Windows only this path reaches `self-replace`.
#[tokio::test]
#[ignore = "run by a_running_cli_replaces_itself, inside a copy of this binary"]
async fn replace_the_running_copy() {
    if std::env::var_os(REPLACE_SELF).is_none() {
        return; // never replace the test binary cargo built
    }
    let exe = std::env::current_exe().unwrap().canonicalize().unwrap();
    let kind = InstallKind::Standalone(exe);
    let (_s, st) = staged(&staging_dir(&kind).unwrap(), "binary", NEW).await;
    assert_eq!(install(&kind, st), Ok(Relaunch::Nothing));
}

// The test binary is copied out and rerun on one test, so the copy replaces itself while it runs.
#[test]
fn a_running_cli_replaces_itself() {
    let dir = tempfile::tempdir().unwrap();
    let copy = dir
        .path()
        .join(format!("dbento{}", std::env::consts::EXE_SUFFIX));
    std::fs::copy(std::env::current_exe().unwrap(), &copy).unwrap();
    let own = dir.path().join("dbento.exe.old");
    std::fs::write(&own, "the user's own").unwrap();
    let out = std::process::Command::new(&copy)
        .env(REPLACE_SELF, "1")
        .args([
            "update_install::replace_the_running_copy",
            "--exact",
            "--ignored",
        ])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success() && stdout.contains("1 passed"),
        "{out:?}"
    );
    assert_eq!(std::fs::read(&copy).unwrap(), NEW);
    assert_eq!(std::fs::read(&own).unwrap(), b"the user's own");
    // Windows cannot remove a program that runs, so one moved aside here would still be there.
    let names = leftovers(dir.path());
    assert!(!names.iter().any(|n| n.contains(".old-")), "{names:?}");
}

// A time an hour from now; `-1` is an hour ago.
fn an_hour(sign: i32) -> SystemTime {
    let hour = Duration::from_secs(3600);
    if sign < 0 {
        SystemTime::now() - hour
    } else {
        SystemTime::now() + hour
    }
}

// Ages or post-dates a file; a write handle is what Windows needs to set the time.
fn set_mtime(path: &Path, at: SystemTime) {
    std::fs::File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(at)
        .unwrap();
}

// A file another copy holds survives; an old unlocked leftover from a crash goes.
#[test]
fn a_locked_staged_file_survives_the_sweep() {
    let dir = tempfile::tempdir().unwrap();
    let held = dir
        .path()
        .join("dbento-update-98.0.0-11-1a2b-0.AppImage.part");
    let stale = dir
        .path()
        .join("dbento-update-98.0.0-12-3c4d-0.AppImage.part");
    for p in [&held, &stale] {
        std::fs::write(p, b"x").unwrap();
        set_mtime(p, an_hour(-1));
    }
    let holder = std::fs::File::open(&held).unwrap();
    holder.lock().unwrap();
    sweep_files(dir.path());
    assert!(held.exists(), "the sweep removed a file another copy holds");
    assert!(!stale.exists(), "the sweep kept an old unlocked leftover");
    drop(holder);
    sweep_files(dir.path());
    assert!(
        leftovers(dir.path()).is_empty(),
        "{:?}",
        leftovers(dir.path())
    );
}

// A file just created may not be locked yet, and a future time is not trusted: both stay.
#[test]
fn a_young_or_future_unlocked_file_survives_the_sweep() {
    let dir = tempfile::tempdir().unwrap();
    let fresh = dir
        .path()
        .join("dbento-update-98.0.0-13-5e6f-0.AppImage.part");
    let future = dir
        .path()
        .join("dbento-update-98.0.0-14-7a8b-0.AppImage.part");
    std::fs::write(&fresh, b"x").unwrap();
    std::fs::write(&future, b"x").unwrap();
    set_mtime(&future, an_hour(1));
    sweep_files(dir.path());
    assert!(
        fresh.exists(),
        "the sweep removed a file inside the grace period"
    );
    assert!(
        future.exists(),
        "the sweep removed a file dated in the future"
    );
    set_mtime(&fresh, an_hour(-1));
    sweep_files(dir.path());
    assert!(!fresh.exists(), "the sweep kept an old unlocked leftover");
}

#[tokio::test]
async fn a_held_download_survives_the_sweep_until_dropped() {
    let dir = tempfile::tempdir().unwrap();
    let (_s, st) = staged(dir.path(), "appimage", NEW).await;
    let path = st.path().to_path_buf();
    set_mtime(&path, an_hour(-1));
    sweep_files(dir.path());
    assert!(
        path.exists(),
        "the sweep removed a staged release still held"
    );
    drop(st);
    sweep_files(dir.path());
    assert!(
        leftovers(dir.path()).is_empty(),
        "{:?}",
        leftovers(dir.path())
    );
}

// `sweep` says whether to come back: yes for a file in use or just made, no otherwise.
#[test]
fn a_sweep_says_whether_something_is_left_for_later() {
    let dir = tempfile::tempdir().unwrap();
    let kind = InstallKind::AppImage(dir.path().join("Dbento.AppImage"));
    let file = dir.path().join("dbento-update-98.0.0-11-1a2b-0.AppImage");
    std::fs::write(&file, b"x").unwrap();
    assert!(sweep(&kind), "just made");
    set_mtime(&file, an_hour(1));
    assert!(!sweep(&kind), "a future date is not waited for");
    set_mtime(&file, an_hour(-1));
    let holder = std::fs::File::open(&file).unwrap();
    holder.lock().unwrap();
    assert!(sweep(&kind), "in use");
    assert!(file.exists());
    holder.unlock().unwrap();
    assert!(!sweep(&kind));
    assert!(!file.exists());
    assert!(!sweep(&InstallKind::NotOwned(Reason::SystemPackage)));
}

// The unpacked app of a release this process still holds is in use.
#[cfg(unix)]
#[tokio::test]
async fn a_waiting_app_is_not_swept_and_folders_are_only_swept_for_an_app() {
    let dir = tempfile::tempdir().unwrap();
    let (_bundle, kind) = mac_app(dir.path());
    std::fs::write(dir.path().join("Dbento.app/Contents/Info.plist"), b"p").unwrap();
    let (_s, st) = staged(dir.path(), "app", &bundle_tarball(b"new exe")).await;
    let st = unpack(&kind, st).await.unwrap();
    assert!(sweep(&kind));
    assert_eq!(exe(st.path()), b"new exe");
    let image = InstallKind::AppImage(dir.path().join("Dbento.AppImage"));
    assert!(!sweep(&image));
    assert_eq!(exe(st.path()), b"new exe");
    st.discard();
    assert!(!sweep(&kind));
}
