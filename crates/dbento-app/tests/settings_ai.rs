//! The AI page of Settings over a real workspace: every control writes `ai_policy.json` as a
//! delta of the file on disk, and a file the page cannot read is never written.
use crate::support::{self, Started, click_id, label_of, present, started};
use dbento_app::settings_dialog::SettingsView;
use dbento_app::settings_index::SettingsPage;
use dbento_core::Limit;
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{
    AnyWindowHandle, AppContext as _, Entity, Role, ScrollDelta, TestAppContext, point, px,
};
use serde_json::{Value, json};
use std::path::PathBuf;

const TOML: &str = "dbento = 1\n\
[folders.\"Prod\"]\ncolor = \"red\"\n\
[connections.lite]\nengine = \"sqlite\"\npath = \"app.db\"\n\
[connections.shop]\nengine = \"sqlite\"\npath = \"shop.db\"\nfolder = \"Prod\"\n\
[connections.pg]\nengine = \"postgres\"\nhost = \"127.0.0.1\"\nport = 9\ndatabase = \"x\"\nuser = \"x\"\ncolor = \"red\"\ndatabases = [\"app\", \"booking\"]\n";

pub(crate) fn policy(s: &Started) -> PathBuf {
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
pub(crate) fn open_ai(cx: &mut TestAppContext, s: &Started) -> Entity<SettingsView> {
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
    // The safety row ends the page; bring it into view so its lines can be clicked.
    cx.update_window(s.win, |_, w, cx| {
        w.render_frame(cx);
        w.scroll(
            "settings-body",
            ScrollDelta::Pixels(point(px(0.), px(-4000.))),
            cx,
        )
    })
    .unwrap();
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

pub(crate) fn key(s: &Started) -> String {
    std::fs::canonicalize(s.dir.path())
        .unwrap()
        .to_string_lossy()
        .into_owned()
}
pub(crate) fn mine(s: &Started) -> Value {
    let raw: Value = serde_json::from_slice(&std::fs::read(policy(s)).expect("written")).unwrap();
    raw["workspaces"][key(s).as_str()].clone()
}
/// This workspace's entry as an MCP server reads it.
fn saved(s: &Started) -> dbento_core::WorkspacePolicy {
    let file = dbento_core::AiTuningPolicy::read(&policy(s)).expect("readable");
    file.workspace(std::path::Path::new(&key(s)))
}
fn disabled(cx: &mut TestAppContext, win: AnyWindowHandle, id: &'static str) -> Option<bool> {
    cx.run_until_parked();
    cx.update_window(win, |_, w, cx| {
        w.render_frame(cx);
        w.try_find(id).and_then(|e| e.disabled())
    })
    .unwrap()
}

#[gpui_kit::test]
fn the_switch_turns_tuning_on_and_off(cx: &mut TestAppContext) {
    let s = started(cx, TOML);
    open_ai(cx, &s);
    assert!(!policy(&s).exists(), "loading writes nothing");
    assert_ne!(disabled(cx, s.win, "settings-ai-enabled"), Some(true));
    click_id(cx, s.win, "settings-ai-enabled");
    assert_eq!(mine(&s)["enabled"], true);
    click_id(cx, s.win, "settings-ai-enabled");
    assert_eq!(mine(&s)["enabled"], false);
    assert!(!present(cx, s.win, "settings-ai-error"));
}

#[gpui_kit::test]
fn the_switch_works_from_search_results(cx: &mut TestAppContext) {
    let s = started(cx, TOML);
    let view = open_settings(cx, s.win, &s.shell);
    set_query(cx, s.win, &view, "mcp");
    click_id(cx, s.win, "settings-ai-enabled");
    assert_eq!(mine(&s)["enabled"], true);
}

#[gpui_kit::test]
fn an_edit_keeps_hand_edits_made_after_the_page_opened(cx: &mut TestAppContext) {
    let s = started(cx, TOML);
    std::fs::write(
        policy(&s),
        json!({"v": 1, "workspaces": {"/other": {"enabled": true}}}).to_string(),
    )
    .unwrap();
    open_ai(cx, &s);
    let hand = json!({"v": 1, "workspaces": {
        "/other": {"enabled": true},
        "/later": {"enabled": true},
        key(&s): {"limits": {"cell_cut": {"locked": true}}}}});
    std::fs::write(policy(&s), hand.to_string()).unwrap();
    click_id(cx, s.win, "settings-ai-enabled");
    let raw: Value = serde_json::from_slice(&std::fs::read(policy(&s)).unwrap()).unwrap();
    assert_eq!(raw["workspaces"]["/other"]["enabled"], true);
    assert_eq!(raw["workspaces"]["/later"]["enabled"], true);
    assert_eq!(mine(&s)["enabled"], true);
    assert_eq!(mine(&s)["limits"]["cell_cut"]["locked"], true);
}

#[gpui_kit::test]
fn an_unreadable_policy_disables_the_page_and_is_never_written(cx: &mut TestAppContext) {
    let s = started(cx, TOML);
    std::fs::write(policy(&s), "{\"v\":1,").unwrap();
    open_ai(cx, &s);
    assert!(
        label_of(cx, s.win, "settings-ai-unreadable").is_some_and(|l| l.contains("ai_policy.json"))
    );
    assert_eq!(disabled(cx, s.win, "settings-ai-enabled"), Some(true));
    click_id(cx, s.win, "settings-ai-enabled");
    assert_eq!(std::fs::read(policy(&s)).unwrap(), b"{\"v\":1,");
}

#[cfg(unix)]
#[gpui_kit::test]
fn a_failed_save_shows_an_error_and_keeps_the_file(cx: &mut TestAppContext) {
    use std::os::unix::fs::PermissionsExt as _;
    let s = started(cx, TOML);
    let text = json!({"v": 1, "workspaces": {}}).to_string();
    std::fs::write(policy(&s), &text).unwrap();
    open_ai(cx, &s);
    let folder = s.files.path().to_path_buf();
    std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o555)).unwrap();
    click_id(cx, s.win, "settings-ai-enabled");
    std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert!(label_of(cx, s.win, "settings-ai-error").is_some_and(|l| l.contains("ai_policy.json")));
    assert_eq!(std::fs::read(policy(&s)).unwrap(), text.as_bytes());
    assert!(present(cx, s.win, "settings-dialog"));
}

