//! Every scroll area outside the result grid draws the grid's scrollbar: a source check finds
//! an area that scrolls without the shared wrapper.

use crate::scroll_layout::{bounds, click_at, wheel};
use crate::support::{click_id, form, launched, opened, present};
use gpui_kit::component::Theme;
use gpui_kit::component::scroll::ScrollbarMode;
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{AnyWindowHandle, AppContext as _, Pixels, TestAppContext, px, size};

/// Areas that scroll without the wrapper on purpose: file, element id, why.
const UNWRAPPED: &[(&str, &str, &str)] = &[
    (
        "shell.rs",
        "tab-scroll",
        "a tab strip: an overlay bar would cover the tab labels",
    ),
    (
        "results_pane.rs",
        "statement-tabs",
        "a tab strip: an overlay bar would cover the tab labels",
    ),
];

/// Every source file of the app: its file name and text.
fn sources() -> Vec<(String, String)> {
    fn scan(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
        for e in std::fs::read_dir(dir).unwrap() {
            let p = e.unwrap().path();
            if p.is_dir() {
                scan(&p, out)
            } else if p.extension().is_some_and(|x| x == "rs") {
                out.push(p)
            }
        }
    }
    let mut files = Vec::new();
    scan(
        &std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src"),
        &mut files,
    );
    files
        .into_iter()
        .map(|p| {
            let name = p.file_name().unwrap().to_string_lossy().to_string();
            (name, std::fs::read_to_string(&p).unwrap())
        })
        .collect()
}

/// The id of the element a scroll call sits on: the first string literal on the nearest
/// `.id(` line at or above the call.
fn id_above(lines: &[&str], at: usize) -> String {
    lines[..=at]
        .iter()
        .rev()
        .take(16)
        .find_map(|l| l.split_once(".id(").map(|(_, rest)| rest))
        .and_then(|rest| rest.split('"').nth(1))
        .unwrap_or("<no id>")
        .to_owned()
}

/// The id a `uniform_list(` call names: the first string literal on its line or the two after.
fn id_after(lines: &[&str], at: usize) -> String {
    lines[at..]
        .iter()
        .take(3)
        .find_map(|l| l.split('"').nth(1))
        .unwrap_or("<no id>")
        .to_owned()
}

fn listed(file: &str, id: &str) -> bool {
    UNWRAPPED.iter().any(|(f, i, _)| *f == file && *i == id)
}

#[test]
fn every_scroll_area_has_a_scrollbar() {
    const SCROLLS: [&str; 3] = [
        "overflow_scroll()",
        "overflow_x_scroll()",
        "overflow_y_scroll()",
    ];
    let mut problems = Vec::new();
    let mut seen: Vec<(String, String)> = Vec::new();
    for (file, text) in sources() {
        if file == "scroll.rs" {
            continue;
        }
        let lines: Vec<&str> = text.lines().collect();
        let (mut lists, mut wrapped) = (0, 0);
        for (n, line) in lines.iter().enumerate() {
            if line.trim_start().starts_with("//") {
                continue;
            }
            if SCROLLS.iter().any(|c| line.contains(c)) {
                let id = id_above(&lines, n);
                if !listed(&file, &id) {
                    problems.push(format!(
                        "{file}:{}: `{id}` scrolls without `.scrolls(..)` from crate::scroll",
                        n + 1
                    ));
                }
                seen.push((file.clone(), id));
            }
            if line.contains("uniform_list(") {
                lists += 1;
                seen.push((file.clone(), id_after(&lines, n)));
            }
            if line.contains("scroll_list(") {
                wrapped += 1;
            }
            if line.contains("ListState::new") {
                problems.push(format!(
                    "{file}:{}: a gpui list draws no scrollbar; use uniform_list with scroll_list",
                    n + 1
                ));
            }
        }
        if lists != wrapped {
            problems.push(format!(
                "{file}: {lists} uniform lists to wrap but {wrapped} scroll_list calls"
            ));
        }
    }
    for (file, id, _) in UNWRAPPED {
        if !seen.iter().any(|(f, i)| f == file && i == id) {
            problems.push(format!(
                "{file}: `{id}` is listed but no longer scrolls on its own"
            ));
        }
    }
    assert!(problems.is_empty(), "{}", problems.join("\n"));
}

/// Wheels `area` up 40 px, then clicks low on its right edge, where the bar's track lies.
/// Returns how far `content` moved for each.
fn wheel_then_click_the_track(
    cx: &mut TestAppContext,
    win: AnyWindowHandle,
    area: &'static str,
    content: &'static str,
) -> (Pixels, Pixels) {
    let body = bounds(cx, win, area);
    let start = bounds(cx, win, content).top();
    wheel(cx, win, area, 0., -40.);
    let wheeled = bounds(cx, win, content).top();
    assert_eq!(bounds(cx, win, area), body, "the bar takes no room");
    click_at(
        cx,
        win,
        area,
        body.size.width - px(6.),
        body.size.height - px(6.),
    );
    let clicked = bounds(cx, win, content).top();
    (wheeled - start, clicked - wheeled)
}

