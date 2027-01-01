//! The approvals dialog: what it shows, what its buttons write, and that no key answers it.
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::support::{Started, answer_id, click_id, label_of, present, started, wait_real};
use dbento_app::app::AppPaths;
use dbento_app::approvals::{
    AGAIN_NOTE, ANSWER_HOLD, APPROVAL_POLL, CHANGED_NOTE, Countdown, Standing,
    answered_elsewhere_notice, approve_is_danger, approved_notice, class_label, countdown,
    countdown_line, denied_notice, headline, next_pending, pending_count, pending_requests,
    read_again, standing_after, too_late_notice,
};
use dbento_app::confirm::DIALOG_TOP;
use dbento_app::ssh_prompt::ask_ssh_prompt;
use dbento_app::ui::NoticeKind;
use dbento_core::{
    ApprovalRequest, ApprovalStore, Claim, Color, Decision, Engine, RunOutcome, Secret,
    SessionOptions, SshEnv, SshHome, StatePaths, Unguarded, Verdict, Withdraw, Workspace, Writes,
    connect,
};
use dbento_testkit::SSH_PASSWORD;
use gpui_kit::component::{ActiveTheme as _, WindowExt as _};
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{
    AppContext as _, Hsla, InputEvent as _, KeyDownEvent, KeyUpEvent, Keystroke, MouseButton,
    MouseDownEvent, MouseUpEvent, ParentElement as _, Pixels, PlatformInput, Point, TestAppContext,
    VisualTestContext, px,
};

// `lite` is production through its red tag; `calm` is untagged.
pub(crate) const TOML: &str = "dbento = 1\n[connections.lite]\nengine = \"sqlite\"\npath = \"l.db\"\ncolor = \"red\"\n\n[connections.calm]\nengine = \"sqlite\"\npath = \"c.db\"\n";

pub(crate) fn store(s: &Started) -> ApprovalStore {
    ApprovalStore::open(&AppPaths::in_dir(s.files.path()).approvals).unwrap()
}

/// Files a request for this workspace, `age_s` seconds old.
pub(crate) fn file(
    s: &Started,
    conn: &str,
    sql: &str,
    unguarded: Vec<Unguarded>,
    age_s: u64,
) -> ApprovalRequest {
    let r = ApprovalRequest::new(
        s.dir.path(),
        conn,
        crate::support::approval_target(s.dir.path(), conn),
        sql,
        Writes::Yes,
        unguarded,
    )
    .with_time(SystemTime::now() - Duration::from_secs(age_s));
    store(s).request(&r).unwrap();
    r
}

pub(crate) fn tick(cx: &mut TestAppContext) {
    cx.executor().advance_clock(APPROVAL_POLL);
    cx.run_until_parked();
}

#[gpui_kit::test]
fn a_filed_request_opens_the_dialog_with_what_it_will_run(cx: &mut TestAppContext) {
    let s = started(cx, TOML);
    assert!(!present(cx, s.win, "approval-dialog"));
    file(
        &s,
        "lite",
        "DELETE FROM t",
        vec![Unguarded::DeleteWithoutWhere],
        1,
    );
    tick(cx);
    assert!(present(cx, s.win, "approval-dialog"));
    assert_eq!(
        label_of(cx, s.win, "approval-sql").as_deref(),
        Some("DELETE FROM t")
    );
    assert_eq!(
        label_of(cx, s.win, "approval-connection").as_deref(),
        Some("lite \u{B7} DELETE")
    );
    assert_eq!(
        label_of(cx, s.win, "approval-class").as_deref(),
        Some("DELETE without WHERE")
    );
    assert!(present(cx, s.win, "approval-production"));
    let ws = s
        .dir
        .path()
        .file_name()
        .unwrap()
        .to_string_lossy()
        .into_owned();
    assert_eq!(label_of(cx, s.win, "approval-workspace"), Some(ws));
}

#[gpui_kit::test]
fn approve_writes_a_grant_and_closes(cx: &mut TestAppContext) {
    let s = started(cx, TOML);
    let r = file(&s, "calm", "INSERT INTO t VALUES (1)", vec![], 1);
    tick(cx);
    assert!(
        !present(cx, s.win, "approval-production"),
        "calm is not production"
    );
    answer_id(cx, s.win, "approval-approve");
    assert!(!present(cx, s.win, "approval-dialog"));
    assert!(store(&s).pending().is_empty());
    assert_eq!(store(&s).claim(r.id()).unwrap(), Claim::Granted);
}

#[gpui_kit::test]
fn deny_writes_a_denial_and_closes(cx: &mut TestAppContext) {
    let s = started(cx, TOML);
    let r = file(&s, "calm", "INSERT INTO t VALUES (1)", vec![], 1);
    tick(cx);
    answer_id(cx, s.win, "approval-deny");
    assert!(!present(cx, s.win, "approval-dialog"));
    assert_eq!(store(&s).claim(r.id()).unwrap(), Claim::Denied);
}

#[gpui_kit::test]
fn deny_sends_the_typed_reason_with_the_denial(cx: &mut TestAppContext) {
    let s = started(cx, TOML);
    let r = file(&s, "calm", "INSERT INTO t VALUES (1)", vec![], 1);
    tick(cx);
    assert!(present(cx, s.win, "approval-reason"));
    click_id(cx, s.win, "approval-reason");
    cx.update_window(s.win, |_, w, cx| w.input("use the staging table", cx))
        .unwrap();
    cx.run_until_parked();
    // Enter in the reason field answers nothing; only the buttons do.
    cx.update_window(s.win, |_, w, cx| w.press("enter", cx))
        .unwrap();
    cx.run_until_parked();
    assert!(
        present(cx, s.win, "approval-dialog"),
        "enter closed the dialog"
    );
    answer_id(cx, s.win, "approval-deny");
    assert!(!present(cx, s.win, "approval-dialog"));
    assert_eq!(
        store(&s).claim_with_reason(r.id()).unwrap(),
        (Claim::Denied, Some("use the staging table".to_owned()))
    );
}

#[gpui_kit::test]
fn approve_ignores_a_typed_reason(cx: &mut TestAppContext) {
    let s = started(cx, TOML);
    let r = file(&s, "calm", "INSERT INTO t VALUES (1)", vec![], 1);
    tick(cx);
    click_id(cx, s.win, "approval-reason");
    cx.update_window(s.win, |_, w, cx| w.input("changed my mind", cx))
        .unwrap();
    cx.run_until_parked();
    answer_id(cx, s.win, "approval-approve");
    assert_eq!(
        store(&s).claim_with_reason(r.id()).unwrap(),
        (Claim::Granted, None)
    );
}

#[gpui_kit::test]
fn enter_escape_and_space_answer_nothing(cx: &mut TestAppContext) {
    let s = started(cx, TOML);
    let r = file(&s, "calm", "INSERT INTO t VALUES (1)", vec![], 1);
    tick(cx);
    // The keys must reach the dialog for their silence to mean anything.
    let focused = cx
        .update_window(s.win, |_, w, cx| {
            w.render_frame(cx);
            w.find("approval-dialog").focused()
        })
        .unwrap();
    assert_eq!(focused, Some(true), "focus is not inside the dialog");
    for key in ["enter", "escape", "space"] {
        cx.update_window(s.win, |_, w, cx| w.press(key, cx))
            .unwrap();
        assert!(
            present(cx, s.win, "approval-dialog"),
            "{key} closed the dialog"
        );
    }
    assert_eq!(store(&s).pending().len(), 1);
    assert_eq!(store(&s).claim(r.id()).unwrap(), Claim::None);
}

#[gpui_kit::test]
fn requests_queue_oldest_first_and_show_one_at_a_time(cx: &mut TestAppContext) {
    let s = started(cx, TOML);
    let older = file(&s, "calm", "INSERT INTO t VALUES (1)", vec![], 20);
    let newer = file(&s, "calm", "INSERT INTO t VALUES (2)", vec![], 10);
    tick(cx);
    assert_eq!(
        label_of(cx, s.win, "approval-sql").as_deref(),
        Some("INSERT INTO t VALUES (1)")
    );
    answer_id(cx, s.win, "approval-approve");
    tick(cx);
    assert_eq!(
        label_of(cx, s.win, "approval-sql").as_deref(),
        Some("INSERT INTO t VALUES (2)")
    );
    answer_id(cx, s.win, "approval-deny");
    assert_eq!(store(&s).claim(older.id()).unwrap(), Claim::Granted);
    assert_eq!(store(&s).claim(newer.id()).unwrap(), Claim::Denied);
}

#[gpui_kit::test]
fn a_request_for_another_workspace_shows_its_folder_name(cx: &mut TestAppContext) {
    let s = started(cx, TOML);
    let elsewhere = tempfile::tempdir().unwrap();
    std::fs::write(
        elsewhere.path().join("dbento.toml"),
        "dbento = 1\n[connections.far]\nengine = \"sqlite\"\npath = \"f.db\"\n",
    )
    .unwrap();
    let r = ApprovalRequest::new(
        elsewhere.path(),
        "far",
        crate::support::approval_target(elsewhere.path(), "far"),
        "DROP TABLE x",
        Writes::Yes,
        vec![],
    );
    store(&s).request(&r).unwrap();
    tick(cx);
    assert_eq!(
        label_of(cx, s.win, "approval-workspace"),
        Some(
            elsewhere
                .path()
                .file_name()
                .unwrap()
                .to_string_lossy()
                .into_owned()
        )
    );
    assert_eq!(
        label_of(cx, s.win, "approval-connection").as_deref(),
        Some("far \u{B7} DROP")
    );
    assert!(!present(cx, s.win, "approval-production"));
}

#[test]
fn class_labels_name_only_what_needs_a_second_look() {
    use Unguarded::{DeleteWithoutWhere, Drop, Truncate, UpdateWithoutWhere};
    assert_eq!(class_label(Writes::Yes, &[]), None);
    assert_eq!(
        class_label(Writes::No, &[]),
        None,
        "a read is not an unparsed write"
    );
    assert_eq!(
        class_label(Writes::Unknown, &[]).as_deref(),
        Some("may write (not parsed)")
    );
    assert_eq!(
        class_label(Writes::Yes, &[UpdateWithoutWhere, DeleteWithoutWhere]).as_deref(),
        Some("UPDATE without WHERE \u{B7} DELETE without WHERE")
    );
    assert_eq!(
        class_label(Writes::Yes, &[Drop, Truncate]).as_deref(),
        Some("DROP \u{B7} TRUNCATE")
    );
    assert_eq!(
        class_label(Writes::Unknown, &[Drop]).as_deref(),
        Some("may write (not parsed) \u{B7} DROP")
    );
}

/// The headline for `sql`, a write on `engine`.
fn headline_of(connection: &str, engine: Option<Engine>, sql: &str) -> String {
    let ws = std::path::Path::new("/nowhere");
    let target = crate::support::approval_target(ws, connection);
    let r = ApprovalRequest::new(ws, connection, target, sql, Writes::Yes, vec![]);
    headline(connection, engine, &r)
}

#[test]
fn headlines_lead_with_the_connection_and_the_statement() {
    let pg = Some(Engine::Postgres);
    assert_eq!(
        headline_of("shop", pg, "UPDATE t SET x = 1"),
        "shop \u{B7} UPDATE"
    );
    assert_eq!(
        headline_of("shop", pg, "-- why\n  delete from t"),
        "shop \u{B7} DELETE"
    );
    assert_eq!(headline_of("shop", pg, "  "), "shop \u{B7} statement");
    assert_eq!(
        headline_of("shop", None, "UPDATE t SET x = 1"),
        "shop \u{B7} statement",
        "nobody knows how an unknown engine reads it"
    );
}

#[test]
fn approve_is_red_only_for_production_or_unguarded_writes() {
    assert!(!approve_is_danger(false, &[]));
    assert!(approve_is_danger(true, &[]));
    assert!(approve_is_danger(false, &[Unguarded::Truncate]));
}

#[test]
fn the_approved_notice_says_what_to_do_next() {
    assert_eq!(
        approved_notice(Standing::Same).text.to_string(),
        "Approved. A waiting AI call runs it now; otherwise ask your AI to retry the same call."
    );
}

const CHANGED_SINCE: &str = ", but the connection has changed since the AI asked, and the approval does not cover it as it is now. The AI has to ask again.";
const GONE_SINCE: &str = ", but the connection cannot be found or its workspace cannot be opened, so the AI cannot run this now.";
const LOCKED_SINCE: &str = ", but the connection is read-only now, so the AI cannot write to it.";
const ONLY_A_SESSION: &str = ". A waiting AI call runs it only if the connection still reaches the target you approved. If no call is waiting, ask your AI to retry the same call.";

