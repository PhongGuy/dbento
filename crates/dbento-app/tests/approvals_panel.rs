//! The approvals panel: pending requests, this session's decisions and their outcome, the MCP command.
use crate::support;
use std::cell::Cell;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::{Duration, SystemTime};

use crate::support::{Started, answer_id, click_id, label_of, present, started};
use dbento_app::app::AppPaths;
use dbento_app::approvals::{
    APPIMAGE_HINT, APPROVAL_POLL, CliPath, Quoting, cli_hint, connect_command, connect_command_with,
};
use dbento_app::approvals_panel::{ApprovalsPanel, Decided, Outcome};
use dbento_core::{
    ApprovalRequest, ApprovalStore, Claim, Decision, GrantState, RunOutcome, RunTicket, Writes,
};
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{AppContext as _, ScrollDelta, TestAppContext, point, px};

const TOML: &str = "dbento = 1\n[connections.calm]\nengine = \"sqlite\"\npath = \"c.db\"\n";
const SQL: &str = "INSERT INTO t VALUES (1)";

fn store(s: &Started) -> ApprovalStore {
    ApprovalStore::open(&AppPaths::in_dir(s.files.path()).approvals).unwrap()
}
fn file(s: &Started, age_s: u64) -> ApprovalRequest {
    let r = ApprovalRequest::new(
        s.dir.path(),
        "calm",
        crate::support::approval_target(s.dir.path(), "calm"),
        SQL,
        Writes::Yes,
        vec![],
    )
    .with_time(SystemTime::now() - Duration::from_secs(age_s));
    store(s).request(&r).unwrap();
    r
}
fn tick(cx: &mut TestAppContext) {
    cx.executor().advance_clock(APPROVAL_POLL);
    cx.run_until_parked();
}
fn decided(cx: &mut TestAppContext, s: &Started) -> Option<String> {
    label_of(cx, s.win, ("approvals-decided", 0usize))
}

#[test]
fn the_command_quotes_only_a_path_that_needs_it() {
    let bare = CliPath::Bare;
    assert_eq!(
        connect_command_with(&bare, Path::new("/home/a/shop"), Quoting::Posix),
        "dbento --workspace /home/a/shop mcp"
    );
    assert_eq!(
        connect_command_with(&bare, Path::new("/home/a/my shop"), Quoting::Posix),
        "dbento --workspace '/home/a/my shop' mcp"
    );
    assert_eq!(
        connect_command_with(&bare, Path::new("/tmp/it's"), Quoting::Posix),
        "dbento --workspace '/tmp/it'\\''s' mcp"
    );
}

#[cfg(unix)]
#[test]
fn the_native_command_is_posix_on_unix() {
    assert_eq!(
        connect_command(&CliPath::Bare, Path::new("/home/a/my shop")),
        "dbento --workspace '/home/a/my shop' mcp"
    );
}

#[test]
fn a_bundled_cli_is_named_by_its_absolute_path() {
    let cli = CliPath::Absolute("/opt/dbento/bin/dbento".into());
    assert_eq!(
        connect_command_with(&cli, Path::new("/home/a/shop"), Quoting::Posix),
        "/opt/dbento/bin/dbento --workspace /home/a/shop mcp"
    );
    let spaced = CliPath::Absolute("/opt/my apps/dbento".into());
    assert_eq!(
        connect_command_with(&spaced, Path::new("/home/a/shop"), Quoting::Posix),
        "'/opt/my apps/dbento' --workspace /home/a/shop mcp"
    );
}

#[test]
fn inside_an_appimage_the_command_stays_bare_with_a_hint() {
    assert_eq!(
        connect_command_with(
            &CliPath::AppImage,
            Path::new("/home/a/shop"),
            Quoting::Posix
        ),
        "dbento --workspace /home/a/shop mcp"
    );
    assert_eq!(cli_hint(&CliPath::AppImage), Some(APPIMAGE_HINT));
    assert_eq!(cli_hint(&CliPath::Bare), None);
    assert_eq!(cli_hint(&CliPath::Absolute("/x/dbento".into())), None);
}

