#![cfg(target_os = "linux")]

use std::path::Path;
use std::process::Command;

/// Runs `scripts/install.sh <action>` from `tmp` with cargo skipped, the data in `tmp/data`
/// and `prefix` (relative to `tmp`) as the install root.
fn script_in(action: &str, tmp: &Path, prefix: Option<&str>) -> std::process::Output {
    let mut cmd = Command::new("bash");
    cmd.arg(xtask::workspace_root().join("scripts/install.sh"))
        .arg(action)
        .current_dir(tmp)
        .env_remove("DBENTO_PREFIX")
        .env("DBENTO_INSTALL_SKIP_CARGO", "1")
        .env("XDG_DATA_HOME", tmp.join("data"));
    if let Some(prefix) = prefix {
        cmd.env("DBENTO_PREFIX", prefix);
    }
    cmd.output().unwrap()
}

fn script(action: &str, tmp: &Path) -> std::process::Output {
    script_in(action, tmp, Some("prefix"))
}

fn entry(tmp: &Path) -> String {
    std::fs::read_to_string(tmp.join("data/applications/dbento-app.desktop")).unwrap()
}

/// The hicolor sizes `make install` puts on disk.
const SIZES: [u32; 8] = [16, 24, 32, 48, 64, 128, 256, 512];

fn icon(tmp: &Path, size: u32) -> std::path::PathBuf {
    tmp.join(format!(
        "data/icons/hicolor/{size}x{size}/apps/dbento-app.png"
    ))
}

fn old_files(tmp: &Path) -> [std::path::PathBuf; 2] {
    [
        tmp.join("data/applications/dbento.desktop"),
        tmp.join("data/icons/hicolor/scalable/apps/dbento.svg"),
    ]
}

fn seed_old_files(tmp: &Path) {
    for f in old_files(tmp) {
        std::fs::create_dir_all(f.parent().unwrap()).unwrap();
        std::fs::write(&f, b"old").unwrap();
    }
}

#[test]
fn install_writes_the_desktop_entry_and_icons_and_uninstall_removes_them() {
    let tmp = tempfile::tempdir().unwrap();
    let out = script("install", tmp.path());
    assert!(out.status.success(), "{out:?}");

    let desktop = tmp.path().join("data/applications/dbento-app.desktop");
    let entry = std::fs::read_to_string(&desktop).unwrap();
    let exec = format!(
        "Exec=\"{}/prefix/bin/dbento-app\" %f",
        tmp.path().canonicalize().unwrap().display()
    );
    for line in [
        "[Desktop Entry]",
        "Name=Dbento",
        exec.as_str(),
        "Icon=dbento-app",
        "StartupWMClass=dbento-app",
        "Type=Application",
        "Categories=Development;Database;",
        "MimeType=application/vnd.sqlite3;application/x-sqlite3;application/sql;",
        "Terminal=false",
    ] {
        assert!(entry.lines().any(|l| l == line), "{line} missing:\n{entry}");
    }
    for size in SIZES {
        let committed =
            xtask::workspace_root().join(format!("assets/icon/generated/png/{size}x{size}.png"));
        assert_eq!(
            std::fs::read(icon(tmp.path(), size)).unwrap(),
            std::fs::read(committed).unwrap(),
            "{size}"
        );
    }
    assert!(
        !tmp.path().join("data/icons/hicolor/1024x1024").exists(),
        "hicolor has no 1024 directory"
    );
    // The validator is optional on the host; when present the entry must pass it.
    if let Ok(v) = Command::new("desktop-file-validate").arg(&desktop).output() {
        assert!(v.status.success() && v.stdout.is_empty(), "{v:?}");
    }

    let out = script("uninstall", tmp.path());
    assert!(out.status.success(), "{out:?}");
    assert!(!desktop.exists());
    for size in SIZES {
        assert!(!icon(tmp.path(), size).exists(), "{size}");
    }
}

#[test]
fn install_replaces_the_old_entry_and_scalable_icon() {
    let tmp = tempfile::tempdir().unwrap();
    seed_old_files(tmp.path());
    let out = script("install", tmp.path());
    assert!(out.status.success(), "{out:?}");
    for f in old_files(tmp.path()) {
        assert!(!f.exists(), "{} kept", f.display());
    }
    assert!(
        tmp.path()
            .join("data/applications/dbento-app.desktop")
            .exists()
    );
}

