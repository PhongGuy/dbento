//! The AI page while its file changes under it: another window, a hand edit, or a save that
//! cannot finish. Nothing ends up looser than the page showed, and every refusal is seen.
use crate::settings_ai::{commit, field, key, mine, open_ai, policy};
use crate::support::{Started, click_id, label_of, present, started};
use dbento_core::Limit;
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{AppContext as _, Entity, TestAppContext, VisualTestContext};
use serde_json::{Value, json};

use dbento_app::settings_dialog::SettingsView;

pub(crate) const TOML: &str =
    "dbento = 1\n[connections.lite]\nengine = \"sqlite\"\npath = \"app.db\"\n";
pub(crate) const CHANGED: &str = "Another Dbento window changed the AI settings";

/// Writes `entry` as another window or a text editor would, and returns the file's text.
pub(crate) fn outside(s: &Started, entry: Value) -> String {
    let text = json!({"v": 1, "workspaces": {key(s): entry}}).to_string();
    std::fs::write(policy(s), &text).unwrap();
    text
}
pub(crate) fn rows(ceiling: u64) -> Value {
    json!({"limits": {"max_rows": {"ceiling": ceiling}}})
}
pub(crate) fn text(s: &Started) -> String {
    std::fs::read_to_string(policy(s)).unwrap()
}
pub(crate) fn error(cx: &mut TestAppContext, s: &Started) -> String {
    label_of(cx, s.win, "settings-ai-error").unwrap_or_default()
}
pub(crate) fn focus(
    cx: &mut TestAppContext,
    s: &Started,
    view: &Entity<SettingsView>,
    limit: Limit,
) {
    let input = view.read_with(cx, |v, _| v.ai_ceiling_input(limit).unwrap());
    cx.update_window(s.win, |_, w, cx| input.update(cx, |st, cx| st.focus(w, cx)))
        .unwrap();
    cx.run_until_parked();
}
pub(crate) fn reactivate(cx: &mut TestAppContext, s: &Started) {
    VisualTestContext::from_window(s.win, cx).deactivate_window();
    cx.run_until_parked();
    cx.update_window(s.win, |_, w, _| w.activate_window())
        .unwrap();
    cx.run_until_parked();
}

#[gpui_kit::test]
fn passing_through_a_field_does_not_round_a_hand_written_ceiling(cx: &mut TestAppContext) {
    let s = started(cx, TOML);
    let before = outside(&s, json!({"limits": {"byte_budget": {"ceiling": 70_001}}}));
    let view = open_ai(cx, &s);
    assert_eq!(field(cx, &view, Limit::ByteBudget), "68.4");
    focus(cx, &s, &view, Limit::ByteBudget);
    focus(cx, &s, &view, Limit::MaxRows);
    assert_eq!(text(&s), before, "a blur");
    commit(cx, &s, &view, Limit::ByteBudget, "68.4");
    assert_eq!(text(&s), before, "Enter on the same text");
    commit(cx, &s, &view, Limit::ByteBudget, "70");
    assert_eq!(mine(&s)["limits"]["byte_budget"]["ceiling"], 70 * 1024);
}

#[gpui_kit::test]
fn a_ceiling_typed_over_a_stale_one_is_refused_once(cx: &mut TestAppContext) {
    let s = started(cx, TOML);
    outside(&s, rows(3000));
    let view = open_ai(cx, &s);
    let before = outside(&s, rows(1000));
    commit(cx, &s, &view, Limit::MaxRows, "2000");
    assert_eq!(text(&s), before);
    assert!(error(cx, &s).starts_with(CHANGED));
    assert_eq!(
        error(cx, &s),
        format!("{CHANGED}, so this was not saved. The AI settings page shows the current values.")
    );
    assert_eq!(label_of(cx, s.win, "notice"), Some(error(cx, &s)));
    assert_eq!(
        field(cx, &view, Limit::MaxRows),
        "1000",
        "the field shows the file even while it has focus"
    );
    commit(cx, &s, &view, Limit::MaxRows, "2000");
    assert_eq!(mine(&s)["limits"]["max_rows"]["ceiling"], 2000);
    assert!(!present(cx, s.win, "settings-ai-error"));
}

#[gpui_kit::test]
fn a_field_that_kept_its_old_text_refuses_with_what_it_showed(cx: &mut TestAppContext) {
    let s = started(cx, TOML);
    outside(&s, rows(3000));
    let view = open_ai(cx, &s);
    focus(cx, &s, &view, Limit::MaxRows);
    outside(&s, rows(1000));
    // The page has read the new value, but the field in use was left alone.
    reactivate(cx, &s);
    assert_eq!(field(cx, &view, Limit::MaxRows), "3000");
    let before = text(&s);
    commit(cx, &s, &view, Limit::MaxRows, "2000");
    assert_eq!(text(&s), before);
    assert!(error(cx, &s).starts_with(CHANGED));
    assert_eq!(field(cx, &view, Limit::MaxRows), "1000");
}

