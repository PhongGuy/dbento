use crate::support;
use dbento_app::app::{MIN_WINDOW, start, window_options, window_options_for};
use gpui_kit::base::Root;
use gpui_kit::component::Theme;
use gpui_kit::{AppContext as _, TestAppContext};
#[gpui_kit::test]
fn start_opens_a_themed_window_with_the_shell(cx: &mut TestAppContext) {
    support::init(cx);
    let files = tempfile::tempdir().unwrap();
    let (win, shell) = support::start(cx, support::services(files.path()), None).unwrap();
    assert!(support::present(cx, win, "shell"));
    assert_eq!(
        shell.read_with(cx, |s, _| s.requested().map(|p| p.to_path_buf())),
        None
    );
    cx.update(|cx| {
        let t = Theme::global(cx);
        assert_eq!(t.dark_theme.name.as_ref(), dbento_app::theme::DARK);
        assert_eq!(t.light_theme.name.as_ref(), dbento_app::theme::LIGHT);
        assert_eq!(t.font_family.as_ref(), "Inter");
        assert_eq!(t.mono_font_family.as_ref(), "JetBrains Mono");
    });
}
#[test]
fn the_window_is_titled_dbento() {
    let o = window_options();
    assert_eq!(
        o.titlebar.as_ref().and_then(|t| t.title.clone()),
        Some("Dbento".into())
    );
    assert_eq!(o.app_id.as_deref(), Some("dbento-app"));
}
#[test]
fn linux_windows_draw_their_own_title_bar() {
    // The kit title bar is the only one: a compositor bar above it would double it.
    let expected = cfg!(target_os = "linux").then_some(gpui_kit::WindowDecorations::Client);
    assert_eq!(window_options().window_decorations, expected);
}
#[test]
fn the_window_cannot_be_resized_below_its_minimum() {
    let min = Some(gpui_kit::size(
        gpui_kit::px(MIN_WINDOW.0),
        gpui_kit::px(MIN_WINDOW.1),
    ));
    assert_eq!(window_options().window_min_size, min);
    let saved = dbento_app::app::WindowState {
        x: 0.,
        y: 0.,
        width: 900.,
        height: 600.,
        maximized: false,
    };
    assert_eq!(window_options_for(Some(&saved)).window_min_size, min);
}
#[gpui_kit::test]
fn the_start_task_resolves_to_the_open_window_and_its_shell(cx: &mut TestAppContext) {
    support::init(cx);
    let files = tempfile::tempdir().unwrap();
    let (win, shell) =
        support::resolve(cx, |cx| start(support::services(files.path()), None, cx)).unwrap();
    assert!(
        cx.update(|cx| cx.windows().contains(&win)),
        "the resolved handle is an open window"
    );
    let content = cx
        .update_window(win, |root, _, cx| {
            root.downcast::<Root>()
                .map(|r| r.read(cx).view().entity_id())
        })
        .unwrap();
    assert_eq!(
        content.ok(),
        Some(shell.entity_id()),
        "the window's root holds the resolved shell"
    );
}

/// An empty window's content.
struct Blank;
impl gpui_kit::Render for Blank {
    fn render(
        &mut self,
        _: &mut gpui_kit::Window,
        _: &mut gpui_kit::Context<Self>,
    ) -> impl gpui_kit::IntoElement {
        gpui_kit::div()
    }
}

// Dropping the kit's task doesn't keep its window from opening, so nothing may rely on that.
#[gpui_kit::test]
fn a_dropped_open_window_task_still_opens_its_window(cx: &mut TestAppContext) {
    support::init(cx);
    cx.update(|cx| {
        drop(gpui_kit::open_window(Default::default(), cx, |_, cx| {
            cx.new(|_| Blank)
        }))
    });
    cx.run_until_parked();
    assert_eq!(cx.update(|cx| cx.windows().len()), 1);
}
