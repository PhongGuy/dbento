//! The import dialog: the CSV options, a preview of the file and the per-column mapping, around
//! one [`ImportForm`]. The dialog owns the form, so closing it drops the form.

use std::sync::Arc;

use dbento_core::data_import::{ReadError, preview_file};
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenu, PopupMenuItem};
use gpui_kit::component::{ActiveTheme as _, Disableable as _, Sizable as _, WindowExt as _};
use gpui_kit::component::{h_flex, v_flex};
use gpui_kit::{
    App, AppContext as _, Context, InteractiveElement as _, IntoElement, ParentElement as _,
    Render, SharedString, StatefulInteractiveElement as _, Styled as _, TestSupportExt as _,
    WeakEntity, Window, div, px,
};

use crate::confirm::{dialog_top, footer, frame, title_row};
use crate::import_data::{
    Delimiter, ImportForm, NullChoice, PREVIEW_ROWS, Quote, preview_row_label,
};
use crate::ui;

/// The dialog's width: wider than an ask, so a preview row and a mapping row fit.
const WIDTH: f32 = 560.;

/// The import dialog's view of one form.
pub struct ImportDialog {
    form: ImportForm,
    // Numbers the preview reads; an answer to anything but the newest is dropped. Until the
    // newest is answered, the form's preview and mapping are for older options.
    asked: u64,
    answered: u64,
}

impl ImportDialog {
    /// Opens the dialog on `form` and starts its first preview. The returned handle is weak:
    /// the open dialog holds the only strong one, so closing it drops the form.
    pub fn open(form: ImportForm, window: &mut Window, cx: &mut App) -> WeakEntity<Self> {
        let view = cx.new(|cx| {
            let mut dialog = Self {
                form,
                asked: 0,
                answered: 0,
            };
            dialog.reread(cx);
            dialog
        });
        let weak = view.downgrade();
        window.defer(cx, move |window, cx| {
            window.open_dialog(cx, move |dialog, window, cx| {
                frame(dialog, px(WIDTH), None, cx)
                    .margin_top(dialog_top(window))
                    .child(view.clone())
            });
        });
        weak
    }

    /// The form the dialog edits.
    pub fn form(&self) -> &ImportForm {
        &self.form
    }

    // Applies one option change and reads the preview again under it.
    fn change(&mut self, edit: impl FnOnce(&mut ImportForm), cx: &mut Context<Self>) {
        edit(&mut self.form);
        self.reread(cx);
        cx.notify();
    }

    // Reads the preview off the UI thread; a later read supersedes this one, so only the
    // answer matching the newest number lands in the form.
    fn reread(&mut self, cx: &mut Context<Self>) {
        self.asked += 1;
        let asked = self.asked;
        let (path, format) = (self.form.path().to_owned(), self.form.format());
        let read = crate::tokio_bridge::spawn(cx, async move {
            tokio::task::spawn_blocking(move || preview_file(&path, &format, PREVIEW_ROWS))
                .await
                .unwrap_or_else(|e| Err(ReadError::Io(e.to_string())))
        });
        cx.spawn(async move |this, cx| {
            let preview = read
                .await
                .unwrap_or_else(|e| Err(ReadError::Io(e.to_string())));
            let _ = this.update(cx, |dialog, cx| {
                if dialog.asked == asked {
                    dialog.answered = asked;
                    dialog.form.set_preview(preview);
                    cx.notify();
                }
            });
        })
        .detach();
    }

    // Points file column `column` at `table_column`, or skips it.
    fn pick(&mut self, column: usize, table_column: Option<String>, cx: &mut Context<Self>) {
        self.form.set_mapping(column, table_column);
        cx.notify();
    }

    // Why the import cannot run, once the file has been read at least once.
    fn problem(&self) -> Option<String> {
        let read = self.form.preview().is_some() || self.form.preview_error().is_some();
        read.then(|| self.form.request().err()).flatten()
    }
}