#[test]
fn uninstall_removes_the_old_entry_too() {
    let tmp = tempfile::tempdir().unwrap();
    seed_old_files(tmp.path());
    let out = script("uninstall", tmp.path());
    assert!(out.status.success(), "{out:?}");
    for f in old_files(tmp.path()) {
        assert!(!f.exists(), "{} kept", f.display());
    }
}

#[test]
fn an_unknown_action_is_a_usage_error() {
    let tmp = tempfile::tempdir().unwrap();
    assert_eq!(script("frobnicate", tmp.path()).status.code(), Some(2));
}

#[test]
fn a_prefix_with_a_space_is_absolute_and_quoted_in_exec() {
    let tmp = tempfile::tempdir().unwrap();
    let out = script_in("install", tmp.path(), Some("my $dir"));
    assert!(out.status.success(), "{out:?}");
    let want = format!(
        "Exec=\"{}/my \\\\$dir/bin/dbento-app\" %f",
        tmp.path().canonicalize().unwrap().display()
    );
    let entry = entry(tmp.path());
    assert!(entry.lines().any(|l| l == want), "{want} missing:\n{entry}");
    if let Ok(v) = Command::new("desktop-file-validate")
        .arg(tmp.path().join("data/applications/dbento-app.desktop"))
        .output()
    {
        assert!(v.status.success() && v.stdout.is_empty(), "{v:?}");
    }
}

#[test]
fn an_exported_prefix_does_not_move_the_install() {
    let tmp = tempfile::tempdir().unwrap();
    let out = Command::new("bash")
        .arg(xtask::workspace_root().join("scripts/install.sh"))
        .arg("install")
        .env_remove("DBENTO_PREFIX")
        .env("HOME", tmp.path())
        .env("PREFIX", tmp.path().join("stray"))
        .env("DBENTO_INSTALL_SKIP_CARGO", "1")
        .env("XDG_DATA_HOME", tmp.path().join("data"))
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    assert!(
        !entry(tmp.path()).contains("stray"),
        "{}",
        entry(tmp.path())
    );
}

/// A fake `cargo` whose root is `--root`, else `$CARGO_INSTALL_ROOT`, else `$CARGO_HOME`, as
/// real cargo does: `install --path P` writes `<root>/bin/<name>`, `install --list` prints
/// `$FAKE_CARGO_LIST`, `uninstall` deletes `<root>/bin/<name>` and fails when it is missing,
/// and every call is logged to `$FAKE_CARGO_LOG`. `FAKE_CARGO_FAIL` fails every build, `FAKE_CARGO_FAIL_PKG` only that
/// package's, `FAKE_CARGO_MKDIR` names a folder each build creates, and
/// `FAKE_CARGO_UNINSTALL_FAIL` fails every uninstall.
const FAKE_CARGO: &str = r#"#!/bin/sh
echo "$*" >> "$FAKE_CARGO_LOG"
root=${CARGO_INSTALL_ROOT:-$CARGO_HOME}
case "$1" in
install)
    if [ "$2" = --list ]; then
        if [ -f "$FAKE_CARGO_LIST" ]; then cat "$FAKE_CARGO_LIST"; fi
        exit 0
    fi
    path=
    while [ $# -gt 0 ]; do
        case "$1" in --root) root=$2; shift ;; --path) path=$2; shift ;; esac
        shift
    done
    if [ -n "$FAKE_CARGO_FAIL" ]; then exit 1; fi
    if [ "$(basename "$path")" = "$FAKE_CARGO_FAIL_PKG" ]; then exit 1; fi
    if [ -n "$FAKE_CARGO_MKDIR" ]; then mkdir -p "$FAKE_CARGO_MKDIR"; fi
    case $(basename "$path") in dbento-cli) n=dbento ;; *) n=dbento-app ;; esac
    mkdir -p "$root/bin"
    echo "new $n" > "$root/bin/$n"
    ;;
