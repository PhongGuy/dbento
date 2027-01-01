//! The temporary files of exports and downloads: each is noted while it is there, and a start
//! removes the ones a cut-off run left, with a notice for those that stay.
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use crate::support::crash_child::{Folders, child, crashing, until};
use crate::support::{
    self, Opened, click_id, fixture, here, label_of, next_event, opened, present, services, spec,
    until_event, wait_real,
};
use dbento_app::app::AppPaths;
use dbento_app::runner::{Command, Event, RunnerSpec, spawn_on};
use dbento_app::ssh::SshContext;
use dbento_app::temp_files::sweep;
use dbento_core::export::{ExportFormat, ExportOptions};
use dbento_core::{MemoryStore, ParamValues, StatePaths, TempRecords, Workspace};
use gpui_kit::component::WindowExt as _;
use gpui_kit::{AnyWindowHandle, AppContext as _, Bounds, TestAppContext, point, px, size};

const NOTICE: &str = "temp-files-notice";

/// Asserts that a temporary file was noted under `state` and that no note is left: the folder of
/// the records is made for the first one and stays.
fn noted_and_done(state: &Path) {
    let left = std::fs::read_dir(AppPaths::in_dir(state).temp_records)
        .expect("a temporary file was noted")
        .count();
    assert_eq!(left, 0, "the record goes with its file");
}

fn choose(cx: &mut TestAppContext, to: &Path) {
    let to = to.to_path_buf();
    cx.simulate_new_path_selection(move |_| Some(to));
}

fn with_a_row(cx: &mut TestAppContext) -> Opened {
    let o = opened(cx, "", "", 0);
    o.run(cx, "SELECT 'abc' AS a");
    o.idle(cx);
    o
}

#[gpui_kit::test]
fn an_export_of_the_loaded_rows_notes_its_temporary_file(cx: &mut TestAppContext) {
    let o = with_a_row(cx);
    let out = o.files.path().join("rows.csv");
    click_id(cx, o.win, "result-export");
    click_id(cx, o.win, "export-save");
    cx.run_until_parked();
    choose(cx, &out);
    wait_real(cx, "the export", |cx| present(cx, o.win, "notice"));
    assert!(out.exists());
    noted_and_done(o.files.path());
}

#[gpui_kit::test]
fn a_saved_value_notes_its_temporary_file(cx: &mut TestAppContext) {
    let o = crate::value_panel::browsing_v(cx, "");
    let out = o.files.path().join("value.bin");
    crate::value_panel::select(cx, &o, 1, 2);
    crate::value_panel::press(cx, &o, "value-panel-save-file");
    choose(cx, &out);
    wait_real(cx, "the save", |cx| present(cx, o.win, "notice"));
    assert!(out.exists());
    noted_and_done(o.files.path());
}

#[tokio::test(flavor = "multi_thread")]
async fn an_export_of_the_whole_result_notes_its_temporary_file() {
    let (fx, state) = (fixture("", ""), tempfile::tempdir().unwrap());
    let mut spec = spec(&fx, "lite");
    spec.ssh = SshContext::new(None, Some(StatePaths::in_dir(state.path())));
    let runner = spawn_on(&here(), spec);
    runner.send(Command::Connect);
    let Event::Connected { session_gen, .. } = next_event(&runner.events()).await else {
        panic!("the runner did not connect first");
    };
    let out = fx.dir.path().join("all.csv");
    runner.send(Command::Export {
        export_id: 1,
        session_gen,
        sql: "SELECT 1 AS a".into(),
        format: Box::new(ExportFormat::Csv),
        path: out.clone(),
        options: ExportOptions::default(),
        expect_columns: Vec::new(),
        params: ParamValues::default(),
    });
    until_event(&runner.events(), |e| matches!(e, Event::ExportDone { .. })).await;
    assert!(out.exists());
    noted_and_done(state.path());
}

#[cfg(feature = "s3")]
#[gpui_kit::test]
fn a_download_notes_its_temporary_file(cx: &mut TestAppContext) {
    use dbento_app::downloads::{DownloadRequest, DownloadState, Downloads};
    support::init(cx);
    support::init_tokio(cx);
    let rt = tokio::runtime::Runtime::new().unwrap();
    let _enter = rt.enter();
    let s3 = rt.block_on(dbento_testkit::s3_moto());
    let (ws, mut spec) = support::s3_spec(&s3, "");
    let state = tempfile::tempdir().unwrap();
    spec.ssh = SshContext::new(None, Some(StatePaths::in_dir(state.path())));
    let out = ws.path().join("hello.txt");
    let key = dbento_core::ObjectKey::new(s3.bucket(), "text/hello.txt");
    let d = cx.new(|_| Downloads::new());
    let id = d.update(cx, |d, cx| {
        d.start(DownloadRequest::new(spec, key, out.clone()), cx)
    });
    wait_real(cx, "the download", |cx| {
        matches!(
            d.read_with(cx, |d, _| d.state(id)),
            Some(DownloadState::Done { .. })
        )
    });
    assert!(out.exists());
    noted_and_done(state.path());
}

