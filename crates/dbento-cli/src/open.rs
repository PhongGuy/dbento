//! `dbento <path>` and `dbento open <path>`: find the desktop app that belongs with this
//! command and start it, detached, on one file or folder.

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// The systems whose app layouts differ.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Os {
    Linux,
    Macos,
    Windows,
    OtherUnix,
}

impl Os {
    fn current() -> Os {
        if cfg!(target_os = "linux") {
            Os::Linux
        } else if cfg!(target_os = "macos") {
            Os::Macos
        } else if cfg!(windows) {
            Os::Windows
        } else {
            Os::OtherUnix
        }
    }
}

/// The program to start and its arguments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LaunchPlan {
    pub(crate) program: PathBuf,
    pub(crate) args: Vec<OsString>,
}

/// Why a file or folder was not opened.
#[derive(Debug)]
pub(crate) enum OpenError {
    WorkspaceFlag,
    ExtraArguments(usize),
    NoSuchFileOrCommand {
        arg: OsString,
        suggestion: Option<String>,
    },
    NotFound(PathBuf),
    NotAFileOrFolder(PathBuf),
    NoDisplay,
    AppNotFound(Vec<PathBuf>),
    Io(&'static str, std::io::Error),
}

impl std::fmt::Display for OpenError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            OpenError::WorkspaceFlag => write!(
                f,
                "--workspace does not go with a path to open; the app finds the workspace itself"
            ),
            // Later words are counted, never quoted: they may hold a pasted secret.
            OpenError::ExtraArguments(more) => write!(
                f,
                "`dbento <path>` takes exactly one path, got {more} more; see `dbento --help`"
            ),
            OpenError::NoSuchFileOrCommand { arg, suggestion } => {
                write!(f, "no such file or command '{}'", arg.to_string_lossy())?;
                match suggestion {
                    Some(name) => write!(f, "; did you mean '{name}'?"),
                    None => write!(f, "; see `dbento --help`"),
                }
            }
            OpenError::NotFound(path) => write!(f, "no such file or folder: {}", path.display()),
            OpenError::NotAFileOrFolder(path) => {
                write!(f, "{} is not a file or folder", path.display())
            }
            OpenError::NoDisplay => write!(
                f,
                "no display to open the app on (neither WAYLAND_DISPLAY nor DISPLAY is set); \
                 run a saved query here with `dbento run <file>`"
            ),
            OpenError::AppNotFound(looked) => {
                write!(f, "cannot find the Dbento desktop app; looked for:")?;
                for place in looked {
                    write!(f, "\n  {}", place.display())?;
                }
                Ok(())
            }
            OpenError::Io(what, e) => write!(f, "{what}: {e}"),
        }
    }
}

impl std::error::Error for OpenError {}

/// Starts the app; tests record the plan instead.
pub(crate) trait Launcher {
    fn launch(&self, plan: &LaunchPlan) -> std::io::Result<()>;
}

/// The launcher that starts real processes.
struct SystemLauncher;

impl Launcher for SystemLauncher {
    // The app gets its own process group and no standard streams, so it outlives this
    // command and the terminal it ran in.
    fn launch(&self, plan: &LaunchPlan) -> std::io::Result<()> {
        let mut command = Command::new(&plan.program);
        command
            .args(&plan.args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        #[cfg(unix)]
        std::os::unix::process::CommandExt::process_group(&mut command, 0);
        #[cfg(windows)]
        {
            const DETACHED_PROCESS: u32 = 0x8;
            const CREATE_NEW_PROCESS_GROUP: u32 = 0x200;
            std::os::windows::process::CommandExt::creation_flags(
                &mut command,
                DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP,
            );
        }
        command.spawn().map(drop)
    }
}

/// Whether a Wayland or X11 display is named, given an environment lookup.
pub(crate) fn has_display(env: impl Fn(&str) -> Option<OsString>) -> bool {
    ["WAYLAND_DISPLAY", "DISPLAY"]
        .iter()
        .any(|v| env(v).is_some_and(|s| !s.is_empty()))
}

/// The closest subcommand to a mistyped word, if any is close enough to be a typo.
pub(crate) fn suggest<'a>(
    word: &OsStr,
    names: impl IntoIterator<Item = &'a str>,
) -> Option<String> {
    let word = word.to_string_lossy();
    names
        .into_iter()
        .map(|name| (edit_distance(&word, name), name))
        .filter(|&(d, name)| d <= 2 && d < name.len())
        .min_by_key(|&(d, _)| d)
        .map(|(_, name)| name.to_owned())
}