uninstall)
    if [ -n "$FAKE_CARGO_UNINSTALL_FAIL" ]; then
        echo "error: failed to remove file" >&2
        exit 101
    fi
    for a in "$@"; do
        case "$a" in dbento-cli) n=dbento ;; dbento-app) n=dbento-app ;; *) continue ;; esac
        if [ ! -e "$root/bin/$n" ]; then
            echo "error: corrupt metadata, $root/bin/$n does not exist when it should" >&2
            exit 101
        fi
        rm -f "$root/bin/$n"
    done
    ;;
esac
"#;

/// `cargo install --list` lines for both packages installed from a local checkout.
const LOCAL_LIST: &str = "dbento-app v0.9.0 (/src/my dbento/crates/dbento-app):\n    dbento-app\n\
dbento-cli v0.9.0 (/src/my dbento/crates/dbento-cli):\n    dbento\n";

/// A temp HOME, CARGO_HOME and data folder with the fake cargo, so no run touches the real
/// `~/.local/bin` or `~/.cargo/bin`.
struct Sandbox {
    _dir: tempfile::TempDir,
    root: std::path::PathBuf,
}

impl Sandbox {
    fn new() -> Self {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        std::fs::create_dir_all(root.join("home/.cargo/bin")).unwrap();
        let cargo = root.join("fake-cargo");
        std::fs::write(&cargo, FAKE_CARGO).unwrap();
        std::fs::set_permissions(&cargo, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::write(root.join("cargo.log"), "").unwrap();
        Sandbox { _dir: dir, root }
    }

    fn home(&self) -> std::path::PathBuf {
        self.root.join("home")
    }

    fn bin(&self) -> std::path::PathBuf {
        self.home().join(".local/bin")
    }

    fn cargo_bin(&self) -> std::path::PathBuf {
        self.home().join(".cargo/bin")
    }

    fn manifest(&self) -> std::path::PathBuf {
        self.root.join("data/dbento/make-install.manifest")
    }

    /// Writes what `cargo install --list` prints.
    fn list(&self, text: &str) {
        std::fs::write(self.root.join("cargo.list"), text).unwrap();
    }

    /// Puts an old cargo-installed copy of both binaries in `$CARGO_HOME/bin`.
    fn seed_cargo_copies(&self) {
        for n in ["dbento", "dbento-app"] {
            std::fs::write(self.cargo_bin().join(n), "old").unwrap();
        }
    }

    fn cmd(&self, action: &str) -> Command {
        let mut cmd = Command::new("bash");
        cmd.arg(xtask::workspace_root().join("scripts/install.sh"))
            .arg(action)
            .current_dir(&self.root)
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", self.home())
            .env("CARGO_HOME", self.home().join(".cargo"))
            .env("XDG_DATA_HOME", self.root.join("data"))
            .env("SHELL", "/bin/bash")
            .env("DBENTO_INSTALL_OS", "Linux")
            .env("CARGO", self.root.join("fake-cargo"))
            .env("FAKE_CARGO_LOG", self.root.join("cargo.log"))
            .env("FAKE_CARGO_LIST", self.root.join("cargo.list"));
        cmd
    }

    fn run(&self, action: &str) -> std::process::Output {
        self.cmd(action).output().unwrap()
    }

    fn log(&self) -> String {
        std::fs::read_to_string(self.root.join("cargo.log")).unwrap()
    }

    /// Staging folders the install left in `~/.local/bin`.
    fn staged(&self) -> Vec<String> {
        let Ok(dir) = std::fs::read_dir(self.bin()) else {
            return Vec::new();
        };
        dir.map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|n| n.starts_with(".dbento-install."))
            .collect()
    }

    fn uninstalls(&self) -> Vec<String> {
        self.log()
            .lines()
            .filter(|l| l.starts_with("uninstall"))
            .map(str::to_owned)
            .collect()
    }
}