#[test]
fn windows_double_quotes_a_path_with_a_space() {
    let cli = CliPath::Absolute(r"C:\Program Files\Dbento\dbento.exe".into());
    assert_eq!(
        connect_command_with(&cli, Path::new(r"C:\Users\a\my shop"), Quoting::Windows),
        r#""C:\Program Files\Dbento\dbento.exe" --workspace "C:\Users\a\my shop" mcp"#
    );
    assert_eq!(
        connect_command_with(
            &CliPath::Bare,
            Path::new(r"C:\Users\a\shop"),
            Quoting::Windows
        ),
        r"dbento --workspace C:\Users\a\shop mcp"
    );
}

fn env_of(pairs: &'static [(&'static str, &'static str)]) -> impl Fn(&str) -> Option<String> {
    move |k| {
        pairs
            .iter()
            .find(|(n, _)| *n == k)
            .map(|(_, v)| (*v).to_owned())
    }
}

/// A temp dir holding `dbento-app` and, when `cli`, a sibling `dbento`; returns it and the app's path.
fn install(cli: bool) -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let suffix = std::env::consts::EXE_SUFFIX;
    let exe = dir.path().join(format!("dbento-app{suffix}"));
    std::fs::write(&exe, b"app").unwrap();
    if cli {
        std::fs::write(dir.path().join(format!("dbento{suffix}")), b"cli").unwrap();
    }
    (dir, exe)
}

#[test]
fn a_sibling_cli_resolves_to_its_absolute_path() {
    let (dir, exe) = install(true);
    let want = dir
        .path()
        .join(format!("dbento{}", std::env::consts::EXE_SUFFIX));
    assert_eq!(
        CliPath::resolve(Some(exe.as_path()), &env_of(&[])),
        CliPath::Absolute(want)
    );
}

#[test]
fn an_appimage_wins_over_a_sibling_cli() {
    let (_dir, exe) = install(true);
    let env = env_of(&[("APPIMAGE", "/home/a/Dbento.AppImage")]);
    assert_eq!(
        CliPath::resolve(Some(exe.as_path()), &env),
        CliPath::AppImage
    );
    let empty = env_of(&[("APPIMAGE", "")]);
    assert!(matches!(
        CliPath::resolve(Some(exe.as_path()), &empty),
        CliPath::Absolute(_)
    ));
}

#[test]
fn no_sibling_no_exe_or_a_relative_exe_is_bare() {
    let (_dir, exe) = install(false);
    assert_eq!(
        CliPath::resolve(Some(exe.as_path()), &env_of(&[])),
        CliPath::Bare
    );
    assert_eq!(CliPath::resolve(None, &env_of(&[])), CliPath::Bare);
    assert_eq!(
        CliPath::resolve(Some(Path::new("dbento-app")), &env_of(&[])),
        CliPath::Bare
    );
}

#[test]
fn a_directory_named_dbento_is_not_the_cli() {
    let (dir, exe) = install(false);
    std::fs::create_dir(
        dir.path()
            .join(format!("dbento{}", std::env::consts::EXE_SUFFIX)),
    )
    .unwrap();
    assert_eq!(
        CliPath::resolve(Some(exe.as_path()), &env_of(&[])),
        CliPath::Bare
    );
}

/// A bare panel window naming `cli`, showing the command for `/home/a/shop`.
fn panel(cx: &mut TestAppContext, cli: CliPath) -> gpui_kit::AnyWindowHandle {
    support::init(cx);
    let win = cx.add_window(|_, cx| ApprovalsPanel::with_cli(cli, cx));
    win.update(cx, |p, _, cx| {
        p.set(Vec::new(), Vec::new(), Some("/home/a/shop".into()), cx)
    })
    .unwrap();
    win.into()
}

#[test]
fn each_decision_has_its_own_outcome() {
    assert_eq!(
        Outcome::of(Decision::Approve),
        Some(Outcome::Granted(GrantState::Waiting))
    );
    assert_eq!(Outcome::of(Decision::Deny), Some(Outcome::Denied));
}

