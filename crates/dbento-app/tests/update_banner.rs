//! The update banner in the shell, the Settings section and the manual check's toast.
use crate::support::{self, LONG, centred_banner, click_id, label_of, present, wait_real};
use dbento_app::keymap::{self, CheckForUpdates};
use dbento_app::palette::PaletteCommand;
use dbento_app::settings_dialog::SettingsView;
use dbento_app::settings_store;
use dbento_app::theme::Appearance;
use dbento_app::updates::{
    self, CheckResult, Checker, Notes, NotesState, Offer, Prepared, Progress, Stager, UpdateHooks,
    Updates,
};
use dbento_core::update::{DOWNLOAD_PAGE, Relaunch, ReleaseNotes, release_notes_url};
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{
    AnyWindowHandle, App, AppContext as _, Bounds, ElementId, Entity, Pixels, Task, TestAppContext,
    WindowBounds, WindowOptions, point, px, size,
};
use std::rc::Rc;

fn checker() -> Checker {
    Rc::new(|_| {
        Task::ready(Ok(CheckResult::Available(Offer {
            version: "99.0.0".into(),
            download_page: "https://example.com/download".into(),
        })))
    })
}
/// A stager that reports half the download and never finishes.
fn stalled() -> Stager {
    Rc::new(|cx: &mut App, _v: String, mut progress: Progress| {
        progress(5, 10);
        cx.background_spawn(futures_util::future::pending::<Result<Prepared, String>>())
    })
}
/// A stager whose release is ready at once and installs nothing.
fn ready() -> Stager {
    Rc::new(|_: &mut App, v: String, _: Progress| {
        Task::ready(Ok(Prepared::relaunch_only(
            v,
            Relaunch::Restart("/a/Dbento.AppImage".into()),
        )))
    })
}

pub(crate) struct Open {
    files: tempfile::TempDir,
    pub(crate) win: AnyWindowHandle,
    updates: Entity<Updates>,
}
fn open(cx: &mut TestAppContext, stager: Option<Stager>) -> Open {
    support::init(cx);
    // The schedule waits for the user's settings, so they exist before the first tick.
    cx.update(|cx| settings_store::ensure(Appearance::System, cx));
    let files = tempfile::tempdir().unwrap();
    let mut hooks = UpdateHooks::checking(checker());
    if let Some(s) = stager {
        hooks = hooks.with_stager(s);
    }
    let path = files.path().join("update-state.json");
    let updates = cx.update(|cx| updates::install(Some(path), hooks, cx));
    let (win, _) = support::start(cx, support::services(files.path()), None).unwrap();
    Open {
        files,
        win,
        updates,
    }
}

#[gpui_kit::test]
fn the_banner_offers_the_release_and_its_links(cx: &mut TestAppContext) {
    let o = open(cx, None);
    assert_eq!(
        label_of(cx, o.win, "update-banner-text").as_deref(),
        Some("Dbento 99.0.0 is available")
    );
    for id in [
        "update-notes",
        "update-download-page",
        "update-later",
        "update-skip",
    ] {
        assert!(present(cx, o.win, id), "{id} missing");
    }
    assert!(
        !present(cx, o.win, "update-install"),
        "a source build offered to install"
    );
    click_id(cx, o.win, "update-notes");
    assert_eq!(cx.opened_url(), Some(release_notes_url("99.0.0")));
    click_id(cx, o.win, "update-download-page");
    assert_eq!(
        cx.opened_url().as_deref(),
        Some("https://example.com/download")
    );
}

#[gpui_kit::test]
fn later_and_skip_hide_the_banner(cx: &mut TestAppContext) {
    let o = open(cx, None);
    click_id(cx, o.win, "update-later");
    assert!(!present(cx, o.win, "update-banner"));
    o.updates.update(cx, |u, cx| u.check_now(cx));
    assert!(present(cx, o.win, "update-banner"));
    click_id(cx, o.win, "update-skip");
    assert!(!present(cx, o.win, "update-banner"));
    let text = std::fs::read_to_string(o.files.path().join("update-state.json")).unwrap();
    let saved: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert_eq!(saved["skipped_version"], serde_json::json!("99.0.0"));
}

