//! The export dialog: which format the loaded rows are written as, asked before the file.

use std::cell::Cell;
use std::rc::Rc;

use dbento_core::export::ExportFormatKind;
use gpui_kit::base::Selectable as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::{Disableable as _, WindowExt as _, v_flex};
use gpui_kit::{
    App, FocusHandle, InteractiveElement as _, ParentElement, StatefulInteractiveElement as _,
    Styled, TestSupportExt as _, Window, div, px,
};

use crate::confirm::{ChoiceStyle, DIALOG_WIDTH, dialog_top, footer, frame, title_row, with_keys};
use crate::{theme, ui};

/// What the export dialog offers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExportAsk {
    /// Whether SQL INSERT can be picked: the result names a table on an engine with INSERT.
    pub insert: bool,
    /// The format chosen when the dialog opens.
    pub initial: ExportFormatKind,
}

/// The formats in the order the dialog lists them, with their button ids and labels.
const FORMATS: [(ExportFormatKind, &str, &str); 7] = [
    (ExportFormatKind::Csv, "export-format-csv", "CSV"),
    (ExportFormatKind::Tsv, "export-format-tsv", "TSV"),
    (ExportFormatKind::Json, "export-format-json", "JSON"),
    (
        ExportFormatKind::JsonLines,
        "export-format-jsonl",
        "JSON Lines",
    ),
    (
        ExportFormatKind::Markdown,
        "export-format-markdown",
        "Markdown",
    ),
    (
        ExportFormatKind::Insert,
        "export-format-insert",
        "SQL INSERT",
    ),
    (ExportFormatKind::Xlsx, "export-format-xlsx", "XLSX"),
];

/// Dialog `export-dialog`: one button per format (`export-format-csv`, `-tsv`, `-json`,
/// `-jsonl`, `-markdown`, `-insert`, `-xlsx`; INSERT disabled when `!insert`),
/// `export-dialog-cancel` (Escape) and `export-save` (Enter). The receiver yields the chosen
/// kind once on Export; closing it sends nothing.
pub fn ask_export(
    spec: ExportAsk,
    window: &mut Window,
    cx: &mut App,
) -> async_channel::Receiver<ExportFormatKind> {
    let (tx, rx) = async_channel::bounded(1);
    let chosen = Rc::new(Cell::new(spec.initial));
    // Export takes the first focus once the first frame is drawn, so the ring sits on what
    // Enter presses: picking a format is harmless, and the save dialog still follows.
    let (save_focus, focused): (FocusHandle, _) = (cx.focus_handle(), Rc::new(Cell::new(false)));
    window.defer(cx, move |window, cx| {
        window.open_dialog(cx, move |dialog, window, cx| {
            if !focused.replace(true) {
                let handle = save_focus.clone();
                window.defer(cx, move |window, cx| handle.focus(window, cx));
            }
            // The choice is the dialog's own state, painted as the selected row; a click only
            // moves it, and Export sends whatever it holds then.
            let rows = FORMATS.iter().map(|&(kind, id, label)| {
                let chosen = Rc::clone(&chosen);
                let on = chosen.get() == kind;
                Button::new(id)
                    .ghost()
                    .w_full()
                    .h(px(28.))
                    .label(label)
                    .accessibility_label(label)
                    .selected(on)
                    .disabled(kind == ExportFormatKind::Insert && !spec.insert)
                    .on_click(move |_, window, _| {
                        chosen.set(kind);
                        window.refresh();
                    })
            });
            let cancel = with_keys(
                ui::secondary(Button::new("export-dialog-cancel"))
                    .label("Cancel")
                    .h(px(32.)),
                Some("Esc"),
                ChoiceStyle::Neutral,
                cx,
            )
            .on_click(|_, window, cx| window.close_dialog(cx));
            let save = {
                let (tx, chosen) = (tx.clone(), Rc::clone(&chosen));
                let button = Button::new("export-save")
                    .label("Export")
                    .h(px(32.))
                    .primary()
                    .track_focus(&save_focus);
                with_keys(button, Some("\u{23CE}"), ChoiceStyle::Primary, cx).on_click(
                    move |_, window, cx| {
                        let _ = tx.try_send(chosen.get());
                        window.close_dialog(cx);
                    },
                )
            };
            let ok = {
                let (tx, chosen) = (tx.clone(), Rc::clone(&chosen));
                move |_: &_, _: &mut Window, _: &mut App| {
                    let _ = tx.try_send(chosen.get());
                    true
                }
            };
            frame(dialog, DIALOG_WIDTH, None, cx)
                .margin_top(dialog_top(window))
                .on_ok(ok)
                .child(
                    v_flex()
                        .id("export-dialog")
                        .aria_label("Export loaded rows")
                        .test_support()
                        .child(title_row(None, "Export loaded rows", cx))
                        .child(
                            v_flex()
                                .gap_3()
                                .px_4()
                                .pt_2()
                                .pb_4()
                                .child(div().text_sm().text_color(theme::dim(cx)).child(
                                    "A file name ending in a known extension picks its own format.",
                                ))
                                .child(v_flex().children(rows)),
                        )
                        .child(footer(cx).child(div().flex_1()).child(cancel).child(save)),
                )
        });
    });
    rx
}
