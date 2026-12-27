//! Notices asked for at a start, some while the window is still being built.
use std::path::PathBuf;

use crate::support::{self, label_of, present, seed_state, services, wait_real};
use dbento_app::app::{AppPaths, TabState, WorkspaceSession};
use dbento_app::launch::Target;
use dbento_app::ui::{self, Notice, NoticeKind};
use dbento_core::{ApprovalRequest, ApprovalStore, Writes};
use gpui_kit::{AppContext as _, Context, IntoElement, Render, TestAppContext, Window, div};

/// Starts on the file `path`, remembered as writable, and expects a read-only session, a notice
/// that says why, and the unlock still remembered.
#[cfg(any(unix, feature = "duckdb"))]
fn starts_read_only(cx: &mut TestAppContext, path: PathBuf, kind: dbento_core::FileKind) {
    support::init(cx);
    support::init_tokio(cx);
    let files = tempfile::tempdir().unwrap();
    let remembered = dbento_app::app::RecentFile::new(path.clone(), kind, true);
    seed_state(files.path(), &[], &[remembered], &[]);
    let target = Target::File(path.clone());
    let (win, shell) = support::start(cx, services(files.path()), Some(target)).unwrap();
    assert_eq!(
        shell.read_with(cx, |s, _| s.file().map(|f| f.writable)),
        Some(false),
        "the file opens read-only"
    );
    let name = path.file_name().unwrap().to_str().unwrap();
    let notice = label_of(cx, win, "notice").expect("a notice says why");
    let why = notice.strip_prefix(&format!("{name} opened read-only: "));
    assert!(why.is_some_and(|why| !why.is_empty()), "{notice}");
    let state = AppPaths::in_dir(files.path()).state;
    let saved: dbento_app::app::SavedState = dbento_app::persist::load_json(&state).value;
    let kept = saved.recent_file(&path).map(|f| f.writable);
    assert_eq!(kept, Some(true), "the unlock stays remembered");
}

#[cfg(unix)]
#[gpui_kit::test]
fn a_start_on_a_write_protected_file_says_why_it_is_read_only(cx: &mut TestAppContext) {
    use std::os::unix::fs::PermissionsExt as _;
    let d = tempfile::tempdir().unwrap();
    let p = support::app_sqlite(d.path());
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o444)).unwrap();
    starts_read_only(cx, p, dbento_core::FileKind::Sqlite);
}

/// DuckDB locks a file against other processes only, so the holder is a process of its own.
#[cfg(feature = "duckdb")]
mod held {
    use super::*;
    use dbento_core::{FileKind, SessionOptions, connect, file_workspace};
    use std::path::Path;
    use std::process::{Child, Command, Stdio};
    use std::time::{Duration, Instant};

    /// The database the child is to hold; unset, the child's test does nothing.
    const CHILD: &str = "DBENTO_TEST_HELD_DUCKDB";

    /// A process with a writable session on a file, ended on drop.
    struct Holder(Child);

    impl Holder {
        fn on(file: &Path) -> Self {
            let child = Command::new(std::env::current_exe().unwrap())
                .args(["start_notices::held::child_holds_the_file", "--exact"])
                .env(CHILD, file)
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .spawn()
                .unwrap();
            let mut holder = Self(child);
            let deadline = Instant::now() + Duration::from_secs(30);
            while !file.with_extension("held").exists() {
                let ended = holder.0.try_wait().unwrap();
                assert!(ended.is_none(), "the holder ended early: {ended:?}");
                assert!(Instant::now() < deadline, "the holder never had the file");
                std::thread::sleep(Duration::from_millis(20));
            }
            holder
        }
    }

    impl Drop for Holder {
        // Its input closes with this process too, so a holder never outlives a crashed test.
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    #[test]
    fn child_holds_the_file() {
        let Some(file) = std::env::var_os(CHILD).map(PathBuf::from) else {
            return;
        };
        let ws = file_workspace(&file, FileKind::Duckdb, false, file.with_extension("d")).unwrap();
        let rt = tokio::runtime::Runtime::new().unwrap();
        let conn = &ws.connections()[0];
        let _session = rt
            .block_on(connect(&ws, conn, None, SessionOptions::default()))
            .unwrap();
        std::fs::write(file.with_extension("held"), "").unwrap();
        let _ = std::io::copy(&mut std::io::stdin(), &mut std::io::sink());
    }