#[gpui_kit::test]
fn a_long_policy_error_is_cut_short(cx: &mut TestAppContext) {
    let s = started(cx, TOML);
    let quoted = "x".repeat(5000);
    let text = json!({"v": 1, "workspaces": {"/w": {"enabled": quoted}}}).to_string();
    std::fs::write(policy(&s), &text).unwrap();
    open_ai(cx, &s);
    let shown = label_of(cx, s.win, "settings-ai-unreadable").expect("shown");
    assert!(shown.contains("ai_policy.json"), "{shown}");
    assert!(
        shown.chars().count() < 400,
        "{} chars",
        shown.chars().count()
    );
}

pub(crate) fn commit(
    cx: &mut TestAppContext,
    s: &Started,
    view: &Entity<SettingsView>,
    limit: Limit,
    text: &str,
) {
    let input = view.read_with(cx, |v, _| v.ai_ceiling_input(limit).expect("a field"));
    cx.update_window(s.win, |_, w, cx| input.update(cx, |st, cx| st.focus(w, cx)))
        .unwrap();
    cx.run_until_parked();
    cx.update_window(s.win, |_, w, cx| w.press("ctrl-a", cx))
        .unwrap();
    cx.update_window(s.win, |_, w, cx| w.input(text, cx))
        .unwrap();
    cx.update_window(s.win, |_, w, cx| w.press("enter", cx))
        .unwrap();
    cx.run_until_parked();
}
pub(crate) fn field(cx: &mut TestAppContext, view: &Entity<SettingsView>, limit: Limit) -> String {
    view.read_with(cx, |v, cx| {
        v.ai_ceiling_input(limit)
            .unwrap()
            .read(cx)
            .value()
            .to_string()
    })
}