fn text(out: &std::process::Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

fn sha256(path: &Path) -> String {
    let out = Command::new("sha256sum").arg(path).output().unwrap();
    String::from_utf8(out.stdout).unwrap()[..64].to_owned()
}

fn is_regular(path: &Path) -> bool {
    std::fs::symlink_metadata(path)
        .map(|m| m.file_type().is_file())
        .unwrap_or(false)
}

const EXPORT_LINE: &str = "export PATH=\"$HOME/.local/bin:$PATH\"";

#[test]
fn install_places_both_binaries_in_local_bin_and_records_them() {
    let sb = Sandbox::new();
    let out = sb.run("install");
    assert!(out.status.success(), "{out:?}");
    let manifest = std::fs::read_to_string(sb.manifest()).unwrap();
    for n in ["dbento", "dbento-app"] {
        let path = sb.bin().join(n);
        assert!(is_regular(&path), "{n}");
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            format!("new {n}\n")
        );
        let want = format!("{} {}", sha256(&path), path.display());
        assert!(manifest.lines().any(|l| l == want), "{want}:\n{manifest}");
    }
    let exec = format!("Exec=\"{}/dbento-app\" %f", sb.bin().display());
    let entry = entry(&sb.root);
    assert!(entry.lines().any(|l| l == exec), "{exec}:\n{entry}");
    assert!(sb.uninstalls().is_empty(), "{}", sb.log());
    assert!(sb.staged().is_empty(), "{:?}", sb.staged());

    // A reinstall updates the lines for the same paths instead of adding more.
    let out = sb.run("install");
    assert!(out.status.success(), "{out:?}");
    let manifest = std::fs::read_to_string(sb.manifest()).unwrap();
    assert_eq!(manifest.lines().count(), 2, "{manifest}");
}

#[test]
fn install_notes_a_regular_file_it_did_not_place() {
    let sb = Sandbox::new();
    std::fs::create_dir_all(sb.bin()).unwrap();
    std::fs::write(sb.bin().join("dbento"), "mine").unwrap();
    let out = sb.run("install");
    assert!(out.status.success(), "{out:?}");
    assert!(text(&out).contains("eplacing"), "{}", text(&out));
    assert_eq!(
        std::fs::read_to_string(sb.bin().join("dbento")).unwrap(),
        "new dbento\n"
    );
}

#[test]
fn the_path_hint_names_the_startup_file_for_each_shell() {
    for (shell, os, file) in [
        ("/usr/bin/zsh", "Linux", "~/.zshrc"),
        ("/bin/zsh", "Darwin", "~/.zprofile"),
        ("/bin/bash", "Linux", "~/.bashrc"),
        ("/bin/bash", "Darwin", "~/.bash_profile"),
    ] {
        let sb = Sandbox::new();
        let out = sb
            .cmd("install")
            .env("SHELL", shell)
            .env("DBENTO_INSTALL_OS", os)
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        let text = text(&out);
        assert!(text.contains(file), "{shell} {os}: {text}");
        assert!(text.contains(EXPORT_LINE), "{shell} {os}: {text}");
        assert!(text.contains("hash -r"), "{shell} {os}: {text}");
        if os == "Darwin" {
            assert!(
                !sb.root
                    .join("data/applications/dbento-app.desktop")
                    .exists(),
                "no desktop entry on macOS"
            );
            assert!(is_regular(&sb.bin().join("dbento-app")));
        }
    }
}

#[test]
fn the_zsh_hint_follows_zdotdir() {
    let sb = Sandbox::new();
    let out = sb
        .cmd("install")
        .env("SHELL", "/bin/zsh")
        .env("ZDOTDIR", "/cfg/zsh")
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    assert!(text(&out).contains("/cfg/zsh/.zshrc"), "{}", text(&out));
}

#[test]
fn the_fish_hint_uses_fish_add_path() {
    let sb = Sandbox::new();
    let out = sb
        .cmd("install")
        .env("SHELL", "/usr/bin/fish")
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    assert!(
        text(&out).contains("fish_add_path ~/.local/bin"),
        "{}",
        text(&out)
    );
}

#[test]
fn no_path_hint_when_the_folder_is_on_path() {
    let sb = Sandbox::new();
    let path = format!("/usr/bin:{}/:/bin", sb.bin().display());
    let out = sb.cmd("install").env("PATH", path).output().unwrap();
    assert!(out.status.success(), "{out:?}");
    let text = text(&out);
    assert!(!text.contains("PATH"), "{text}");
    assert!(!text.contains("hash -r"), "{text}");
}