    #[gpui_kit::test]
    fn a_start_on_a_file_another_process_holds_says_why_it_is_read_only(cx: &mut TestAppContext) {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("app.duckdb");
        dbento_testkit::duckdb_file(&p, "CREATE TABLE t(a INTEGER)");
        let p = std::fs::canonicalize(p).unwrap();
        let _holder = Holder::on(&p);
        starts_read_only(cx, p, FileKind::Duckdb);
    }
}

#[gpui_kit::test]
fn a_start_with_broken_settings_and_keymap_names_both(cx: &mut TestAppContext) {
    support::init(cx);
    let files = tempfile::tempdir().unwrap();
    let paths = AppPaths::in_dir(files.path());
    for p in [&paths.settings, &paths.keymap] {
        std::fs::write(p, "{").unwrap();
    }
    let (win, _) = support::start(cx, services(files.path()), None).unwrap();
    let notice = label_of(cx, win, "notice").expect("a notice names the files");
    for p in [&paths.settings, &paths.keymap] {
        let name = p.file_name().unwrap().to_str().unwrap();
        assert!(notice.contains(name), "{name}: {notice}");
    }
}

// Each part asks something of the window as the session comes back: two tabs whose files are
// gone, and an approval that opens its dialog.
#[gpui_kit::test]
fn a_start_restores_tabs_without_their_files_and_asks_a_waiting_approval(cx: &mut TestAppContext) {
    support::init(cx);
    support::init_tokio(cx);
    let fx = support::fixture("", "");
    let files = tempfile::tempdir().unwrap();
    let ws = dbento_core::Workspace::open(fx.dir.path()).unwrap();
    let name = ws.connections()[0].name().to_owned();
    let tab = |file: Option<PathBuf>, outside_file: Option<PathBuf>| TabState {
        connection: name.clone(),
        draft: dbento_app::drafts::Drafts::new_id(),
        file,
        outside_file,
        ..TabState::default()
    };
    let session = WorkspaceSession {
        workspace: ws.dir().to_path_buf(),
        tabs: vec![
            tab(Some("gone.sql".into()), None),
            tab(None, Some(files.path().join("gone.sql"))),
        ],
        active: Some(1),
        ..WorkspaceSession::default()
    };
    seed_state(files.path(), &[ws.dir()], &[], &[session]);
    let target = support::approval_target(ws.dir(), &name);
    let request = ApprovalRequest::new(
        ws.dir(),
        &name,
        target,
        "DELETE FROM t",
        Writes::Yes,
        vec![],
    );
    ApprovalStore::open(&AppPaths::in_dir(files.path()).approvals)
        .unwrap()
        .request(&request)
        .unwrap();
    let target = Target::Workspace(ws.dir().to_path_buf());
    let (win, shell) = support::start(cx, services(files.path()), Some(target)).unwrap();
    assert_eq!(shell.read_with(cx, |s, _| s.tabs().len()), 2);
    wait_real(cx, "the approval dialog", |cx| {
        present(cx, win, "approval-dialog")
    });
}

struct Blank;
impl Render for Blank {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
    }
}

// The newest toast is `notice` and an older one keeps its number, so the ids tell the order.
#[gpui_kit::test]
fn notices_asked_for_while_the_window_is_built_show_in_order(cx: &mut TestAppContext) {
    support::init(cx);
    let (win, _) = support::open_window(cx, Default::default(), |window, cx| {
        for text in ["first", "second"] {
            let (text, kind) = (text.to_owned(), NoticeKind::Warning);
            ui::notice(window, cx, Notice { text, kind });
        }
        cx.new(|_| Blank)
    })
    .unwrap();
    assert_eq!(
        label_of(cx, win, ("notice", 1usize)).as_deref(),
        Some("first")
    );
    assert_eq!(label_of(cx, win, "notice").as_deref(), Some("second"));
}