#[gpui_kit::test]
fn ceilings_show_today_and_echo_the_clamped_saved_value(cx: &mut TestAppContext) {
    let s = started(cx, TOML);
    let view = open_ai(cx, &s);
    assert_eq!(field(cx, &view, Limit::MaxRows), "1000");
    assert_eq!(field(cx, &view, Limit::ByteBudget), "64");
    assert_eq!(
        label_of(cx, s.win, "settings-ai-hint-max_rows").as_deref(),
        Some("1000 to 5000 rows")
    );
    assert_eq!(
        label_of(cx, s.win, "settings-ai-hint-cell_cut").as_deref(),
        Some("4 to 64 KiB")
    );
    assert!(view.read_with(cx, |v, _| v.ai_ceiling_input(Limit::Timeout).is_none()));
    commit(cx, &s, &view, Limit::MaxRows, "99999");
    assert_eq!(mine(&s)["limits"]["max_rows"]["ceiling"], 5000);
    assert_eq!(field(cx, &view, Limit::MaxRows), "5000");
    commit(cx, &s, &view, Limit::ByteBudget, "96");
    assert_eq!(mine(&s)["limits"]["byte_budget"]["ceiling"], 96 * 1024);
    assert_eq!(field(cx, &view, Limit::ByteBudget), "96");
    commit(cx, &s, &view, Limit::CellCut, "1");
    assert_eq!(
        saved(&s).ceiling(Limit::CellCut),
        Some(4096),
        "raised to today's value, which needs no write"
    );
    assert_eq!(field(cx, &view, Limit::CellCut), "4");
    assert!(!saved(&s).enabled(), "ceilings are set while tuning is off");
}

#[gpui_kit::test]
fn a_second_commit_before_the_first_lands_keeps_its_own_value(cx: &mut TestAppContext) {
    let s = started(cx, TOML);
    let view = open_ai(cx, &s);
    // Both Enters go in before either save returns: each result echoes only its own field.
    for (limit, text) in [(Limit::MaxRows, "1500"), (Limit::CellCut, "8")] {
        let input = view.read_with(cx, |v, _| v.ai_ceiling_input(limit).expect("a field"));
        cx.update_window(s.win, |_, w, cx| {
            input.update(cx, |st, cx| {
                st.focus(w, cx);
                st.set_value(text, w, cx);
            });
            w.render_frame(cx);
            w.press("enter", cx);
        })
        .unwrap();
    }
    cx.run_until_parked();
    assert_eq!(mine(&s)["limits"]["max_rows"]["ceiling"], 1500);
    assert_eq!(mine(&s)["limits"]["cell_cut"]["ceiling"], 8 * 1024);
    assert_eq!(field(cx, &view, Limit::MaxRows), "1500");
    assert_eq!(
        field(cx, &view, Limit::CellCut),
        "8",
        "the later field keeps its value"
    );
    let other = view.read_with(cx, |v, _| v.ai_ceiling_input(Limit::MaxRows).unwrap());
    cx.update_window(s.win, |_, w, cx| other.update(cx, |st, cx| st.focus(w, cx)))
        .unwrap();
    cx.run_until_parked();
    assert_eq!(
        mine(&s)["limits"]["cell_cut"]["ceiling"],
        8 * 1024,
        "leaving the field does not revert it"
    );
}

#[gpui_kit::test]
fn tabbing_through_a_field_writes_nothing(cx: &mut TestAppContext) {
    let s = started(cx, TOML);
    let view = open_ai(cx, &s);
    let (a, b) = view.read_with(cx, |v, _| {
        (
            v.ai_ceiling_input(Limit::MaxRows).unwrap(),
            v.ai_ceiling_input(Limit::CellCut).unwrap(),
        )
    });
    cx.update_window(s.win, |_, w, cx| a.update(cx, |st, cx| st.focus(w, cx)))
        .unwrap();
    cx.run_until_parked();
    cx.update_window(s.win, |_, w, cx| b.update(cx, |st, cx| st.focus(w, cx)))
        .unwrap();
    cx.run_until_parked();
    assert!(
        !policy(&s).exists(),
        "a blur with the saved value is not an edit"
    );
    commit(cx, &s, &view, Limit::DefaultRows, "100");
    assert!(
        !policy(&s).exists(),
        "Enter on the saved value is not an edit"
    );
}

#[gpui_kit::test]
fn unparseable_text_goes_back_to_the_saved_value(cx: &mut TestAppContext) {
    let s = started(cx, TOML);
    let view = open_ai(cx, &s);
    commit(cx, &s, &view, Limit::DefaultRows, "lots");
    assert_eq!(field(cx, &view, Limit::DefaultRows), "100");
    assert!(!policy(&s).exists(), "nothing to save");
}

