//! The import dialog: the format, encoding and reader options, a preview of the file and the
//! per-column mapping, around one [`ImportForm`], then the run with its progress and Stop and the
//! commit prompt. The dialog owns the form and the run's progress, so closing it drops the form
//! and stops the run.

use std::cell::Cell;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use dbento_core::data_import::{
    self, ImportError, ImportProgress, ImportRequest, PreviewError, ReadError, TextEncoding,
    preview_file,
};
use dbento_core::{Applied, ApplyError, ExecuteError, HostKey, RelationRef, SessionOptions};
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenu, PopupMenuItem};
use gpui_kit::component::scroll::ScrollbarAxis;
use gpui_kit::component::{ActiveTheme as _, Disableable as _, Sizable as _, WindowExt as _};
use gpui_kit::component::{h_flex, v_flex};
use gpui_kit::{
    App, AppContext as _, Context, ElementId, InteractiveElement as _, IntoElement,
    ParentElement as _, Render, ScrollHandle, SharedString, StatefulInteractiveElement as _,
    Styled as _, Task, TestSupportExt as _, WeakEntity, Window, div, point,
    prelude::FluentBuilder as _, px,
};

use crate::confirm::{ask, capped, capped_top, footer, frame, title_row};
use crate::host_keys::{Gated, HostKeyPrompt, with_trust};
use crate::import_data::{
    Delimiter, FormatChoice, ImportForm, NullChoice, PREVIEW_ROWS, PreviewCell, Quote, commit_ask,
    done_notice, preview_cells, production_ask, progress_text,
};
use crate::open_work::{self, DialogSlot, Hold, ImportStage, Work};
use crate::runner::{self, RunnerSpec};
use crate::scroll::ScrollArea as _;
use crate::{parks, settings, ssh, staged, theme, tokio_bridge, ui};

/// The dialog's width: wider than an ask, so a preview row and a mapping row fit.
const WIDTH: f32 = 560.;

/// The width of every preview column, so cells line up under the file's column names.
const PREVIEW_CELL: f32 = 120.;

/// How often a running import's progress is redrawn.
const TICK: Duration = Duration::from_millis(100);

/// The import dialog's view of one form.
pub struct ImportDialog {
    form: ImportForm,
    // Numbers the preview reads; an answer to anything but the newest is dropped. Until the
    // newest is answered, the form's preview and mapping are for older options.
    asked: u64,
    answered: u64,
    // The connection the import runs on.
    spec: RunnerSpec,
    // The running import's progress; None when nothing runs.
    progress: Option<ImportProgress>,
    // Why the last run failed, shown until the next run or option change.
    failed: Option<String>,
    // Redraws the progress while the import runs.
    ticker: Option<Task<()>>,
    // Where the dialog itself is, since a question may lie above it when the import ends.
    slot: DialogSlot,
    // The preview's offset, which the header above it follows sideways.
    preview_scroll: ScrollHandle,
}

// Closing the dialog mid-run stops the import, which then rolls back.
impl Drop for ImportDialog {
    fn drop(&mut self) {
        if let Some(progress) = self.progress.take() {
            progress.cancel();
        }
    }
}

impl ImportDialog {
    /// Opens the dialog on `form` and starts its first preview. The returned handle is weak:
    /// the open dialog holds the only strong one, so closing it drops the form.
    pub fn open(
        form: ImportForm,
        spec: RunnerSpec,
        window: &mut Window,
        cx: &mut App,
    ) -> WeakEntity<Self> {
        let view = cx.new(|cx| {
            let mut dialog = Self {
                form,
                asked: 0,
                answered: 0,
                spec,
                progress: None,
                failed: None,
                ticker: None,
                slot: DialogSlot::default(),
                preview_scroll: ScrollHandle::new(),
            };
            dialog.reread(cx);
            dialog
        });
        let weak = view.downgrade();
        let slot = view.read(cx).slot.clone();
        window.defer(cx, move |window, cx| {
            slot.open(window, cx, move |dialog, window, cx| {
                let view = view.clone();
                capped(
                    frame(dialog, px(WIDTH), None, cx),
                    capped_top(window),
                    window,
                    move |column, _, _| column.child(view.clone()),
                )
            });
        });
        weak
    }