#[gpui_kit::test]
fn download_and_restart_shows_progress(cx: &mut TestAppContext) {
    let o = open(cx, Some(stalled()));
    assert!(present(cx, o.win, "update-install"));
    click_id(cx, o.win, "update-install");
    assert_eq!(
        label_of(cx, o.win, "update-progress").as_deref(),
        Some("Downloading 50%")
    );
}

// Checking and unpacking come after the last byte.
#[gpui_kit::test]
fn a_finished_download_says_that_it_is_being_prepared(cx: &mut TestAppContext) {
    let whole: Stager = Rc::new(|cx: &mut App, _v: String, mut progress: Progress| {
        progress(10, 10);
        cx.background_spawn(futures_util::future::pending::<Result<Prepared, String>>())
    });
    let o = open(cx, Some(whole));
    click_id(cx, o.win, "update-install");
    assert_eq!(
        label_of(cx, o.win, "update-progress").as_deref(),
        Some("Preparing the update")
    );
}

#[gpui_kit::test]
fn an_armed_release_says_when_it_installs_and_can_be_cancelled(cx: &mut TestAppContext) {
    let o = open(cx, Some(ready()));
    o.updates.update(cx, |u, cx| u.prepare(|_, _| {}, cx));
    cx.run_until_parked();
    o.updates.update(cx, |u, cx| u.arm(cx));
    assert_eq!(
        label_of(cx, o.win, "update-armed").as_deref(),
        Some("Dbento 99.0.0 installs when you quit")
    );
    assert!(!present(cx, o.win, "update-install"));
    click_id(cx, o.win, "update-cancel");
    assert!(!o.updates.read_with(cx, |u, _| u.armed()));
    assert!(present(cx, o.win, "update-install"));
}

#[gpui_kit::test]
fn check_for_updates_reports_in_a_toast(cx: &mut TestAppContext) {
    let o = open(cx, None);
    cx.update_window(o.win, |_, w, cx| {
        w.dispatch_action(Box::new(CheckForUpdates), cx)
    })
    .unwrap();
    cx.run_until_parked();
    assert_eq!(
        label_of(cx, o.win, "notice").as_deref(),
        Some("Dbento 99.0.0 is available.")
    );
}

#[gpui_kit::test]
fn check_now_in_open_settings_reports_only_under_the_button(cx: &mut TestAppContext) {
    let o = open(cx, None);
    cx.update_window(o.win, |_, w, cx| {
        w.dispatch_action(Box::new(keymap::OpenSettings), cx)
    })
    .unwrap();
    cx.run_until_parked();
    assert!(
        present(cx, o.win, "settings-dialog"),
        "Settings did not open"
    );
    click_id(cx, o.win, "settings-nav-updates");
    click_id(cx, o.win, "settings-check-now");
    assert_eq!(
        label_of(cx, o.win, "settings-update-status").as_deref(),
        Some("Dbento 99.0.0 is available.")
    );
    assert!(
        !present(cx, o.win, "notice"),
        "the report also toasted over Settings"
    );
}

#[test]
fn check_for_updates_is_in_the_palette_and_the_keymap() {
    assert!(PaletteCommand::ALL.contains(&PaletteCommand::CheckForUpdates));
    assert_eq!(PaletteCommand::CheckForUpdates.label(), "Check for updates");
    let row = keymap::bindings()
        .into_iter()
        .find(|b| b.id == "app.check_for_updates")
        .expect("no keymap row");
    assert_eq!(
        (row.keys, row.context, row.label),
        (keymap::CHECK_UPDATES_KEYS, None, Some("Check for updates"))
    );
}

#[gpui_kit::test]
fn settings_toggle_the_check_and_check_now(cx: &mut TestAppContext) {
    support::init(cx);
    let files = tempfile::tempdir().unwrap();
    let store = cx.update(|cx| settings_store::install(None, Appearance::System, cx));
    let path = files.path().join("update-state.json");
    cx.update(|cx| updates::install(Some(path), UpdateHooks::checking(checker()), cx));
    let (win, _) = support::open_window(cx, WindowOptions::default(), |w, cx| {
        cx.new(|cx| SettingsView::new(w, cx))
    })
    .unwrap();
    click_id(cx, win, "settings-nav-updates");
    assert!(!present(cx, win, "settings-update-status"));
    click_id(cx, win, "settings-check-updates");
    assert!(!store.read_with(cx, |s, _| s.get().check_for_updates));
    click_id(cx, win, "settings-check-now");
    assert_eq!(
        label_of(cx, win, "settings-update-status").as_deref(),
        Some("Dbento 99.0.0 is available.")
    );
}