// Levenshtein distance over characters, one row at a time.
fn edit_distance(a: &str, b: &str) -> usize {
    let b: Vec<char> = b.chars().collect();
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.chars().enumerate() {
        let mut diagonal = row[0];
        row[0] = i + 1;
        for (j, &cb) in b.iter().enumerate() {
            let above = row[j + 1];
            row[j + 1] = (diagonal + usize::from(ca != cb))
                .min(above + 1)
                .min(row[j] + 1);
            diagonal = above;
        }
    }
    row[b.len()]
}

/// `arg` made absolute without resolving links, when it names a file or folder.
pub(crate) fn resolve_target(arg: &OsStr) -> Result<PathBuf, OpenError> {
    let Ok(abs) = std::path::absolute(arg) else {
        return Err(OpenError::NotFound(PathBuf::from(arg)));
    };
    match std::fs::metadata(&abs) {
        Ok(m) if m.is_dir() || m.is_file() => Ok(abs),
        Ok(_) => Err(OpenError::NotAFileOrFolder(abs)),
        Err(_) => Err(OpenError::NotFound(abs)),
    }
}

/// How to start the app on `target`, given this command's canonical path `exe`.
pub(crate) fn plan_launch(
    exe: &Path,
    target: &Path,
    env: impl Fn(&str) -> Option<OsString>,
    os: Os,
    is_exe: impl Fn(&Path) -> bool,
) -> Result<LaunchPlan, OpenError> {
    let plan = |program: PathBuf| LaunchPlan {
        program,
        args: vec![target.as_os_str().to_owned()],
    };
    // Inside a mounted AppImage the image itself is run, since the mount ends with this
    // process; APPIMAGE alone may be left over from a parent that was one.
    let set = |name| env(name).filter(|v| !v.is_empty()).map(PathBuf::from);
    if let (Some(image), Some(dir)) = (set("APPIMAGE"), set("APPDIR"))
        && image.is_absolute()
        && dir.is_absolute()
        && exe.starts_with(&dir)
    {
        return Ok(plan(image));
    }
    if os == Os::Macos
        && let Some(bundle) = macos_bundle(exe)
    {
        return Ok(LaunchPlan {
            program: PathBuf::from("/usr/bin/open"),
            args: vec![
                "-n".into(),
                "-a".into(),
                bundle.as_os_str().to_owned(),
                "--args".into(),
                target.as_os_str().to_owned(),
            ],
        });
    }
    // Then the app beside this command, then PATH; only absolute PATH entries count, so the
    // working directory never supplies the binary.
    let app = if os == Os::Windows {
        "dbento-app.exe"
    } else {
        "dbento-app"
    };
    let path_dirs = env("PATH")
        .map(|path| std::env::split_paths(&path).collect::<Vec<_>>())
        .unwrap_or_default();
    let looked: Vec<PathBuf> = exe
        .parent()
        .into_iter()
        .map(Path::to_path_buf)
        .chain(path_dirs.into_iter().filter(|d| d.is_absolute()))
        .map(|dir| dir.join(app))
        .collect();
    match looked.iter().find(|p| is_exe(p)) {
        Some(found) => Ok(plan(found.clone())),
        None => Err(OpenError::AppNotFound(looked)),
    }
}