#[gpui_kit::test]
fn setting_the_same_lists_again_does_not_redraw_the_panel(cx: &mut TestAppContext) {
    support::init(cx);
    let win = cx.add_window(|_, cx| ApprovalsPanel::with_cli(CliPath::Bare, cx));
    let panel = win.update(cx, |_, _, cx| cx.entity()).unwrap();
    let redraws = Rc::new(Cell::new(0));
    let seen = Rc::clone(&redraws);
    cx.update(|cx| {
        cx.observe(&panel, move |_, _| seen.set(seen.get() + 1))
            .detach()
    });
    let r = ApprovalRequest::new(
        Path::new("/w"),
        "calm",
        crate::support::approval_target(Path::new("/w"), "calm"),
        SQL,
        Writes::Yes,
        vec![],
    );
    let set = |cx: &mut TestAppContext| {
        let decided = vec![Decided::new(r.clone(), Outcome::Denied)];
        win.update(cx, |p, _, cx| {
            p.set(vec![r.clone()], decided, Some("/w".into()), cx)
        })
        .unwrap();
        cx.run_until_parked();
    };
    set(cx);
    assert_eq!(redraws.get(), 1);
    set(cx);
    assert_eq!(redraws.get(), 1, "unchanged lists must not notify");
}

#[gpui_kit::test]
fn the_panel_shows_the_appimage_hint_under_a_bare_command(cx: &mut TestAppContext) {
    let win = panel(cx, CliPath::AppImage);
    assert_eq!(
        label_of(cx, win, "approvals-connect").as_deref(),
        Some("dbento --workspace /home/a/shop mcp")
    );
    assert_eq!(
        label_of(cx, win, "approvals-connect-hint").as_deref(),
        Some(APPIMAGE_HINT)
    );
}

#[cfg(unix)]
#[gpui_kit::test]
fn the_panel_names_a_bundled_cli_without_a_hint(cx: &mut TestAppContext) {
    let win = panel(cx, CliPath::Absolute("/opt/dbento/bin/dbento".into()));
    assert_eq!(
        label_of(cx, win, "approvals-connect").as_deref(),
        Some("/opt/dbento/bin/dbento --workspace /home/a/shop mcp")
    );
    assert!(!present(cx, win, "approvals-connect-hint"));
}
#[gpui_kit::test]
fn the_robot_opens_the_panel_in_the_shared_dock(cx: &mut TestAppContext) {
    let s = started(cx, TOML);
    assert!(!present(cx, s.win, "approvals-panel"));
    click_id(cx, s.win, "rail-approvals");
    assert!(present(cx, s.win, "approvals-panel"));
    assert!(s.shell.read_with(cx, |sh, _| sh.approvals_open()));
    click_id(cx, s.win, "history-toggle");
    assert!(
        !present(cx, s.win, "approvals-panel"),
        "the dock holds one panel"
    );
    click_id(cx, s.win, "rail-approvals");
    click_id(cx, s.win, "rail-approvals");
    assert!(!present(cx, s.win, "approvals-panel"));
}

#[gpui_kit::test]
fn the_panel_lists_pending_requests(cx: &mut TestAppContext) {
    let s = started(cx, TOML);
    click_id(cx, s.win, "rail-approvals");
    file(&s, 1);
    tick(cx);
    assert_eq!(
        label_of(cx, s.win, ("approvals-pending", 0usize)).as_deref(),
        Some("calm \u{B7} c.db \u{B7} INSERT INTO t VALUES (1)")
    );
}

#[gpui_kit::test]
fn an_approval_waits_then_reads_ran_once_the_ai_retries(cx: &mut TestAppContext) {
    let s = started(cx, TOML);
    click_id(cx, s.win, "rail-approvals");
    let r = file(&s, 1);
    tick(cx);
    answer_id(cx, s.win, "approval-approve");
    tick(cx);
    assert!(!present(cx, s.win, ("approvals-pending", 0usize)));
    assert_eq!(
        decided(cx, &s).as_deref(),
        Some("calm \u{B7} c.db \u{B7} INSERT INTO t VALUES (1) \u{B7} waiting for the AI")
    );
    let ticket = claim(&s, &r);
    store(&s).record_run(&ticket, RunOutcome::Ran).unwrap();
    tick(cx);
    assert_eq!(
        decided(cx, &s).as_deref(),
        Some("calm \u{B7} c.db \u{B7} INSERT INTO t VALUES (1) \u{B7} ran")
    );
}

// Files a request, approves it in the panel and returns it, its grant still waiting.
fn approved(cx: &mut TestAppContext, s: &Started) -> ApprovalRequest {
    click_id(cx, s.win, "rail-approvals");
    let r = file(s, 1);
    tick(cx);
    answer_id(cx, s.win, "approval-approve");
    tick(cx);
    r
}