#[gpui_kit::test]
fn enter_in_a_ceiling_keeps_the_dialog_open(cx: &mut TestAppContext) {
    let s = started(cx, TOML);
    let view = open_ai(cx, &s);
    commit(cx, &s, &view, Limit::MaxRows, "1500");
    assert!(present(cx, s.win, "settings-dialog"));
    assert_eq!(mine(&s)["limits"]["max_rows"]["ceiling"], 1500);
}

#[gpui_kit::test]
fn locks_write_each_limit_and_the_timeout(cx: &mut TestAppContext) {
    let s = started(cx, TOML);
    open_ai(cx, &s);
    for key in [
        "default_rows",
        "max_rows",
        "byte_budget",
        "cell_cut",
        "timeout",
    ] {
        click_id(cx, s.win, format!("settings-ai-lock-{key}"));
        assert_eq!(mine(&s)["limits"][key]["locked"], true, "{key}");
    }
    click_id(cx, s.win, "settings-ai-lock-timeout");
    assert_eq!(mine(&s)["limits"]["timeout"]["locked"], false);
    assert!(label_of(cx, s.win, "settings-ai-lock-timeout").is_some_and(|l| l.contains("shorten")));
}

#[gpui_kit::test]
fn two_edits_in_one_frame_both_land(cx: &mut TestAppContext) {
    let s = started(cx, TOML);
    open_ai(cx, &s);
    cx.update_window(s.win, |_, w, cx| {
        w.render_frame(cx);
        w.click("settings-ai-enabled", cx);
        w.click("settings-ai-lock-max_rows", cx);
    })
    .unwrap();
    cx.run_until_parked();
    assert_eq!(mine(&s)["enabled"], true);
    assert_eq!(mine(&s)["limits"]["max_rows"]["locked"], true);
    click_id(cx, s.win, "settings-ai-enabled");
    assert_eq!(
        mine(&s)["enabled"],
        false,
        "the switch shows what is on disk"
    );
    assert_eq!(mine(&s)["limits"]["max_rows"]["locked"], true);
}

#[gpui_kit::test]
fn the_production_row_names_the_red_connections(cx: &mut TestAppContext) {
    let s = started(cx, TOML);
    open_ai(cx, &s);
    let says = label_of(cx, s.win, "settings-ai-production").unwrap();
    assert!(says.contains("pg, shop"), "{says}");
    assert!(says.contains("databases"), "{says}");
    assert!(!says.contains("lite"), "{says}");
}

#[gpui_kit::test]
fn an_unreadable_policy_disables_the_ceilings_and_locks(cx: &mut TestAppContext) {
    let s = started(cx, TOML);
    std::fs::write(policy(&s), "not json").unwrap();
    open_ai(cx, &s);
    assert_eq!(disabled(cx, s.win, "settings-ai-lock-max_rows"), Some(true));
    click_id(cx, s.win, "settings-ai-lock-timeout");
    assert_eq!(std::fs::read(policy(&s)).unwrap(), b"not json");
}

#[gpui_kit::test]
fn an_unreadable_policy_leaves_the_ceiling_fields_inert(cx: &mut TestAppContext) {
    let s = started(cx, TOML);
    std::fs::write(policy(&s), "not json").unwrap();
    let view = open_ai(cx, &s);
    commit(cx, &s, &view, Limit::MaxRows, "1500");
    assert_eq!(
        field(cx, &view, Limit::MaxRows),
        "",
        "a disabled field takes no text"
    );
    assert_eq!(std::fs::read(policy(&s)).unwrap(), b"not json");
}

#[gpui_kit::test]
fn a_policy_that_breaks_under_the_open_page_says_so_once_and_empties_the_fields(
    cx: &mut TestAppContext,
) {
    let s = started(cx, TOML);
    let view = open_ai(cx, &s);
    commit(cx, &s, &view, Limit::MaxRows, "1500");
    assert_eq!(field(cx, &view, Limit::MaxRows), "1500");
    std::fs::write(policy(&s), "not json").unwrap();
    click_id(cx, s.win, "settings-ai-enabled");
    cx.run_until_parked();
    assert!(present(cx, s.win, "settings-ai-unreadable"));
    assert!(
        !present(cx, s.win, "settings-ai-error"),
        "the unreadable file is the one message"
    );
    for limit in [
        Limit::DefaultRows,
        Limit::MaxRows,
        Limit::ByteBudget,
        Limit::CellCut,
    ] {
        assert_eq!(
            field(cx, &view, limit),
            "",
            "{limit:?} shows no stale value"
        );
    }
    assert_eq!(std::fs::read(policy(&s)).unwrap(), b"not json");
}