    /// The form the dialog edits.
    pub fn form(&self) -> &ImportForm {
        &self.form
    }

    // Whether an import is in flight; its request was taken from the current options and
    // mapping, so they stay put until it ends.
    fn locked(&self) -> bool {
        self.progress.is_some()
    }

    // Applies one option change and reads the preview again under it.
    fn change(&mut self, edit: impl FnOnce(&mut ImportForm), cx: &mut Context<Self>) {
        if self.locked() {
            return;
        }
        edit(&mut self.form);
        self.failed = None;
        self.reread(cx);
        cx.notify();
    }

    // Reads the preview off the UI thread; a later read supersedes this one, so only the
    // answer matching the newest number lands in the form.
    fn reread(&mut self, cx: &mut Context<Self>) {
        self.asked += 1;
        self.preview_scroll.set_offset(point(px(0.), px(0.)));
        let asked = self.asked;
        let (path, format) = (self.form.path().to_owned(), self.form.format());
        let read = crate::tokio_bridge::spawn(cx, async move {
            tokio::task::spawn_blocking(move || preview_file(&path, &format, PREVIEW_ROWS))
                .await
                .unwrap_or_else(|e| Err(PreviewError::File(ReadError::Io(e.to_string()))))
        });
        cx.spawn(async move |this, cx| {
            let preview = read
                .await
                .unwrap_or_else(|e| Err(PreviewError::File(ReadError::Io(e.to_string()))));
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
        if self.locked() {
            return;
        }
        self.form.set_mapping(column, table_column);
        cx.notify();
    }

    // Why the import cannot run, once the file has been read at least once.
    fn problem(&self) -> Option<String> {
        let read = self.form.preview().is_some() || self.form.preview_error().is_some();
        read.then(|| self.form.request().err()).flatten()
    }

    // Import pressed: a connection that confirms writes asks first, and only Import runs.
    fn start(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let config = self.spec.workspace.connection(&self.spec.connection);
        if !config.is_some_and(|c| c.confirms_writes()) {
            self.run(window, cx);
            return;
        }
        let spec = production_ask(&self.spec.connection, self.form.target().relation());
        let reply = ask(spec, window, cx);
        cx.spawn_in(window, async move |this, cx| {
            if reply.recv().await == Ok(1) {
                let _ = this.update_in(cx, |dialog, window, cx| dialog.run(window, cx));
            }
        })
        .detach();
    }

    // Runs the import off the UI thread with a fresh progress, redrawn on a tick. A failure
    // stays in the dialog; the open transaction closes the dialog and asks commit or roll back.
    // The run is detached, so a dialog closed mid-run still sees its import roll back.
    fn run(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Ok(req) = self.form.request() else {
            return;
        };
        if self.progress.is_some() {
            return;
        }
        let progress = ImportProgress::new();
        self.progress = Some(progress.clone());
        self.failed = None;
        let spec = self.spec.clone();
        let rel = self.form.target().relation().clone();
        // Stop reaches only an import that has not landed; one that has waits for Commit.
        let landed = Rc::new(Cell::new(false));
        let at_risk = {
            let (progress, landed) = (progress.clone(), Rc::clone(&landed));
            move |_: &App| landed.get() || !progress.cancelled()
        };
        let import = |stage| Work::Import {
            table: rel.name().to_owned(),
            stage,
        };
        let waiting = import(ImportStage::Waiting);
        let held = open_work::hold(import(ImportStage::Loading), at_risk, window, cx);
        let work = tokio_bridge::spawn(cx, run_import(spec.clone(), req, progress));
        self.tick(cx);
        cx.notify();
        cx.spawn_in(window, async move |this, cx| {
            let result = work
                .await
                .unwrap_or_else(|e| Err(format!("the import stopped: {e}")));
            let open = this.update_in(cx, |dialog, window, cx| {
                dialog.progress = None;
                match &result {
                    Ok(_) => dialog.slot.close(window, cx),
                    Err(text) => dialog.failed = Some(text.clone()),
                }
                cx.notify();
            });
            let Ok(applied) = result else {
                return;
            };
            if open.is_err() {
                let _ = cx.update(|_, cx| tokio_bridge::spawn(cx, applied.rollback()).detach());
                return;
            }
            landed.set(true);
            held.set_work(waiting);
            // A closed window drops `applied` unasked, and its closed session rolls back.
            let _ = cx.update(|window, cx| finish(spec, rel, applied, held, window, cx));
        })
        .detach();
    }

    // Redraws while the import runs, so its row count moves.
    fn tick(&mut self, cx: &mut Context<Self>) {
        self.ticker = Some(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(TICK).await;
                let more = this.update(cx, |dialog, cx| {
                    cx.notify();
                    dialog.progress.is_some()
                });
                if !matches!(more, Ok(true)) {
                    break;
                }
            }
        }));
    }
}