#[test]
fn install_moves_a_local_path_cargo_copy_out_of_cargo_bin() {
    let sb = Sandbox::new();
    sb.list(LOCAL_LIST);
    sb.seed_cargo_copies();
    let out = sb.run("install");
    assert!(out.status.success(), "{out:?}");
    let log = sb.log();
    let uninstalls = sb.uninstalls();
    assert_eq!(
        uninstalls,
        ["uninstall dbento-cli", "uninstall dbento-app"],
        "{log}"
    );
    // The old copies go only after both builds succeeded.
    let lines: Vec<&str> = log.lines().collect();
    let last_build = lines.iter().rposition(|l| l.contains("--path")).unwrap();
    let first_uninstall = lines
        .iter()
        .position(|l| l.starts_with("uninstall"))
        .unwrap();
    assert!(last_build < first_uninstall, "{log}");
    for n in ["dbento", "dbento-app"] {
        assert!(!sb.cargo_bin().join(n).exists(), "{n}");
        assert!(is_regular(&sb.bin().join(n)), "{n}");
    }
    let text = text(&out);
    assert!(
        text.contains("dbento-cli") && text.contains("emoved"),
        "{text}"
    );
}

#[test]
fn install_only_warns_about_a_registry_or_git_cargo_copy() {
    let sb = Sandbox::new();
    sb.list(
        "dbento-app v0.9.0 (https://github.com/PhongGuy/dbento#abc123):\n    dbento-app\n\
dbento-cli v0.9.0:\n    dbento\n",
    );
    sb.seed_cargo_copies();
    let out = sb.run("install");
    assert!(out.status.success(), "{out:?}");
    assert!(sb.uninstalls().is_empty(), "{}", sb.log());
    let text = text(&out);
    for p in ["dbento-cli", "dbento-app"] {
        assert!(
            text.lines().any(|l| l.contains(p) && l.contains("drift")),
            "{p}: {text}"
        );
    }
    assert!(sb.cargo_bin().join("dbento").exists());
}

#[test]
fn install_with_a_prefix_moves_nothing() {
    let sb = Sandbox::new();
    sb.list(LOCAL_LIST);
    sb.seed_cargo_copies();
    let out = sb
        .cmd("install")
        .env("DBENTO_PREFIX", "pfx")
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    assert!(sb.uninstalls().is_empty(), "{}", sb.log());
    assert!(sb.cargo_bin().join("dbento").exists());
    assert!(is_regular(&sb.root.join("pfx/bin/dbento")));
    assert!(!sb.bin().exists());
    assert!(text(&out).contains("drift"), "{}", text(&out));
}

#[test]
fn install_refuses_a_foreign_symlink_before_building() {
    let sb = Sandbox::new();
    sb.list(LOCAL_LIST);
    sb.seed_cargo_copies();
    std::fs::create_dir_all(sb.bin()).unwrap();
    let link = sb.bin().join("dbento");
    std::os::unix::fs::symlink("/opt/elsewhere/dbento", &link).unwrap();
    let out = sb.run("install");
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let text = text(&out);
    assert!(text.contains(&link.display().to_string()), "{text}");
    assert!(text.contains("/opt/elsewhere/dbento"), "{text}");
    assert!(text.contains("rm "), "{text}");
    assert!(!sb.log().contains("--path"), "{}", sb.log());
    assert!(sb.uninstalls().is_empty(), "{}", sb.log());
    assert_eq!(
        std::fs::read_link(&link).unwrap(),
        Path::new("/opt/elsewhere/dbento")
    );
    assert!(sb.cargo_bin().join("dbento").exists());
    assert!(!sb.bin().join("dbento-app").exists());
}

#[test]
fn install_refuses_a_link_to_a_cargo_copy_it_does_not_move() {
    let sb = Sandbox::new();
    sb.list("dbento-cli v0.9.0:\n    dbento\n");
    sb.seed_cargo_copies();
    std::fs::create_dir_all(sb.bin()).unwrap();
    std::os::unix::fs::symlink(sb.cargo_bin().join("dbento"), sb.bin().join("dbento")).unwrap();
    let out = sb.run("install");
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert!(!sb.log().contains("--path"), "{}", sb.log());
    assert_eq!(
        std::fs::read_link(sb.bin().join("dbento")).unwrap(),
        sb.cargo_bin().join("dbento")
    );
}