// Takes the grant as the MCP server does, returning the ticket that records its outcome.
fn claim(s: &Started, r: &ApprovalRequest) -> RunTicket {
    let (claim, _, ticket) = store(s).claim_run(r.id()).unwrap();
    assert_eq!(
        claim,
        Claim::Granted,
        "the approved grant is there to claim"
    );
    ticket.expect("a granted claim carries a ticket")
}

fn reads(cx: &mut TestAppContext, s: &Started, word: &str) {
    let want = format!("calm \u{B7} c.db \u{B7} INSERT INTO t VALUES (1) \u{B7} {word}");
    assert_eq!(decided(cx, s), Some(want), "the decided row's outcome word");
}

#[gpui_kit::test]
fn each_recorded_outcome_has_its_own_word(cx: &mut TestAppContext) {
    for (outcome, word) in [
        (RunOutcome::Ran, "ran"),
        (RunOutcome::Failed, "failed"),
        (RunOutcome::NotRun, "not run (approval spent)"),
    ] {
        let s = started(cx, TOML);
        let r = approved(cx, &s);
        store(&s).record_run(&claim(&s, &r), outcome).unwrap();
        tick(cx);
        reads(cx, &s, word);
    }
}

#[gpui_kit::test]
fn a_claim_with_no_outcome_reads_started_then_its_outcome(cx: &mut TestAppContext) {
    let s = started(cx, TOML);
    let r = approved(cx, &s);
    let ticket = claim(&s, &r);
    tick(cx);
    reads(cx, &s, "started, no outcome yet");
    store(&s).record_run(&ticket, RunOutcome::Failed).unwrap();
    tick(cx);
    reads(cx, &s, "failed");
}

#[gpui_kit::test]
fn a_started_row_stays_started_once_its_marker_is_gone(cx: &mut TestAppContext) {
    let s = started(cx, TOML);
    let r = approved(cx, &s);
    claim(&s, &r);
    tick(cx);
    reads(cx, &s, "started, no outcome yet");
    let dir = AppPaths::in_dir(s.files.path()).approvals;
    std::fs::remove_file(dir.join("used").join(format!("{}.json", r.id()))).unwrap();
    tick(cx);
    tick(cx);
    reads(cx, &s, "started, no outcome yet");
}

#[gpui_kit::test]
fn a_denial_reads_denied(cx: &mut TestAppContext) {
    let s = started(cx, TOML);
    click_id(cx, s.win, "rail-approvals");
    file(&s, 1);
    tick(cx);
    answer_id(cx, s.win, "approval-deny");
    tick(cx);
    assert_eq!(
        decided(cx, &s).as_deref(),
        Some("calm \u{B7} c.db \u{B7} INSERT INTO t VALUES (1) \u{B7} denied")
    );
}

#[gpui_kit::test]
fn the_panel_offers_the_mcp_command_to_copy(cx: &mut TestAppContext) {
    let s = started(cx, TOML);
    click_id(cx, s.win, "rail-approvals");
    let ws = s
        .shell
        .read_with(cx, |sh, _| sh.workspace().unwrap().dir().to_path_buf());
    let want = connect_command(&CliPath::current(), &ws);
    assert_eq!(label_of(cx, s.win, "approvals-connect"), Some(want.clone()));
    click_id(cx, s.win, "approvals-copy");
    assert_eq!(cx.read_from_clipboard().and_then(|c| c.text()), Some(want));
}

#[gpui_kit::test]
fn an_expired_reading_waits_one_tick_for_the_marker(cx: &mut TestAppContext) {
    let s = started(cx, TOML);
    click_id(cx, s.win, "rail-approvals");
    let r = file(&s, 1);
    tick(cx);
    answer_id(cx, s.win, "approval-approve");
    tick(cx);
    // The server has taken the grant but not yet written its marker.
    let dir = AppPaths::in_dir(s.files.path()).approvals;
    std::fs::remove_file(dir.join("grants").join(format!("{}.json", r.id()))).unwrap();
    tick(cx);
    assert_eq!(
        decided(cx, &s).as_deref(),
        Some("calm \u{B7} c.db \u{B7} INSERT INTO t VALUES (1) \u{B7} waiting for the AI")
    );
    let ms = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap()
        .as_millis();
    let marker = format!(
        r#"{{"v":2,"id":"{}","at_ms":{ms},"outcome":"ran"}}"#,
        r.id()
    );
    std::fs::write(dir.join("used").join(format!("{}.json", r.id())), marker).unwrap();
    tick(cx);
    assert_eq!(
        decided(cx, &s).as_deref(),
        Some("calm \u{B7} c.db \u{B7} INSERT INTO t VALUES (1) \u{B7} ran")
    );
}

