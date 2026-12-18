//! The grouped target picker: where a script opens, chosen from headed groups of rows or
//! through the dialog's last button.

use gpui_kit::component::button::Button;
use gpui_kit::component::scroll::ScrollbarAxis;
use gpui_kit::component::{ActiveTheme as _, WindowExt as _, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    App, InteractiveElement as _, ParentElement as _, SharedString,
    StatefulInteractiveElement as _, Styled as _, TestSupportExt as _, Window, div, px,
};

use crate::confirm::{DIALOG_WIDTH, dialog_top, footer, frame, sql_box, sql_preview, title_row};
use crate::scroll::ScrollArea as _;
use crate::ui;

/// One headed group of target rows.
#[derive(Debug, Clone)]
pub struct PickGroup {
    /// Shown above the rows.
    pub heading: SharedString,
    /// One label per row.
    pub rows: Vec<SharedString>,
}

/// What the target picker shows.
#[derive(Debug, Clone)]
pub struct TargetAsk {
    /// The dialog title.
    pub title: SharedString,
    /// Text shown boxed under the title.
    pub preview: Option<SharedString>,
    /// The groups, top to bottom.
    pub groups: Vec<PickGroup>,
    /// The label of the button that picks a target some other way.
    pub choose: SharedString,
}

/// The user's pick.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Picked {
    /// A row, numbered flat across the groups.
    Row(usize),
    /// The choose button.
    Choose,
}

/// Opens the picker: `target-dialog` labelled by the title, `target-preview` by the preview,
/// `("target-group", g)` by each heading, `("target-row", n)` by each row, then `target-choose`
/// and `target-cancel`. Yields one pick; Cancel or Escape closes it and sends nothing.
pub fn pick_target(
    spec: TargetAsk,
    window: &mut Window,
    cx: &mut App,
) -> async_channel::Receiver<Picked> {
    let (tx, rx) = async_channel::bounded(1);
    window.defer(cx, move |window, cx| {
        // Made once here: the builder runs every frame and must not rebuild the preview.
        let preview = (spec.preview.clone()).map(|text| (sql_preview(&text, window, cx), text));
        window.open_dialog(cx, move |dialog, window, cx| {
            let theme = cx.theme();
            let (muted, fg, hover, radius) = (
                theme.muted_foreground,
                theme.foreground,
                theme.list_hover,
                theme.radius,
            );
            // Rows are numbered on through the groups, so one index names any row.
            let mut n = 0;
            let groups: Vec<_> = (spec.groups.iter().enumerate())
                .map(|(g, group)| {
                    let rows: Vec<_> = (group.rows.iter())
                        .map(|label| {
                            let (ix, tx) = (n, tx.clone());
                            n += 1;
                            div()
                                .id(("target-row", ix))
                                .aria_label(label.clone())
                                .test_support()
                                .flex()
                                .items_center()
                                .w_full()
                                .h(px(28.))
                                .px(px(8.))
                                .rounded(radius)
                                .text_sm()
                                .text_color(muted)
                                .cursor_pointer()
                                .hover(move |s| s.bg(hover).text_color(fg))
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .overflow_hidden()
                                        .whitespace_nowrap()
                                        .text_ellipsis_start()
                                        .child(label.clone()),
                                )
                                .on_click(move |_, window, cx| {
                                    let _ = tx.try_send(Picked::Row(ix));
                                    window.close_dialog(cx);
                                })
                        })
                        .collect();
                    v_flex()
                        .child(
                            div()
                                .id(("target-group", g))
                                .aria_label(group.heading.clone())
                                .test_support()
                                .child(ui::section_label(&group.heading, cx).mb(px(4.))),
                        )
                        .children(rows)
                })
                .collect();
            let choose = {
                let tx = tx.clone();
                ui::secondary(Button::new("target-choose"))
                    .label(spec.choose.clone())
                    .h(px(32.))
                    .on_click(move |_, window, cx| {
                        let _ = tx.try_send(Picked::Choose);
                        window.close_dialog(cx);
                    })
            };
            let cancel = ui::secondary(Button::new("target-cancel"))
                .label("Cancel")
                .h(px(32.))
                .on_click(|_, window, cx| window.close_dialog(cx));
            frame(dialog, DIALOG_WIDTH, None, cx)
                .margin_top(dialog_top(window))
                .child(
                    v_flex()
                        .id("target-dialog")
                        .aria_label(spec.title.clone())
                        .test_support()
                        .child(title_row(None, spec.title.clone(), cx))
                        .child(
                            v_flex()
                                .gap_3()
                                .px_4()
                                .pt_2()
                                .pb_4()
                                .when_some(preview.clone(), |el, (state, text)| {
                                    el.child(
                                        div()
                                            .id("target-preview")
                                            .aria_label(text.clone())
                                            .test_support()
                                            .child(sql_box(text, &state, cx)),
                                    )
                                })
                                .child(
                                    v_flex()
                                        .id("target-list")
                                        .gap_2()
                                        .max_h(px(240.))
                                        .children(groups)
                                        .scrolls(ScrollbarAxis::Vertical),
                                ),
                        )
                        .child(footer(cx).child(div().flex_1()).child(choose).child(cancel)),
                )
        });
    });
    rx
}