#[test]
fn both_approved_notices_say_where_the_connection_stands() {
    for (standing, rest, kind) in [
        (Standing::Changed, CHANGED_SINCE, NoticeKind::Warning),
        (Standing::Gone, GONE_SINCE, NoticeKind::Warning),
        (Standing::ReadOnly, LOCKED_SINCE, NoticeKind::Warning),
        (Standing::NeedsSession, ONLY_A_SESSION, NoticeKind::Success),
    ] {
        let here = approved_notice(standing);
        assert_eq!((here.text, here.kind), (format!("Approved{rest}"), kind));
        let there = answered_elsewhere_notice(Verdict::Approved, standing);
        let text = format!("Already approved in another window{rest}");
        assert_eq!((there.text, there.kind), (text, kind));
        assert_eq!(
            answered_elsewhere_notice(Verdict::Denied, standing).text,
            DENIED_ELSEWHERE,
            "a denial says nothing about the connection"
        );
    }
}

#[tokio::test]
async fn a_read_that_hangs_or_fails_keeps_the_last_standing() {
    use std::future::{pending, ready};
    let hung = standing_after(pending(), ready(()), Standing::Changed).await;
    assert_eq!(hung, Standing::Changed, "the cap ends a hung read");
    let failed = standing_after(ready(None), pending(), Standing::Gone).await;
    assert_eq!(failed, Standing::Gone, "a failed read tells nothing new");
    let ws = tempfile::tempdir().unwrap();
    let read = shown_for(ws.path(), "pg");
    let fresh = standing_after(ready(Some(read)), pending(), Standing::Same).await;
    assert_eq!(fresh, Standing::Gone, "a fresh reading decides");
}

#[gpui_kit::test]
fn approving_shows_what_to_do_next(cx: &mut TestAppContext) {
    let s = started(cx, TOML);
    file(&s, "calm", "INSERT INTO t VALUES (1)", vec![], 1);
    tick(cx);
    assert!(!present(cx, s.win, "notice"));
    answer_id(cx, s.win, "approval-approve");
    wait_real(cx, "the approved notice", |cx| {
        label_of(cx, s.win, "notice").as_deref()
            == Some(
                "Approved. A waiting AI call runs it now; otherwise ask your AI to retry the same call.",
            )
    });
}

#[test]
fn the_denied_notice_says_what_the_ai_will_see() {
    assert_eq!(
        denied_notice(true).text.to_string(),
        "Denied. Your AI gets your reason now, or on its next try."
    );
    assert_eq!(
        denied_notice(false).text.to_string(),
        "Denied. Your AI is told no now, or on its next try."
    );
    assert_eq!(denied_notice(true).kind, NoticeKind::Info);
    assert_eq!(denied_notice(false).kind, NoticeKind::Info);
}

#[gpui_kit::test]
fn denying_without_a_reason_says_the_ai_is_told_no(cx: &mut TestAppContext) {
    let s = started(cx, TOML);
    let r = file(&s, "calm", "INSERT INTO t VALUES (1)", vec![], 1);
    tick(cx);
    assert!(!present(cx, s.win, "notice"));
    answer_id(cx, s.win, "approval-deny");
    wait_real(cx, "the denied notice", |cx| {
        label_of(cx, s.win, "notice").as_deref()
            == Some("Denied. Your AI is told no now, or on its next try.")
    });
    assert_eq!(store(&s).claim(r.id()).unwrap(), Claim::Denied);
}

#[gpui_kit::test]
fn denying_with_a_reason_says_the_ai_sees_it(cx: &mut TestAppContext) {
    let s = started(cx, TOML);
    file(&s, "calm", "INSERT INTO t VALUES (1)", vec![], 1);
    tick(cx);
    click_id(cx, s.win, "approval-reason");
    cx.update_window(s.win, |_, w, cx| w.input("use staging", cx))
        .unwrap();
    cx.run_until_parked();
    answer_id(cx, s.win, "approval-deny");
    wait_real(cx, "the denied notice", |cx| {
        label_of(cx, s.win, "notice").as_deref()
            == Some("Denied. Your AI gets your reason now, or on its next try.")
    });
}

#[gpui_kit::test]
fn a_blank_reason_counts_as_none_in_the_denied_notice(cx: &mut TestAppContext) {
    let s = started(cx, TOML);
    file(&s, "calm", "INSERT INTO t VALUES (1)", vec![], 1);
    tick(cx);
    click_id(cx, s.win, "approval-reason");
    cx.update_window(s.win, |_, w, cx| w.input("   ", cx))
        .unwrap();
    cx.run_until_parked();
    answer_id(cx, s.win, "approval-deny");
    wait_real(cx, "the denied notice", |cx| {
        label_of(cx, s.win, "notice").as_deref()
            == Some("Denied. Your AI is told no now, or on its next try.")
    });
}

#[gpui_kit::test]
fn a_backdrop_click_answers_nothing(cx: &mut TestAppContext) {
    let s = started(cx, TOML);
    // Control: the same point closes an ordinary dialog, so it is backdrop, not the surface.
    let spot = px(8.);
    let below_title = px(200.);
    cx.update_window(s.win, |_, w, cx| {
        w.open_dialog(cx, |d, _, _| d.title("Plain").child("body"));
    })
    .unwrap();
    cx.run_until_parked();
    cx.update_window(s.win, |_, w, cx| {
        w.click_at("dialog", gpui_kit::point(spot, below_title), cx)
    })
    .unwrap();
    cx.run_until_parked();
    let plain_open = cx
        .update_window(s.win, |_, w, cx| w.has_active_dialog(cx))
        .unwrap();
    assert!(
        !plain_open,
        "the control click did not land on the backdrop"
    );

    let r = file(&s, "calm", "INSERT INTO t VALUES (1)", vec![], 1);
    tick(cx);
    assert!(present(cx, s.win, "approval-dialog"));
    // Guard: the click must miss the approval surface, or this half passes without testing anything.
    cx.update_window(s.win, |_, w, cx| {
        w.render_frame(cx);
        let surface = w.find("approval-dialog").bounds();
        assert!(
            surface.left() > spot + px(32.),
            "the approval surface covers the backdrop click point: {surface:?}"
        );
    })
    .unwrap();
    cx.update_window(s.win, |_, w, cx| {
        w.click_at("dialog", gpui_kit::point(spot, below_title), cx)
    })
    .unwrap();
    cx.run_until_parked();
    tick(cx);
    assert!(
        present(cx, s.win, "approval-dialog"),
        "a backdrop click closed it"
    );
    assert_eq!(store(&s).claim(r.id()).unwrap(), Claim::None);
    assert_eq!(store(&s).pending().len(), 1);
}

#[gpui_kit::test]
fn several_waiting_requests_show_one_of_n(cx: &mut TestAppContext) {
    let s = started(cx, TOML);
    file(&s, "calm", "INSERT INTO t VALUES (1)", vec![], 1);
    tick(cx);
    assert!(
        !present(cx, s.win, "approval-queue"),
        "a lone request has no count"
    );
    answer_id(cx, s.win, "approval-deny");
    file(&s, "calm", "INSERT INTO t VALUES (2)", vec![], 3);
    file(&s, "calm", "INSERT INTO t VALUES (3)", vec![], 2);
    tick(cx);
    assert_eq!(
        label_of(cx, s.win, "approval-queue").as_deref(),
        Some("1 of 2")
    );
}

#[gpui_kit::test]
fn an_answer_opens_the_next_request_at_once(cx: &mut TestAppContext) {
    let s = started(cx, TOML);
    file(&s, "calm", "INSERT INTO t VALUES (1)", vec![], 3);
    file(&s, "calm", "INSERT INTO t VALUES (2)", vec![], 2);
    file(&s, "calm", "INSERT INTO t VALUES (3)", vec![], 1);
    tick(cx);
    answer_id(cx, s.win, "approval-approve");
    // No poll interval passes: the queue moves on as soon as the answer is recorded.
    cx.run_until_parked();
    assert_eq!(
        label_of(cx, s.win, "approval-sql").as_deref(),
        Some("INSERT INTO t VALUES (2)")
    );
    answer_id(cx, s.win, "approval-deny");
    cx.run_until_parked();
    assert_eq!(
        label_of(cx, s.win, "approval-sql").as_deref(),
        Some("INSERT INTO t VALUES (3)")
    );
}

#[gpui_kit::test]
fn the_count_follows_the_badge_while_the_dialog_waits(cx: &mut TestAppContext) {
    let s = started(cx, TOML);
    file(&s, "calm", "INSERT INTO t VALUES (1)", vec![], 3);
    tick(cx);
    assert!(!present(cx, s.win, "approval-queue"));
    file(&s, "calm", "INSERT INTO t VALUES (2)", vec![], 2);
    file(&s, "calm", "INSERT INTO t VALUES (3)", vec![], 1);
    tick(cx);
    assert_eq!(
        label_of(cx, s.win, "rail-approvals-badge").as_deref(),
        Some("3")
    );
    assert_eq!(
        label_of(cx, s.win, "approval-queue").as_deref(),
        Some("1 of 3")
    );
    answer_id(cx, s.win, "approval-approve");
    cx.run_until_parked();
    assert_eq!(
        label_of(cx, s.win, "rail-approvals-badge").as_deref(),
        Some("2")
    );
    assert_eq!(
        label_of(cx, s.win, "approval-queue").as_deref(),
        Some("1 of 2")
    );
    answer_id(cx, s.win, "approval-deny");
    cx.run_until_parked();
    assert_eq!(
        label_of(cx, s.win, "rail-approvals-badge").as_deref(),
        Some("1")
    );
    assert!(
        !present(cx, s.win, "approval-queue"),
        "a lone request has no count"
    );
}

#[test]
fn pending_count_counts_live_requests() {
    let dir = tempfile::tempdir().unwrap();
    assert_eq!(pending_count(dir.path()), 0);
    let store = ApprovalStore::open(dir.path()).unwrap();
    for sql in ["INSERT INTO t VALUES (1)", "INSERT INTO t VALUES (2)"] {
        let r = ApprovalRequest::new(
            dir.path(),
            "calm",
            crate::support::approval_target(dir.path(), "calm"),
            sql,
            Writes::Yes,
            vec![],
        );
        store.request(&r).unwrap();
    }
    assert_eq!(pending_count(dir.path()), 2);
}

#[gpui_kit::test]
fn the_dialog_sits_under_the_toolbar_like_the_confirm_dialog(cx: &mut TestAppContext) {
    let s = started(cx, TOML);
    cx.simulate_window_resize(s.win, gpui_kit::size(px(1280.), px(800.)));
    file(
        &s,
        "lite",
        "DELETE FROM t",
        vec![Unguarded::DeleteWithoutWhere],
        1,
    );
    tick(cx);
    assert!(present(cx, s.win, "approval-dialog"));
    cx.update_window(s.win, |_, w, cx| {
        w.render_frame(cx);
        let surface = w.find("approval-dialog").bounds();
        let approve = w.find("approval-approve").bounds();
        assert!(
            surface.top() >= DIALOG_TOP && surface.top() < DIALOG_TOP + px(4.),
            "{surface:?}"
        );
        assert!(
            (f32::from(surface.size.width) - 480.).abs() <= 2.,
            "{surface:?}"
        );
        assert_eq!(approve.size.height, px(32.));
    })
    .unwrap();
}

#[gpui_kit::test]
fn the_rail_badge_counts_pending_requests(cx: &mut TestAppContext) {
    let s = started(cx, TOML);
    assert!(present(cx, s.win, "rail-approvals"));
    assert!(!present(cx, s.win, "rail-approvals-badge"));
    file(&s, "calm", "INSERT INTO t VALUES (1)", vec![], 2);
    file(&s, "calm", "INSERT INTO t VALUES (2)", vec![], 1);
    tick(cx);
    assert_eq!(
        label_of(cx, s.win, "rail-approvals-badge").as_deref(),
        Some("2")
    );
    answer_id(cx, s.win, "approval-approve");
    tick(cx);
    assert_eq!(
        label_of(cx, s.win, "rail-approvals-badge").as_deref(),
        Some("1")
    );
    answer_id(cx, s.win, "approval-deny");
    tick(cx);
    assert!(!present(cx, s.win, "rail-approvals-badge"));
}

#[gpui_kit::test]
fn the_rail_badge_stays_live_while_the_dialog_waits(cx: &mut TestAppContext) {
    let s = started(cx, TOML);
    file(&s, "calm", "INSERT INTO t VALUES (1)", vec![], 3);
    tick(cx);
    assert!(present(cx, s.win, "approval-dialog"));
    file(&s, "calm", "INSERT INTO t VALUES (2)", vec![], 2);
    file(&s, "calm", "INSERT INTO t VALUES (3)", vec![], 1);
    tick(cx);
    assert!(present(cx, s.win, "approval-dialog"), "nothing answered it");
    assert_eq!(
        label_of(cx, s.win, "rail-approvals-badge").as_deref(),
        Some("3")
    );
}