#[gpui_kit::test]
fn a_grant_gone_without_a_marker_reads_expired_on_the_second_tick(cx: &mut TestAppContext) {
    let s = started(cx, TOML);
    click_id(cx, s.win, "rail-approvals");
    let r = file(&s, 1);
    tick(cx);
    answer_id(cx, s.win, "approval-approve");
    tick(cx);
    let dir = AppPaths::in_dir(s.files.path()).approvals;
    std::fs::remove_file(dir.join("grants").join(format!("{}.json", r.id()))).unwrap();
    tick(cx);
    tick(cx);
    assert_eq!(
        decided(cx, &s).as_deref(),
        Some("calm \u{B7} c.db \u{B7} INSERT INTO t VALUES (1) \u{B7} expired")
    );
}

#[gpui_kit::test]
fn a_long_statement_never_hides_its_outcome(cx: &mut TestAppContext) {
    let s = started(cx, TOML);
    click_id(cx, s.win, "rail-approvals");
    let sql = "UPDATE products SET price = price * 1.1, name = upper(name) WHERE id = 3";
    let r = ApprovalRequest::new(
        s.dir.path(),
        "calm",
        crate::support::approval_target(s.dir.path(), "calm"),
        sql,
        Writes::Yes,
        vec![],
    );
    store(&s).request(&r).unwrap();
    tick(cx);
    answer_id(cx, s.win, "approval-approve");
    tick(cx);
    assert!(present(cx, s.win, ("approvals-decided", 0usize)));
    cx.update_window(s.win, |_, w, cx| {
        w.render_frame(cx);
        let panel = w.find("approvals-panel").bounds();
        let word = w.find(("approvals-decided-word", 0usize)).bounds();
        assert!(
            word.left() > panel.left() && word.right() <= panel.right(),
            "the outcome word sits inside the panel: {word:?} in {panel:?}"
        );
    })
    .unwrap();
}

#[gpui_kit::test]
fn the_mcp_command_follows_a_workspace_switch_at_once(cx: &mut TestAppContext) {
    let s = started(cx, TOML);
    click_id(cx, s.win, "rail-approvals");
    let other = tempfile::tempdir().unwrap();
    std::fs::write(other.path().join("dbento.toml"), "dbento = 1\n").unwrap();
    let dir = other.path().to_path_buf();
    cx.update_window(s.win, |_, w, cx| {
        s.shell.update(cx, |sh, cx| sh.switch_workspace(dir, w, cx))
    })
    .unwrap();
    // No poll tick passes, so only the switch itself can update the command.
    cx.run_until_parked();
    let ws = s
        .shell
        .read_with(cx, |sh, _| sh.workspace().unwrap().dir().to_path_buf());
    let want = connect_command(&CliPath::current(), &ws);
    assert_eq!(label_of(cx, s.win, "approvals-connect"), Some(want));
}

#[gpui_kit::test]
fn each_pending_row_shows_its_own_target(cx: &mut TestAppContext) {
    let s = started(cx, TOML);
    click_id(cx, s.win, "rail-approvals");
    file(&s, 2);
    std::fs::write(
        s.dir.path().join("dbento.toml"),
        TOML.replace("c.db", "d.db"),
    )
    .unwrap();
    file(&s, 1);
    tick(cx);
    assert_eq!(
        label_of(cx, s.win, ("approvals-pending", 0usize)).as_deref(),
        Some("calm \u{B7} c.db \u{B7} INSERT INTO t VALUES (1)")
    );
    assert_eq!(
        label_of(cx, s.win, ("approvals-pending", 1usize)).as_deref(),
        Some("calm \u{B7} d.db \u{B7} INSERT INTO t VALUES (1)")
    );
}

