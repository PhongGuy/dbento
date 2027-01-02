//! The export dialog: which rows (the loaded ones shown or the whole result) and in which format,
//! asked before the file.

use std::cell::Cell;
use std::rc::Rc;

use dbento_core::export::ExportFormatKind;
use gpui_kit::base::Selectable as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::{Disableable as _, Sizable as _, WindowExt as _, v_flex};
use gpui_kit::{
    App, FocusHandle, InteractiveElement as _, ParentElement, StatefulInteractiveElement as _,
    Styled, TestSupportExt as _, Window, div, px,
};

use crate::confirm::{
    ChoiceStyle, DIALOG_WIDTH, answers, dialog_top, footer, frame, title_row, with_keys,
};
use crate::labels::group_digits;
use crate::tab_model::WholeExport;
use crate::{theme, ui};

/// What the export dialog offers.
#[derive(Debug, Clone)]
pub struct ExportAsk {
    /// Whether SQL INSERT can be picked: the result names a table on an engine with INSERT.
    pub insert: bool,
    /// The format chosen when the dialog opens.
    pub initial: ExportFormatKind,
    /// The rows shown, for the "Loaded rows (N)" or "Filtered rows (N)" scope.
    pub loaded_rows: u64,
    /// Whether column filters hide loaded rows, which every text then says.
    pub filtered: bool,
    /// The whole result when it can be exported by running it again; None hides that scope.
    pub whole: Option<WholeExport>,
}

/// What Export answers: the format, whether the whole result is exported, and whether CSV and
/// TSV cells a spreadsheet would run as formulas are escaped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExportChoice {
    /// The format picked in the list.
    pub kind: ExportFormatKind,
    /// The whole result, run again, rather than the loaded rows.
    pub whole: bool,
    /// Formula cells get a leading `'`; only ever true with CSV or TSV picked.
    pub escape_formulas: bool,
}

/// Whether `kind` offers formula escaping: the delimited formats a spreadsheet opens as text.
fn escapable(kind: ExportFormatKind) -> bool {
    matches!(kind, ExportFormatKind::Csv | ExportFormatKind::Tsv)
}