/// What a run that was cut off left: a temporary file in a folder of the user's, and its record.
struct Leftover {
    file: PathBuf,
    record: PathBuf,
}

/// Leaves one in `dir`, noted under `state`. `mark` is the record's: `w` while it is written, `f`
/// once it is complete. `name` is one character, which sets the two names.
fn leave(state: &Path, dir: &Path, name: &str, mark: char) -> Leftover {
    let random = name.repeat(16);
    let file = dir.join(format!(".dbento-export-{random}"));
    std::fs::write(&file, "id\n1\n").unwrap();
    let file = file.canonicalize().unwrap();
    let records = AppPaths::in_dir(state).temp_records;
    std::fs::create_dir_all(&records).unwrap();
    let record = records.join(format!("{random}.rec"));
    let text = format!("dbento-temp 1 {mark}\n{}\n", file.to_str().unwrap());
    std::fs::write(&record, text).unwrap();
    Leftover { file, record }
}

/// The path as a notice shows it.
fn shown(file: &Path) -> String {
    dunce::simplified(file).display().to_string()
}

fn finished_text(file: &Path) -> String {
    format!(
        "A complete export is still under its temporary name: {}. Rename it to keep it, or \
         delete it.",
        shown(file)
    )
}

/// Closes the notices as their close button does, and lets them go.
fn close_notices(cx: &mut TestAppContext, win: AnyWindowHandle) {
    cx.update_window(win, |_, window, cx| {
        for notice in window.notifications(cx).iter() {
            notice.update(cx, |notice, cx| notice.dismiss(window, cx));
        }
    })
    .unwrap();
    wait_out(cx);
    assert!(!present(cx, win, NOTICE), "it closes");
}

/// Lets a notice that hides on its own do so: after 5 s, and then its exit.
fn wait_out(cx: &mut TestAppContext) {
    for _ in 0..2 {
        cx.executor().advance_clock(Duration::from_secs(6));
        cx.run_until_parked();
    }
}

#[gpui_kit::test]
fn a_start_removes_what_a_cut_off_run_left_and_says_nothing(cx: &mut TestAppContext) {
    support::init(cx);
    let (state, user) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let left = leave(state.path(), user.path(), "a", 'w');
    let (win, _) = support::start(cx, services(state.path()), None).unwrap();
    wait_real(cx, "the sweep", |_| !left.record.exists());
    assert!(!left.file.exists());
    assert!(!present(cx, win, NOTICE));
    assert!(!present(cx, win, "notice"));
}

#[gpui_kit::test]
fn a_complete_export_that_was_left_is_told_until_its_notice_is_closed(cx: &mut TestAppContext) {
    support::init(cx);
    let (state, user) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let left = leave(state.path(), user.path(), "a", 'f');
    // The first run ends with the notice up, so the second tells it again.
    for close in [false, true] {
        let (win, _) = support::start(cx, services(state.path()), None).unwrap();
        wait_real(cx, "the notice", |cx| present(cx, win, NOTICE));
        assert_eq!(label_of(cx, win, NOTICE), Some(finished_text(&left.file)));
        wait_out(cx);
        assert!(present(cx, win, NOTICE), "it waits for the user");
        if close {
            close_notices(cx, win);
            wait_real(cx, "the record to go", |_| !left.record.exists());
        } else {
            cx.update_window(win, |_, window, _| window.remove_window())
                .unwrap();
            cx.run_until_parked();
            assert!(left.record.exists(), "nobody closed the notice");
        }
    }
    let (win, _) = support::start(cx, services(state.path()), None).unwrap();
    assert!(!present(cx, win, NOTICE), "told already");
    assert!(left.file.exists());
}

#[gpui_kit::test]
fn a_leftover_waits_until_the_other_warnings_of_the_start_are_gone(cx: &mut TestAppContext) {
    support::init(cx);
    let (state, user) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    leave(state.path(), user.path(), "a", 'f');
    std::fs::write(AppPaths::in_dir(state.path()).settings, "{").unwrap();
    let (win, _) = support::start(cx, services(state.path()), None).unwrap();
    assert!(present(cx, win, "notice"), "the settings cannot be read");
    assert!(!present(cx, win, NOTICE), "it would cover the other");
    wait_out(cx);
    assert!(!present(cx, win, "notice"));
    assert!(present(cx, win, NOTICE));
}