#[gpui_kit::test]
fn the_approvals_panel_is_titled_and_closes_from_its_own_x(cx: &mut TestAppContext) {
    let s = started(cx, TOML);
    click_id(cx, s.win, "rail-approvals");
    assert!(present(cx, s.win, "approvals-panel"));
    assert_eq!(
        label_of(cx, s.win, "approvals-title").map(|l| l.to_lowercase()),
        Some("approvals".to_owned())
    );
    click_id(cx, s.win, "approvals-close");
    assert!(!present(cx, s.win, "approvals-panel"));
    // The rail opens it again: the X closed the dock, it did not break it.
    click_id(cx, s.win, "rail-approvals");
    assert!(present(cx, s.win, "approvals-panel"));
}

#[gpui_kit::test]
fn a_section_title_wraps_in_a_narrow_panel(cx: &mut TestAppContext) {
    let win = panel(cx, CliPath::Bare);
    let mut at = |width: f32| {
        cx.simulate_window_resize(win, gpui_kit::size(px(width), px(600.)));
        cx.run_until_parked();
        cx.update_window(win, |_, w, cx| {
            w.render_frame(cx);
            ["approvals-section-connect", "approvals-connect"].map(|id| w.find(id).bounds())
        })
        .unwrap()
    };
    let ([wide, _], [narrow, below]) = (at(400.), at(94.));
    assert!(narrow.size.height > wide.size.height, "{narrow:?}");
    assert!(narrow.right() <= px(94.), "{narrow:?}");
    assert!(narrow.bottom() <= below.top(), "{narrow:?} over {below:?}");
}

#[gpui_kit::test]
fn the_title_and_its_x_stay_put_while_the_list_scrolls(cx: &mut TestAppContext) {
    let s = started(cx, TOML);
    cx.simulate_window_resize(s.win, gpui_kit::size(px(1280.), px(360.)));
    click_id(cx, s.win, "rail-approvals");
    for age in 1..=4 {
        file(&s, age);
        tick(cx);
        answer_id(cx, s.win, "approval-deny");
        tick(cx);
    }
    let at = |cx: &mut TestAppContext, id: &'static str| {
        cx.update_window(s.win, |_, w, cx| {
            w.render_frame(cx);
            w.find(id).bounds()
        })
        .unwrap()
    };
    let connect_before = at(cx, "approvals-connect");
    cx.update_window(s.win, |_, w, cx| {
        w.scroll(
            "approvals-panel",
            ScrollDelta::Pixels(point(px(0.), px(-400.))),
            cx,
        )
    })
    .unwrap();
    cx.run_until_parked();
    let connect_after = at(cx, "approvals-connect");
    assert!(
        connect_after.top() < connect_before.top(),
        "the list did not scroll: {connect_before:?} -> {connect_after:?}"
    );
    let panel = at(cx, "approvals-panel");
    let title = at(cx, "approvals-title");
    let close = at(cx, "approvals-close");
    assert!(
        (title.top() - panel.top()).abs() <= px(2.),
        "the title scrolled away: panel {panel:?}, title {title:?}"
    );
    assert!(
        close.top() >= panel.top() && close.bottom() <= title.bottom(),
        "the close X left the title row: title {title:?}, close {close:?}"
    );
}

#[gpui_kit::test]
fn a_pending_row_shows_hidden_characters_as_escapes(cx: &mut TestAppContext) {
    let s = started(cx, TOML);
    click_id(cx, s.win, "rail-approvals");
    let r = ApprovalRequest::new(
        s.dir.path(),
        "calm",
        crate::support::approval_target(s.dir.path(), "calm"),
        "DELETE FROM t \u{202E}-- x\nWHERE a = 1",
        Writes::Yes,
        vec![],
    );
    store(&s).request(&r).unwrap();
    tick(cx);
    assert_eq!(
        label_of(cx, s.win, ("approvals-pending", 0usize)).as_deref(),
        Some("calm \u{B7} c.db \u{B7} DELETE FROM t \\u{202e}-- x")
    );
}

#[gpui_kit::test]
fn a_pending_row_shows_hidden_characters_in_its_target_as_escapes(cx: &mut TestAppContext) {
    let s = started(cx, &TOML.replace("c.db", "c\u{202E}.db"));
    click_id(cx, s.win, "rail-approvals");
    file(&s, 1);
    tick(cx);
    assert_eq!(
        label_of(cx, s.win, ("approvals-pending", 0usize)).as_deref(),
        Some("calm \u{B7} c\\u{202e}.db \u{B7} INSERT INTO t VALUES (1)")
    );
}