#[test]
fn install_replaces_a_link_to_the_old_cargo_copy_with_a_file() {
    let sb = Sandbox::new();
    sb.list(LOCAL_LIST);
    sb.seed_cargo_copies();
    std::fs::create_dir_all(sb.bin()).unwrap();
    std::os::unix::fs::symlink(sb.cargo_bin().join("dbento"), sb.bin().join("dbento")).unwrap();
    // A relative link resolves against the link's own folder.
    std::os::unix::fs::symlink("../../.cargo/bin/dbento-app", sb.bin().join("dbento-app")).unwrap();
    let out = sb.run("install");
    assert!(out.status.success(), "{out:?}");
    for n in ["dbento", "dbento-app"] {
        let path = sb.bin().join(n);
        assert!(is_regular(&path), "{n}");
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            format!("new {n}\n")
        );
    }
}

#[test]
fn a_failed_build_leaves_the_cargo_copy() {
    let sb = Sandbox::new();
    sb.list(LOCAL_LIST);
    sb.seed_cargo_copies();
    let out = sb
        .cmd("install")
        .env("FAKE_CARGO_FAIL", "1")
        .output()
        .unwrap();
    assert!(!out.status.success(), "{out:?}");
    assert!(sb.uninstalls().is_empty(), "{}", sb.log());
    assert!(sb.cargo_bin().join("dbento").exists());
    assert!(!sb.bin().join("dbento").exists());
    assert!(!sb.manifest().exists());
    assert!(sb.staged().is_empty(), "{:?}", sb.staged());
}

#[test]
fn a_failed_app_build_keeps_both_cargo_copies() {
    let sb = Sandbox::new();
    sb.list(LOCAL_LIST);
    sb.seed_cargo_copies();
    let out = sb
        .cmd("install")
        .env("FAKE_CARGO_FAIL_PKG", "dbento-app")
        .output()
        .unwrap();
    assert!(!out.status.success(), "{out:?}");
    assert!(sb.log().contains("crates/dbento-cli"), "{}", sb.log());
    assert!(sb.uninstalls().is_empty(), "{}", sb.log());
    for n in ["dbento", "dbento-app"] {
        assert!(sb.cargo_bin().join(n).exists(), "{n}");
        assert!(!sb.bin().join(n).exists(), "{n}");
    }
    assert!(!sb.manifest().exists());
    assert!(sb.staged().is_empty(), "{:?}", sb.staged());
}

#[test]
fn a_folder_that_appears_during_the_build_is_not_moved_into() {
    let sb = Sandbox::new();
    let target = sb.bin().join("dbento-app");
    let out = sb
        .cmd("install")
        .env("FAKE_CARGO_MKDIR", &target)
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert!(target.is_dir());
    assert_eq!(
        std::fs::read_dir(&target).unwrap().count(),
        0,
        "binary moved into the folder"
    );
    assert!(text(&out).contains("mv "), "{}", text(&out));
    assert!(sb.staged().is_empty(), "{:?}", sb.staged());
}

#[test]
fn install_keeps_the_new_binaries_when_cargo_root_is_the_target() {
    let sb = Sandbox::new();
    sb.list(LOCAL_LIST);
    std::fs::create_dir_all(sb.bin()).unwrap();
    for n in ["dbento", "dbento-app"] {
        std::fs::write(sb.bin().join(n), "old").unwrap();
    }
    let out = sb
        .cmd("install")
        .env("CARGO_INSTALL_ROOT", sb.home().join(".local"))
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    assert_eq!(
        sb.uninstalls(),
        ["uninstall dbento-cli", "uninstall dbento-app"],
        "{}",
        sb.log()
    );
    let manifest = std::fs::read_to_string(sb.manifest()).unwrap();
    for n in ["dbento", "dbento-app"] {
        let path = sb.bin().join(n);
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            format!("new {n}\n"),
            "{n}"
        );
        let want = format!("{} {}", sha256(&path), path.display());
        assert!(manifest.lines().any(|l| l == want), "{want}:\n{manifest}");
    }
}