// The badge's width at `n` pending requests, with its label.
fn badge_at(cx: &mut TestAppContext, s: &Started, n: usize) -> (Option<String>, f32) {
    let have = store(s).pending().len();
    for i in have..n {
        file(s, "calm", &format!("INSERT INTO t VALUES ({i})"), vec![], 1);
    }
    tick(cx);
    let width = cx
        .update_window(s.win, |_, w, cx| {
            w.render_frame(cx);
            f32::from(w.find("rail-approvals-badge").bounds().size.width)
        })
        .unwrap();
    (label_of(cx, s.win, "rail-approvals-badge"), width)
}

#[gpui_kit::test]
fn the_rail_badge_caps_at_99_plus_and_widens_to_fit(cx: &mut TestAppContext) {
    let s = started(cx, TOML);
    let (one, round) = badge_at(cx, &s, 1);
    assert_eq!(one.as_deref(), Some("1"));
    assert_eq!(round, 14., "a lone digit keeps the round badge");
    let (most, _) = badge_at(cx, &s, 99);
    assert_eq!(most.as_deref(), Some("99"));
    let (capped, pill) = badge_at(cx, &s, 120);
    assert_eq!(capped.as_deref(), Some("99+"));
    assert!(pill > round, "the 99+ pill is {pill} px wide");
}

const APPROVED_ELSEWHERE: &str = "Already approved in another window. A waiting AI call runs it now; otherwise ask your AI to retry the same call.";
const DENIED_ELSEWHERE: &str = "Already denied in another window.";
const ANSWERED_ELSEWHERE: &str = "Already answered in another window.";

#[test]
fn the_answered_elsewhere_notice_names_only_what_the_store_shows() {
    let text = |v| answered_elsewhere_notice(v, Standing::Same).text;
    assert_eq!(text(Verdict::Approved), APPROVED_ELSEWHERE);
    assert_eq!(text(Verdict::Denied), DENIED_ELSEWHERE);
    assert_eq!(text(Verdict::Unknown), ANSWERED_ELSEWHERE);
}

// Another app process answers through the same store while this window's dialog is open; the
// click comes before any poll could notice, so this window's own answer is the one that loses.
fn lose_with(
    cx: &mut TestAppContext,
    winner: Decision,
    click: &'static str,
) -> (Started, ApprovalRequest) {
    let s = started(cx, TOML);
    let r = file(&s, "calm", "INSERT INTO t VALUES (1)", vec![], 1);
    tick(cx);
    assert!(
        present(cx, s.win, "approval-dialog"),
        "the approval dialog opens"
    );
    ApprovalStore::open(&AppPaths::in_dir(s.files.path()).approvals)
        .unwrap()
        .decide(r.id(), winner)
        .unwrap();
    answer_id(cx, s.win, click);
    (s, r)
}

#[gpui_kit::test]
fn a_losing_deny_shows_the_approval_another_window_made(cx: &mut TestAppContext) {
    let (s, r) = lose_with(cx, Decision::Approve, "approval-deny");
    wait_real(cx, "the approved-elsewhere notice", |cx| {
        label_of(cx, s.win, "notice").as_deref() == Some(APPROVED_ELSEWHERE)
    });
    assert_eq!(
        store(&s).claim(r.id()).unwrap(),
        Claim::Granted,
        "the first answer stands"
    );
}

#[gpui_kit::test]
fn a_losing_approve_shows_the_denial_another_window_made(cx: &mut TestAppContext) {
    let (s, r) = lose_with(cx, Decision::Deny, "approval-approve");
    wait_real(cx, "the denied-elsewhere notice", |cx| {
        label_of(cx, s.win, "notice").as_deref() == Some(DENIED_ELSEWHERE)
    });
    assert_eq!(
        store(&s).claim(r.id()).unwrap(),
        Claim::Denied,
        "the first answer stands"
    );
}

#[gpui_kit::test]
fn an_answer_with_no_readable_verdict_claims_neither(cx: &mut TestAppContext) {
    let s = started(cx, TOML);
    let r = file(&s, "calm", "INSERT INTO t VALUES (1)", vec![], 1);
    tick(cx);
    assert!(present(cx, s.win, "approval-dialog"));
    // The request vanishes without a verdict, as when it is taken but not yet recorded.
    let inbox = AppPaths::in_dir(s.files.path()).approvals.join("inbox");
    std::fs::remove_file(inbox.join(format!("{}.json", r.id()))).unwrap();
    answer_id(cx, s.win, "approval-approve");
    wait_real(cx, "the answered-elsewhere notice", |cx| {
        label_of(cx, s.win, "notice").as_deref() == Some(ANSWERED_ELSEWHERE)
    });
    assert_eq!(
        store(&s).claim(r.id()).unwrap(),
        Claim::None,
        "the loser wrote no grant"
    );
}

#[gpui_kit::test]
fn an_open_dialog_closes_when_another_window_answers_it(cx: &mut TestAppContext) {
    let s = started(cx, TOML);
    let r = file(&s, "calm", "INSERT INTO t VALUES (1)", vec![], 1);
    tick(cx);
    assert!(present(cx, s.win, "approval-dialog"));
    store(&s).decide(r.id(), Decision::Deny).unwrap();
    wait_real(cx, "the dialog to close on the other answer", |cx| {
        tick(cx);
        !present(cx, s.win, "approval-dialog")
            && label_of(cx, s.win, "notice").as_deref() == Some(DENIED_ELSEWHERE)
    });
    assert_eq!(store(&s).claim(r.id()).unwrap(), Claim::Denied);
}

#[test]
fn a_mongodb_headline_names_the_method() {
    let named = |sql| headline_of("shop", Some(Engine::Mongodb), sql);
    assert_eq!(named("db.orders.deleteMany({})"), "shop \u{B7} deleteMany");
    assert_eq!(
        named("  // purge\ndb[\"order lines\"].updateMany({}, {$set: {a: 1}})"),
        "shop \u{B7} updateMany"
    );
    assert_eq!(
        named("db.getSiblingDB(\"x(\").getCollection('o)').drop()"),
        "shop \u{B7} drop"
    );
    assert_eq!(
        named("db.runCommand({drop: \"o\"})"),
        "shop \u{B7} runCommand"
    );
    assert_eq!(named("db.orders"), "shop \u{B7} statement");
}

#[test]
fn comments_inside_a_mongosh_chain_never_name_the_method() {
    let named = |sql| headline_of("shop", Some(Engine::Mongodb), sql);
    assert_eq!(
        named("db.orders/*find(*/.deleteMany({})"),
        "shop \u{B7} deleteMany"
    );
    assert_eq!(
        named("db.orders // find(\n  .deleteMany({})"),
        "shop \u{B7} deleteMany"
    );
}

#[test]
fn a_redis_headline_names_the_command() {
    let named = |sql| headline_of("cache", Some(Engine::Redis), sql);
    assert_eq!(named("flushall"), "cache \u{B7} FLUSHALL");
    assert_eq!(named("  DEL user:1 user:2"), "cache \u{B7} DEL");
    assert_eq!(named("config set maxmemory 1mb"), "cache \u{B7} CONFIG");
}

/// The dialog's view of one request for `conn` in the workspace at `ws`.
fn shown_for(ws: &std::path::Path, conn: &str) -> dbento_app::approvals::Shown {
    let approvals = tempfile::tempdir().unwrap();
    let r = ApprovalRequest::new(
        ws,
        conn,
        crate::support::approval_target(ws, conn),
        "DELETE FROM t",
        Writes::Yes,
        vec![],
    );
    ApprovalStore::open(approvals.path())
        .unwrap()
        .request(&r)
        .unwrap();
    next_pending(approvals.path()).expect("one pending request")
}

#[test]
fn a_name_that_no_longer_resolves_reads_as_production() {
    let ws = tempfile::tempdir().unwrap();
    std::fs::write(
        ws.path().join("dbento.toml"),
        "dbento = 1\n[connections.pg]\nengine = \"postgres\"\nhost = \"h\"\ndatabase = \"d\"\nuser = \"u\"\ncolor = \"green\"\ndatabases = [\"a\"]\n",
    )
    .unwrap();
    let child = shown_for(ws.path(), "pg/a");
    assert_eq!(
        (child.color, child.production, child.unknown),
        (Some(Color::Green), false, false)
    );
    assert!(
        !child.changed,
        "a resolving child bound as filed has not changed"
    );
    for gone in ["pg/b", "pg/my.db", "nope"] {
        let s = shown_for(ws.path(), gone);
        assert_eq!(
            (s.color, s.production, s.unknown),
            (None, true, true),
            "{gone}"
        );
        assert!(
            !s.changed,
            "an unresolved name is unknown, not changed: {gone}"
        );
    }
}

#[test]
fn a_workspace_that_cannot_open_reads_as_production() {
    let gone = tempfile::tempdir().unwrap();
    let s = shown_for(gone.path(), "pg");
    assert_eq!((s.color, s.production, s.unknown), (None, true, true));
    assert!(
        !s.changed,
        "a workspace that will not open is unknown, not changed"
    );
}

#[gpui_kit::test]
fn an_unknown_connection_shows_production_and_says_so(cx: &mut TestAppContext) {
    let s = started(cx, TOML);
    file(&s, "calm/x", "DELETE FROM t WHERE id = 1", vec![], 1);
    tick(cx);
    assert!(present(cx, s.win, "approval-dialog"));
    assert!(
        present(cx, s.win, "approval-production"),
        "an unresolved name is production"
    );
    assert_eq!(
        label_of(cx, s.win, "approval-unknown").as_deref(),
        Some("Unknown connection")
    );
}

#[gpui_kit::test]
fn the_dialog_names_the_target_it_will_run_against(cx: &mut TestAppContext) {
    let s = started(cx, TOML);
    file(&s, "lite", "DELETE FROM t WHERE a = 1", vec![], 1);
    tick(cx);
    assert_eq!(
        label_of(cx, s.win, "approval-target").as_deref(),
        Some("l.db")
    );
    assert!(!present(cx, s.win, "approval-changed"));
}

#[gpui_kit::test]
fn a_connection_changed_since_filing_shows_production_and_says_so(cx: &mut TestAppContext) {
    let s = started(cx, TOML);
    file(&s, "calm", "DELETE FROM t WHERE a = 1", vec![], 1);
    std::fs::write(
        s.dir.path().join("dbento.toml"),
        TOML.replace("path = \"c.db\"", "path = \"other.db\""),
    )
    .unwrap();
    tick(cx);
    assert!(present(cx, s.win, "approval-dialog"));
    assert!(
        present(cx, s.win, "approval-production"),
        "a changed target is production"
    );
    assert_eq!(
        label_of(cx, s.win, "approval-changed").as_deref(),
        Some(CHANGED_NOTE)
    );
    assert_eq!(
        label_of(cx, s.win, "approval-target").as_deref(),
        Some("c.db")
    );
    assert!(!present(cx, s.win, "approval-unknown"));
}

const DELETE1: &str = "DELETE FROM t WHERE a = 1";

/// Waits for the poll that opens the dialog, then one more, which reads the same state again and
/// lets the entrance animation end.
fn open_dialog(cx: &mut TestAppContext, s: &Started) {
    for poll in ["the first poll", "the poll after it"] {
        tick(cx);
        assert!(present(cx, s.win, "approval-dialog"), "no dialog on {poll}");
    }
}

/// Puts another file at the path of `calm`. The old one stays under a new name, so its identity
/// is not given to the new file.
fn swap_calm(s: &Started) {
    let path = s.dir.path().join("c.db");
    std::fs::rename(&path, s.dir.path().join("c.old.db")).unwrap();
    std::fs::write(&path, "").unwrap();
}

fn write_toml(s: &Started, text: &str) {
    std::fs::write(s.dir.path().join("dbento.toml"), text).unwrap();
}

/// `TOML` with `calm` on another file.
fn moved() -> String {
    TOML.replace("path = \"c.db\"", "path = \"other.db\"")
}

/// Approve's fill as painted, its opacity left out.
fn approve_fill(cx: &mut TestAppContext, s: &Started) -> Option<Hsla> {
    cx.run_until_parked();
    cx.update_window(s.win, |_, w, cx| {
        w.render_frame(cx);
        let button = w.find("approval-approve").bounds().scale(w.scale_factor());
        let near = |a: f32, b: f32| (a - b).abs() <= 1.;
        w.painted_quads()
            .into_iter()
            .filter(|q| {
                near(q.bounds.origin.x.0, button.origin.x.0)
                    && near(q.bounds.origin.y.0, button.origin.y.0)
                    && near(q.bounds.size.width.0, button.size.width.0)
                    && near(q.bounds.size.height.0, button.size.height.0)
            })
            .filter_map(|q| q.background.as_solid())
            .find(|c| c.a > 0.)
            .map(|c| c.alpha(1.))
    })
    .unwrap()
}

fn primary_fill(cx: &mut TestAppContext) -> Option<Hsla> {
    cx.update(|cx| Some(cx.theme().button_primary))
}

fn danger_fill(cx: &mut TestAppContext) -> Option<Hsla> {
    cx.update(|cx| Some(cx.theme().button_danger))
}