// Asks commit or roll back over the import's open transaction, ends it the chosen way and says
// how it ended. `held` names the import as at risk until the answer; a Commit then makes a
// closing window wait for its end.
fn finish(
    spec: RunnerSpec,
    rel: RelationRef,
    applied: Applied,
    held: Hold,
    window: &mut Window,
    cx: &mut App,
) {
    let config = spec.workspace.connection(&spec.connection);
    let production = config
        .filter(|c| c.is_production())
        .map(|c| c.name().to_owned());
    let added = applied.affected();
    let reply = ask(commit_ask(&rel, added, production.as_deref()), window, cx);
    let file = runner::sqlite_file(&spec);
    window
        .spawn(cx, async move |cx| {
            let commit = reply.recv().await == Ok(1);
            // Before anything else runs, so no close asks about an import already answered.
            let sent = commit.then(|| (held.commit_sent(), held));
            // A closed window drops `applied` unasked, and its closed session rolls back.
            let Ok(work) = cx.update(|_, cx| {
                tokio_bridge::spawn(cx, async move {
                    if !commit {
                        return applied.rollback().await;
                    }
                    // Reads parked on the file hold its shared lock, which would fail the COMMIT.
                    if let Some(file) = file {
                        parks::release(&file, crate::tab_model::RELEASE_WAIT).await;
                    }
                    applied.commit().await
                })
            }) else {
                return;
            };
            let ended = work.await;
            if let Some((sent, _held)) = sent {
                let _ = sent.try_send(matches!(ended, Ok(Ok(()))));
            }
            let notice = match ended {
                Ok(Ok(())) => ui::Notice {
                    text: done_notice(&rel, added, commit),
                    kind: ui::NoticeKind::Success,
                },
                Ok(Err(e)) => ui::Notice {
                    text: if commit {
                        staged::commit_error_text(&e)
                    } else {
                        e.to_string()
                    },
                    kind: ui::NoticeKind::Warning,
                },
                Err(e) => ui::Notice {
                    text: if commit {
                        let lost = ApplyError::CommitUnknown(ExecuteError::SessionClosed);
                        staged::commit_error_text(&lost)
                    } else {
                        format!("the rollback stopped: {e}")
                    },
                    kind: ui::NoticeKind::Warning,
                },
            };
            let _ = cx.update(|window, cx| ui::notice(window, cx, notice));
        })
        .detach();
}

// Imports on a fresh session of the spec's connection with its secrets and SSH settings; an
// unknown host key asks once and retries. A failure is the text to show.
async fn run_import(
    spec: RunnerSpec,
    req: ImportRequest,
    progress: ImportProgress,
) -> Result<Applied, String> {
    let found = runner::resolve(&spec).await?;
    // A read parked on the file would hold up every page-cache spill, so it lets go first.
    if let Some(file) = runner::sqlite_file(&spec) {
        parks::release(&file, crate::tab_model::RELEASE_WAIT).await;
    }
    let options = runner::shared_options(
        &spec,
        SessionOptions::default(),
        found.ca,
        found.key_passphrase,
        found.proxy_secret,
        found.ssh_secrets,
    );
    let attempt = || {
        data_import::import_file(
            &spec.workspace,
            &found.conn,
            found.secret.clone(),
            options.clone(),
            req.clone(),
            &progress,
        )
    };
    let unknown = |e: &ImportError| unknown_key(&spec.connection, e);
    with_trust(&spec.ssh.gate, unknown, attempt)
        .await
        .map_err(|g| failure_text(&spec, g))
}