impl Render for ImportDialog {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let this = cx.entity().downgrade();
        let rel = self.form.target().relation();
        let title = format!("Import into {}.{}", rel.schema(), rel.name());
        let options = self.options(&this, window, cx);
        let preview = self.preview_rows(cx);
        let mapping = self.mapping_rows(&this, cx);
        let problem = self.problem();
        let danger = cx.theme().danger;
        let run = Button::new("import-run")
            .primary()
            .label("Import")
            .h(px(32.))
            .disabled(
                problem.is_some() || self.form.preview().is_none() || self.asked != self.answered,
            );
        let close = ui::secondary(Button::new("import-close"))
            .label("Close")
            .h(px(32.))
            .on_click(|_, window, cx| window.close_dialog(cx));
        v_flex()
            .id("import-dialog")
            .aria_label(title.clone())
            .test_support()
            .child(title_row(None, title, cx))
            .child(
                v_flex()
                    .gap_3()
                    .px_4()
                    .pt_2()
                    .pb_4()
                    .child(options)
                    .child(section("Preview", preview, cx))
                    .child(section("Columns", mapping, cx))
                    .children(problem.map(|text| {
                        div()
                            .id("import-error")
                            .aria_label(text.clone())
                            .test_support()
                            .text_sm()
                            .text_color(danger)
                            .child(text)
                    })),
            )
            .child(footer(cx).child(div().flex_1()).child(close).child(run))
    }
}

impl ImportDialog {
    // The four option rows, each a segmented control whose pick re-reads the preview.
    fn options(
        &self,
        this: &WeakEntity<Self>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let form = &self.form;
        let null = match &form.null {
            NullChoice::EmptyUnquoted => 0,
            NullChoice::Text(marker) if marker == "NULL" => 2,
            NullChoice::Text(_) => 1,
            NullChoice::Never => 3,
        };
        let header = ui::segmented_ids(
            "import-header",
            &[
                ("import-header-on", "Header"),
                ("import-header-off", "No header"),
            ],
            usize::from(!form.header),
            on_pick(this, |f, ix| f.header = ix == 0),
            window,
            cx,
        );
        let delimiter = ui::segmented_ids(
            "import-delim",
            &[
                ("import-delim-comma", ","),
                ("import-delim-semicolon", ";"),
                ("import-delim-tab", "Tab"),
                ("import-delim-pipe", "|"),
            ],
            match form.delimiter {
                Delimiter::Comma => 0,
                Delimiter::Semicolon => 1,
                Delimiter::Tab => 2,
                Delimiter::Pipe => 3,
            },
            on_pick(this, |f, ix| {
                f.delimiter = match ix {
                    1 => Delimiter::Semicolon,
                    2 => Delimiter::Tab,
                    3 => Delimiter::Pipe,
                    _ => Delimiter::Comma,
                }
            }),
            window,
            cx,
        );
        let quote = ui::segmented_ids(
            "import-quote",
            &[("import-quote-double", "\""), ("import-quote-single", "'")],
            usize::from(form.quote == Quote::Single),
            on_pick(this, |f, ix| {
                f.quote = if ix == 1 {
                    Quote::Single
                } else {
                    Quote::Double
                }
            }),
            window,
            cx,
        );
        let null = ui::segmented_ids(
            "import-null",
            &[
                ("import-null-empty", "Empty"),
                ("import-null-backslash", "\\N"),
                ("import-null-word", "NULL"),
                ("import-null-never", "Never"),
            ],
            null,
            on_pick(this, |f, ix| {
                f.null = match ix {
                    1 => NullChoice::Text("\\N".into()),
                    2 => NullChoice::Text("NULL".into()),
                    3 => NullChoice::Never,
                    _ => NullChoice::EmptyUnquoted,
                }
            }),
            window,
            cx,
        );
        let row = |label: &'static str, control: gpui_kit::AnyElement| {
            h_flex()
                .gap_3()
                .child(div().w(px(96.)).text_sm().child(label))
                .child(control)
        };
        v_flex()
            .gap_2()
            .child(row("First row", header.into_any_element()))
            .child(row("Delimiter", delimiter.into_any_element()))
            .child(row("Quote", quote.into_any_element()))
            .child(row("NULL is", null.into_any_element()))
    }

    // One line per preview record, each cell shown escaped by the form's label helper.
    fn preview_rows(&self, cx: &App) -> impl IntoElement + use<> {
        let muted = cx.theme().muted_foreground;
        let rows = self.form.preview().map_or(&[][..], |p| p.rows.as_slice());
        v_flex()
            .id("import-preview")
            .max_h(px(160.))
            .overflow_y_scroll()
            .children(rows.iter().enumerate().map(|(r, row)| {
                let label: SharedString = preview_row_label(row).into();
                div()
                    .id(("import-preview-row", r))
                    .aria_label(label.clone())
                    .test_support()
                    .text_sm()
                    .text_color(muted)
                    .whitespace_nowrap()
                    .overflow_hidden()
                    .text_ellipsis()
                    .child(label)
            }))
    }

    // One row per file column: its escaped name, then a dropdown of skip and the table's
    // columns that sets the column it fills.
    fn mapping_rows(&self, this: &WeakEntity<Self>, cx: &App) -> impl IntoElement + use<> {
        let table: Arc<[String]> = self.form.table_columns().into();
        let names = self.form.file_column_labels();
        let mapping = self.form.mapping();
        let muted = cx.theme().muted_foreground;
        v_flex()
            .id("import-mapping")
            .gap_1()
            .max_h(px(200.))
            .overflow_y_scroll()
            .children(names.into_iter().enumerate().map(|(i, name)| {
                let current = mapping.get(i).cloned().flatten();
                let shown: SharedString = current.clone().unwrap_or_else(|| "skip".into()).into();
                let (this, table) = (this.clone(), Arc::clone(&table));
                let name: SharedString = name.into();
                h_flex()
                    .gap_3()
                    .child(
                        div()
                            .id(("import-file-column", i))
                            .aria_label(name.clone())
                            .test_support()
                            .w(px(180.))
                            .text_sm()
                            .text_color(muted)
                            .whitespace_nowrap()
                            .overflow_hidden()
                            .text_ellipsis()
                            .child(name),
                    )
                    .child(
                        ui::MenuButton::new(
                            Button::new(("import-map", i))
                                .ghost()
                                .xsmall()
                                .label(shown)
                                .dropdown_caret(true),
                        )
                        .dropdown_menu(move |menu, _, _| {
                            map_menu(menu, &this, i, &table, current.as_deref())
                        }),
                    )
            }))
    }
}