#[gpui_kit::test]
fn a_request_closed_for_no_response_reads_no_response(cx: &mut TestAppContext) {
    support::init(cx);
    let win = cx.add_window(|_, cx| ApprovalsPanel::with_cli(CliPath::Bare, cx));
    let r = ApprovalRequest::new(
        Path::new("/w"),
        "calm",
        crate::support::approval_target(Path::new("/w"), "calm"),
        SQL,
        Writes::Yes,
        vec![],
    );
    win.update(cx, |p, _, cx| {
        p.set(
            Vec::new(),
            vec![Decided::new(r.clone(), Outcome::NoResponse)],
            None,
            cx,
        )
    })
    .unwrap();
    assert_eq!(
        label_of(cx, win.into(), ("approvals-decided", 0usize)).as_deref(),
        Some("calm \u{B7} u@nowhere:5432/x \u{B7} INSERT INTO t VALUES (1) \u{B7} no response")
    );
}

#[gpui_kit::test]
fn a_waiting_row_shows_the_time_left(cx: &mut TestAppContext) {
    let s = started(cx, TOML);
    click_id(cx, s.win, "rail-approvals");
    let r = file(&s, 1);
    let _guard = store(&s)
        .wait_start(r.id(), SystemTime::now() + Duration::from_secs(120))
        .unwrap();
    tick(cx);
    let row = label_of(cx, s.win, ("approvals-pending", 0usize)).expect("a pending row");
    let left = row
        .strip_prefix("calm \u{B7} c.db \u{B7} INSERT INTO t VALUES (1) \u{B7} AI waiting ")
        .unwrap_or_else(|| panic!("{row}"));
    assert!(left == "2:00" || left == "1:59", "{row}");
}

#[gpui_kit::test]
fn a_row_keeps_its_own_deadline_when_another_row_goes(cx: &mut TestAppContext) {
    let s = started(cx, TOML);
    click_id(cx, s.win, "rail-approvals");
    let waits = file(&s, 2);
    let plain = ApprovalRequest::new(
        s.dir.path(),
        "calm",
        crate::support::approval_target(s.dir.path(), "calm"),
        "INSERT INTO t VALUES (2)",
        Writes::Yes,
        vec![],
    )
    .with_time(SystemTime::now() - Duration::from_secs(1));
    store(&s).request(&plain).unwrap();
    let _guard = store(&s)
        .wait_start(waits.id(), SystemTime::now() + Duration::from_secs(120))
        .unwrap();
    tick(cx);
    let rows: Vec<String> = (0..2usize)
        .map(|i| label_of(cx, s.win, ("approvals-pending", i)).expect("two rows"))
        .collect();
    let waiting = rows
        .iter()
        .filter(|r| r.contains(" \u{B7} AI waiting "))
        .count();
    assert_eq!(waiting, 1, "{rows:?}");
    store(&s).decide(waits.id(), Decision::Approve).unwrap();
    tick(cx);
    assert_eq!(
        label_of(cx, s.win, ("approvals-pending", 0usize)).as_deref(),
        Some("calm \u{B7} c.db \u{B7} INSERT INTO t VALUES (2)"),
        "the remaining row shows no deadline of the row that went"
    );
}

#[gpui_kit::test]
fn a_row_names_the_connection_of_a_masked_target(cx: &mut TestAppContext) {
    let toml = "dbento = 1\n[connections.shop]\nengine = \"postgres\"\nhost = \"h\"\nuser = \"u\"\ndatabase = \"app:hunter2@h\"\n";
    let s = started(cx, toml);
    click_id(cx, s.win, "rail-approvals");
    let target = crate::support::approval_target(s.dir.path(), "shop");
    let r = ApprovalRequest::new(s.dir.path(), "shop", target, SQL, Writes::Yes, vec![]);
    store(&s).request(&r).unwrap();
    tick(cx);
    assert_eq!(
        label_of(cx, s.win, ("approvals-pending", 0usize)).as_deref(),
        Some(
            "shop \u{b7} u@h:5432/(withheld) (withheld: `database` of `shop` in dbento.toml) \u{b7} INSERT INTO t VALUES (1)"
        )
    );
}