#[test]
fn install_refuses_a_registry_copy_in_cargo_root_when_it_is_the_target() {
    let sb = Sandbox::new();
    sb.list("dbento-cli v0.9.0:\n    dbento\n");
    std::fs::create_dir_all(sb.bin()).unwrap();
    std::fs::write(sb.bin().join("dbento"), "registry").unwrap();
    let out = sb
        .cmd("install")
        .env("CARGO_INSTALL_ROOT", sb.home().join(".local"))
        .output()
        .unwrap();
    assert!(!out.status.success(), "{out:?}");
    assert_eq!(
        std::fs::read_to_string(sb.bin().join("dbento")).unwrap(),
        "registry"
    );
    assert!(!sb.log().contains("--path"), "{}", sb.log());
    let text = text(&out);
    assert!(text.contains("cargo uninstall dbento-cli"), "{text}");
    assert!(text.contains("PREFIX"), "{text}");
    assert!(!text.contains("Kept"), "{text}");
}

#[test]
fn a_folder_from_the_build_in_cargo_root_keeps_the_old_cargo_copy() {
    let sb = Sandbox::new();
    sb.list(LOCAL_LIST);
    std::fs::create_dir_all(sb.bin()).unwrap();
    std::fs::write(sb.bin().join("dbento"), "old").unwrap();
    let target = sb.bin().join("dbento-app");
    let out = sb
        .cmd("install")
        .env("CARGO_INSTALL_ROOT", sb.home().join(".local"))
        .env("FAKE_CARGO_MKDIR", &target)
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert!(sb.uninstalls().is_empty(), "{}", sb.log());
    assert_eq!(
        std::fs::read_to_string(sb.bin().join("dbento")).unwrap(),
        "old"
    );
    assert!(target.is_dir());
    assert_eq!(std::fs::read_dir(&target).unwrap().count(), 0);
    let text = text(&out);
    assert!(text.contains("mv "), "{text}");
    assert!(!text.contains("rm:"), "{text}");
    assert!(sb.staged().is_empty(), "{:?}", sb.staged());
}

#[test]
fn a_prefix_that_is_cargo_root_gets_its_own_refusal() {
    let sb = Sandbox::new();
    sb.list("dbento-cli v0.9.0:\n    dbento\n");
    std::fs::create_dir_all(sb.bin()).unwrap();
    std::fs::write(sb.bin().join("dbento"), "registry").unwrap();
    let root = sb.home().join(".local");
    let out = sb
        .cmd("install")
        .env("CARGO_INSTALL_ROOT", &root)
        .env("DBENTO_PREFIX", &root)
        .output()
        .unwrap();
    assert!(!out.status.success(), "{out:?}");
    assert!(!sb.log().contains("--path"), "{}", sb.log());
    let text = text(&out);
    assert!(text.contains("cargo uninstall dbento-cli"), "{text}");
    assert!(!text.contains("PREFIX=<dir>"), "{text}");
    assert!(text.contains("PREFIX"), "{text}");
}

#[test]
fn a_failed_cargo_uninstall_in_cargo_root_keeps_the_manifest() {
    let sb = Sandbox::new();
    let root = sb.home().join(".local");
    let out = sb
        .cmd("install")
        .env("CARGO_INSTALL_ROOT", &root)
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    sb.list(LOCAL_LIST);
    for run in 1..=2 {
        let out = sb
            .cmd("uninstall")
            .env("CARGO_INSTALL_ROOT", &root)
            .env("FAKE_CARGO_UNINSTALL_FAIL", "1")
            .output()
            .unwrap();
        assert!(!out.status.success(), "run {run}: {out:?}");
        let text = text(&out);
        assert!(!text.contains("did not place"), "run {run}: {text}");
        assert!(!text.contains("Uninstalled"), "run {run}: {text}");
        assert!(!text.contains("Skipped"), "run {run}: {text}");
        let manifest = std::fs::read_to_string(sb.manifest()).unwrap();
        for n in ["dbento", "dbento-app"] {
            let path = sb.bin().join(n);
            assert!(path.exists(), "run {run}: {n}");
            assert!(
                manifest.contains(&format!(" {}\n", path.display())),
                "run {run}: {manifest}"
            );
        }
    }
    // Both packages are tried on each run, not only the first.
    assert_eq!(sb.uninstalls().len(), 4, "{}", sb.log());

    let out = sb
        .cmd("uninstall")
        .env("CARGO_INSTALL_ROOT", &root)
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    for n in ["dbento", "dbento-app"] {
        assert!(!sb.bin().join(n).exists(), "{n}");
    }
    assert!(!sb.manifest().exists());
}