#[gpui_kit::test]
fn a_close_the_user_keeps_open_leaves_the_release_armed(cx: &mut TestAppContext) {
    let o = support::opened(cx, "CREATE TABLE t(id INTEGER PRIMARY KEY);", "", 0);
    let hooks = UpdateHooks::checking(checker()).with_stager(ready());
    let updates = cx.update(|cx| updates::install(None, hooks, cx));
    updates.update(cx, |u, cx| u.check_now(cx));
    // A running statement makes the close ask first; its SQL counts as saved.
    let m = o.model(cx);
    o.run(cx, LONG);
    let tab = o.shell.read_with(cx, |s, _| s.tab().unwrap().clone());
    cx.update(|cx| tab.update(cx, |t, cx| t.mark_saved(cx)));
    wait_real(cx, "the running row", |cx| {
        m.read_with(cx, |m, _| m.running())
    });
    click_id(cx, o.win, "update-install");
    wait_real(cx, "the close question", |cx| {
        present(cx, o.win, "confirm-dialog")
    });
    click_id(cx, o.win, "discard-keep");
    assert!(
        !cx.update(|cx| cx.windows().is_empty()),
        "the window closed"
    );
    assert!(updates.read_with(cx, |u, _| u.armed()), "Keep disarmed it");
    m.update(cx, |m, _| m.cancel());
    o.idle(cx);
}

const LONG_FAILURE: &str = "could not reach the update server: error connecting to \
    updates.example.com on every address it resolved to, after trying each of them twice";

fn bounds_of(cx: &mut TestAppContext, win: AnyWindowHandle, id: &'static str) -> Bounds<Pixels> {
    cx.run_until_parked();
    cx.update_window(win, |_, w, cx| {
        w.render_frame(cx);
        w.find(id).bounds()
    })
    .unwrap()
}

// A long failure wraps inside the 640 px dialog, and Check now matches the dialog's
// default-size buttons, such as Reset to defaults.
#[gpui_kit::test]
fn a_long_failure_wraps_in_settings_beside_a_default_size_button(cx: &mut TestAppContext) {
    support::init(cx);
    let files = tempfile::tempdir().unwrap();
    cx.update(|cx| settings_store::install(None, Appearance::System, cx));
    let failing: Checker = Rc::new(|_| Task::ready(Err(LONG_FAILURE.to_string())));
    let path = files.path().join("update-state.json");
    cx.update(|cx| updates::install(Some(path), UpdateHooks::checking(failing), cx));
    let options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(Bounds::new(
            point(px(0.), px(0.)),
            size(px(640.), px(1000.)),
        ))),
        ..Default::default()
    };
    let (win, _) =
        support::open_window(cx, options, |w, cx| cx.new(|cx| SettingsView::new(w, cx))).unwrap();
    click_id(cx, win, "settings-nav-updates");
    click_id(cx, win, "settings-check-now");
    let status = bounds_of(cx, win, "settings-update-status");
    assert!(
        status.right() <= px(640.),
        "the failure ran past the dialog: {status:?}"
    );
    let check = bounds_of(cx, win, "settings-check-now");
    assert!(
        status.size.height > check.size.height,
        "the failure did not wrap: {status:?}"
    );
    let reset = bounds_of(cx, win, "settings-reset");
    assert_eq!(
        check.size.height, reset.size.height,
        "Check now is not the dialog's button size"
    );
}

#[gpui_kit::test]
fn a_narrow_window_wraps_the_banner_and_a_wide_one_keeps_one_row(cx: &mut TestAppContext) {
    let o = open(cx, None);
    for (width, one_row) in [(1280., true), (560., false)] {
        cx.simulate_window_resize(o.win, size(px(width), px(800.)));
        cx.run_until_parked();
        let row = bounds_of(cx, o.win, "update-banner");
        let last = bounds_of(cx, o.win, "update-skip");
        assert!(
            row.contains(&last.origin) && row.contains(&last.bottom_right()),
            "at {width} px Skip sits inside the row: {last:?} in {row:?}"
        );
        assert_eq!(
            row.size.height == px(32.),
            one_row,
            "at {width} px the row is {:?} high",
            row.size.height
        );
    }
}