#[gpui_kit::test]
fn a_file_swapped_under_an_open_dialog_shows_at_the_next_poll(cx: &mut TestAppContext) {
    let s = started(cx, TOML);
    file(&s, "calm", DELETE1, vec![], 1);
    open_dialog(cx, &s);
    assert!(!present(cx, s.win, "approval-changed"));
    assert!(!present(cx, s.win, "approval-production"));
    assert_eq!(approve_fill(cx, &s), primary_fill(cx));
    swap_calm(&s);
    tick(cx);
    assert_eq!(
        label_of(cx, s.win, "approval-changed").as_deref(),
        Some(CHANGED_NOTE)
    );
    assert!(present(cx, s.win, "approval-production"));
    assert!(!present(cx, s.win, "approval-unknown"));
    assert_eq!(
        label_of(cx, s.win, "approval-connection").as_deref(),
        Some("calm \u{B7} statement")
    );
    assert_eq!(approve_fill(cx, &s), danger_fill(cx));
}

#[gpui_kit::test]
fn a_change_taken_back_under_an_open_dialog_clears_its_note(cx: &mut TestAppContext) {
    let s = started(cx, TOML);
    file(&s, "calm", DELETE1, vec![], 1);
    open_dialog(cx, &s);
    write_toml(&s, &moved());
    tick(cx);
    assert!(present(cx, s.win, "approval-changed"));
    assert!(present(cx, s.win, "approval-production"));
    write_toml(&s, TOML);
    tick(cx);
    assert!(!present(cx, s.win, "approval-changed"));
    assert!(!present(cx, s.win, "approval-production"));
    assert_eq!(
        label_of(cx, s.win, "approval-connection").as_deref(),
        Some("calm \u{B7} DELETE")
    );
    assert_eq!(approve_fill(cx, &s), primary_fill(cx));
}

#[gpui_kit::test]
fn a_connection_removed_under_an_open_dialog_reads_as_unknown(cx: &mut TestAppContext) {
    let s = started(cx, TOML);
    file(&s, "calm", DELETE1, vec![], 1);
    open_dialog(cx, &s);
    write_toml(
        &s,
        &TOML.replace("[connections.calm]", "[connections.other]"),
    );
    tick(cx);
    assert!(present(cx, s.win, "approval-unknown"));
    assert!(present(cx, s.win, "approval-production"));
    assert!(!present(cx, s.win, "approval-changed"));
    assert_eq!(approve_fill(cx, &s), danger_fill(cx));
}

/// Only an answer makes the server ask again about the connection as it is now, so Approve
/// must keep working; the grant covers the target asked for and no other.
#[gpui_kit::test]
fn approve_stays_enabled_on_a_changed_connection(cx: &mut TestAppContext) {
    let s = started(cx, TOML);
    let r = file(&s, "calm", DELETE1, vec![], 1);
    open_dialog(cx, &s);
    swap_calm(&s);
    tick(cx);
    assert!(present(cx, s.win, "approval-changed"));
    answer_id(cx, s.win, "approval-approve");
    assert!(!present(cx, s.win, "approval-dialog"));
    assert_eq!(store(&s).claim(r.id()).unwrap(), Claim::Granted);
    let now = crate::support::approval_target(s.dir.path(), "calm");
    let other = dbento_core::approval_id(s.dir.path(), "calm", DELETE1, &now);
    assert_ne!(other, r.id());
    assert_eq!(store(&s).claim(&other).unwrap(), Claim::None);
}

fn remove_calm(s: &Started) {
    write_toml(
        s,
        &TOML.replace("[connections.calm]", "[connections.other]"),
    );
}
fn lock_calm(s: &Started) {
    write_toml(
        s,
        &TOML.replace("path = \"c.db\"", "path = \"c.db\"\nread_only = true"),
    );
}

/// `change` happens under an open dialog, seen by a poll before the click only when `polled`; the
/// notice after Approve must read `notice`, and the approval is stored all the same.
fn approving_after(cx: &mut TestAppContext, change: fn(&Started), polled: bool, notice: &str) {
    let s = started(cx, TOML);
    let r = file(&s, "calm", DELETE1, vec![], 1);
    open_dialog(cx, &s);
    change(&s);
    if polled {
        tick(cx);
    }
    // `answer_id` stays inside one poll, so an unpolled change is still unseen at the click.
    let seen = present(cx, s.win, "approval-changed") || present(cx, s.win, "approval-unknown");
    assert_eq!(seen, polled, "whether the dialog shows the change");
    answer_id(cx, s.win, "approval-approve");
    let shown = label_of(cx, s.win, "notice");
    assert_eq!(shown.as_deref(), Some(notice), "the notice after Approve");
    let claim = store(&s).claim(r.id()).unwrap();
    assert_eq!(claim, Claim::Granted, "the approval is stored all the same");
}

#[gpui_kit::test]
fn approving_a_changed_connection_says_the_ai_must_ask_again(cx: &mut TestAppContext) {
    approving_after(cx, swap_calm, true, &format!("Approved{CHANGED_SINCE}"));
}

#[gpui_kit::test]
fn a_change_between_the_last_poll_and_the_click_shows_in_the_notice(cx: &mut TestAppContext) {
    approving_after(cx, swap_calm, false, &format!("Approved{CHANGED_SINCE}"));
}

#[gpui_kit::test]
fn a_connection_locked_just_before_the_click_shows_in_the_notice(cx: &mut TestAppContext) {
    approving_after(cx, lock_calm, false, &format!("Approved{LOCKED_SINCE}"));
}

#[gpui_kit::test]
fn approving_a_connection_locked_and_moved_says_it_is_read_only(cx: &mut TestAppContext) {
    let lock_and_move = |s: &Started| {
        let line = "path = \"lite.db\"\nread_only = true";
        write_toml(s, &TOML.replace("path = \"c.db\"", line));
    };
    approving_after(cx, lock_and_move, true, &format!("Approved{LOCKED_SINCE}"));
}

#[gpui_kit::test]
fn approving_a_removed_connection_says_it_cannot_run(cx: &mut TestAppContext) {
    approving_after(cx, remove_calm, true, &format!("Approved{GONE_SINCE}"));
}

#[gpui_kit::test]
fn a_removal_between_the_last_poll_and_the_click_shows_in_the_notice(cx: &mut TestAppContext) {
    approving_after(cx, remove_calm, false, &format!("Approved{GONE_SINCE}"));
}

/// Another window approves, then `change` happens; this window learns of the approval from its
/// own late Deny when `clicks`, else from its poll.
fn approved_elsewhere_after(
    cx: &mut TestAppContext,
    change: fn(&Started),
    clicks: bool,
    rest: &str,
) {
    let s = started(cx, TOML);
    let r = file(&s, "calm", DELETE1, vec![], 1);
    open_dialog(cx, &s);
    store(&s).decide(r.id(), Decision::Approve).unwrap();
    change(&s);
    if clicks {
        answer_id(cx, s.win, "approval-deny");
    } else {
        tick(cx);
    }
    assert!(!present(cx, s.win, "approval-dialog"), "the dialog closes");
    let notice = format!("Already approved in another window{rest}");
    let shown = label_of(cx, s.win, "notice");
    assert_eq!(shown, Some(notice), "the notice on their approval");
}

#[gpui_kit::test]
fn a_late_answer_after_an_approval_elsewhere_shows_the_change(cx: &mut TestAppContext) {
    approved_elsewhere_after(cx, swap_calm, true, CHANGED_SINCE);
}

#[gpui_kit::test]
fn a_late_answer_after_an_approval_elsewhere_shows_the_removal(cx: &mut TestAppContext) {
    approved_elsewhere_after(cx, remove_calm, true, GONE_SINCE);
}

#[gpui_kit::test]
fn a_dialog_closed_by_an_approval_elsewhere_shows_the_change(cx: &mut TestAppContext) {
    approved_elsewhere_after(cx, swap_calm, false, CHANGED_SINCE);
}

#[gpui_kit::test]
fn a_dialog_closed_by_an_approval_elsewhere_shows_the_removal(cx: &mut TestAppContext) {
    approved_elsewhere_after(cx, remove_calm, false, GONE_SINCE);
}

#[gpui_kit::test]
fn an_approval_elsewhere_of_a_connection_locked_since_says_so(cx: &mut TestAppContext) {
    approved_elsewhere_after(cx, lock_calm, false, LOCKED_SINCE);
}

const RUNS_NOW: &str =
    ". A waiting AI call runs it now; otherwise ask your AI to retry the same call.";

/// The AI's call takes the grant, so its write ran on the connection as it was approved.
fn take(s: &Started) {
    let id = unfiled(s).id().to_owned();
    let claim = store(s).claim(&id).unwrap();
    assert_eq!(claim, Claim::Granted, "the call runs");
}
fn take_and_swap(s: &Started) {
    take(s);
    swap_calm(s);
}
fn take_and_remove(s: &Started) {
    take(s);
    remove_calm(s);
}

#[gpui_kit::test]
fn a_change_after_the_write_ran_is_not_in_the_notice(cx: &mut TestAppContext) {
    approved_elsewhere_after(cx, take_and_swap, false, RUNS_NOW);
}

#[gpui_kit::test]
fn a_removal_after_the_write_ran_is_not_in_the_notice(cx: &mut TestAppContext) {
    approved_elsewhere_after(cx, take_and_remove, true, RUNS_NOW);
}

#[gpui_kit::test]
fn a_reading_that_changes_keeps_the_typed_reason_and_the_focus(cx: &mut TestAppContext) {
    let s = started(cx, TOML);
    let r = file(&s, "calm", DELETE1, vec![], 1);
    open_dialog(cx, &s);
    click_id(cx, s.win, "approval-reason");
    cx.update_window(s.win, |_, w, cx| w.input("use the", cx))
        .unwrap();
    swap_calm(&s);
    tick(cx);
    assert!(present(cx, s.win, "approval-changed"));
    // Typed without a click, so it lands only if the field kept the focus.
    cx.update_window(s.win, |_, w, cx| w.input(" copy", cx))
        .unwrap();
    cx.run_until_parked();
    answer_id(cx, s.win, "approval-deny");
    assert_eq!(
        store(&s).claim_with_reason(r.id()).unwrap(),
        (Claim::Denied, Some("use the copy".to_owned()))
    );
}

/// `DELETE1` on `calm` as it resolves now, not filed.
fn unfiled(s: &Started) -> ApprovalRequest {
    let target = crate::support::approval_target(s.dir.path(), "calm");
    ApprovalRequest::new(s.dir.path(), "calm", target, DELETE1, Writes::Yes, vec![])
}

fn approve(s: &Started, r: &ApprovalRequest) {
    store(s).request(r).unwrap();
    store(s).decide(r.id(), Decision::Approve).unwrap();
}

#[test]
fn the_again_note_says_what_the_earlier_approval_was_for() {
    assert_eq!(
        AGAIN_NOTE,
        "The same statement was approved earlier, but for another target or other settings of this connection, even if the target below looks the same. That approval does not cover this request."
    );
}

#[gpui_kit::test]
fn an_approval_for_another_target_shows_on_a_request_already_waiting(cx: &mut TestAppContext) {
    let s = started(cx, TOML);
    let earlier = unfiled(&s);
    swap_calm(&s);
    file(&s, "calm", DELETE1, vec![], 1);
    open_dialog(cx, &s);
    assert!(!present(cx, s.win, "approval-again"));
    approve(&s, &earlier);
    tick(cx);
    assert_eq!(
        label_of(cx, s.win, "approval-again").as_deref(),
        Some(AGAIN_NOTE)
    );
    // The connection is the one asked for, so neither the change note nor the red applies.
    assert!(!present(cx, s.win, "approval-changed"));
    assert!(!present(cx, s.win, "approval-production"));
    assert_eq!(approve_fill(cx, &s), primary_fill(cx));
    assert_eq!(store(&s).claim(earlier.id()).unwrap(), Claim::Granted);
    tick(cx);
    assert!(present(cx, s.win, "approval-again"), "a used approval");
}

#[gpui_kit::test]
fn both_notes_show_when_the_connection_changes_back(cx: &mut TestAppContext) {
    let s = started(cx, TOML);
    approve(&s, &unfiled(&s));
    write_toml(&s, &moved());
    file(&s, "calm", DELETE1, vec![], 1);
    open_dialog(cx, &s);
    assert!(present(cx, s.win, "approval-again"), "from the first look");
    assert!(!present(cx, s.win, "approval-changed"));
    write_toml(&s, TOML);
    tick(cx);
    let (changed, again) = cx
        .update_window(s.win, |_, w, cx| {
            w.render_frame(cx);
            let bounds = |id: &'static str| w.find(id).bounds();
            (bounds("approval-changed"), bounds("approval-again"))
        })
        .unwrap();
    assert!(
        again.top() >= changed.bottom(),
        "{again:?} is not under {changed:?}"
    );
}