#[gpui_kit::test]
fn the_settings_body_draws_the_grids_bar(cx: &mut TestAppContext) {
    let o = launched(cx, "", "");
    click_id(cx, o.win, "rail-settings");
    click_id(cx, o.win, "settings-nav-keyboard");
    let body = bounds(cx, o.win, "settings-body");
    let page = bounds(cx, o.win, "settings-page-keyboard");
    assert!(
        page.bottom() > body.bottom() + px(300.),
        "the Keyboard page overflows: {page:?} in {body:?}"
    );
    let (wheeled, clicked) =
        wheel_then_click_the_track(cx, o.win, "settings-body", "settings-page-keyboard");
    assert_eq!(wheeled, px(-40.));
    assert!(
        clicked < px(-100.),
        "a click on the track moved the page {clicked:?}"
    );
}

#[gpui_kit::test]
fn the_connection_body_draws_the_grids_bar(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    cx.simulate_window_resize(o.win, size(px(900.), px(480.)));
    cx.update_window(o.win, |_, w, cx| w.press("ctrl-shift-n", cx))
        .unwrap();
    cx.run_until_parked();
    let _form = form(cx, &o);
    let (wheeled, clicked) = wheel_then_click_the_track(cx, o.win, "conn-body", "conn-name");
    assert_eq!(wheeled, px(-40.));
    assert!(
        clicked < px(-100.),
        "a click on the track moved the form {clicked:?}"
    );
}

/// The window's height: no part of a dialog may end below it.
fn window_bottom(cx: &mut TestAppContext, win: AnyWindowHandle) -> Pixels {
    cx.update_window(win, |_, w, _| w.viewport_size().height)
        .unwrap()
}