const NOTES: &str = r#"{"schema":1,"releases":[{"version":"99.0.0","previous":"98.0.0","date":"2026-12-01","intro":"Big one.","groups":[{"kind":"features","title":"New features","items":[{"text":"Search fast","pr":12,"issues":[{"text":"Search hangs","issue":7},{"text":"Search misses a row","issue":9}]}]}]}]}"#;

fn notes_hook(result: Result<Option<&'static str>, &'static str>) -> Notes {
    Rc::new(move |_: &mut App, _version: String| {
        Task::ready(match result {
            Ok(Some(doc)) => Ok(Some(ReleaseNotes::parse(doc.as_bytes()).unwrap())),
            Ok(None) => Ok(None),
            Err(e) => Err(e.to_owned()),
        })
    })
}

fn open_with_notes(cx: &mut TestAppContext, notes: Notes) -> Open {
    support::init(cx);
    cx.update(|cx| settings_store::ensure(Appearance::System, cx));
    let files = tempfile::tempdir().unwrap();
    let hooks = UpdateHooks::checking(checker()).with_notes(notes);
    let path = files.path().join("update-state.json");
    let updates = cx.update(|cx| updates::install(Some(path), hooks, cx));
    let (win, _) = support::start(cx, support::services(files.path()), None).unwrap();
    Open {
        files,
        win,
        updates,
    }
}

/// Hooks that offer a release whose notes load at once.
pub(crate) fn offering_notes() -> UpdateHooks {
    UpdateHooks::checking(checker()).with_notes(notes_hook(Ok(Some(NOTES))))
}
/// The app offering a release whose notes are loaded.
pub(crate) fn with_notes(cx: &mut TestAppContext) -> Open {
    open_with_notes(cx, notes_hook(Ok(Some(NOTES))))
}

#[gpui_kit::test]
fn whats_new_opens_the_grouped_notes(cx: &mut TestAppContext) {
    let o = open_with_notes(cx, notes_hook(Ok(Some(NOTES))));
    assert!(present(cx, o.win, "update-whats-new"));
    click_id(cx, o.win, "update-whats-new");
    assert!(present(cx, o.win, "update-notes-dialog"));
    assert!(present(cx, o.win, "update-notes-scroll"));
    for (id, want) in [
        ("update-notes-release-0", "Dbento 99.0.0 (2026-12-01)"),
        ("update-notes-intro-0", "Big one."),
        ("update-notes-group-0-0", "New features"),
        ("update-notes-item-0-0-0", "• Search fast (#12)"),
        ("update-notes-issue-0-0-0-0", "• Search hangs (#7)"),
        ("update-notes-issue-0-0-0-1", "• Search misses a row (#9)"),
        (
            "update-notes-older",
            "Older changes are on the release page",
        ),
    ] {
        assert_eq!(label_of(cx, o.win, id).as_deref(), Some(want), "{id}");
    }
    click_id(cx, o.win, "update-notes-releases");
    assert_eq!(
        cx.opened_url().as_deref(),
        Some(dbento_core::update::RELEASES_URL)
    );
    click_id(cx, o.win, "update-notes-close");
    assert!(!present(cx, o.win, "update-notes-dialog"));
    assert!(present(cx, o.win, "update-banner"));
}

#[gpui_kit::test]
fn notes_that_fail_say_so_and_keep_the_offer(cx: &mut TestAppContext) {
    let o = open_with_notes(cx, notes_hook(Err("bad hash")));
    assert!(matches!(
        o.updates.read_with(cx, |u, _| u.notes_state().clone()),
        NotesState::Failed(_)
    ));
    click_id(cx, o.win, "update-whats-new");
    assert_eq!(
        label_of(cx, o.win, "update-notes-failed").as_deref(),
        Some("Release notes couldn't be loaded")
    );
    assert!(o.updates.read_with(cx, |u, _| u.offer().is_some()));
    assert_eq!(
        label_of(cx, o.win, "update-banner-text").as_deref(),
        Some("Dbento 99.0.0 is available")
    );
}