// The `<X>.app` whose `Contents/MacOS` holds `exe`.
fn macos_bundle(exe: &Path) -> Option<&Path> {
    let macos = exe.parent()?;
    let contents = macos.parent()?;
    let bundle = contents.parent()?;
    let named = |p: &Path, name: &str| p.file_name() == Some(OsStr::new(name));
    (named(macos, "MacOS")
        && named(contents, "Contents")
        && bundle.extension() == Some(OsStr::new("app")))
    .then_some(bundle)
}

/// Refuses without a display on Linux, then plans and starts the app on `target`.
pub(crate) fn launch_on(
    target: &Path,
    exe: &Path,
    env: impl Fn(&str) -> Option<OsString>,
    os: Os,
    is_exe: impl Fn(&Path) -> bool,
    launcher: &dyn Launcher,
) -> Result<(), OpenError> {
    if os == Os::Linux && !has_display(&env) {
        return Err(OpenError::NoDisplay);
    }
    let plan = plan_launch(exe, target, env, os, is_exe)?;
    launcher
        .launch(&plan)
        .map_err(|e| OpenError::Io("cannot start the app", e))
}

/// `dbento open <path>`.
pub(crate) fn open_path(path: &OsStr, workspace_flag: bool) -> Result<(), OpenError> {
    if workspace_flag {
        return Err(OpenError::WorkspaceFlag);
    }
    launch(&resolve_target(path)?)
}

/// `dbento <path>`: the words clap passed on, refused unless they are one existing path.
pub(crate) fn open_word<'a>(
    words: &[OsString],
    workspace_flag: bool,
    subcommands: impl IntoIterator<Item = &'a str>,
) -> Result<(), OpenError> {
    if workspace_flag {
        return Err(OpenError::WorkspaceFlag);
    }
    let [word, rest @ ..] = words else {
        return Err(OpenError::NotFound(PathBuf::new()));
    };
    // The word may have been meant as a subcommand, so a missing path says both, whatever
    // follows it; extra words are refused only once the first is known to be a path.
    let target = resolve_target(word).map_err(|e| match e {
        OpenError::NotFound(_) => OpenError::NoSuchFileOrCommand {
            arg: word.clone(),
            suggestion: suggest(word, subcommands),
        },
        other => other,
    })?;
    if !rest.is_empty() {
        return Err(OpenError::ExtraArguments(rest.len()));
    }
    launch(&target)
}

// Starts the real app from this command's real location.
fn launch(target: &Path) -> Result<(), OpenError> {
    let exe = std::env::current_exe()
        .and_then(std::fs::canonicalize)
        .map_err(|e| OpenError::Io("cannot find where dbento is installed", e))?;
    launch_on(
        target,
        &exe,
        |name| std::env::var_os(name),
        Os::current(),
        is_executable,
        &SystemLauncher,
    )
}