#[gpui_kit::test]
fn a_leftover_the_notice_only_counts_is_named_at_the_next_start(cx: &mut TestAppContext) {
    support::init(cx);
    let (state, user) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let [a, b] = ["a", "b"].map(|name| leave(state.path(), user.path(), name, 'f'));
    let (win, _) = support::start(cx, services(state.path()), None).unwrap();
    wait_real(cx, "the notice", |cx| present(cx, win, NOTICE));
    let more = "\n1 more temporary file was left. Dbento names the next one when it starts again.";
    let says = label_of(cx, win, NOTICE);
    assert_eq!(says, Some(finished_text(&a.file) + more));
    close_notices(cx, win);
    wait_real(cx, "the named one to be told", |_| !a.record.exists());
    assert!(b.record.exists(), "nobody has heard its path");

    let (win, _) = support::start(cx, services(state.path()), None).unwrap();
    wait_real(cx, "the next notice", |cx| present(cx, win, NOTICE));
    assert_eq!(label_of(cx, win, NOTICE), Some(finished_text(&b.file)));
}

// One that cannot be removed comes up at every start, so it must not hide one told only once.
#[cfg(unix)]
#[gpui_kit::test]
fn a_leftover_that_cannot_be_removed_says_why_after_the_others(cx: &mut TestAppContext) {
    use std::os::unix::fs::PermissionsExt as _;
    support::init(cx);
    let (state, user) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let closed = user.path().join("closed");
    std::fs::create_dir(&closed).unwrap();
    let stuck = leave(state.path(), &closed, "a", 'w');
    let complete = leave(state.path(), user.path(), "b", 'f');
    let mode =
        |mode| std::fs::set_permissions(&closed, std::fs::Permissions::from_mode(mode)).unwrap();
    mode(0o555);
    let probe = std::fs::write(closed.join("probe"), "");
    let notices = [(); 2].map(|()| {
        let (win, _) = support::start(cx, services(state.path()), None).unwrap();
        wait_real(cx, "the notice", |cx| present(cx, win, NOTICE));
        let says = label_of(cx, win, NOTICE).unwrap();
        close_notices(cx, win);
        wait_real(cx, "the complete one to be told", |_| {
            !complete.record.exists()
        });
        says
    });
    mode(0o755);
    assert!(probe.is_err(), "run this as a user, not root");
    let [first, second] = notices;
    assert!(first.starts_with(&finished_text(&complete.file)), "{first}");
    let why = std::io::Error::from_raw_os_error(libc::EACCES);
    let says = "left by a run that was cut off";
    assert_eq!(
        second,
        format!("Could not remove {}, {says}: {why}", shown(&stuck.file))
    );
    assert!(stuck.record.exists(), "the next start tries again");
}

#[gpui_kit::test]
fn a_leftover_whose_window_closed_before_its_notice_is_not_told(cx: &mut TestAppContext) {
    support::init(cx);
    let (state, user) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (win, _) = support::start(cx, services(state.path()), None).unwrap();
    let removed = leave(state.path(), user.path(), "a", 'w');
    let complete = leave(state.path(), user.path(), "b", 'f');
    let records = TempRecords::new(AppPaths::in_dir(state.path()).temp_records);
    cx.update(|cx| sweep(records, win, cx));
    assert!(removed.file.exists(), "the caller does not wait");
    cx.update_window(win, |_, window, _| window.remove_window())
        .unwrap();
    wait_real(cx, "the sweep", |_| !removed.file.exists());
    cx.run_until_parked();
    assert!(complete.record.exists(), "a later start tells it");
}