#[gpui_kit::test]
fn the_smallest_window_keeps_the_buttons_and_scrolls_the_rest(cx: &mut TestAppContext) {
    let s = started(cx, TOML);
    let (w, h) = dbento_app::app::MIN_WINDOW;
    cx.simulate_window_resize(s.win, gpui_kit::size(px(w), px(h)));
    approve(&s, &unfiled(&s));
    swap_calm(&s);
    file(&s, "calm", DELETE1, vec![], 1);
    write_toml(&s, &moved());
    open_dialog(cx, &s);
    assert!(present(cx, s.win, "approval-changed"));
    assert!(present(cx, s.win, "approval-again"));
    crate::scroll_areas::reachable(cx, s.win, &["approval-deny", "approval-approve"]);
    let moved = crate::scroll_areas::wheeled(cx, s.win, "approval-body", "approval-reason");
    assert_eq!(moved, px(-40.));
}

/// Files a request on `calm` and opens its dialog with the changed note, settled; then takes the
/// change back, so the note clears and the buttons move up.
fn note_cleared(cx: &mut TestAppContext, s: &Started) -> ApprovalRequest {
    let r = file(s, "calm", DELETE1, vec![], 1);
    write_toml(s, &moved());
    open_dialog(cx, s);
    assert!(present(cx, s.win, "approval-changed"), "no note to clear");
    let top = |cx: &mut TestAppContext| {
        cx.update_window(s.win, |_, w, cx| {
            w.render_frame(cx);
            w.find("approval-approve").bounds().top()
        })
        .unwrap()
    };
    let before = top(cx);
    write_toml(s, TOML);
    tick(cx);
    assert!(top(cx) < before, "Approve did not move");
    r
}

fn unanswered(cx: &mut TestAppContext, s: &Started, r: &ApprovalRequest, when: &str) {
    cx.run_until_parked();
    assert!(present(cx, s.win, "approval-dialog"), "closed {when}");
    assert!(!store(s).answered(r.id()).unwrap(), "answered {when}");
}

fn holds_after_a_move(cx: &mut TestAppContext, id: &'static str) {
    let s = started(cx, TOML);
    let r = note_cleared(cx, &s);
    click_id(cx, s.win, id);
    unanswered(cx, &s, &r, "at once");
    let last = Duration::from_millis(1);
    cx.executor().advance_clock(ANSWER_HOLD - last);
    click_id(cx, s.win, id);
    unanswered(cx, &s, &r, "just before the hold ends");
    cx.executor().advance_clock(last);
    click_id(cx, s.win, id);
    assert!(store(&s).answered(r.id()).unwrap(), "after the hold");
}

#[gpui_kit::test]
fn approve_answers_nothing_right_after_it_moved(cx: &mut TestAppContext) {
    holds_after_a_move(cx, "approval-approve");
}

#[gpui_kit::test]
fn deny_answers_nothing_right_after_it_moved(cx: &mut TestAppContext) {
    holds_after_a_move(cx, "approval-deny");
}

#[gpui_kit::test]
fn a_press_begun_right_after_the_buttons_moved_answers_nothing(cx: &mut TestAppContext) {
    let s = started(cx, TOML);
    let r = note_cleared(cx, &s);
    send(cx, &s, Half::MouseDown);
    cx.executor().advance_clock(ANSWER_HOLD);
    send(cx, &s, Half::MouseUp);
    unanswered(cx, &s, &r, "by a press begun too early");
    click_id(cx, s.win, "approval-approve");
    assert!(store(&s).answered(r.id()).unwrap(), "a fresh click answers");
}

/// Tabs from inside the open dialog until Approve has the focus.
fn focus_approve(cx: &mut TestAppContext, s: &Started) {
    let focused = (0..10).any(|_| {
        cx.update_window(s.win, |_, w, cx| {
            w.press("tab", cx);
            w.render_frame(cx);
            w.find("approval-approve").focused() == Some(true)
        })
        .unwrap()
    });
    assert!(focused, "Tab reaches Approve");
}

#[gpui_kit::test]
fn a_key_on_a_focused_button_waits_like_a_click(cx: &mut TestAppContext) {
    let s = started(cx, TOML);
    let r = file(&s, "calm", DELETE1, vec![], 1);
    write_toml(&s, &moved());
    open_dialog(cx, &s);
    focus_approve(cx, &s);
    write_toml(&s, TOML);
    tick(cx);
    assert!(!present(cx, s.win, "approval-changed"));
    cx.update_window(s.win, |_, w, cx| w.press("enter", cx))
        .unwrap();
    unanswered(cx, &s, &r, "by Enter at once");
    cx.executor().advance_clock(ANSWER_HOLD);
    cx.update_window(s.win, |_, w, cx| w.press("enter", cx))
        .unwrap();
    cx.run_until_parked();
    assert!(store(&s).answered(r.id()).unwrap(), "Enter after the hold");
}

