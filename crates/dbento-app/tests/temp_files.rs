//! The temporary files of exports and downloads: each is noted while it is there.
use std::path::Path;

use crate::support::{
    self, Opened, click_id, fixture, here, next_event, opened, present, spec, until_event,
    wait_real,
};
use dbento_app::app::AppPaths;
use dbento_app::runner::{Command, Event, spawn_on};
use dbento_app::ssh::SshContext;
use dbento_core::export::{ExportFormat, ExportOptions};
use dbento_core::{ParamValues, StatePaths};
use gpui_kit::{AppContext as _, TestAppContext};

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