#[test]
fn uninstall_keeps_a_changed_file_when_cargo_root_is_the_target() {
    let sb = Sandbox::new();
    let root = sb.home().join(".local");
    let out = sb
        .cmd("install")
        .env("CARGO_INSTALL_ROOT", &root)
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    std::fs::write(sb.bin().join("dbento-app"), "edited").unwrap();
    sb.list(LOCAL_LIST);
    let out = sb
        .cmd("uninstall")
        .env("CARGO_INSTALL_ROOT", &root)
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    assert!(!sb.bin().join("dbento").exists());
    assert_eq!(
        std::fs::read_to_string(sb.bin().join("dbento-app")).unwrap(),
        "edited"
    );
    assert_eq!(sb.uninstalls(), ["uninstall dbento-cli"], "{}", sb.log());
}

#[test]
fn uninstall_removes_only_unchanged_files_and_the_local_cargo_copy() {
    let sb = Sandbox::new();
    assert!(sb.run("install").status.success());
    std::fs::write(sb.bin().join("dbento-app"), "edited").unwrap();
    sb.list(LOCAL_LIST);
    sb.seed_cargo_copies();
    let out = sb.run("uninstall");
    assert!(out.status.success(), "{out:?}");
    assert!(!sb.bin().join("dbento").exists());
    assert_eq!(
        std::fs::read_to_string(sb.bin().join("dbento-app")).unwrap(),
        "edited"
    );
    assert!(
        text(&out)
            .lines()
            .any(|l| l.contains("dbento-app") && l.contains("Kept")),
        "{}",
        text(&out)
    );
    assert_eq!(
        sb.uninstalls(),
        ["uninstall dbento-cli", "uninstall dbento-app"],
        "{}",
        sb.log()
    );
    let manifest = std::fs::read_to_string(sb.manifest()).unwrap();
    assert!(!manifest.contains("/dbento\n"), "{manifest}");
    assert!(manifest.contains("/dbento-app"), "{manifest}");
    assert!(
        !sb.root
            .join("data/applications/dbento-app.desktop")
            .exists()
    );
}

#[test]
fn uninstall_keeps_a_foreign_symlink() {
    let sb = Sandbox::new();
    assert!(sb.run("install").status.success());
    let link = sb.bin().join("dbento");
    std::fs::remove_file(&link).unwrap();
    std::os::unix::fs::symlink("/opt/elsewhere/dbento", &link).unwrap();
    let out = sb.run("uninstall");
    assert!(out.status.success(), "{out:?}");
    assert_eq!(
        std::fs::read_link(&link).unwrap(),
        Path::new("/opt/elsewhere/dbento")
    );
    assert!(!sb.bin().join("dbento-app").exists());
    assert!(!sb.manifest().exists(), "an empty manifest is removed");
}

#[test]
fn uninstall_removes_a_link_to_the_local_cargo_copy() {
    let sb = Sandbox::new();
    sb.list(LOCAL_LIST);
    sb.seed_cargo_copies();
    std::fs::create_dir_all(sb.bin()).unwrap();
    let link = sb.bin().join("dbento");
    std::os::unix::fs::symlink(sb.cargo_bin().join("dbento"), &link).unwrap();
    let out = sb.run("uninstall");
    assert!(out.status.success(), "{out:?}");
    assert!(std::fs::symlink_metadata(&link).is_err(), "link kept");
    assert!(!sb.cargo_bin().join("dbento").exists());
}