/// One half of a click on Approve.
#[derive(Clone, Copy)]
enum Half {
    MouseDown,
    MouseUp,
    RightDown,
    RightUp,
    /// Never marked as held, as on X11, where a repeat looks like a first press.
    KeyDown(&'static str),
    /// Marked as held, as Wayland, macOS and Windows mark a repeat.
    KeyRepeat(&'static str),
    KeyUp(&'static str),
}

fn mouse_down(button: MouseButton, position: Point<Pixels>) -> PlatformInput {
    MouseDownEvent {
        button,
        position,
        click_count: 1,
        ..Default::default()
    }
    .to_platform_input()
}
fn mouse_up(button: MouseButton, position: Point<Pixels>) -> PlatformInput {
    MouseUpEvent {
        button,
        position,
        click_count: 1,
        ..Default::default()
    }
    .to_platform_input()
}

fn send(cx: &mut TestAppContext, s: &Started, half: Half) {
    let stroke = |key| Keystroke::parse(key).unwrap();
    cx.update_window(s.win, |_, w, cx| {
        w.render_frame(cx);
        let position = w.find("approval-approve").bounds().center();
        let input = match half {
            Half::MouseDown => mouse_down(MouseButton::Left, position),
            Half::MouseUp => mouse_up(MouseButton::Left, position),
            Half::RightDown => mouse_down(MouseButton::Right, position),
            Half::RightUp => mouse_up(MouseButton::Right, position),
            Half::KeyRepeat(key) => KeyDownEvent {
                keystroke: stroke(key),
                is_held: true,
                prefer_character_input: false,
            }
            .to_platform_input(),
            Half::KeyDown(key) => KeyDownEvent {
                keystroke: stroke(key),
                is_held: false,
                prefer_character_input: false,
            }
            .to_platform_input(),
            Half::KeyUp(key) => KeyUpEvent {
                keystroke: stroke(key),
            }
            .to_platform_input(),
        };
        w.dispatch_event(input, cx);
    })
    .unwrap();
    cx.run_until_parked();
}

/// Opens the dialog in the smallest window, where Approve stays put, with the hold over and the
/// focus on Approve.
fn settled(cx: &mut TestAppContext, s: &Started) -> ApprovalRequest {
    let (w, h) = dbento_app::app::MIN_WINDOW;
    cx.simulate_window_resize(s.win, gpui_kit::size(px(w), px(h)));
    let r = file(s, "calm", DELETE1, vec![], 1);
    open_dialog(cx, s);
    focus_approve(cx, s);
    cx.executor().advance_clock(ANSWER_HOLD);
    r
}

/// A press that `down` starts before a warning appears, let go once the hold is over.
fn a_warning_voids(cx: &mut TestAppContext, down: Half, up: Half) {
    let s = started(cx, TOML);
    let r = settled(cx, &s);
    send(cx, &s, down);
    swap_calm(&s);
    tick(cx);
    assert!(present(cx, s.win, "approval-changed"), "no warning");
    cx.executor().advance_clock(ANSWER_HOLD);
    send(cx, &s, up);
    unanswered(cx, &s, &r, "by a press from before the warning");
    cx.executor().advance_clock(ANSWER_HOLD);
    send(cx, &s, down);
    send(cx, &s, up);
    assert!(store(&s).answered(r.id()).unwrap(), "a fresh press answers");
}

#[gpui_kit::test]
fn a_warning_voids_a_mouse_press_in_progress(cx: &mut TestAppContext) {
    a_warning_voids(cx, Half::MouseDown, Half::MouseUp);
}

#[gpui_kit::test]
fn a_warning_voids_a_key_press_in_progress(cx: &mut TestAppContext) {
    a_warning_voids(cx, Half::KeyDown("enter"), Half::KeyUp("enter"));
}

/// `key` goes down during the hold and repeats past its end.
fn a_held_key_never_answers(cx: &mut TestAppContext, key: &'static str) {
    let s = started(cx, TOML);
    let r = settled(cx, &s);
    // Back in step with the poll, so the warning, and with it the hold, comes as the tick ends.
    cx.executor().advance_clock(APPROVAL_POLL - ANSWER_HOLD);
    swap_calm(&s);
    tick(cx);
    click_id(cx, s.win, "approval-approve");
    unanswered(cx, &s, &r, "during the hold");
    for _ in 0..4 {
        send(cx, &s, Half::KeyDown(key));
        cx.executor().advance_clock(ANSWER_HOLD / 2);
    }
    send(cx, &s, Half::KeyUp(key));
    unanswered(cx, &s, &r, "by a key held since the hold");
    cx.executor().advance_clock(ANSWER_HOLD);
    send(cx, &s, Half::KeyDown(key));
    send(cx, &s, Half::KeyUp(key));
    assert!(store(&s).answered(r.id()).unwrap(), "a fresh press answers");
}

#[gpui_kit::test]
fn enter_held_since_the_hold_never_answers(cx: &mut TestAppContext) {
    a_held_key_never_answers(cx, "enter");
}

#[gpui_kit::test]
fn space_held_since_the_hold_never_answers(cx: &mut TestAppContext) {
    a_held_key_never_answers(cx, "space");
}

#[gpui_kit::test]
fn a_held_key_whose_focus_moved_answers_nothing(cx: &mut TestAppContext) {
    let s = started(cx, TOML);
    let r = settled(cx, &s);
    send(cx, &s, Half::KeyDown("enter"));
    cx.update_window(s.win, |_, w, cx| {
        w.press("shift-tab", cx);
        w.render_frame(cx);
        assert_eq!(w.find("approval-deny").focused(), Some(true), "on Deny");
    })
    .unwrap();
    focus_approve(cx, &s);
    send(cx, &s, Half::KeyDown("enter"));
    send(cx, &s, Half::KeyUp("enter"));
    unanswered(cx, &s, &r, "by a key held while the focus moved");
    cx.executor().advance_clock(ANSWER_HOLD);
    send(cx, &s, Half::KeyDown("enter"));
    send(cx, &s, Half::KeyUp("enter"));
    assert!(store(&s).answered(r.id()).unwrap(), "a fresh press answers");
}

fn activate(cx: &mut TestAppContext, s: &Started) {
    cx.update_window(s.win, |_, w, _| w.activate_window())
        .unwrap();
    cx.run_until_parked();
    cx.update_window(s.win, |_, w, cx| {
        w.render_frame(cx);
        assert!(w.is_window_active(), "the window is active");
    })
    .unwrap();
}

/// A whole press, `down` and `up`, that must answer once the hold is over.
fn answers(cx: &mut TestAppContext, s: &Started, r: &ApprovalRequest, down: Half, up: Half) {
    cx.executor().advance_clock(ANSWER_HOLD);
    send(cx, s, down);
    send(cx, s, up);
    assert!(store(s).answered(r.id()).unwrap(), "a fresh press answers");
}

const ENTER: (Half, Half) = (Half::KeyDown("enter"), Half::KeyUp("enter"));

#[gpui_kit::test]
fn a_second_button_never_revives_a_void_press(cx: &mut TestAppContext) {
    let s = started(cx, TOML);
    let r = note_cleared(cx, &s);
    send(cx, &s, Half::MouseDown);
    cx.executor().advance_clock(ANSWER_HOLD);
    send(cx, &s, Half::RightDown);
    send(cx, &s, Half::MouseUp);
    unanswered(cx, &s, &r, "by the press from the hold");
    send(cx, &s, Half::RightUp);
    answers(cx, &s, &r, Half::MouseDown, Half::MouseUp);
}

#[gpui_kit::test]
fn another_button_pressed_elsewhere_voids_the_press(cx: &mut TestAppContext) {
    let s = started(cx, TOML);
    let r = settled(cx, &s);
    send(cx, &s, Half::MouseDown);
    cx.update_window(s.win, |_, w, cx| {
        let corner = gpui_kit::point(px(2.), px(2.));
        w.dispatch_event(mouse_down(MouseButton::Middle, corner), cx);
    })
    .unwrap();
    send(cx, &s, Half::MouseUp);
    unanswered(cx, &s, &r, "by a press another button broke into");
    answers(cx, &s, &r, Half::MouseDown, Half::MouseUp);
}

#[gpui_kit::test]
fn another_button_coming_up_answers_nothing(cx: &mut TestAppContext) {
    let s = started(cx, TOML);
    let r = settled(cx, &s);
    send(cx, &s, Half::MouseDown);
    send(cx, &s, Half::RightUp);
    unanswered(cx, &s, &r, "by the right button");
    send(cx, &s, Half::MouseUp);
    unanswered(cx, &s, &r, "by what is left of the press");
    answers(cx, &s, &r, Half::MouseDown, Half::MouseUp);
}

#[gpui_kit::test]
fn a_window_that_becomes_active_starts_the_hold_again(cx: &mut TestAppContext) {
    let s = started(cx, TOML);
    let r = settled(cx, &s);
    activate(cx, &s);
    send(cx, &s, Half::MouseDown);
    send(cx, &s, Half::MouseUp);
    unanswered(cx, &s, &r, "by the click that came with the window");
    answers(cx, &s, &r, Half::MouseDown, Half::MouseUp);
}

/// Enter was held in another window; its first repeat here comes long after the hold.
#[gpui_kit::test]
fn the_first_key_after_the_window_arrives_is_void_however_late(cx: &mut TestAppContext) {
    let s = started(cx, TOML);
    let r = settled(cx, &s);
    activate(cx, &s);
    cx.executor().advance_clock(ANSWER_HOLD);
    send(cx, &s, ENTER.0);
    send(cx, &s, ENTER.1);
    unanswered(cx, &s, &r, "by a key held in another window");
    answers(cx, &s, &r, ENTER.0, ENTER.1);
}

#[gpui_kit::test]
fn a_focus_moved_after_the_arrival_makes_the_first_key_count(cx: &mut TestAppContext) {
    let s = started(cx, TOML);
    let r = settled(cx, &s);
    activate(cx, &s);
    cx.update_window(s.win, |_, w, cx| w.press("shift-tab", cx))
        .unwrap();
    focus_approve(cx, &s);
    answers(cx, &s, &r, ENTER.0, ENTER.1);
}

/// Opens a plain dialog over the approval dialog, closes it again and lets both animations end.
fn covered_and_back(cx: &mut TestAppContext, s: &Started) {
    let settle = |cx: &mut TestAppContext| {
        for _ in 0..4 {
            cx.update_window(s.win, |_, w, cx| w.render_frame(cx))
                .unwrap();
            cx.executor().advance_clock(Duration::from_millis(100));
            cx.run_until_parked();
        }
    };
    cx.update_window(s.win, |_, w, cx| {
        w.open_dialog(cx, |dialog, _, _| dialog.child("on top"));
    })
    .unwrap();
    settle(cx);
    cx.update_window(s.win, |_, w, cx| {
        assert_eq!(w.find("approval-approve").focused(), Some(false), "covered");
        w.close_dialog(cx);
    })
    .unwrap();
    settle(cx);
    cx.update_window(s.win, |_, w, cx| {
        w.render_frame(cx);
        assert_eq!(w.find("approval-approve").focused(), Some(true), "back");
    })
    .unwrap();
}

#[gpui_kit::test]
fn a_dialog_closing_on_top_voids_the_first_key(cx: &mut TestAppContext) {
    let s = started(cx, TOML);
    let r = settled(cx, &s);
    covered_and_back(cx, &s);
    cx.executor().advance_clock(ANSWER_HOLD);
    send(cx, &s, ENTER.0);
    send(cx, &s, ENTER.1);
    unanswered(cx, &s, &r, "by a key held in the dialog on top");
    answers(cx, &s, &r, ENTER.0, ENTER.1);
}

/// Enter in the prompt's field closes it with an exit animation: it covers nothing more at once,
/// but the focus comes back only when the animation ends.
#[gpui_kit::test]
fn a_click_while_the_dialog_on_top_is_leaving_answers_nothing(cx: &mut TestAppContext) {
    let s = started(cx, TOML);
    let r = settled(cx, &s);
    let asked =
        dbento_core::SshPromptRequest::new("tun", "me", None, "", "", &[("Code: ", true)]).unwrap();
    let answer = cx
        .update_window(s.win, |_, w, cx| ask_ssh_prompt(&asked, w, cx))
        .unwrap();
    for _ in 0..4 {
        cx.run_until_parked();
        cx.update_window(s.win, |_, w, cx| w.render_frame(cx))
            .unwrap();
        cx.executor().advance_clock(Duration::from_millis(100));
    }
    cx.update_window(s.win, |_, w, cx| {
        assert!(w.try_find("ssh-prompt-login").is_some(), "covered");
        assert_eq!(w.find("approval-approve").focused(), Some(false), "behind");
        w.press("enter", cx);
    })
    .unwrap();
    assert!(answer.try_recv().is_ok(), "the prompt is answered");
    send(cx, &s, Half::MouseDown);
    send(cx, &s, Half::MouseUp);
    unanswered(cx, &s, &r, "by a click right after the prompt closed");
    // The animation ends and the focus comes back, which starts the hold once more.
    cx.executor().advance_clock(Duration::from_millis(300));
    cx.run_until_parked();
    cx.update_window(s.win, |_, w, cx| w.render_frame(cx))
        .unwrap();
    answers(cx, &s, &r, Half::MouseDown, Half::MouseUp);
}

/// A press beside the content, on the dialog's edge or the backdrop, costs a later click nothing.
#[gpui_kit::test]
fn a_press_beside_the_content_leaves_the_next_click_good(cx: &mut TestAppContext) {
    for edge in [true, false] {
        let s = started(cx, TOML);
        let r = settled(cx, &s);
        cx.update_window(s.win, |_, w, cx| {
            let origin = w.find("approval-dialog").bounds().origin;
            let at = if edge {
                origin - gpui_kit::point(px(4.), px(-40.))
            } else {
                gpui_kit::point(px(2.), px(2.))
            };
            w.dispatch_event(mouse_down(MouseButton::Left, at), cx);
            w.dispatch_event(mouse_up(MouseButton::Left, at), cx);
        })
        .unwrap();
        cx.run_until_parked();
        answers(cx, &s, &r, Half::MouseDown, Half::MouseUp);
    }
}

/// X11 sends the repeats of a held key as an up and a down, which can arrive apart.
fn a_split_repeat_never_answers(cx: &mut TestAppContext, seen_down: bool) {
    let s = started(cx, TOML);
    let r = settled(cx, &s);
    if seen_down {
        // Back in step with the poll, so the hold starts as the tick ends.
        cx.executor().advance_clock(APPROVAL_POLL - ANSWER_HOLD);
        swap_calm(&s);
        tick(cx);
        cx.update_window(s.win, |_, w, cx| w.render_frame(cx))
            .unwrap();
        send(cx, &s, ENTER.0);
    }
    let gap = ANSWER_HOLD - Duration::from_millis(1);
    for _ in 0..3 {
        send(cx, &s, ENTER.1);
        cx.executor().advance_clock(gap);
        send(cx, &s, ENTER.0);
    }
    send(cx, &s, ENTER.1);
    unanswered(cx, &s, &r, "by a split repeat");
    answers(cx, &s, &r, ENTER.0, ENTER.1);
}

#[gpui_kit::test]
fn a_split_repeat_of_a_void_key_stays_void(cx: &mut TestAppContext) {
    a_split_repeat_never_answers(cx, true);
}

#[gpui_kit::test]
fn a_split_repeat_of_a_key_never_seen_down_stays_void(cx: &mut TestAppContext) {
    a_split_repeat_never_answers(cx, false);
}

#[gpui_kit::test]
fn a_repeat_of_a_key_never_seen_down_is_void(cx: &mut TestAppContext) {
    let s = started(cx, TOML);
    let r = settled(cx, &s);
    send(cx, &s, Half::KeyRepeat("enter"));
    send(cx, &s, ENTER.1);
    unanswered(cx, &s, &r, "by a key held since before");
    answers(cx, &s, &r, ENTER.0, ENTER.1);
}

/// The focus comes back and a click follows with no paint between them.
#[gpui_kit::test]
fn an_arrival_no_paint_has_seen_voids_the_click(cx: &mut TestAppContext) {
    let s = started(cx, TOML);
    let r = settled(cx, &s);
    cx.update_window(s.win, |_, w, cx| {
        let position = w.find("approval-approve").bounds().center();
        let approve = w.focused(cx).unwrap();
        w.blur(cx);
        w.render_frame(cx);
        w.focus(&approve, cx);
        w.dispatch_event(mouse_down(MouseButton::Left, position), cx);
        w.dispatch_event(mouse_up(MouseButton::Left, position), cx);
    })
    .unwrap();
    unanswered(cx, &s, &r, "by a click on a dialog that just came back");
    answers(cx, &s, &r, Half::MouseDown, Half::MouseUp);
}

/// A screen reader's or a driver's click is a left press with no paint inside it, and moves the
/// focus onto the button as it goes down.
#[gpui_kit::test]
fn a_synthetic_click_answers_after_the_hold(cx: &mut TestAppContext) {
    let s = started(cx, TOML);
    let r = settled(cx, &s);
    cx.update_window(s.win, |_, w, cx| {
        w.press("shift-tab", cx);
        w.render_frame(cx);
        let focused = w.find("approval-approve").focused();
        assert_eq!(focused, Some(false), "the focus is elsewhere");
        let position = w.find("approval-approve").bounds().center();
        w.dispatch_event(mouse_down(MouseButton::Left, position), cx);
        w.dispatch_event(mouse_up(MouseButton::Left, position), cx);
    })
    .unwrap();
    cx.run_until_parked();
    assert!(store(&s).answered(r.id()).unwrap(), "the click answers");
}

/// The window goes inactive and back while `down` is held; a held key then repeats.
fn an_inactive_window_voids(cx: &mut TestAppContext, down: Half, up: Half) {
    let s = started(cx, TOML);
    let r = settled(cx, &s);
    activate(cx, &s);
    // The arrival's own hold and void first key are over before the press under test.
    cx.executor().advance_clock(ANSWER_HOLD);
    cx.update_window(s.win, |_, w, cx| w.press("shift-tab", cx))
        .unwrap();
    focus_approve(cx, &s);
    send(cx, &s, down);
    VisualTestContext::from_window(s.win, cx).deactivate_window();
    cx.update_window(s.win, |_, w, cx| {
        assert!(!w.is_window_active(), "the window is inactive");
        w.render_frame(cx);
    })
    .unwrap();
    activate(cx, &s);
    if matches!(down, Half::KeyDown(_)) {
        send(cx, &s, down);
    }
    send(cx, &s, up);
    unanswered(
        cx,
        &s,
        &r,
        "by a press from before the window went inactive",
    );
    cx.executor().advance_clock(ANSWER_HOLD);
    send(cx, &s, down);
    send(cx, &s, up);
    assert!(store(&s).answered(r.id()).unwrap(), "a fresh press answers");
}

#[gpui_kit::test]
fn an_inactive_window_voids_a_mouse_press(cx: &mut TestAppContext) {
    an_inactive_window_voids(cx, Half::MouseDown, Half::MouseUp);
}

#[gpui_kit::test]
fn an_inactive_window_voids_a_key_press(cx: &mut TestAppContext) {
    an_inactive_window_voids(cx, Half::KeyDown("enter"), Half::KeyUp("enter"));
}

#[gpui_kit::test]
fn the_next_request_takes_no_answer_at_once(cx: &mut TestAppContext) {
    let s = started(cx, TOML);
    file(&s, "calm", "INSERT INTO t VALUES (1)", vec![], 20);
    let next = file(&s, "calm", "INSERT INTO t VALUES (2)", vec![], 10);
    tick(cx);
    answer_id(cx, s.win, "approval-approve");
    // No poll passes: the next request opens at once, under the same pointer.
    assert_eq!(
        label_of(cx, s.win, "approval-sql").as_deref(),
        Some("INSERT INTO t VALUES (2)")
    );
    click_id(cx, s.win, "approval-approve");
    unanswered(cx, &s, &next, "as it opened");
    answer_id(cx, s.win, "approval-approve");
    assert_eq!(store(&s).claim(next.id()).unwrap(), Claim::Granted);
}

/// Whether a scrollbar thumb is painted along the right edge of the dialog's body.
fn body_bar(cx: &mut TestAppContext, s: &Started) -> bool {
    cx.update_window(s.win, |_, w, cx| {
        w.render_frame(cx);
        let scale = w.scale_factor();
        let body = w.find("approval-body").bounds().scale(scale);
        w.painted_quads().into_iter().any(|q| {
            q.bounds.size.width.0 <= 8. * scale
                && q.bounds.size.height.0 >= 20. * scale
                && q.bounds.left().0 >= body.right().0 - 12. * scale
                && q.bounds.right().0 <= body.right().0
                && q.bounds.top().0 >= body.top().0
                && q.bounds.bottom().0 <= body.bottom().0
                && q.background.as_solid().is_some_and(|c| c.a > 0.)
        })
    })
    .unwrap()
}

#[gpui_kit::test]
fn the_body_shows_its_bar_whenever_it_overflows(cx: &mut TestAppContext) {
    let s = started(cx, TOML);
    file(&s, "calm", DELETE1, vec![], 1);
    open_dialog(cx, &s);
    assert!(!body_bar(cx, &s), "a bar with nothing to scroll");
    let (w, h) = dbento_app::app::MIN_WINDOW;
    cx.simulate_window_resize(s.win, gpui_kit::size(px(w), px(h)));
    for _ in 0..5 {
        tick(cx);
    }
    assert!(body_bar(cx, &s), "no bar, though nothing was scrolled yet");
}

#[gpui_kit::test]
fn a_note_that_appears_scrolls_into_view(cx: &mut TestAppContext) {
    let s = started(cx, TOML);
    let (w, h) = dbento_app::app::MIN_WINDOW;
    cx.simulate_window_resize(s.win, gpui_kit::size(px(w), px(h)));
    let r = file(&s, "calm", DELETE1, vec![], 1);
    open_dialog(cx, &s);
    let moved = crate::scroll_areas::wheeled(cx, s.win, "approval-body", "approval-reason");
    assert_eq!(moved, px(-40.));
    swap_calm(&s);
    tick(cx);
    let (note, body) = cx
        .update_window(s.win, |_, w, cx| {
            w.render_frame(cx);
            let bounds = |id: &'static str| w.find(id).bounds();
            (bounds("approval-changed"), bounds("approval-body"))
        })
        .unwrap();
    assert!(
        note.top() >= body.top() && note.bottom() <= body.bottom(),
        "{note:?} is not inside {body:?}"
    );
    // The buttons stayed put, but what they answer now reads differently.
    click_id(cx, s.win, "approval-approve");
    unanswered(cx, &s, &r, "as the note appeared");
    // A note already read does not pull the body back up.
    let moved = crate::scroll_areas::wheeled(cx, s.win, "approval-body", "approval-reason");
    tick(cx);
    assert_eq!(moved, px(-40.));
    assert_eq!(
        crate::scroll_areas::wheeled(cx, s.win, "approval-body", "approval-reason"),
        px(-40.)
    );
}

#[gpui_kit::test]
fn a_line_break_in_the_target_shows_as_an_escape(cx: &mut TestAppContext) {
    let s = started(cx, &TOML.replace("c.db", "c\\nd.db"));
    click_id(cx, s.win, "rail-approvals");
    file(&s, "calm", DELETE1, vec![], 1);
    open_dialog(cx, &s);
    assert_eq!(
        label_of(cx, s.win, "approval-target").as_deref(),
        Some("c\\u{a}d.db")
    );
    assert_eq!(
        label_of(cx, s.win, ("approvals-pending", 0usize)).as_deref(),
        Some("calm \u{B7} c\\u{a}d.db \u{B7} DELETE FROM t WHERE a = 1")
    );
}

// Windows allows no line break in a folder name.
#[cfg(unix)]
#[gpui_kit::test]
fn hidden_characters_in_the_folder_name_show_as_escapes(cx: &mut TestAppContext) {
    let s = started(cx, TOML);
    let parent = tempfile::tempdir().unwrap();
    let ws = parent.path().join("we\u{202e}ird\nx");
    std::fs::create_dir(&ws).unwrap();
    std::fs::write(ws.join("dbento.toml"), TOML).unwrap();
    let target = crate::support::approval_target(&ws, "calm");
    let r = ApprovalRequest::new(&ws, "calm", target, DELETE1, Writes::Yes, vec![]);
    store(&s).request(&r).unwrap();
    open_dialog(cx, &s);
    assert_eq!(
        label_of(cx, s.win, "approval-workspace").as_deref(),
        Some("we\\u{202e}ird\\u{a}x")
    );
}

#[test]
fn only_a_bound_field_marks_a_request_changed() {
    let ws = tempfile::tempdir().unwrap();
    let toml = ws.path().join("dbento.toml");
    let text =
        "dbento = 1\n[connections.calm]\nengine = \"sqlite\"\npath = \"c.db\"\ncolor = \"green\"\n";
    std::fs::write(&toml, text).unwrap();
    let approvals = tempfile::tempdir().unwrap();
    let target = crate::support::approval_target(ws.path(), "calm");
    let r = ApprovalRequest::new(
        ws.path(),
        "calm",
        target,
        "DELETE FROM t",
        Writes::Yes,
        vec![],
    );
    ApprovalStore::open(approvals.path())
        .unwrap()
        .request(&r)
        .unwrap();
    std::fs::write(&toml, text.replace("green", "blue")).unwrap();
    let s = next_pending(approvals.path()).unwrap();
    assert_eq!(
        (s.color, s.production, s.unknown, s.changed),
        (Some(Color::Blue), false, false, false)
    );
    std::fs::write(&toml, text.replace("c.db", "d.db")).unwrap();
    let s = next_pending(approvals.path()).unwrap();
    assert_eq!(
        (s.color, s.production, s.unknown, s.changed),
        (None, true, false, true)
    );
}

/// Only a run's own session can tell where a tunnel leads, so the dialog reports no change for it.
#[tokio::test(flavor = "multi_thread")]
async fn a_tunnel_reads_as_changed_only_when_its_settings_did() {
    let net = dbento_testkit::ssh_net().await;
    let (dir, files) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let toml = dir.path().join("dbento.toml");
    let text = format!(
        "dbento = 1\n{}",
        crate::host_key_prompt::tunnelled(&net, "tun", net.db_host())
    );
    std::fs::write(&toml, &text).unwrap();
    let known = StatePaths::in_dir(files.path()).ssh_known_hosts;
    std::fs::create_dir_all(known.parent().unwrap()).unwrap();
    let line = format!("[127.0.0.1]:{} {}\n", net.ssh_port(), net.host_key());
    std::fs::write(&known, line).unwrap();
    let ws = Workspace::open(dir.path()).unwrap();
    let conn = ws.declared("tun").unwrap();
    let mut opts = SessionOptions::default();
    opts.ssh_env = Some(SshEnv::new(SshHome::new(files.path(), "tester"), known));
    opts.ssh_secrets.password = Some(Secret::new(SSH_PASSWORD));
    let password = Some(Secret::new(net.pg().password()));
    let session = connect(&ws, conn, password, opts).await.unwrap();
    let store = ApprovalStore::open(&files.path().join("approvals")).unwrap();
    let target = store.target_of(conn, &session.reached()).unwrap();
    session.close().await.unwrap();
    let r = ApprovalRequest::new(
        dir.path(),
        "tun",
        target,
        "DELETE FROM t",
        Writes::Yes,
        vec![],
    );
    store.request(&r).unwrap();
    let s = next_pending(store.dir()).unwrap();
    assert!(
        s.request.target().display().contains(" through "),
        "{:?}",
        s.request
    );
    assert_eq!((s.engine, s.changed), (Some(Engine::Postgres), false));
    assert_eq!(s.standing(), Standing::NeedsSession);
    let edited = text.replace("tls = \"off\"", "tls = \"off\"\nstatement_timeout = \"5s\"");
    assert_ne!(edited, text);
    std::fs::write(&toml, edited).unwrap();
    let s = next_pending(store.dir()).unwrap();
    assert!(s.changed);
    assert_eq!(s.standing(), Standing::Changed);
    // A call that only took the approval may still be refused once its session is up; one that
    // ran is settled.
    std::fs::write(&toml, &text).unwrap();
    store.decide(r.id(), Decision::Approve).unwrap();
    let (claim, _, ticket) = store.claim_run(r.id()).unwrap();
    assert_eq!(claim, Claim::Granted);
    let taken = read_again(store.dir(), r.clone()).unwrap();
    assert_eq!(taken.standing(), Standing::NeedsSession);
    store.record_run(&ticket.unwrap(), RunOutcome::Ran).unwrap();
    let ran = read_again(store.dir(), r).unwrap();
    assert_eq!(ran.standing(), Standing::Same);
}

const RLO_SQL: &str = "DELETE FROM t WHERE id = 1 \u{202E}-- x";
const HIDDEN_NOTE: &str =
    "This SQL contains invisible or control characters, shown here as \\u{\u{2026}}.";

#[gpui_kit::test]
fn hidden_characters_in_the_sql_show_as_escapes_with_a_warning(cx: &mut TestAppContext) {
    let s = started(cx, TOML);
    file(&s, "calm", RLO_SQL, vec![], 1);
    tick(cx);
    assert_eq!(
        label_of(cx, s.win, "approval-sql").as_deref(),
        Some("DELETE FROM t WHERE id = 1 \\u{202e}-- x")
    );
    assert_eq!(
        label_of(cx, s.win, "approval-hidden").as_deref(),
        Some(HIDDEN_NOTE)
    );
}

#[gpui_kit::test]
fn plain_sql_sits_in_a_scroll_box_without_the_warning(cx: &mut TestAppContext) {
    let s = started(cx, TOML);
    file(&s, "calm", "DELETE FROM t WHERE a = 1", vec![], 1);
    tick(cx);
    assert!(present(cx, s.win, "approval-sql-scroll"));
    assert!(!present(cx, s.win, "approval-hidden"));
    assert_eq!(
        label_of(cx, s.win, "approval-sql").as_deref(),
        Some("DELETE FROM t WHERE a = 1")
    );
}

#[gpui_kit::test]
fn a_long_statement_keeps_its_whole_text(cx: &mut TestAppContext) {
    let s = started(cx, TOML);
    let sql = (0..200)
        .map(|n| format!("SELECT {n};"))
        .collect::<Vec<_>>()
        .join("\n");
    file(&s, "calm", &sql, vec![], 1);
    tick(cx);
    assert_eq!(label_of(cx, s.win, "approval-sql"), Some(sql));
    assert_eq!(
        label_of(cx, s.win, "approval-sql-lines").as_deref(),
        Some("200 lines")
    );
}

#[gpui_kit::test]
fn approving_escaped_sql_grants_the_raw_statement(cx: &mut TestAppContext) {
    let s = started(cx, TOML);
    let r = file(&s, "calm", RLO_SQL, vec![], 1);
    tick(cx);
    answer_id(cx, s.win, "approval-approve");
    let raw_id = dbento_core::approval_id(s.dir.path(), "calm", RLO_SQL, r.target());
    assert_eq!(raw_id, r.id(), "the request is bound to the raw SQL");
    assert_eq!(store(&s).claim(&raw_id).unwrap(), Claim::Granted);
}

#[gpui_kit::test]
fn a_one_line_statement_is_counted_as_one_line(cx: &mut TestAppContext) {
    let s = started(cx, TOML);
    file(&s, "calm", "DELETE FROM t WHERE a = 1", vec![], 1);
    tick(cx);
    assert_eq!(
        label_of(cx, s.win, "approval-sql-lines").as_deref(),
        Some("1 line")
    );
}

#[gpui_kit::test]
fn a_hidden_character_in_a_shell_method_names_no_method(cx: &mut TestAppContext) {
    let s = started(cx, ENGINES);
    let sql = "db.orders.delete\u{1160}Many({})";
    file(&s, "docs", sql, vec![], 1);
    tick(cx);
    assert_eq!(
        label_of(cx, s.win, "approval-connection").as_deref(),
        Some("docs \u{B7} statement")
    );
    assert_eq!(
        label_of(cx, s.win, "approval-sql").as_deref(),
        Some("db.orders.delete\\u{1160}Many({})")
    );
}

const WITHDRAWN: &str =
    "The AI stopped waiting, so the request closed. If it asks again, a new request appears.";
const TOO_LATE: &str = "Too late: the AI stopped waiting and the request closed.";

#[test]
fn the_countdown_rounds_up_to_whole_seconds_and_ends_at_zero() {
    let now = UNIX_EPOCH + Duration::from_secs(1_000_000);
    let left = |ms| countdown(now + Duration::from_millis(ms), now);
    assert_eq!(left(32_000), Countdown::Left("0:32".into()));
    assert_eq!(left(31_200), Countdown::Left("0:32".into()));
    assert_eq!(left(400), Countdown::Left("0:01".into()));
    assert_eq!(left(65_000), Countdown::Left("1:05".into()));
    assert_eq!(left(600_000), Countdown::Left("10:00".into()));
    assert_eq!(left(0), Countdown::Done);
    assert_eq!(
        countdown(now - Duration::from_secs(3), now),
        Countdown::Done
    );
}

#[test]
fn the_countdown_line_reads_as_the_dialog_shows_it() {
    assert_eq!(
        countdown_line(&Countdown::Left("0:32".into())),
        "The AI is waiting for your answer: 0:32"
    );
    assert_eq!(countdown_line(&Countdown::Done), "Closing...");
}

#[test]
fn a_withdrawn_request_says_the_ai_stopped_waiting() {
    let n = answered_elsewhere_notice(Verdict::Withdrawn, Standing::Same);
    assert_eq!(n.text, WITHDRAWN);
    assert_eq!(n.kind, NoticeKind::Info);
    assert_eq!(too_late_notice().text, TOO_LATE);
    assert_eq!(too_late_notice().kind, NoticeKind::Info);
}

const SQL1: &str = "INSERT INTO t VALUES (1)";

#[gpui_kit::test]
fn a_dialog_closes_with_a_notice_when_the_ai_stops_waiting(cx: &mut TestAppContext) {
    let s = started(cx, TOML);
    let r = file(&s, "calm", SQL1, vec![], 1);
    tick(cx);
    assert!(present(cx, s.win, "approval-dialog"));
    assert_eq!(
        store(&s).withdraw(r.id(), r.time()).unwrap(),
        Withdraw::Withdrawn
    );
    wait_real(cx, "the dialog to close on the withdrawal", |cx| {
        tick(cx);
        !present(cx, s.win, "approval-dialog")
            && label_of(cx, s.win, "notice").as_deref() == Some(WITHDRAWN)
    });
    click_id(cx, s.win, "rail-approvals");
    assert_eq!(
        label_of(cx, s.win, ("approvals-decided", 0usize)).as_deref(),
        Some("calm \u{B7} c.db \u{B7} INSERT INTO t VALUES (1) \u{B7} no response")
    );
}

#[gpui_kit::test]
fn a_click_after_the_ai_stopped_waiting_says_too_late(cx: &mut TestAppContext) {
    let s = started(cx, TOML);
    let r = file(&s, "calm", SQL1, vec![], 1);
    tick(cx);
    store(&s).withdraw(r.id(), r.time()).unwrap();
    answer_id(cx, s.win, "approval-approve");
    wait_real(cx, "the too-late notice", |cx| {
        label_of(cx, s.win, "notice").as_deref() == Some(TOO_LATE)
    });
    assert_eq!(
        store(&s).claim(r.id()).unwrap(),
        Claim::None,
        "nothing was granted"
    );
}

#[gpui_kit::test]
fn an_answer_binds_to_the_filing_on_screen(cx: &mut TestAppContext) {
    let s = started(cx, TOML);
    let shown = file(&s, "calm", SQL1, vec![], 10);
    tick(cx);
    assert!(present(cx, s.win, "approval-dialog"));
    store(&s).withdraw(shown.id(), shown.time()).unwrap();
    let refiled = file(&s, "calm", SQL1, vec![], 0);
    answer_id(cx, s.win, "approval-approve");
    wait_real(cx, "the too-late notice", |cx| {
        label_of(cx, s.win, "notice").as_deref() == Some(TOO_LATE)
    });
    assert_eq!(
        store(&s).claim(shown.id()).unwrap(),
        Claim::None,
        "the newer filing was not approved"
    );
    let pending = store(&s).pending();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].time(), refiled.time());
}

#[gpui_kit::test]
fn a_refiling_within_one_poll_replaces_the_dialog(cx: &mut TestAppContext) {
    let s = started(cx, TOML);
    let shown = file(&s, "calm", SQL1, vec![], 10);
    tick(cx);
    store(&s).withdraw(shown.id(), shown.time()).unwrap();
    file(&s, "calm", SQL1, vec![], 0);
    wait_real(cx, "the old dialog to close", |cx| {
        tick(cx);
        label_of(cx, s.win, "notice").as_deref() == Some(WITHDRAWN)
    });
    wait_real(cx, "the new filing's dialog", |cx| {
        tick(cx);
        present(cx, s.win, "approval-dialog")
    });
    answer_id(cx, s.win, "approval-approve");
    assert_eq!(
        store(&s).claim(shown.id()).unwrap(),
        Claim::Granted,
        "the new filing was approved"
    );
}

const PREFIX: &str = "The AI is waiting for your answer: ";

#[gpui_kit::test]
fn a_waiting_call_shows_how_long_it_still_waits(cx: &mut TestAppContext) {
    let s = started(cx, TOML);
    let r = file(&s, "calm", SQL1, vec![], 1);
    let _guard = store(&s)
        .wait_start(r.id(), SystemTime::now() + Duration::from_secs(120))
        .unwrap();
    tick(cx);
    tick(cx);
    let line = label_of(cx, s.win, "approval-countdown").expect("the countdown shows");
    let left = line
        .strip_prefix(PREFIX)
        .unwrap_or_else(|| panic!("{line}"));
    assert!(left == "2:00" || left == "1:59", "{line}");
    assert!(!present(cx, s.win, "approval-countdown-done"));
}

#[gpui_kit::test]
fn without_a_waiting_call_no_countdown_shows(cx: &mut TestAppContext) {
    let s = started(cx, TOML);
    file(&s, "calm", SQL1, vec![], 1);
    tick(cx);
    tick(cx);
    assert!(present(cx, s.win, "approval-dialog"));
    assert!(!present(cx, s.win, "approval-countdown"));
    assert!(!present(cx, s.win, "approval-countdown-done"));
}

#[gpui_kit::test]
fn at_zero_the_answers_wait_and_a_later_deadline_frees_them(cx: &mut TestAppContext) {
    let s = started(cx, TOML);
    let r = file(&s, "calm", SQL1, vec![], 1);
    let soon = store(&s)
        // Far enough out that the watcher reads the marker live before it passes.
        .wait_start(r.id(), SystemTime::now() + Duration::from_secs(3))
        .unwrap();
    tick(cx);
    tick(cx);
    wait_real(cx, "the countdown to reach zero", |cx| {
        label_of(cx, s.win, "approval-countdown-done").as_deref() == Some("Closing...")
    });
    tick(cx);
    assert!(
        present(cx, s.win, "approval-countdown-done"),
        "a passed marker keeps the line"
    );
    answer_id(cx, s.win, "approval-approve");
    assert!(
        present(cx, s.win, "approval-dialog"),
        "a click at zero answers nothing"
    );
    assert!(!store(&s).answered(r.id()).unwrap(), "no grant at zero");
    drop(soon);
    let _later = store(&s)
        .wait_start(r.id(), SystemTime::now() + Duration::from_secs(120))
        .unwrap();
    tick(cx);
    assert!(
        present(cx, s.win, "approval-countdown"),
        "a later deadline shows again"
    );
    answer_id(cx, s.win, "approval-approve");
    assert!(
        store(&s).answered(r.id()).unwrap(),
        "the answers work again"
    );
}

/// A workspace whose engines read comments or statements each in their own way.
const ENGINES: &str = r#"dbento = 1
[connections.duck]
engine = "duckdb"
path = "d.duckdb"
[connections.pg]
engine = "postgres"
host = "h"
database = "d"
user = "u"
[connections.docs]
engine = "mongodb"
uri = "mongodb://h/shop"
[connections.calm]
engine = "sqlite"
path = "c.db"
"#;

/// The dialog's headline for `sql` filed on `conn`.
fn shown_headline(cx: &mut TestAppContext, conn: &str, sql: &str) -> String {
    let s = started(cx, ENGINES);
    file(&s, conn, sql, vec![], 1);
    tick(cx);
    assert!(!present(cx, s.win, "approval-unknown"), "{conn} resolves");
    label_of(cx, s.win, "approval-connection").expect("the dialog is open")
}

#[gpui_kit::test]
fn a_nested_comment_never_names_a_word_the_engine_skips(cx: &mut TestAppContext) {
    let sql = "/* /* */ SELECT */ DELETE FROM t RETURNING [1]";
    assert_eq!(shown_headline(cx, "duck", sql), "duck \u{B7} statement");
}

#[gpui_kit::test]
fn a_comment_ended_by_a_carriage_return_names_the_word_behind_it(cx: &mut TestAppContext) {
    let sql = "-- x\rDELETE FROM t WHERE a = 1\nINSERT";
    assert_eq!(shown_headline(cx, "pg", sql), "pg \u{B7} DELETE");
}

#[gpui_kit::test]
fn two_shell_statements_name_neither(cx: &mut TestAppContext) {
    let sql = "db.t.insertOne({a: 1}); db.t.drop()";
    assert_eq!(shown_headline(cx, "docs", sql), "docs \u{B7} statement");
}

#[gpui_kit::test]
fn a_plain_shell_method_is_named(cx: &mut TestAppContext) {
    let sql = "db.t.deleteMany({})";
    assert_eq!(shown_headline(cx, "docs", sql), "docs \u{B7} deleteMany");
}

#[gpui_kit::test]
fn a_connection_changed_since_filing_names_no_verb(cx: &mut TestAppContext) {
    let s = started(cx, ENGINES);
    file(&s, "calm", "DELETE FROM t WHERE a = 1", vec![], 1);
    let changed = ENGINES.replace("c.db", "other.db");
    std::fs::write(s.dir.path().join("dbento.toml"), changed).unwrap();
    tick(cx);
    assert_eq!(
        label_of(cx, s.win, "approval-connection").as_deref(),
        Some("calm \u{B7} statement")
    );
}

#[gpui_kit::test]
fn an_unlimited_merge_says_so_in_the_dialog(cx: &mut TestAppContext) {
    let s = started(cx, ENGINES);
    let sql = "MERGE INTO t USING u ON true WHEN MATCHED THEN DELETE";
    file(&s, "duck", sql, vec![Unguarded::MergeWithoutCondition], 1);
    tick(cx);
    assert_eq!(
        label_of(cx, s.win, "approval-class").as_deref(),
        Some("MERGE without a condition")
    );
    assert_eq!(
        label_of(cx, s.win, "approval-connection").as_deref(),
        Some("duck \u{B7} MERGE")
    );
    assert!(approve_is_danger(
        false,
        &[Unguarded::MergeWithoutCondition]
    ));
}

#[gpui_kit::test]
fn the_dialog_names_the_connection_of_a_masked_target(cx: &mut TestAppContext) {
    let s = started(cx, FLAGGED);
    file(&s, "shop", "DELETE FROM t WHERE a = 1", vec![], 1);
    tick(cx);
    assert_eq!(
        label_of(cx, s.win, "approval-connection").as_deref(),
        Some("shop \u{B7} DELETE")
    );
    assert_eq!(
        label_of(cx, s.win, "approval-target").as_deref(),
        Some("u@h:5432/(withheld) (withheld: `database` of `shop` in dbento.toml)")
    );
}

const FLAGGED: &str = "dbento = 1\n[connections.shop]\nengine = \"postgres\"\nhost = \"h\"\nuser = \"u\"\ndatabase = \"app:hunter2@h\"\n";

#[test]
fn an_older_requests_target_is_shown_masked() {
    let (dir, approvals) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let toml = dir.path().join("dbento.toml");
    let shown = || {
        let listed = pending_requests(approvals.path()).pop().unwrap();
        let asked = next_pending(approvals.path()).unwrap().request;
        let again = read_again(approvals.path(), asked.clone()).unwrap().request;
        assert_eq!(listed.target().display(), asked.target().display());
        assert_eq!(listed.target().display(), again.target().display());
        assert_eq!(
            (listed.connection(), listed.id()),
            ("shop", asked.id()),
            "the call stays the same"
        );
        listed.target().clone()
    };
    std::fs::write(&toml, FLAGGED).unwrap();
    let filed = crate::support::approval_target(dir.path(), "shop");
    let r = ApprovalRequest::new(
        dir.path(),
        "shop",
        filed.clone(),
        "DROP TABLE t",
        Writes::Yes,
        vec![],
    );
    ApprovalStore::open(approvals.path())
        .unwrap()
        .request(&r)
        .unwrap();
    // An older version stored the target as written.
    let file = approvals
        .path()
        .join("inbox")
        .join(format!("{}.json", r.id()));
    let mut raw: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
    raw["target_display"] = "u@h:5432/app:hunter2@h".into();
    std::fs::write(&file, raw.to_string()).unwrap();

    assert_eq!(shown().display(), filed.display(), "the target of now");
    assert_eq!(shown().fingerprint(), filed.fingerprint());
    std::fs::write(&toml, FLAGGED.replace("\"u\"", "\"other\"")).unwrap();
    assert_eq!(shown().display(), "(withheld)", "another target by now");
    std::fs::write(&toml, FLAGGED.replace("app:hunter2@h", "d")).unwrap();
    assert_eq!(
        shown().display(),
        "u@h:5432/app:hunter2@h",
        "nothing is flagged, so the text is not judged"
    );
}

#[gpui_kit::test]
fn the_side_bar_says_how_many_requests_wait(cx: &mut TestAppContext) {
    let s = started(cx, TOML);
    let told = |cx: &mut TestAppContext| {
        cx.update_window(s.win, |_, w, cx| {
            w.render_frame(cx);
            w.find("rail-approvals").description().map(str::to_owned)
        })
        .unwrap()
    };
    let line = "Allow or deny data changes an AI asks for";
    assert_eq!(told(cx).as_deref(), Some(line));
    file(&s, "calm", "INSERT INTO t VALUES (1)", vec![], 1);
    tick(cx);
    assert_eq!(told(cx), Some(format!("1 waiting. {line}")));
}