#[gpui_kit::test]
fn a_release_without_notes_shows_no_whats_new(cx: &mut TestAppContext) {
    let o = open_with_notes(cx, notes_hook(Ok(None)));
    assert!(present(cx, o.win, "update-banner"));
    assert!(!present(cx, o.win, "update-whats-new"));
}

#[gpui_kit::test]
fn no_notes_hook_shows_no_whats_new(cx: &mut TestAppContext) {
    let o = open(cx, None);
    assert!(present(cx, o.win, "update-banner"));
    assert!(
        !present(cx, o.win, "update-whats-new"),
        "no hook still offered notes"
    );
}

// The hook resolves only after the dialog is open, so the Loading dialog must repaint when the notes land.
#[gpui_kit::test]
fn an_open_dialog_shows_notes_that_arrive_later(cx: &mut TestAppContext) {
    let (tx, rx) = async_channel::bounded::<()>(1);
    let hook: Notes = Rc::new(move |cx: &mut App, _version: String| {
        let rx = rx.clone();
        cx.background_spawn(async move {
            let _ = rx.recv().await;
            Ok(Some(ReleaseNotes::parse(NOTES.as_bytes()).unwrap()))
        })
    });
    let o = open_with_notes(cx, hook);
    assert_eq!(
        o.updates.read_with(cx, |u, _| u.notes_state().clone()),
        NotesState::Loading
    );
    click_id(cx, o.win, "update-whats-new");
    assert!(present(cx, o.win, "update-notes-loading"));
    assert!(!present(cx, o.win, "update-notes-release-0"));
    tx.try_send(()).unwrap();
    cx.run_until_parked();
    assert_eq!(
        label_of(cx, o.win, "update-notes-release-0").as_deref(),
        Some("Dbento 99.0.0 (2026-12-01)")
    );
    assert!(!present(cx, o.win, "update-notes-loading"));
}

#[gpui_kit::test]
fn skip_clears_the_notes(cx: &mut TestAppContext) {
    let o = open_with_notes(cx, notes_hook(Ok(Some(NOTES))));
    assert!(matches!(
        o.updates.read_with(cx, |u, _| u.notes_state().clone()),
        NotesState::Loaded(_)
    ));
    click_id(cx, o.win, "update-skip");
    assert_eq!(
        o.updates.read_with(cx, |u, _| u.notes_state().clone()),
        NotesState::Unavailable
    );
}

#[gpui_kit::test]
fn escape_closes_whats_new(cx: &mut TestAppContext) {
    let o = open_with_notes(cx, notes_hook(Ok(Some(NOTES))));
    click_id(cx, o.win, "update-whats-new");
    assert!(present(cx, o.win, "update-notes-dialog"));
    cx.update_window(o.win, |_, w, cx| w.press("escape", cx))
        .unwrap();
    assert!(
        !present(cx, o.win, "update-notes-dialog"),
        "Escape left it open"
    );
}

#[gpui_kit::test]
fn the_banner_is_centred_on_one_line_and_wrapped(cx: &mut TestAppContext) {
    let o = open(cx, None);
    let texts = ["update-banner-text".into()];
    let buttons = [
        "update-notes",
        "update-download-page",
        "update-later",
        "update-skip",
    ]
    .map(ElementId::from);
    let wide = centred_banner(cx, o.win, 1280., "update-banner", &texts, &buttons);
    assert_eq!(wide, 32., "one line");
    let narrow = centred_banner(cx, o.win, 560., "update-banner", &texts, &buttons);
    assert!(narrow > wide, "it wraps: {narrow}");
}