#[gpui_kit::test]
fn leaving_a_field_with_stale_text_shows_the_file_and_writes_nothing(cx: &mut TestAppContext) {
    let s = started(cx, TOML);
    outside(&s, rows(3000));
    let view = open_ai(cx, &s);
    focus(cx, &s, &view, Limit::MaxRows);
    let before = outside(&s, rows(1000));
    reactivate(cx, &s);
    focus(cx, &s, &view, Limit::CellCut);
    assert_eq!(field(cx, &view, Limit::MaxRows), "1000");
    assert_eq!(text(&s), before);
}

#[gpui_kit::test]
fn the_switch_does_not_turn_on_over_a_ceiling_the_page_never_showed(cx: &mut TestAppContext) {
    let s = started(cx, TOML);
    let view = open_ai(cx, &s);
    let before = outside(&s, rows(5000));
    click_id(cx, s.win, "settings-ai-enabled");
    assert_eq!(text(&s), before);
    assert!(error(cx, &s).starts_with(CHANGED));
    assert_eq!(field(cx, &view, Limit::MaxRows), "5000");
    click_id(cx, s.win, "settings-ai-enabled");
    assert_eq!(mine(&s)["enabled"], true, "the user has seen it now");
}

#[gpui_kit::test]
fn a_tightening_lands_on_a_stale_page(cx: &mut TestAppContext) {
    let s = started(cx, TOML);
    let view = open_ai(cx, &s);
    outside(&s, rows(5000));
    click_id(cx, s.win, "settings-ai-lock-max_rows");
    let limit = json!({"ceiling": 5000, "locked": true});
    assert_eq!(mine(&s)["limits"]["max_rows"], limit);
    assert_eq!(field(cx, &view, Limit::MaxRows), "5000");
    assert!(!present(cx, s.win, "settings-ai-error"));
}

#[gpui_kit::test]
fn two_quick_loosenings_both_land(cx: &mut TestAppContext) {
    let s = started(cx, TOML);
    let view = open_ai(cx, &s);
    let input = view.read_with(cx, |v, _| v.ai_ceiling_input(Limit::MaxRows).unwrap());
    // Every edit is made before the first save returns.
    cx.update_window(s.win, |_, w, cx| {
        for text in ["1500", "2000"] {
            input.update(cx, |st, cx| {
                st.focus(w, cx);
                st.set_value(text, w, cx);
            });
            w.render_frame(cx);
            w.press("enter", cx);
        }
        w.click("settings-ai-enabled", cx);
    })
    .unwrap();
    cx.run_until_parked();
    assert_eq!(mine(&s)["limits"]["max_rows"]["ceiling"], 2000);
    assert_eq!(mine(&s)["enabled"], true);
    assert_eq!(field(cx, &view, Limit::MaxRows), "2000");
    assert!(!present(cx, s.win, "settings-ai-error"));
}

#[gpui_kit::test]
fn a_page_shows_the_file_again_when_its_window_is_activated(cx: &mut TestAppContext) {
    let s = started(cx, TOML);
    let view = open_ai(cx, &s);
    let before = outside(&s, rows(2500));
    assert_eq!(field(cx, &view, Limit::MaxRows), "1000", "no file watching");
    reactivate(cx, &s);
    assert_eq!(field(cx, &view, Limit::MaxRows), "2500");
    assert_eq!(text(&s), before);
}

#[gpui_kit::test]
fn a_save_that_finds_the_file_locked_says_so_and_keeps_the_page(cx: &mut TestAppContext) {
    let s = started(cx, TOML);
    outside(&s, rows(3000));
    let view = open_ai(cx, &s);
    let before = text(&s);
    let lock = s.files.path().join("ai_policy.json.lock");
    let held = std::fs::File::create(lock).unwrap();
    held.lock().unwrap();
    commit(cx, &s, &view, Limit::MaxRows, "1200");
    assert_eq!(text(&s), before);
    assert_eq!(error(cx, &s), "Another window is saving; try again.");
    assert_eq!(field(cx, &view, Limit::MaxRows), "3000", "what still holds");
    held.unlock().unwrap();
    commit(cx, &s, &view, Limit::MaxRows, "1200");
    assert_eq!(mine(&s)["limits"]["max_rows"]["ceiling"], 1200);
}

#[gpui_kit::test]
fn a_failed_save_is_seen_after_the_dialog_has_closed(cx: &mut TestAppContext) {
    let s = started(cx, TOML);
    let view = open_ai(cx, &s);
    let input = view.read_with(cx, |v, _| v.ai_ceiling_input(Limit::MaxRows).unwrap());
    drop(view);
    std::fs::write(policy(&s), "not json").unwrap();
    cx.update_window(s.win, |_, w, cx| {
        input.update(cx, |st, cx| {
            st.focus(w, cx);
            st.set_value("1500", w, cx);
        });
        w.render_frame(cx);
        w.press("enter", cx);
        w.click("settings-close", cx);
    })
    .unwrap();
    drop(input);
    cx.run_until_parked();
    assert!(!present(cx, s.win, "settings-dialog"));
    let says = label_of(cx, s.win, "notice").expect("a notice in the window");
    assert!(says.starts_with("The AI settings were not saved"), "{says}");
    assert_eq!(text(&s), "not json");
}
