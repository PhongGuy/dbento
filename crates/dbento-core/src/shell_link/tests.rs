//! The shell command link, on a temp home and a temp `Dbento.app`.
use super::*;
use std::fs;
use std::os::unix::fs::{PermissionsExt as _, symlink};

struct Fx {
    _dir: tempfile::TempDir,
    root: PathBuf,
    home: PathBuf,
}
fn fx() -> Fx {
    let dir = tempfile::tempdir().unwrap();
    // macOS puts temp folders behind a symlink; the app passes a canonical executable.
    let root = dir.path().canonicalize().unwrap();
    let home = root.join("home");
    fs::create_dir(&home).unwrap();
    Fx {
        _dir: dir,
        root,
        home,
    }
}
impl Fx {
    /// Makes `<root>/<name>` a bundle and returns its app executable.
    fn bundle(&self, name: impl AsRef<Path>) -> PathBuf {
        let macos = self.root.join(name).join("Contents/MacOS");
        fs::create_dir_all(&macos).unwrap();
        fs::write(macos.join("dbento"), b"cli").unwrap();
        fs::write(macos.join("dbento-app"), b"app").unwrap();
        macos.join("dbento-app")
    }
    fn link(&self) -> PathBuf {
        link_path(&self.home)
    }
    fn bin(&self) -> PathBuf {
        let bin = self.home.join(".local/bin");
        fs::create_dir_all(&bin).unwrap();
        fs::set_permissions(&bin, fs::Permissions::from_mode(0o755)).unwrap();
        bin
    }
    fn names(&self) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(self.home.join(".local/bin"))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }
}
fn cli(exe: &Path) -> PathBuf {
    exe.with_file_name("dbento")
}

#[test]
fn installs_into_a_new_folder_only_the_user_can_write() {
    let fx = fx();
    let exe = fx.bundle("Dbento.app");
    assert_eq!(install(&exe, &fx.home).unwrap(), Installed::Created);
    assert_eq!(fs::read_link(fx.link()).unwrap(), cli(&exe));
    assert_eq!(fs::read(fx.link()).unwrap(), b"cli");
    for folder in [".local", ".local/bin"] {
        let mode = fs::metadata(fx.home.join(folder))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o022, 0, "{folder} is {mode:o}");
    }
    assert_eq!(fx.names(), ["dbento"]);
}

#[test]
fn a_second_install_changes_nothing() {
    let fx = fx();
    let exe = fx.bundle("Dbento.app");
    install(&exe, &fx.home).unwrap();
    assert_eq!(install(&exe, &fx.home).unwrap(), Installed::AlreadyLinked);
    assert_eq!(fx.names(), ["dbento"]);
}

#[test]
fn a_link_to_another_bundle_is_repointed_even_when_dangling() {
    let fx = fx();
    let (old, exe) = (fx.bundle("Old.app"), fx.bundle("Dbento.app"));
    install(&old, &fx.home).unwrap();
    fs::remove_dir_all(fx.root.join("Old.app")).unwrap();
    assert_eq!(
        install(&exe, &fx.home).unwrap(),
        Installed::Repointed {
            previous: cli(&old)
        }
    );
    assert_eq!(fs::read_link(fx.link()).unwrap(), cli(&exe));
    assert_eq!(fx.names(), ["dbento"], "a temporary link was left behind");
}

