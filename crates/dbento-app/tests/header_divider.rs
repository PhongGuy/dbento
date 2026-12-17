//! The result grid's header dividers: visible at rest, plain on hover, in both modes.
use crate::support::{self, contrast};
use dbento_app::theme;
use gpui_kit::TestAppContext;
use gpui_kit::component::{ActiveTheme as _, ThemeMode};

#[gpui_kit::test]
fn dividers_read_on_the_header_and_the_selected_column(cx: &mut TestAppContext) {
    support::init(cx);
    for mode in [ThemeMode::Dark, ThemeMode::Light] {
        cx.update(|cx| {
            theme::set_mode(mode, None, cx);
            let t = cx.theme().clone();
            let (idle, hover) = (theme::header_divider(cx), theme::header_divider_hover(cx));
            let (on_head, on_active) =
                (contrast(idle, t.table_head), contrast(idle, t.table_active));
            assert!(
                (1.5..=3.0).contains(&on_head),
                "{mode:?} idle on head {on_head}"
            );
            assert!(
                (1.3..=3.0).contains(&on_active),
                "{mode:?} idle on active {on_active}"
            );
            assert!(
                contrast(hover, t.table_head) >= 3.0,
                "{mode:?} hover on head"
            );
            assert!(
                contrast(hover, t.table_active) >= 3.0,
                "{mode:?} hover on active"
            );
        });
    }
}