/// The host key question a failed describe or import connect carries, for `with_trust`.
pub(crate) fn unknown_key(connection: &str, e: &ImportError) -> Option<HostKeyPrompt<HostKey>> {
    let ImportError::Connect(c) = e else {
        return None;
    };
    ssh::unknown_key(connection, c)
}

/// The text of a failed describe or import: a connect failure carries its SSH fix, an untrusted
/// host key says so, and any other failure is the import's own text.
pub(crate) fn failure_text(spec: &RunnerSpec, gated: Gated<ImportError>) -> String {
    match gated {
        Gated::Failed(ImportError::Connect(c)) => {
            ssh::connect_message(&spec.connection, &c, &spec.ssh)
        }
        Gated::Failed(e) => crate::import_data::error_text(&e),
        Gated::NotTrusted { host, port, answer } => {
            ssh::not_trusted_text(&spec.connection, &host, port, answer)
        }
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
        let running = self.progress.as_ref().map(ImportProgress::sent);
        let run = Button::new("import-run")
            .primary()
            .label("Import")
            .h(px(32.))
            .disabled(
                problem.is_some()
                    || running.is_some()
                    || self.form.preview().is_none()
                    || self.asked != self.answered,
            )
            .on_click(cx.listener(|dialog, _, window, cx| dialog.start(window, cx)));
        let status = running.map(|sent| {
            let text: SharedString = progress_text(sent).into();
            let stop = self.progress.clone();
            h_flex()
                .gap_2()
                .child(
                    div()
                        .id("import-progress")
                        .aria_label(text.clone())
                        .test_support()
                        .text_sm()
                        .child(text),
                )
                .child(
                    ui::secondary(Button::new("import-stop"))
                        .label("Stop")
                        .h(px(32.))
                        .on_click(move |_, _, _| {
                            if let Some(progress) = &stop {
                                progress.cancel();
                            }
                        }),
                )
        });
        let close = ui::secondary(Button::new("import-close"))
            .label("Close")
            .h(px(32.))
            .on_click(|_, window, cx| window.close_dialog(cx));
        v_flex()
            .id("import-dialog")
            .aria_label(title.clone())
            .test_support()
            .flex_1()
            .min_h_0()
            .child(title_row(None, title, cx).flex_none())
            .child(
                v_flex()
                    .id("import-body")
                    .test_support()
                    .flex_1()
                    .min_h_0()
                    .gap_3()
                    .px_4()
                    .pt_2()
                    .pb_4()
                    .child(options)
                    .child(section("Preview", preview, cx))
                    .child(section("Columns", mapping, cx))
                    .children(self.failed.clone().or(problem).map(|text| {
                        div()
                            .id("import-error")
                            .aria_label(text.clone())
                            .test_support()
                            .text_sm()
                            .text_color(danger)
                            .child(text)
                    }))
                    // Otherwise gpui turns a sideways wheel into a vertical one here.
                    .restrict_scroll_to_axis()
                    .scrolls(ScrollbarAxis::Vertical),
            )
            .child(
                footer(cx)
                    .children(status)
                    .child(div().flex_1())
                    .child(close)
                    .child(run),
            )
    }
}