#[gpui_kit::test]
fn a_narrow_window_keeps_the_ceiling_hints_on_one_line(cx: &mut TestAppContext) {
    let s = started(cx, TOML);
    open_ai(cx, &s);
    cx.simulate_window_resize(s.win, gpui_kit::size(px(480.), px(320.)));
    cx.run_until_parked();
    for key in ["default_rows", "max_rows", "byte_budget", "cell_cut"] {
        let id = format!("settings-ai-hint-{key}");
        // Only what is painted is observed, so scroll the short body until the hint shows.
        let hint = (0..40)
            .find_map(|_| {
                cx.update_window(s.win, |_, w, cx| {
                    w.render_frame(cx);
                    let found = w.try_find(id.clone()).map(|e| e.bounds());
                    if found.is_none() {
                        w.scroll(
                            "settings-body",
                            ScrollDelta::Pixels(point(px(0.), px(-60.))),
                            cx,
                        );
                    }
                    found
                })
                .unwrap()
            })
            .unwrap_or_else(|| panic!("{id} never shows"));
        // One line of the extra-small text, and wide enough for whole words.
        assert!(f32::from(hint.size.width) > 60., "{id}: {hint:?}");
        assert!(f32::from(hint.size.height) < 24., "{id}: {hint:?}");
    }
}

#[gpui_kit::test]
fn an_edit_landing_leaves_the_field_being_typed_in_alone(cx: &mut TestAppContext) {
    let s = started(cx, TOML);
    let view = open_ai(cx, &s);
    let input = view.read_with(cx, |v, _| v.ai_ceiling_input(Limit::MaxRows).unwrap());
    // The switch's save is still on its way when the field takes focus and new text.
    cx.update_window(s.win, |_, w, cx| {
        w.render_frame(cx);
        w.click("settings-ai-enabled", cx);
        input.update(cx, |st, cx| {
            st.focus(w, cx);
            st.set_value("12", w, cx);
        });
    })
    .unwrap();
    cx.run_until_parked();
    assert_eq!(mine(&s)["enabled"], true);
    assert_eq!(field(cx, &view, Limit::MaxRows), "12", "the typing stays");
}

#[gpui_kit::test]
fn with_no_production_connections_the_line_says_only_that(cx: &mut TestAppContext) {
    let s = started(
        cx,
        "dbento = 1\n[connections.lite]\nengine = \"sqlite\"\npath = \"app.db\"\n",
    );
    open_ai(cx, &s);
    let says = label_of(cx, s.win, "settings-ai-production").unwrap();
    assert!(says.contains("No production connections"), "{says}");
    assert!(!says.contains("databases"), "{says}");
}

fn tuning(s: &Started) -> PathBuf {
    s.files.path().join("ai_tuning.jsonl")
}
fn audit(s: &Started, at: u64, conn: Option<&str>, outcome: dbento_core::AuditOutcome) {
    let dir = std::fs::canonicalize(s.dir.path()).unwrap();
    let entry =
        dbento_core::TuningAudit::new(at, &dir, conn, vec![(Limit::MaxRows, 1500)], outcome);
    dbento_core::append_tuning_audit(&tuning(s), &entry).unwrap();
}
fn refused(code: &str) -> dbento_core::AuditOutcome {
    dbento_core::AuditOutcome::Refused {
        code: code.to_owned(),
    }
}

#[gpui_kit::test]
fn the_log_lists_this_workspace_newest_first_and_classifies_names(cx: &mut TestAppContext) {
    let s = started(cx, TOML);
    audit(&s, 1_000, Some("lite"), dbento_core::AuditOutcome::Applied);
    audit(&s, 2_000, Some("pg/app"), refused("locked"));
    audit(&s, 3_000, Some("made-up"), refused("no_connection"));
    let other = dbento_core::TuningAudit::new(
        4_000,
        std::path::Path::new("/elsewhere"),
        Some("x"),
        vec![],
        dbento_core::AuditOutcome::Applied,
    );
    dbento_core::append_tuning_audit(&tuning(&s), &other).unwrap();
    open_ai(cx, &s);
    let row = |cx: &mut TestAppContext, i: usize| {
        label_of(cx, s.win, format!("settings-ai-log-{i}")).unwrap()
    };
    let r0 = row(cx, 0);
    assert!(
        r0.contains("made-up (unknown)") && r0.contains("refused: no_connection"),
        "{r0}"
    );
    let r1 = row(cx, 1);
    assert!(
        r1.contains("pg/app (production)") && r1.contains("refused: locked"),
        "{r1}"
    );
    let r2 = row(cx, 2);
    assert!(
        r2.contains("lite") && !r2.contains("(unknown)") && r2.contains("max_rows 1500 · applied"),
        "{r2}"
    );
    assert!(
        !present(cx, s.win, "settings-ai-log-3"),
        "another workspace's line"
    );
    assert!(!policy(&s).exists(), "reading the log writes nothing");
}