/// What the Whole result scope warns about once picked: the timeout always, and the parked
/// result that stops fetching and the filters it leaves aside.
fn whole_note(whole: &WholeExport, filtered: bool) -> String {
    let mut note = "The statement timeout covers the whole export.".to_owned();
    if whole.parked {
        note.push_str(" The loaded result stops fetching.");
    }
    if filtered {
        note.push_str(" The column filters do not apply.");
    }
    note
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

/// Dialog `export-dialog`: the scope (`export-scope-loaded`, and `export-scope-whole` with its
/// `export-scope-note` when `whole` is Some), one button per format (`export-format-csv`,
/// `-tsv`, `-json`, `-jsonl`, `-markdown`, `-insert`, `-xlsx`; INSERT disabled when `!insert`),
/// `export-escape-formulas` while CSV or TSV is picked (off at every open), `export-dialog-cancel`
/// (Escape) and `export-save` (Enter). The receiver yields the choice
/// once on Export; closing it sends nothing.
pub fn ask_export(
    spec: ExportAsk,
    window: &mut Window,
    cx: &mut App,
) -> async_channel::Receiver<ExportChoice> {
    let (tx, rx) = async_channel::bounded(1);
    let chosen = Rc::new(Cell::new(spec.initial));
    let whole = Rc::new(Cell::new(false));
    let escape = Rc::new(Cell::new(false));
    let insert = spec.insert;
    let which = if spec.filtered { "Filtered" } else { "Loaded" };
    let loaded_label = format!("{which} rows ({})", group_digits(spec.loaded_rows));
    let note = spec.whole.as_ref().map(|w| whole_note(w, spec.filtered));
    let loaded_title = match &note {
        _ if spec.filtered => "Export filtered rows",
        Some(_) => "Export rows",
        None => "Export loaded rows",
    };
    // Export takes the first focus once the first frame is drawn, so the ring sits on what
    // Enter presses: picking a format is harmless, and the save dialog still follows.
    let (save_focus, focused): (FocusHandle, _) = (cx.focus_handle(), Rc::new(Cell::new(false)));
    window.defer(cx, move |window, cx| {
        window.open_dialog(cx, move |dialog, window, cx| {
            if !focused.replace(true) {
                let handle = save_focus.clone();
                window.defer(cx, move |window, cx| handle.focus(window, cx));
            }
            let title = if whole.get() {
                "Export the whole result"
            } else {
                loaded_title
            };
            // The choices are the dialog's own state, painted as the selected rows; a click only
            // moves one, and Export sends whatever they hold then.
            let scope_row = |id: &'static str, label: String, is_whole: bool| {
                let whole = Rc::clone(&whole);
                Button::new(id)
                    .ghost()
                    .w_full()
                    .h(px(28.))
                    .label(label.clone())
                    .accessibility_label(label)
                    .selected(whole.get() == is_whole)
                    .on_click(move |_, window, _| {
                        whole.set(is_whole);
                        window.refresh();
                    })
            };
            let scopes = v_flex()
                .child(scope_row(
                    "export-scope-loaded",
                    loaded_label.clone(),
                    false,
                ))
                .children(note.is_some().then(|| {
                    scope_row(
                        "export-scope-whole",
                        "Whole result: runs the statement again, read-only".to_owned(),
                        true,
                    )
                }));
            let shown_note = note.clone().filter(|_| whole.get()).map(|text| {
                div()
                    .id("export-scope-note")
                    .aria_label(text.clone())
                    .test_support()
                    .text_sm()
                    .text_color(theme::dim(cx))
                    .child(text)
            });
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
                    .disabled(kind == ExportFormatKind::Insert && !insert)
                    .on_click(move |_, window, _| {
                        chosen.set(kind);
                        window.refresh();
                    })
            });
            let escape_row = escapable(chosen.get()).then(|| {
                let escape = Rc::clone(&escape);
                Checkbox::new("export-escape-formulas")
                    .small()
                    .label("Prefix ' to cells a spreadsheet would run as formulas")
                    .checked(escape.get())
                    .on_click(move |&on: &bool, window, _| {
                        escape.set(on);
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
            let answer = {
                let (chosen, whole, escape) =
                    (Rc::clone(&chosen), Rc::clone(&whole), Rc::clone(&escape));
                move || ExportChoice {
                    kind: chosen.get(),
                    whole: whole.get(),
                    escape_formulas: escape.get() && escapable(chosen.get()),
                }
            };
            let save = {
                let (tx, answer) = (tx.clone(), answer.clone());
                let button = Button::new("export-save")
                    .label("Export")
                    .h(px(32.))
                    .primary()
                    .track_focus(&save_focus);
                with_keys(button, Some("\u{23CE}"), ChoiceStyle::Primary, cx).on_click(
                    move |_, window, cx| {
                        let _ = tx.try_send(answer());
                        window.close_dialog(cx);
                    },
                )
            };
            let ok = {
                let tx = tx.clone();
                move |_: &mut Window, _: &mut App| {
                    let _ = tx.try_send(answer());
                    true
                }
            };
            frame(dialog, DIALOG_WIDTH, None, cx)
                .margin_top(dialog_top(window))
                .on_ok(answers(ok))
                .child(
                    v_flex()
                        .id("export-dialog")
                        .aria_label(title)
                        .test_support()
                        .child(title_row(None, title, cx))
                        .child(
                            v_flex()
                                .gap_3()
                                .px_4()
                                .pt_2()
                                .pb_4()
                                .child(v_flex().children(rows))
                                .children(escape_row)
                                .child(div().text_sm().text_color(theme::dim(cx)).child(
                                    "A file name ending in a known extension picks its own format.",
                                ))
                                .child(scopes)
                                .children(shown_note),
                        )
                        .child(footer(cx).child(div().flex_1()).child(cancel).child(save)),
                )
        });
    });
    rx
}