// The pick handler of one option control: applies `edit` with the picked index, then re-reads.
fn on_pick(
    this: &WeakEntity<ImportDialog>,
    edit: impl Fn(&mut ImportForm, usize) + 'static,
) -> impl Fn(&usize, &mut Window, &mut App) + 'static {
    let this = this.clone();
    move |&ix, _, cx| {
        let _ = this.update(cx, |dialog, cx| dialog.change(|f| edit(f, ix), cx));
    }
}

// The mapping menu of file column `column`: "skip" at 0, then each table column, the current
// choice checked.
fn map_menu(
    menu: PopupMenu,
    this: &WeakEntity<ImportDialog>,
    column: usize,
    table: &[String],
    current: Option<&str>,
) -> PopupMenu {
    let choices = std::iter::once(None).chain(table.iter().map(|c| Some(c.clone())));
    choices.enumerate().fold(menu, |menu, (n, choice)| {
        let label: SharedString = choice.clone().unwrap_or_else(|| "skip".into()).into();
        let checked = choice.as_deref() == current;
        let this = this.clone();
        let row = PopupMenuItem::element(move |_, _| {
            div()
                .id(("import-map-pick", n))
                .aria_label(label.clone())
                .test_support()
                .child(label.clone())
        })
        .checked(checked)
        .on_click(move |_, _, cx| {
            let _ = this.update(cx, |dialog, cx| dialog.pick(column, choice.clone(), cx));
        });
        menu.item(row)
    })
}

// A titled block of the dialog body.
fn section(title: &str, body: impl IntoElement, cx: &App) -> gpui_kit::Div {
    v_flex()
        .gap_1()
        .child(ui::section_label(title, cx))
        .child(body)
}