/// A window of the app at /apps after 99.0.0 failed there for `reason`, with what `hooks` add.
fn open_failed(cx: &mut TestAppContext, reason: Option<&str>, hooks: UpdateHooks) -> Open {
    support::init(cx);
    cx.update(|cx| settings_store::ensure(Appearance::System, cx));
    let files = tempfile::tempdir().unwrap();
    let path = files.path().join("update-state.json");
    let failed = serde_json::json!({
        "version": "99.0.0", "install": "/apps/Dbento.AppImage", "reason": reason, "at": "1-a",
    });
    let state = serde_json::json!({ "failed": failed }).to_string();
    std::fs::write(&path, state).unwrap();
    let hooks = hooks.with_install("/apps/Dbento.AppImage".into());
    let updates = cx.update(|cx| updates::install(Some(path), hooks, cx));
    let (win, _) = support::start(cx, support::services(files.path()), None).unwrap();
    Open {
        files,
        win,
        updates,
    }
}

fn recorded(o: &Open) -> bool {
    let text = std::fs::read_to_string(o.files.path().join("update-state.json")).unwrap();
    !serde_json::from_str::<serde_json::Value>(&text).unwrap()["failed"].is_null()
}

// As at a start that is offline, or with the checks off.
#[gpui_kit::test]
fn a_failed_update_is_told_without_an_offer(cx: &mut TestAppContext) {
    let o = open_failed(cx, Some("the disk is full"), UpdateHooks::none());
    assert!(!present(cx, o.win, "update-banner"));
    assert_eq!(
        label_of(cx, o.win, "update-failure").as_deref(),
        Some("Dbento 99.0.0 could not be installed: the disk is full")
    );
    click_id(cx, o.win, "update-failure-page");
    assert_eq!(cx.opened_url().as_deref(), Some(DOWNLOAD_PAGE));
    assert!(recorded(&o), "looking at the page dismissed it");
    click_id(cx, o.win, "update-failure-dismiss");
    assert!(!present(cx, o.win, "update-failure-banner"));
    assert!(!recorded(&o), "it comes back at the next start");
}

#[gpui_kit::test]
fn an_update_that_never_reported_back_did_not_finish(cx: &mut TestAppContext) {
    let o = open_failed(cx, None, UpdateHooks::none());
    assert_eq!(
        label_of(cx, o.win, "update-failure").as_deref(),
        Some("Dbento 99.0.0 is not installed here. The update did not finish.")
    );
}

#[gpui_kit::test]
fn a_failed_update_is_told_beside_its_offer_until_it_is_tried_again(cx: &mut TestAppContext) {
    let hooks = UpdateHooks::checking(checker()).with_stager(stalled());
    let o = open_failed(cx, Some("the disk is full"), hooks);
    assert!(present(cx, o.win, "update-banner-text"));
    assert!(!present(cx, o.win, "update-failure-banner"), "two rows");
    assert_eq!(
        label_of(cx, o.win, "update-failure").as_deref(),
        Some("Dbento 99.0.0 could not be installed: the disk is full")
    );
    click_id(cx, o.win, "update-install");
    assert!(present(cx, o.win, "update-progress"));
    assert!(!present(cx, o.win, "update-failure"));
    assert!(!recorded(&o));
}

// The file is anyone's to edit: no control or direction character and no endless text.
#[gpui_kit::test]
fn the_text_of_a_failure_is_cleaned_and_cut(cx: &mut TestAppContext) {
    let reason = format!("a\u{202e}b\u{7}\nc\u{2028}{}", "x".repeat(5000));
    let o = open_failed(cx, Some(&reason), UpdateHooks::none());
    let told = label_of(cx, o.win, "update-failure").unwrap();
    let says = format!(
        "Dbento 99.0.0 could not be installed: ab c {}",
        "x".repeat(295)
    );
    assert_eq!(told, says);
}

#[gpui_kit::test]
fn the_failure_row_is_centred_on_one_line_and_wrapped(cx: &mut TestAppContext) {
    let reason = "cannot write the update into /opt/a/rather/long/folder/name/apps";
    let o = open_failed(cx, Some(reason), UpdateHooks::none());
    let texts = ["update-failure".into()];
    let buttons = ["update-failure-page", "update-failure-dismiss"].map(ElementId::from);
    let row = "update-failure-banner";
    let wide = centred_banner(cx, o.win, 1280., row, &texts, &buttons);
    assert_eq!(wide, 32., "one line");
    let narrow = centred_banner(cx, o.win, 560., row, &texts, &buttons);
    assert!(narrow > wide, "it wraps: {narrow}");
}