fn is_executable(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(path).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
    }
    #[cfg(not(unix))]
    {
        path.is_file()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::collections::HashMap;

    // An absolute path on the host, so the same tests hold on Windows and Unix.
    fn abs(rest: &str) -> PathBuf {
        let root = if cfg!(windows) { "C:\\" } else { "/" };
        rest.split('/').fold(PathBuf::from(root), |p, c| p.join(c))
    }

    fn env_of(pairs: &[(&str, OsString)]) -> impl Fn(&str) -> Option<OsString> + use<> {
        let map: HashMap<String, OsString> = pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), v.clone()))
            .collect();
        move |k| map.get(k).cloned()
    }

    fn path_var(dirs: &[PathBuf]) -> OsString {
        std::env::join_paths(dirs).unwrap()
    }

    fn exes(set: &[PathBuf]) -> impl Fn(&Path) -> bool + use<> {
        let set = set.to_vec();
        move |p| set.iter().any(|e| e == p)
    }

    fn target() -> PathBuf {
        abs("home/me/q.sql")
    }

    #[test]
    fn an_appimage_runs_itself_when_the_exe_is_under_appdir() {
        let exe = abs("tmp/.mount_x/usr/bin/dbento");
        let env = env_of(&[
            ("APPIMAGE", abs("apps/Dbento.AppImage").into()),
            ("APPDIR", abs("tmp/.mount_x").into()),
        ]);
        let sibling = abs("tmp/.mount_x/usr/bin/dbento-app");
        let plan = plan_launch(&exe, &target(), env, Os::Linux, exes(&[sibling])).unwrap();
        assert_eq!(
            plan,
            LaunchPlan {
                program: abs("apps/Dbento.AppImage"),
                args: vec![target().into()],
            }
        );
    }

    #[test]
    fn appdir_is_matched_by_whole_components() {
        // `/tmp/.mount_xy` starts with the string `/tmp/.mount_x` but is not inside it.
        let exe = abs("tmp/.mount_xy/usr/bin/dbento");
        let env = env_of(&[
            ("APPIMAGE", abs("apps/Dbento.AppImage").into()),
            ("APPDIR", abs("tmp/.mount_x").into()),
        ]);
        let sibling = abs("tmp/.mount_xy/usr/bin/dbento-app");
        let plan = plan_launch(
            &exe,
            &target(),
            env,
            Os::Linux,
            exes(std::slice::from_ref(&sibling)),
        )
        .unwrap();
        assert_eq!(plan.program, sibling);
    }

    #[test]
    fn a_relative_appimage_is_ignored() {
        let exe = abs("tmp/.mount_x/usr/bin/dbento");
        let env = env_of(&[
            ("APPIMAGE", "Dbento.AppImage".into()),
            ("APPDIR", abs("tmp/.mount_x").into()),
        ]);
        let sibling = abs("tmp/.mount_x/usr/bin/dbento-app");
        let plan = plan_launch(
            &exe,
            &target(),
            env,
            Os::Linux,
            exes(std::slice::from_ref(&sibling)),
        )
        .unwrap();
        assert_eq!(plan.program, sibling);
    }

    #[test]
    fn extra_words_are_counted_and_never_quoted() {
        let message = OpenError::ExtraArguments(2).to_string();
        assert!(
            message.contains("exactly one path, got 2 more"),
            "{message}"
        );
    }

    #[test]
    fn a_stray_appimage_without_appdir_is_ignored() {
        let exe = abs("usr/bin/dbento");
        let env = env_of(&[("APPIMAGE", abs("apps/Other.AppImage").into())]);
        let sibling = abs("usr/bin/dbento-app");
        let plan = plan_launch(
            &exe,
            &target(),
            env,
            Os::Linux,
            exes(std::slice::from_ref(&sibling)),
        )
        .unwrap();
        assert_eq!(plan.program, sibling);
    }

    #[test]
    fn a_macos_bundle_opens_through_open_with_a_new_instance() {
        let exe = abs("Applications/Dbento.app/Contents/MacOS/dbento");
        let sibling = abs("Applications/Dbento.app/Contents/MacOS/dbento-app");
        let plan = plan_launch(&exe, &target(), env_of(&[]), Os::Macos, exes(&[sibling])).unwrap();
        assert_eq!(
            plan,
            LaunchPlan {
                program: PathBuf::from("/usr/bin/open"),
                args: vec![
                    "-n".into(),
                    "-a".into(),
                    abs("Applications/Dbento.app").into(),
                    "--args".into(),
                    target().into(),
                ],
            }
        );
    }

    #[test]
    fn a_macos_exe_outside_a_bundle_uses_its_sibling() {
        let exe = abs("opt/dbento/MacOS/dbento");
        let sibling = abs("opt/dbento/MacOS/dbento-app");
        let plan = plan_launch(
            &exe,
            &target(),
            env_of(&[]),
            Os::Macos,
            exes(std::slice::from_ref(&sibling)),
        )
        .unwrap();
        assert_eq!(plan.program, sibling);
    }

    #[test]
    fn a_sibling_app_comes_before_path() {
        let exe = abs("opt/dbento/dbento");
        let sibling = abs("opt/dbento/dbento-app");
        let on_path = abs("usr/bin/dbento-app");
        let env = env_of(&[("PATH", path_var(&[abs("usr/bin")]))]);
        let plan = plan_launch(
            &exe,
            &target(),
            env,
            Os::Linux,
            exes(&[on_path, sibling.clone()]),
        )
        .unwrap();
        assert_eq!(
            plan,
            LaunchPlan {
                program: sibling,
                args: vec![target().into()],
            }
        );
    }

    #[test]
    fn the_windows_sibling_is_the_exe() {
        let exe = abs("Dbento/dbento.exe");
        let sibling = abs("Dbento/dbento-app.exe");
        let plan = plan_launch(
            &exe,
            &target(),
            env_of(&[]),
            Os::Windows,
            exes(std::slice::from_ref(&sibling)),
        )
        .unwrap();
        assert_eq!(plan.program, sibling);
    }

    #[test]
    fn path_skips_empty_and_relative_entries() {
        let exe = abs("opt/cli/dbento");
        let found = abs("usr/local/bin/dbento-app");
        let path =
            std::env::join_paths([PathBuf::new(), PathBuf::from("bin"), abs("usr/local/bin")])
                .unwrap();
        // A relative `bin/dbento-app` or a bare `dbento-app` in the working directory never runs.
        let is_exe = exes(&[
            PathBuf::from("dbento-app"),
            PathBuf::from("bin/dbento-app"),
            found.clone(),
        ]);
        let plan = plan_launch(
            &exe,
            &target(),
            env_of(&[("PATH", path)]),
            Os::Linux,
            is_exe,
        )
        .unwrap();
        assert_eq!(plan.program, found);
    }

    #[test]
    fn windows_never_runs_a_batch_or_cmd_file_from_path() {
        let exe = abs("cli/dbento.exe");
        let dir = abs("tools");
        let is_exe = exes(&[dir.join("dbento-app.bat"), dir.join("dbento-app.cmd")]);
        let env = env_of(&[("PATH", path_var(std::slice::from_ref(&dir)))]);
        let Err(OpenError::AppNotFound(looked)) =
            plan_launch(&exe, &target(), env, Os::Windows, is_exe)
        else {
            panic!("a batch file was accepted");
        };
        assert_eq!(
            looked,
            vec![abs("cli/dbento-app.exe"), dir.join("dbento-app.exe")]
        );
    }

    #[test]
    fn not_finding_the_app_lists_every_place_looked() {
        let exe = abs("opt/cli/dbento");
        let env = env_of(&[("PATH", path_var(&[abs("usr/bin"), abs("bin")]))]);
        let err = plan_launch(&exe, &target(), env, Os::Linux, |_: &Path| false).unwrap_err();
        let OpenError::AppNotFound(looked) = &err else {
            panic!("unexpected {err:?}");
        };
        let places = [
            abs("opt/cli/dbento-app"),
            abs("usr/bin/dbento-app"),
            abs("bin/dbento-app"),
        ];
        assert_eq!(looked, &places);
        let message = err.to_string();
        for place in places {
            assert!(message.contains(&place.display().to_string()), "{message}");
        }
    }

    #[test]
    fn a_display_is_a_non_empty_wayland_or_x11_name() {
        assert!(has_display(env_of(&[(
            "WAYLAND_DISPLAY",
            "wayland-0".into()
        )])));
        assert!(has_display(env_of(&[("DISPLAY", ":0".into())])));
        assert!(!has_display(env_of(&[
            ("DISPLAY", "".into()),
            ("WAYLAND_DISPLAY", "".into())
        ])));
        assert!(!has_display(env_of(&[])));
    }

    #[derive(Default)]
    struct Recorder(RefCell<Vec<LaunchPlan>>);

    impl Launcher for Recorder {
        fn launch(&self, plan: &LaunchPlan) -> std::io::Result<()> {
            self.0.borrow_mut().push(plan.clone());
            Ok(())
        }
    }

    #[test]
    fn linux_without_a_display_refuses_and_starts_nothing() {
        let rec = Recorder::default();
        let exe = abs("usr/bin/dbento");
        let sibling = abs("usr/bin/dbento-app");
        let err = launch_on(
            &target(),
            &exe,
            env_of(&[]),
            Os::Linux,
            exes(&[sibling]),
            &rec,
        )
        .unwrap_err();
        assert!(matches!(err, OpenError::NoDisplay));
        assert!(err.to_string().contains("dbento run"), "{err}");
        assert!(rec.0.borrow().is_empty());
    }

    #[test]
    fn macos_needs_no_display_and_launches_the_plan() {
        let rec = Recorder::default();
        let exe = abs("opt/dbento/dbento");
        let sibling = abs("opt/dbento/dbento-app");
        launch_on(
            &target(),
            &exe,
            env_of(&[]),
            Os::Macos,
            exes(std::slice::from_ref(&sibling)),
            &rec,
        )
        .unwrap();
        assert_eq!(
            *rec.0.borrow(),
            vec![LaunchPlan {
                program: sibling,
                args: vec![target().into()],
            }]
        );
    }

    #[test]
    fn a_typo_suggests_the_nearest_subcommand() {
        let names = ["init", "connections", "query", "run", "open"];
        assert_eq!(
            suggest(OsStr::new("qurey"), names).as_deref(),
            Some("query")
        );
        assert_eq!(
            suggest(OsStr::new("conections"), names).as_deref(),
            Some("connections")
        );
        assert_eq!(suggest(OsStr::new("./notes/today.sql"), names), None);
        assert_eq!(suggest(OsStr::new("xyz"), names), None);
    }

    #[test]
    fn a_missing_word_says_no_such_file_or_command_with_the_hint() {
        let err = OpenError::NoSuchFileOrCommand {
            arg: "qurey".into(),
            suggestion: Some("query".into()),
        };
        let message = err.to_string();
        assert!(
            message.contains("no such file or command 'qurey'"),
            "{message}"
        );
        assert!(message.contains("did you mean 'query'?"), "{message}");
    }

    #[test]
    fn a_relative_target_is_made_absolute_without_resolving_links() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("q.sql");
        std::fs::write(&file, "select 1").unwrap();
        let resolved = resolve_target(file.as_os_str()).unwrap();
        assert!(resolved.is_absolute());
        assert_eq!(resolved, std::path::absolute(&file).unwrap());
        assert_eq!(
            resolve_target(dir.path().as_os_str()).unwrap(),
            std::path::absolute(dir.path()).unwrap()
        );
        #[cfg(unix)]
        {
            let link = dir.path().join("link.sql");
            std::os::unix::fs::symlink(&file, &link).unwrap();
            assert_eq!(resolve_target(link.as_os_str()).unwrap(), link);
        }
    }

    #[test]
    fn a_missing_target_is_not_found() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("gone.sql");
        assert!(
            matches!(resolve_target(missing.as_os_str()), Err(OpenError::NotFound(p)) if p == missing)
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_non_utf8_target_is_kept_byte_for_byte() {
        use std::os::unix::ffi::OsStrExt;
        let dir = tempfile::tempdir().unwrap();
        let name = OsStr::from_bytes(b"caf\xe9.sql");
        let file = dir.path().join(name);
        std::fs::write(&file, "select 1").unwrap();
        assert_eq!(resolve_target(file.as_os_str()).unwrap(), file);
        let plan = plan_launch(
            &abs("opt/dbento"),
            &file,
            env_of(&[]),
            Os::Linux,
            exes(&[abs("opt/dbento-app")]),
        )
        .unwrap();
        assert_eq!(plan.args, vec![file.into_os_string()]);
    }
}