/// Asserts each of `buttons` ends inside both the window and the dialog's surface.
pub fn reachable(cx: &mut TestAppContext, win: AnyWindowHandle, buttons: &[&'static str]) {
    let bottom = window_bottom(cx, win);
    let surface = bounds(cx, win, "surface").bottom();
    for id in buttons {
        let button = bounds(cx, win, *id);
        assert!(
            button.bottom() <= bottom,
            "`{id}` ends at {:?}, below the window's {bottom:?}",
            button.bottom()
        );
        assert!(
            button.bottom() <= surface,
            "`{id}` ends at {:?}, below the surface's {surface:?}",
            button.bottom()
        );
    }
}

/// Wheels `area` up 40 px and returns how far `content` moved.
pub fn wheeled(
    cx: &mut TestAppContext,
    win: AnyWindowHandle,
    area: &'static str,
    content: impl Into<gpui_kit::ElementId> + Clone,
) -> Pixels {
    let start = bounds(cx, win, content.clone()).top();
    wheel(cx, win, area, 0., -40.);
    bounds(cx, win, content).top() - start
}

#[gpui_kit::test]
fn the_import_dialog_keeps_its_footer_in_a_small_window(cx: &mut TestAppContext) {
    let o = crate::import_dialog::opened(cx, "");
    cx.simulate_window_resize(o.win, size(px(480.), px(320.)));
    crate::import_dialog::dialog(cx, &o, "id,name\n1,a\n2,b\n");
    reachable(cx, o.win, &["import-close", "import-run"]);
    assert_eq!(wheeled(cx, o.win, "import-body", "import-format"), px(-40.));
}

#[gpui_kit::test]
fn the_import_dialog_keeps_its_top_in_a_roomy_window(cx: &mut TestAppContext) {
    let o = crate::import_dialog::opened(cx, "");
    cx.simulate_window_resize(o.win, size(px(900.), px(480.)));
    crate::import_dialog::dialog(cx, &o, "id,name\n1,a\n");
    assert_eq!(
        bounds(cx, o.win, "surface").top(),
        dbento_app::confirm::DIALOG_TOP
    );
}

#[gpui_kit::test]
fn the_target_picker_keeps_its_footer_in_a_small_window(cx: &mut TestAppContext) {
    use dbento_app::target_pick::{PickGroup, TargetAsk, pick_target};
    let o = opened(cx, "", "", 0);
    cx.simulate_window_resize(o.win, size(px(480.), px(320.)));
    let group = |heading: &str| PickGroup {
        heading: heading.to_owned().into(),
        rows: (0..8).map(|n| format!("{heading} {n}").into()).collect(),
    };
    let spec = TargetAsk {
        title: "Open in".into(),
        preview: None,
        groups: vec![group("Recent"), group("Workspace")],
        choose: "Choose database file...".into(),
    };
    let _rx = cx
        .update_window(o.win, |_, w, cx| pick_target(spec, w, cx))
        .unwrap();
    cx.run_until_parked();
    reachable(cx, o.win, &["target-choose", "target-cancel"]);
    // The list takes the wheel first; once at its end, the next wheel moves the body.
    wheel(cx, o.win, "target-list", 0., -1000.);
    assert_eq!(wheeled(cx, o.win, "target-list", "target-list"), px(-40.));
}

/// The import dialog on a 30-column file of 20 rows, in a window tall enough to show the
/// whole preview without scrolling the dialog's body.
fn wide_preview(cx: &mut TestAppContext) -> AnyWindowHandle {
    let o = crate::import_dialog::opened(cx, "");
    cx.simulate_window_resize(o.win, size(px(900.), px(900.)));
    let line = |f: &dyn Fn(usize) -> String| (0..30).map(f).collect::<Vec<_>>().join(",");
    let mut text = line(&|c| format!("c{c}")) + "\n";
    for r in 0..20 {
        text += &(line(&|c| format!("v{r}x{c}")) + "\n");
    }
    crate::import_dialog::dialog(cx, &o, &text);
    crate::support::wait_real(cx, "the preview", |cx| {
        crate::support::present(cx, o.win, "import-preview-cell-0-0")
    });
    o.win
}

#[gpui_kit::test]
fn the_import_preview_scrolls_sideways_under_its_header(cx: &mut TestAppContext) {
    let win = wide_preview(cx);
    let cell = "import-preview-cell-0-0";
    let start = bounds(cx, win, cell).left();
    wheel(cx, win, "import-preview", -400., 0.);
    let moved = bounds(cx, win, cell).left() - start;
    assert!(moved < px(0.), "a sideways wheel moved the cells {moved:?}");
    assert_eq!(
        bounds(cx, win, ("import-preview-head", 0usize)).left(),
        bounds(cx, win, cell).left(),
        "the header follows the cells sideways"
    );
    // Past the end the offset clamps, and the last column still lines up with its header.
    wheel(cx, win, "import-preview", -10000., 0.);
    assert_eq!(
        bounds(cx, win, ("import-preview-head", 29usize)).left(),
        bounds(cx, win, "import-preview-cell-0-29").left(),
        "the header follows the cells to their end"
    );
}

#[gpui_kit::test]
fn the_import_preview_header_stays_put_vertically(cx: &mut TestAppContext) {
    let win = wide_preview(cx);
    let head = ("import-preview-head", 0usize);
    let (head_top, row_top) = (
        bounds(cx, win, head).top(),
        bounds(cx, win, "import-preview-cell-0-0").top(),
    );
    wheel(cx, win, "import-preview", 0., -40.);
    assert_eq!(
        bounds(cx, win, head).top(),
        head_top,
        "the header stayed put"
    );
    assert_eq!(
        bounds(cx, win, "import-preview-cell-0-0").top() - row_top,
        px(-40.),
        "a vertical wheel moved the rows"
    );
}

/// Settings open in the smallest window the app allows.
fn small_settings(cx: &mut TestAppContext) -> AnyWindowHandle {
    let o = launched(cx, "", "");
    cx.simulate_window_resize(o.win, size(px(480.), px(320.)));
    click_id(cx, o.win, "rail-settings");
    o.win
}

/// Asserts the nav item `id` lies wholly inside the page list and the window.
fn shown_in_nav(cx: &mut TestAppContext, win: AnyWindowHandle, id: &'static str) {
    let nav = bounds(cx, win, "settings-nav");
    let item = bounds(cx, win, id);
    let bottom = window_bottom(cx, win).min(bounds(cx, win, "settings-sidebar").bottom());
    assert!(
        item.top() >= nav.top() && item.bottom() <= nav.bottom() && item.bottom() <= bottom,
        "`{id}` at {item:?} is outside the list {nav:?} or below {bottom:?}"
    );
}

#[gpui_kit::test]
fn the_settings_page_list_scrolls_in_a_small_window(cx: &mut TestAppContext) {
    let win = small_settings(cx);
    let search = bounds(cx, win, "settings-search");
    let last = "settings-nav-updates";
    // The list keeps its rows at full height rather than squeezing them to fit.
    for page in dbento_app::settings_index::SettingsPage::ALL {
        let id = format!("settings-nav-{}", page.slug());
        let item = bounds(cx, win, gpui_kit::SharedString::from(id.clone()));
        assert_eq!(item.size.height, px(28.), "`{id}` is squeezed");
    }
    let before = bounds(cx, win, last).top();
    wheel(cx, win, "settings-nav", 0., -1000.);
    assert!(
        bounds(cx, win, last).top() < before,
        "the wheel moved the list"
    );
    assert_eq!(
        bounds(cx, win, "settings-search"),
        search,
        "the search stays put"
    );
    shown_in_nav(cx, win, last);
    click_id(cx, win, last);
    assert!(crate::support::present(cx, win, "settings-page-updates"));
}

#[gpui_kit::test]
fn the_settings_arrow_keys_reveal_the_page_they_select(cx: &mut TestAppContext) {
    let win = small_settings(cx);
    click_id(cx, win, "settings-nav-appearance");
    for _ in 1..dbento_app::settings_index::SettingsPage::ALL.len() {
        cx.update_window(win, |_, w, cx| w.press("down", cx))
            .unwrap();
        cx.run_until_parked();
    }
    assert!(crate::support::present(cx, win, "settings-page-updates"));
    shown_in_nav(cx, win, "settings-nav-updates");
}

#[gpui_kit::test]
fn a_sideways_wheel_over_the_preview_leaves_the_body_alone(cx: &mut TestAppContext) {
    let win = wide_preview(cx);
    let cell = "import-preview-cell-0-0";
    let (body_top, start) = (
        bounds(cx, win, "import-format").top(),
        bounds(cx, win, cell).left(),
    );
    // Past the end, so a sideways delta the preview cannot take has to stop there too.
    wheel(cx, win, cell, -10000., 0.);
    assert!(bounds(cx, win, cell).left() < start, "the cells moved left");
    assert_eq!(
        bounds(cx, win, "import-format").top(),
        body_top,
        "the body did not scroll"
    );
}

#[gpui_kit::test]
fn a_sideways_wheel_over_the_preview_header_leaves_the_body_alone(cx: &mut TestAppContext) {
    let win = wide_preview(cx);
    let body_top = bounds(cx, win, "import-format").top();
    wheel(cx, win, ("import-preview-head", 0usize), -400., 0.);
    assert_eq!(
        bounds(cx, win, "import-format").top(),
        body_top,
        "the body did not scroll"
    );
}

#[gpui_kit::test]
fn the_ai_page_scrolls_in_the_settings_body_of_a_small_window(cx: &mut TestAppContext) {
    let win = small_settings(cx);
    // The page list is cut short too; reveal its later items before choosing the AI page.
    wheel(cx, win, "settings-nav", 0., -1000.);
    click_id(cx, win, "settings-nav-ai");
    // Bring the log into the body's view, then wheel over it: the body moves, so the log is
    // a plain list and not a scroller of its own.
    for _ in 0..50 {
        if bounds(cx, win, "settings-ai-log").top()
            < bounds(cx, win, "settings-body").bottom() - px(24.)
        {
            break;
        }
        wheel(cx, win, "settings-body", 0., -40.);
    }
    assert!(
        wheeled(cx, win, "settings-ai-log", "settings-page-ai") < px(0.),
        "a wheel over the log scrolls the body"
    );
    wheel(cx, win, "settings-body", 0., -5000.);
    let (last, body) = (
        bounds(cx, win, "settings-ai-safety-login"),
        bounds(cx, win, "settings-body"),
    );
    assert!(
        last.top() >= body.top() && last.bottom() <= window_bottom(cx, win),
        "{last:?} in {body:?}"
    );
}

/// The bar hides until the user scrolls, whatever the desktop's own setting is.
fn hide_bars_at_rest(cx: &mut TestAppContext) {
    cx.update(|cx| Theme::set_scrollbar_mode(ScrollbarMode::Scrolling, cx));
    cx.run_until_parked();
}

#[gpui_kit::test]
fn a_wheel_over_the_settings_body_shows_its_bar(cx: &mut TestAppContext) {
    let o = launched(cx, "", "");
    hide_bars_at_rest(cx);
    click_id(cx, o.win, "rail-settings");
    click_id(cx, o.win, "settings-nav-keyboard");
    let (wheeled, clicked) =
        wheel_then_click_the_track(cx, o.win, "settings-body", "settings-page-keyboard");
    assert_eq!(wheeled, px(-40.));
    assert!(clicked < px(-100.), "the track took no click: {clicked:?}");
}

#[gpui_kit::test]
fn a_wheel_over_the_palette_shows_its_bar(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    hide_bars_at_rest(cx);
    cx.update_window(o.win, |_, w, cx| w.press("ctrl-shift-p", cx))
        .unwrap();
    cx.run_until_parked();
    let third = ("palette-row", 2usize);
    let start = bounds(cx, o.win, third).top();
    wheel(cx, o.win, third, 0., -20.);
    assert_eq!(bounds(cx, o.win, third).top() - start, px(-20.));
    let list = bounds(cx, o.win, "palette");
    click_at(
        cx,
        o.win,
        "palette",
        list.size.width - px(6.),
        list.size.height - px(12.),
    );
    assert!(
        present(cx, o.win, "palette"),
        "the click ran a row instead of reaching the track"
    );
    assert!(!present(cx, o.win, third), "the list did not move");
}