#[test]
fn anything_else_at_the_name_is_refused_and_kept() {
    let fx = fx();
    let exe = fx.bundle("Dbento.app");
    let link = fx.bin().join("dbento");
    // Each target is refused: elsewhere, dangling, relative, wrong name, wrong folder.
    for target in [
        "/usr/bin/true",
        "/nowhere/dbento",
        "../../Dbento.app/Contents/MacOS/dbento",
        "/Applications/Dbento.app/Contents/MacOS/dbento-app",
        "/Applications/Dbento.app/Contents/Resources/dbento",
        "/Applications/Dbento/Contents/MacOS/dbento",
    ] {
        symlink(target, &link).unwrap();
        match install(&exe, &fx.home) {
            Err(InstallLinkError::Foreign {
                path,
                target: Some(t),
            }) => {
                assert_eq!((path, t), (fx.link(), PathBuf::from(target)));
            }
            other => panic!("{target}: {other:?}"),
        }
        assert!(
            matches!(
                remove(&fx.home),
                Err(RemoveLinkError::Foreign {
                    target: Some(_),
                    ..
                })
            ),
            "{target}"
        );
        assert_eq!(fs::read_link(&link).unwrap(), Path::new(target));
        fs::remove_file(&link).unwrap();
    }

    fs::write(&link, b"mine").unwrap();
    assert!(matches!(
        install(&exe, &fx.home),
        Err(InstallLinkError::Foreign { target: None, .. })
    ));
    assert!(matches!(
        remove(&fx.home),
        Err(RemoveLinkError::Foreign { target: None, .. })
    ));
    assert_eq!(fs::read(&link).unwrap(), b"mine");
    fs::remove_file(&link).unwrap();

    fs::create_dir(&link).unwrap();
    assert!(matches!(
        install(&exe, &fx.home),
        Err(InstallLinkError::Foreign { target: None, .. })
    ));
    assert!(link.is_dir());
}

#[test]
fn a_refusal_names_the_path_and_where_it_links() {
    let fx = fx();
    let exe = fx.bundle("Dbento.app");
    let link = fx.bin().join("dbento");
    symlink("/usr/bin/true", &link).unwrap();
    assert_eq!(
        install(&exe, &fx.home).unwrap_err().to_string(),
        format!(
            "{} (it links to /usr/bin/true) is not a link the Dbento app made, so it was left alone",
            link.display()
        )
    );
}

#[test]
fn remove_takes_only_the_link() {
    let fx = fx();
    let exe = fx.bundle("Dbento.app");
    assert_eq!(remove(&fx.home).unwrap(), Removed::NotInstalled);
    assert!(!fx.home.join(".local").exists(), "remove created a folder");
    install(&exe, &fx.home).unwrap();
    assert_eq!(
        remove(&fx.home).unwrap(),
        Removed::Removed { target: cli(&exe) }
    );
    assert!(fx.link().symlink_metadata().is_err());
    assert!(cli(&exe).exists(), "remove followed the link");
    assert_eq!(remove(&fx.home).unwrap(), Removed::NotInstalled);
}

#[test]
fn a_folder_others_can_write_is_refused_for_install_but_not_remove() {
    let fx = fx();
    let exe = fx.bundle("Dbento.app");
    install(&exe, &fx.home).unwrap();
    let bin = fx.bin();
    for mode in [0o775, 0o757, 0o1777] {
        fs::set_permissions(&bin, fs::Permissions::from_mode(mode)).unwrap();
        // Refused even when the link is already right.
        match install(&exe, &fx.home) {
            Err(InstallLinkError::WritableByOthers(path)) => assert_eq!(path, bin),
            other => panic!("{mode:o}: {other:?}"),
        }
    }
    assert!(matches!(remove(&fx.home), Ok(Removed::Removed { .. })));
}

#[test]
fn the_folder_check_reads_the_mode_and_the_owner() {
    assert_eq!(folder_fault(0o40755, 501, 501), None);
    assert_eq!(folder_fault(0o40700, 501, 501), None);
    assert_eq!(
        folder_fault(0o40775, 501, 501),
        Some(FolderFault::WritableByOthers)
    );
    assert_eq!(
        folder_fault(0o40702, 501, 501),
        Some(FolderFault::WritableByOthers)
    );
    assert_eq!(folder_fault(0o40755, 0, 501), Some(FolderFault::NotOwner));
}

#[test]
fn a_linked_folder_is_followed_and_its_real_mode_checked() {
    let fx = fx();
    let exe = fx.bundle("Dbento.app");
    let real = fx.root.join("dotfiles-bin");
    fs::create_dir(&real).unwrap();
    fs::set_permissions(&real, fs::Permissions::from_mode(0o755)).unwrap();
    fs::create_dir(fx.home.join(".local")).unwrap();
    symlink(&real, fx.home.join(".local/bin")).unwrap();
    assert_eq!(install(&exe, &fx.home).unwrap(), Installed::Created);
    assert_eq!(fs::read_link(real.join("dbento")).unwrap(), cli(&exe));
    fs::set_permissions(&real, fs::Permissions::from_mode(0o777)).unwrap();
    assert!(matches!(
        install(&exe, &fx.home),
        Err(InstallLinkError::WritableByOthers(_))
    ));
}