impl ImportDialog {
    // Format and Encoding, then the chosen format's own options. A pick re-reads the preview,
    // save for the encoding in use over a preview that was read.
    fn options(
        &self,
        this: &WeakEntity<Self>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let format = ui::segmented_ids(
            "import-format",
            &[
                ("import-format-csv", "CSV"),
                ("import-format-json", "JSON array"),
                ("import-format-jsonl", "JSON Lines"),
            ],
            match self.form.kind {
                FormatChoice::Csv => 0,
                FormatChoice::JsonArray => 1,
                FormatChoice::JsonLines => 2,
            },
            on_pick(this, |f, ix| {
                f.kind = match ix {
                    1 => FormatChoice::JsonArray,
                    2 => FormatChoice::JsonLines,
                    _ => FormatChoice::Csv,
                }
            }),
            window,
            cx,
        );
        let current = self.form.encoding;
        let picker = this.clone();
        let encoding = ui::MenuButton::new(
            Button::new("import-encoding")
                .ghost()
                .xsmall()
                .label(current.name())
                .dropdown_caret(true)
                .disabled(self.locked()),
        )
        .dropdown_menu(move |menu, _, _| encoding_menu(menu, &picker, current));
        let rest = if self.form.kind == FormatChoice::Csv {
            self.csv_rows(this, window, cx)
        } else {
            self.json_rows(this)
        };
        // Mid-run the controls dim; `change` refuses their picks until the run ends.
        v_flex()
            .gap_2()
            .when(self.locked(), |d| d.opacity(0.5))
            .child(option_row("Format", format.into_any_element()))
            .child(option_row("Encoding", encoding.into_any_element()))
            .children(rest)
    }

    // The JSON options: the two checkboxes that relax a record's keys.
    fn json_rows(&self, this: &WeakEntity<Self>) -> Vec<gpui_kit::AnyElement> {
        let locked = self.locked();
        let flag = |id: &'static str,
                    label: &'static str,
                    checked: bool,
                    set: fn(&mut ImportForm, bool)| {
            let this = this.clone();
            let check = Checkbox::new(id)
                .small()
                .label(label)
                .checked(checked)
                .disabled(locked)
                .on_click(move |&on: &bool, _, cx| {
                    let _ = this.update(cx, |dialog, cx| dialog.change(|f| set(f, on), cx));
                });
            option_row("", check.into_any_element()).into_any_element()
        };
        vec![
            flag(
                "import-missing-null",
                "Missing keys are NULL",
                self.form.missing_null,
                |f, on| f.missing_null = on,
            ),
            flag(
                "import-ignore-extra",
                "Ignore keys not in the preview",
                self.form.ignore_extra,
                |f, on| f.ignore_extra = on,
            ),
        ]
    }