#[gpui_kit::test]
fn a_hostile_log_is_shown_as_text_and_never_written(cx: &mut TestAppContext) {
    let s = started(cx, TOML);
    let dir = std::fs::canonicalize(s.dir.path()).unwrap();
    let line = json!({"at": 7, "workspace": dir.to_string_lossy(), "connection": "\u{202e}evil\u{2066}",
        "requested": {"enabled": true, "max_rows": 9}, "outcome": "applied", "code": null});
    std::fs::write(tuning(&s), format!("{line}\n")).unwrap();
    open_ai(cx, &s);
    click_id(cx, s.win, "settings-ai-log-refresh");
    let row = label_of(cx, s.win, "settings-ai-log-0").unwrap();
    assert!(
        row.contains("evil (unknown)") && row.contains("max_rows 9"),
        "{row}"
    );
    assert!(
        !row.contains('\u{202e}') && !row.contains('\u{2066}') && !row.contains("enabled"),
        "{row}"
    );
    assert!(!policy(&s).exists(), "the log never reaches the writer");
}

#[gpui_kit::test]
fn an_empty_log_says_so_and_refresh_picks_up_new_lines(cx: &mut TestAppContext) {
    let s = started(cx, TOML);
    open_ai(cx, &s);
    assert!(present(cx, s.win, "settings-ai-log-empty"));
    audit(&s, 5_000, Some("shop"), dbento_core::AuditOutcome::Applied);
    assert!(!present(cx, s.win, "settings-ai-log-0"), "no file watching");
    click_id(cx, s.win, "settings-ai-log-refresh");
    assert!(
        label_of(cx, s.win, "settings-ai-log-0").is_some_and(|l| l.contains("shop (production)"))
    );
    assert!(!policy(&s).exists(), "Refresh writes nothing");
}

#[gpui_kit::test]
fn a_broken_log_shows_in_the_log_area_only(cx: &mut TestAppContext) {
    let s = started(cx, TOML);
    std::fs::create_dir(tuning(&s)).unwrap();
    open_ai(cx, &s);
    assert!(present(cx, s.win, "settings-ai-log-error"));
    assert!(!present(cx, s.win, "settings-ai-error"));
    assert_ne!(disabled(cx, s.win, "settings-ai-enabled"), Some(true));
    click_id(cx, s.win, "settings-ai-enabled");
    assert_eq!(mine(&s)["enabled"], true);
}

#[gpui_kit::test]
fn reset_voids_tuned_values_now_and_says_when(cx: &mut TestAppContext) {
    let s = started(cx, TOML);
    open_ai(cx, &s);
    assert_eq!(
        label_of(cx, s.win, "settings-ai-reset-at").as_deref(),
        Some("Never reset")
    );
    let now = || {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64
    };
    // Reset sits below the fold; bring it into view so it can be clicked.
    cx.update_window(s.win, |_, w, cx| {
        w.render_frame(cx);
        w.scroll(
            "settings-body",
            ScrollDelta::Pixels(point(px(0.), px(-4000.))),
            cx,
        )
    })
    .unwrap();
    let before = now();
    click_id(cx, s.win, "settings-ai-reset");
    let after = now();
    let at = mine(&s)["reset_at"].as_u64().unwrap();
    assert!(
        (before..=after).contains(&at),
        "{before} <= {at} <= {after}"
    );
    assert!(
        label_of(cx, s.win, "settings-ai-reset-at").is_some_and(|l| l.starts_with("Last reset "))
    );
    assert!(present(cx, s.win, "settings-dialog"), "no confirmation");
}