#[test]
fn a_file_or_a_dangling_link_in_place_of_the_folder_is_refused() {
    let fx = fx();
    let exe = fx.bundle("Dbento.app");
    let bin = fx.home.join(".local/bin");
    fs::create_dir(fx.home.join(".local")).unwrap();
    fs::write(&bin, b"x").unwrap();
    assert!(matches!(
        install(&exe, &fx.home),
        Err(InstallLinkError::NotADirectory(p)) if p == bin
    ));
    assert_eq!(remove(&fx.home).unwrap(), Removed::NotInstalled);
    fs::remove_file(&bin).unwrap();
    symlink(fx.root.join("gone"), &bin).unwrap();
    assert!(matches!(
        install(&exe, &fx.home),
        Err(InstallLinkError::NotADirectory(p)) if p == bin
    ));
    assert!(!fx.root.join("gone").exists());
}

#[test]
fn only_an_installed_bundle_can_install() {
    let fx = fx();
    let at = |exe: &str| install(Path::new(exe), &fx.home);
    assert!(matches!(
        at("/Volumes/Dbento/Dbento.app/Contents/MacOS/dbento-app"),
        Err(InstallLinkError::DiskImage)
    ));
    assert!(matches!(
        at("/private/var/folders/x/T/AppTranslocation/AB12/d/Dbento.app/Contents/MacOS/dbento-app"),
        Err(InstallLinkError::Translocated)
    ));
    for exe in [
        "/usr/local/bin/dbento-app",
        "/a/Dbento.app/Contents/Resources/dbento-app",
        "Dbento.app/Contents/MacOS/dbento-app",
    ] {
        assert!(
            matches!(at(exe), Err(InstallLinkError::NotInBundle)),
            "{exe}"
        );
    }
    let exe = fx.bundle("Dbento.app");
    fs::remove_file(cli(&exe)).unwrap();
    assert!(matches!(
        install(&exe, &fx.home),
        Err(InstallLinkError::CliMissing(p)) if p == cli(&exe)
    ));
    assert!(
        !fx.home.join(".local").exists(),
        "a refusal created a folder"
    );
}

#[test]
fn a_relative_home_is_no_home() {
    let fx = fx();
    let exe = fx.bundle("Dbento.app");
    assert!(matches!(
        install(&exe, Path::new("")),
        Err(InstallLinkError::NoHome)
    ));
    assert!(matches!(
        remove(Path::new("home")),
        Err(RemoveLinkError::NoHome)
    ));
}

// APFS refuses names that are not UTF-8, so only other systems can make this bundle.
#[cfg(not(target_os = "macos"))]
#[test]
fn a_bundle_path_that_is_not_utf8_links_byte_for_byte() {
    use std::os::unix::ffi::OsStrExt as _;
    let fx = fx();
    let exe = fx.bundle(std::ffi::OsStr::from_bytes(b"Db\xff.app"));
    install(&exe, &fx.home).unwrap();
    let target = fs::read_link(fx.link()).unwrap();
    assert_eq!(
        target.as_os_str().as_bytes(),
        cli(&exe).as_os_str().as_bytes()
    );
    assert_eq!(install(&exe, &fx.home).unwrap(), Installed::AlreadyLinked);
}

#[test]
fn a_folder_the_user_cannot_write_is_an_io_error_not_anothers() {
    let fx = fx();
    let exe = fx.bundle("Dbento.app");
    let bin = fx.bin();
    let set_mode = |mode| fs::set_permissions(&bin, fs::Permissions::from_mode(mode)).unwrap();
    set_mode(0o555);
    // Root writes whatever the mode says, so there is no refusal to see.
    if fs::write(bin.join("probe"), b"").is_ok() {
        return set_mode(0o755);
    }
    let done = install(&exe, &fx.home);
    let names = fx.names();
    // Restored before any assertion, so a failure still lets the temp folder be deleted.
    set_mode(0o755);
    match done {
        Err(InstallLinkError::Io { path, source }) => {
            assert_eq!(path, bin);
            assert_eq!(source.kind(), ErrorKind::PermissionDenied);
        }
        other => panic!("{other:?}"),
    }
    assert!(names.is_empty(), "left behind: {names:?}");
}