    // The four CSV option rows, each a segmented control.
    fn csv_rows(
        &self,
        this: &WeakEntity<Self>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<gpui_kit::AnyElement> {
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
        [
            ("First row", header.into_any_element()),
            ("Delimiter", delimiter.into_any_element()),
            ("Quote", quote.into_any_element()),
            ("NULL is", null.into_any_element()),
        ]
        .into_iter()
        .map(|(label, control)| option_row(label, control).into_any_element())
        .collect()
    }

    // The preview as a small table: the file's column names over one row per record, every
    // column one fixed width so cells line up. A real NULL is dimmed and italic, as in the grid.
    // Only the rows scroll; the header sits above them and is shifted by their sideways offset.
    // Both get the table's full width, since a scroll area measures its child's bounds.
    fn preview_rows(&self, cx: &App) -> impl IntoElement + use<> {
        let theme = cx.theme();
        let (fg, muted, border) = (theme.foreground, theme.muted_foreground, theme.border);
        let dim = theme::dim(cx);
        let (mono, mono_size) = settings::grid_font(cx);
        let rows = self.form.preview().map_or(&[][..], |p| p.rows.as_slice());
        let labels = self.form.file_column_labels();
        // A ragged file can have rows longer than its header.
        let cols = rows
            .iter()
            .map(|row| row.len())
            .fold(labels.len(), usize::max);
        let width = px(PREVIEW_CELL * cols as f32);
        let cell = |id: ElementId, label: SharedString| {
            div()
                .id(id)
                .aria_label(label.clone())
                .test_support()
                .w(px(PREVIEW_CELL))
                .flex_none()
                .px_2()
                .truncate()
                .child(label)
        };
        let head = h_flex()
            .flex_none()
            .w(width)
            .ml(self.preview_scroll.offset().x)
            .text_xs()
            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
            .text_color(muted)
            .children(
                labels
                    .into_iter()
                    .enumerate()
                    .map(|(c, name)| cell(("import-preview-head", c).into(), name.into())),
            );
        let body = rows.iter().enumerate().map(|(r, row)| {
            let cells = preview_cells(row)
                .into_iter()
                .enumerate()
                .map(|(c, value)| {
                    let id = SharedString::from(format!("import-preview-cell-{r}-{c}")).into();
                    match value {
                        PreviewCell::Null => cell(id, "NULL".into()).text_color(dim).italic(),
                        PreviewCell::Text(text) => cell(id, text.into()).text_color(fg),
                    }
                });
            h_flex()
                .id(("import-preview-row", r))
                .flex_none()
                .font_family(mono.clone())
                .text_size(mono_size)
                .children(cells)
        });
        let rows = div()
            .id("import-preview")
            .test_support()
            .max_h(px(160.))
            .child(v_flex().w(width).children(body))
            .scrolls_with(ScrollbarAxis::Both, &self.preview_scroll);
        v_flex()
            .text_sm()
            .child(
                div()
                    .flex_none()
                    .overflow_hidden()
                    .border_b_1()
                    .border_color(border)
                    .child(head),
            )
            .child(rows)
    }

    // One row per file column: its escaped name, then a dropdown of skip and the table's
    // escaped column names that sets the column it fills.
    fn mapping_rows(&self, this: &WeakEntity<Self>, cx: &App) -> impl IntoElement + use<> {
        let table: Arc<[String]> = self.form.table_columns().into();
        let names = self.form.file_column_labels();
        let mapping = self.form.mapping();
        let locked = self.locked();
        let muted = cx.theme().muted_foreground;
        v_flex()
            .id("import-mapping")
            .gap_1()
            .max_h(px(200.))
            .children(names.into_iter().enumerate().map(|(i, name)| {
                let current = mapping.get(i).cloned().flatten();
                let shown: SharedString = current
                    .as_deref()
                    .map_or_else(|| "skip".into(), ImportForm::table_column_label)
                    .into();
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
                                .dropdown_caret(true)
                                .disabled(locked),
                        )
                        .dropdown_menu(move |menu, _, _| {
                            map_menu(menu, &this, i, &table, current.as_deref())
                        }),
                    )
            }))
            .scrolls(ScrollbarAxis::Vertical)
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

// One option row: its label in a fixed column, then the control.
fn option_row(label: &'static str, control: gpui_kit::AnyElement) -> gpui_kit::Div {
    h_flex()
        .gap_3()
        .child(div().w(px(96.)).text_sm().child(label))
        .child(control)
}

// The encoding menu: every offered encoding by name, the current one checked.
fn encoding_menu(
    menu: PopupMenu,
    this: &WeakEntity<ImportDialog>,
    current: TextEncoding,
) -> PopupMenu {
    let choices = TextEncoding::common().iter().copied().enumerate();
    choices.fold(menu, |menu, (n, encoding)| {
        let label: SharedString = encoding.name().into();
        let this = this.clone();
        let row = PopupMenuItem::element(move |_, _| {
            div()
                .id(("import-encoding-pick", n))
                .aria_label(label.clone())
                .test_support()
                .child(label.clone())
        })
        .checked(encoding == current)
        .on_click(move |_, _, cx| {
            let _ = this.update(cx, |dialog, cx| {
                // Reading the file again drops the mapping, so the encoding in use does it only
                // after a failed read, which left no mapping to lose.
                if dialog.form.encoding != encoding || dialog.form.preview_error().is_some() {
                    dialog.change(|f| f.encoding = encoding, cx)
                }
            });
        });
        menu.item(row)
    })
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
        let label: SharedString = choice
            .as_deref()
            .map_or_else(|| "skip".into(), ImportForm::table_column_label)
            .into();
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
