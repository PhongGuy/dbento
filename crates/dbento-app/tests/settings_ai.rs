//! The AI page of Settings over a real workspace: every control writes `ai_policy.json` as a
//! delta of the file on disk, and a file the page cannot read is never written.
use crate::support::{self, Started, click_id, label_of, present, started};
use dbento_app::settings_dialog::SettingsView;
use dbento_app::settings_index::SettingsPage;
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{AnyWindowHandle, AppContext as _, Entity, Role, TestAppContext};
use std::path::PathBuf;

const TOML: &str = "dbento = 1\n\
[folders.\"Prod\"]\ncolor = \"red\"\n\
[connections.lite]\nengine = \"sqlite\"\npath = \"app.db\"\n\
[connections.shop]\nengine = \"sqlite\"\npath = \"shop.db\"\nfolder = \"Prod\"\n\
[connections.pg]\nengine = \"postgres\"\nhost = \"127.0.0.1\"\nport = 9\ndatabase = \"x\"\nuser = \"x\"\ncolor = \"red\"\ndatabases = [\"app\", \"booking\"]\n";

fn policy(s: &Started) -> PathBuf {
    s.files.path().join("ai_policy.json")
}
fn open_settings(
    cx: &mut TestAppContext,
    win: AnyWindowHandle,
    shell: &Entity<dbento_app::shell::Shell>,
) -> Entity<SettingsView> {
    let sh = shell.clone();
    cx.update_window(win, |_, w, cx| {
        sh.update(cx, |s, cx| s.open_settings(w, cx))
    })
    .unwrap();
    cx.run_until_parked();
    shell.read_with(cx, |s, _| {
        s.settings_view().cloned().expect("the dialog is open")
    })
}
fn open_ai(cx: &mut TestAppContext, s: &Started) -> Entity<SettingsView> {
    let view = open_settings(cx, s.win, &s.shell);
    click_id(cx, s.win, "settings-nav-ai");
    view
}
fn role_of(cx: &mut TestAppContext, win: AnyWindowHandle, id: String) -> Option<Role> {
    cx.run_until_parked();
    cx.update_window(win, |_, w, cx| {
        w.render_frame(cx);
        w.try_find(id).and_then(|e| e.role())
    })
    .unwrap()
}
fn set_query(
    cx: &mut TestAppContext,
    win: AnyWindowHandle,
    view: &Entity<SettingsView>,
    text: &str,
) {
    let v = view.clone();
    cx.update_window(win, |_, w, cx| {
        v.update(cx, |v, cx| v.set_query(text, w, cx))
    })
    .unwrap();
    cx.run_until_parked();
}

#[gpui_kit::test]
fn the_ai_page_is_in_the_nav_before_updates_and_opening_writes_nothing(cx: &mut TestAppContext) {
    assert_eq!(SettingsPage::ALL[4], SettingsPage::Ai);
    assert_eq!(SettingsPage::ALL.last(), Some(&SettingsPage::Updates));
    let s = started(cx, TOML);
    let view = open_ai(cx, &s);
    assert_eq!(view.read_with(cx, |v, _| v.page()), SettingsPage::Ai);
    assert!(present(cx, s.win, "settings-page-ai"));
    for key in ["tuning", "ceilings", "locks", "log", "reset", "safety"] {
        assert!(
            present(cx, s.win, format!("settings-row-ai-{key}")),
            "{key}"
        );
    }
    assert!(!policy(&s).exists(), "opening the page writes nothing");
}

#[gpui_kit::test]
fn the_safety_rows_are_text_with_no_control(cx: &mut TestAppContext) {
    let s = started(cx, TOML);
    open_ai(cx, &s);
    for part in ["readonly", "approval", "hidden", "login"] {
        let id = format!("settings-ai-safety-{part}");
        assert_eq!(role_of(cx, s.win, id.clone()), Some(Role::Label), "{id}");
        assert!(
            label_of(cx, s.win, id.clone()).is_some_and(|l| !l.is_empty()),
            "{id}"
        );
        click_id(cx, s.win, id.clone());
        assert!(!policy(&s).exists(), "{id}: a click writes nothing");
    }
}

#[gpui_kit::test]
fn search_finds_the_ai_settings(cx: &mut TestAppContext) {
    let s = started(cx, TOML);
    let view = open_settings(cx, s.win, &s.shell);
    for (q, row) in [
        ("production", "ai-locks"),
        ("mcp", "ai-tuning"),
        ("ceiling", "ai-ceilings"),
        ("audit", "ai-log"),
        ("reset tuned", "ai-reset"),
        ("approval", "ai-safety"),
    ] {
        set_query(cx, s.win, &view, q);
        assert!(present(cx, s.win, format!("settings-row-{row}")), "{q}");
        assert!(present(cx, s.win, "settings-nav-ai-count"), "{q}");
    }
}

#[gpui_kit::test]
fn with_no_workspace_the_page_says_so_and_keeps_the_safety_rows(cx: &mut TestAppContext) {
    support::init(cx);
    let files = tempfile::tempdir().unwrap();
    let (win, shell) = support::start(cx, support::services(files.path()), None).unwrap();
    cx.run_until_parked();
    open_settings(cx, win, &shell);
    click_id(cx, win, "settings-nav-ai");
    assert!(present(cx, win, "settings-ai-no-workspace"));
    assert!(present(cx, win, "settings-ai-safety-readonly"));
    assert!(!present(cx, win, "settings-ai-enabled"));
    assert!(!files.path().join("ai_policy.json").exists());
}

#[gpui_kit::test]
fn the_safety_lines_sit_inside_their_row(cx: &mut TestAppContext) {
    let s = started(cx, TOML);
    open_ai(cx, &s);
    cx.run_until_parked();
    let (row, lines) = cx
        .update_window(s.win, |_, w, cx| {
            w.render_frame(cx);
            let row = w.find("settings-row-ai-safety").bounds();
            let lines = ["readonly", "approval", "hidden", "login"]
                .map(|p| w.find(format!("settings-ai-safety-{p}")).bounds());
            (row, lines)
        })
        .unwrap();
    for line in lines {
        assert!(
            line.top() >= row.top() && line.bottom() <= row.bottom(),
            "{line:?} lies inside {row:?}"
        );
    }
}