// The crash row has its buttons at the top and stays until it is answered, as this notice does.
#[gpui_kit::test]
fn a_leftover_leaves_the_crash_row_in_reach(cx: &mut TestAppContext) {
    use crate::crash_notice::{RUN, report, seed};
    use crate::support::rail::bounds;
    support::init(cx);
    let (state, user) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let left = leave(state.path(), user.path(), "a", 'f');
    seed(state.path(), RUN, &report(1));
    let (win, _) = support::start(cx, services(state.path()), None).unwrap();
    wait_real(cx, "both", |cx| {
        present(cx, win, "crash-banner") && present(cx, win, NOTICE)
    });
    let (min_w, min_h) = dbento_app::app::MIN_WINDOW;
    for (w, h) in [(1280., 800.), (min_w, min_h)] {
        cx.simulate_window_resize(win, size(px(w), px(h)));
        // The notice ends its way in first.
        cx.executor().advance_clock(Duration::from_secs(1));
        let notice = bounds(cx, win, NOTICE);
        let row = bounds(cx, win, "crash-banner");
        assert!(!notice.intersects(&row), "{w}: {notice:?} over {row:?}");
        let window = Bounds::new(point(px(0.), px(0.)), size(px(w), px(h)));
        assert!(notice.is_contained_within(&window), "{w}: {notice:?}");
    }
    click_id(cx, win, "crash-dismiss");
    assert!(!present(cx, win, "crash-banner"));
    assert!(present(cx, win, NOTICE) && left.record.exists());
}

/// The files of an export that is not finished in `dir`.
fn hidden(dir: &Path) -> Vec<PathBuf> {
    let files = std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().path());
    let named = |p: &PathBuf| {
        let name = p.file_name().unwrap().to_string_lossy().into_owned();
        name.starts_with(".dbento-export-")
    };
    files.filter(named).collect()
}

fn records(state: &AppPaths) -> usize {
    std::fs::read_dir(&state.temp_records).map_or(0, Iterator::count)
}

/// Exports rows that never end, and panics as the app does once some are in the file.
#[test]
fn child_that_crashes_in_an_export() {
    let Some((dir, paths)) = child("child_that_crashes_in_an_export") else {
        return;
    };
    crate::crash_exit::leaves(&dir);
    crate::crash_hook::installed(&paths);
    let ws = dir.join("canary-ws");
    support::app_sqlite(&ws);
    let toml = "dbento = 1\n[connections.lite]\nengine = \"sqlite\"\npath = \"app.sqlite\"\n";
    std::fs::write(ws.join("dbento.toml"), toml).unwrap();
    let spec = RunnerSpec {
        workspace: Arc::new(Workspace::open(&ws).unwrap()),
        connection: "lite".into(),
        store: Arc::new(MemoryStore::new()),
        env: Arc::new(|_| None),
        ssh: SshContext::new(None, Some(StatePaths::in_dir(&dir.join("state")))),
        untrusted_file: false,
    };
    let rt = tokio::runtime::Runtime::new().unwrap();
    let runner = spawn_on(rt.handle(), spec);
    runner.send(Command::Connect);
    let connected = rt.block_on(next_event(&runner.events()));
    let Event::Connected { session_gen, .. } = connected else {
        panic!("the runner did not connect first");
    };
    // Gives its rows at once and then runs on without any, so the file stays small.
    let sql = "WITH RECURSIVE r(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM r) \
               SELECT x FROM r WHERE x <= 20000";
    runner.send(Command::Export {
        export_id: 1,
        session_gen,
        sql: sql.into(),
        format: Box::new(ExportFormat::Csv),
        path: ws.join("out.csv"),
        options: ExportOptions::default(),
        expect_columns: Vec::new(),
        params: ParamValues::default(),
    });
    until("rows in the file", || {
        let sizes = hidden(&ws).into_iter().map(std::fs::metadata);
        sizes.flatten().any(|m| m.len() > 0)
    });
    crashing(&dir);
    panic!("canary-payload");
}

#[gpui_kit::test]
fn an_export_cut_off_by_a_crash_is_removed_at_the_next_start(cx: &mut TestAppContext) {
    let f = Folders::new();
    let ended = f.run("temp_files", "child_that_crashes_in_an_export");
    // The hook ended it, as it ends the app; a failure of the child gives 101 too.
    assert!(crate::crash_exit::left(f.path()), "{}", ended.out);
    assert_eq!(ended.status.code(), Some(101), "{}", ended.out);
    assert_eq!(f.crash_files("json").len(), 1, "{}", ended.out);
    let ws = f.path().join("canary-ws");
    assert_eq!(hidden(&ws).len(), 1, "{}", ended.out);
    assert_eq!(records(&f.paths()), 1, "{}", ended.out);

    support::init(cx);
    let (win, _) = support::start(cx, services(&f.path().join("state")), None).unwrap();
    wait_real(cx, "the sweep", |_| records(&f.paths()) == 0);
    assert_eq!(hidden(&ws), [] as [PathBuf; 0]);
    assert!(!ws.join("out.csv").exists());
    wait_real(cx, "the crash row", |cx| present(cx, win, "crash-banner"));
    assert!(!present(cx, win, NOTICE) && !present(cx, win, "notice"));
}
