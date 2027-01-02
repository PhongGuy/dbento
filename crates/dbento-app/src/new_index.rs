//! The New index dialog: a form around one [`IndexDraft`] that shows the whole statement and
//! hands it to a query tab. It never runs anything itself.

use std::rc::Rc;

use dbento_core::ddl::{self, DdlProblem, DdlText, IndexColumn, IndexDraft, IndexMethod};
use dbento_core::{ConnectionConfig, Engine, RelationRef, TransactionMode, display_sql};
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::input::{Enter, Input, InputEvent, InputState};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenu, PopupMenuItem};
use gpui_kit::component::scroll::ScrollbarAxis;
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{ActiveTheme as _, Disableable as _, Sizable as _, WindowExt as _};
use gpui_kit::component::{h_flex, v_flex};
use gpui_kit::{
    AnyElement, AnyView, App, AppContext as _, Context, Entity, FocusHandle, Focusable as _, Hsla,
    InteractiveElement as _, IntoElement, ParentElement as _, Render, Role, ScrollHandle,
    SharedString, StatefulInteractiveElement as _, Styled as _, Subscription, TestSupportExt as _,
    WeakEntity, Window, div, prelude::FluentBuilder as _, px,
};

use crate::catalog::CatalogQuery;
use crate::confirm::{ChoiceStyle, capped, capped_top, footer, frame, title_row, with_keys};
use crate::ddl_handover::{HandOver, HandOverRefused};
use crate::import_data::ImportForm;
use crate::keymap::{RunNewIndex, chip_keys, keys_for};
use crate::open_work::{self, Work};
use crate::schema_tree::NodeKey;
use crate::scroll::ScrollArea as _;
use crate::shell::{Shell, content_size};
use crate::sidebar::Sidebar;
use crate::{theme, ui};

/// Why a connection on another engine gets no dialog.
pub(crate) const NEW_INDEX_ENGINES: &str = "New index works on Postgres and SQLite so far";

/// The dialog's width, the import dialog's: a column row fits its name, order and remove button.
const WIDTH: f32 = 560.;

/// The tallest the statement's box grows before it scrolls.
const PREVIEW_HEIGHT: f32 = 120.;

/// The width a picked column's button may take, so the orders line up from row to row.
const COLUMN_WIDTH: f32 = 200.;

/// What a row needs beside its column button: the dialog's margins, the label, the order and the
/// remove button. In a narrow window the button gets the rest.
const BESIDE_COLUMN: f32 = 314.;

/// The widest a column's tooltip grows before its text wraps, as the app's own tooltips.
const TIP_WIDTH: f32 = 344.;

/// The gap between the form's lines.
const LINE_GAP: f32 = 12.;

/// The gap between two column rows, which belong together.
const ROW_GAP: f32 = 4.;

// One indexed column. Its focus handle belongs to the row, so focus stays with the row when
// another one is removed.
struct Row {
    column: Option<String>,
    descending: bool,
    focus: FocusHandle,
}

impl Row {
    fn new(cx: &App) -> Self {
        Self {
            column: None,
            descending: false,
            focus: cx.focus_handle(),
        }
    }
}

/// The New index dialog on one table of one connection.
pub struct NewIndexDialog {
    // The connection as it was at opening; the hand-over compares it with today's.
    config: ConnectionConfig,
    table: RelationRef,
    sidebar: Entity<Sidebar>,
    shell: WeakEntity<Shell>,
    name: Entity<InputState>,
    // Whether the window has the dialog yet; it opens after the update that asked for it.
    shown: bool,
    rows: Vec<Row>,
    unique: bool,
    // The engine's default method unless another is chosen.
    method: Option<IndexMethod>,
    concurrently: bool,
    // The form's scroll position, moved when focus goes to a row that may be out of view.
    scroll: ScrollHandle,
    // The table's column names, copied once so a later refresh cannot empty the form.
    columns: Option<Rc<[String]>>,
    // The statement for the form as it stands, or everything wrong with it.
    built: Result<DdlText, Vec<DdlProblem>>,
    // Set before the hand-over, so a second submit finds nothing; cleared on a refusal.
    given: bool,
    refused: Option<HandOverRefused>,
    _changes: [Subscription; 2],
}

impl NewIndexDialog {
    /// Opens the dialog; the open dialog holds the only strong handle.
    pub fn open(
        config: ConnectionConfig,
        table: RelationRef,
        sidebar: Entity<Sidebar>,
        shell: WeakEntity<Shell>,
        window: &mut Window,
        cx: &mut App,
    ) -> WeakEntity<Self> {
        let view = cx.new(|cx| {
            let name = cx.new(|cx| InputState::new(window, cx));
            let typed = cx.subscribe(&name, |dialog: &mut Self, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    dialog.changed(cx);
                }
            });
            let loaded = cx.observe(&sidebar, |dialog, _, cx| dialog.take_columns(cx));
            let mut dialog = Self {
                config,
                table,
                sidebar,
                shell,
                name,
                shown: false,
                rows: vec![Row::new(cx)],
                unique: false,
                method: None,
                concurrently: false,
                scroll: ScrollHandle::new(),
                columns: None,
                built: Err(Vec::new()),
                given: false,
                refused: None,
                _changes: [typed, loaded],
            };
            dialog.changed(cx);
            dialog.take_columns(cx);
            dialog
        });
        let weak = view.downgrade();
        let at_risk = {
            let dialog = weak.clone();
            move |cx: &App| dialog.upgrade().is_some_and(|d| d.read(cx).touched(cx))
        };
        let held = open_work::hold(Work::NewIndex, at_risk, window, cx);
        window.defer(cx, move |window, cx| {
            let first = view.update(cx, |dialog, cx| {
                dialog.shown = true;
                dialog.name.focus_handle(cx)
            });
            held.open(window, cx, move |dialog, window, cx| {
                let view = view.clone();
                // A plain Enter that reaches the dialog answers nothing, and a stray click
                // beside it must not lose the form.
                let dialog = frame(dialog, px(WIDTH), None, cx)
                    .on_ok(|_, _, _| false)
                    .overlay_closable(false);
                capped(dialog, capped_top(window), window, move |column, _, _| {
                    column.child(view.clone())
                })
            });
            // The kit focuses its own host on open.
            first.focus(window, cx);
        });
        weak
    }

    /// Whether the dialog is still about to appear, so the window does not know of it yet.
    pub(crate) fn opening(&self) -> bool {
        !self.shown
    }

    // Whether the form holds anything the user put in it and has not handed over yet.
    fn touched(&self, cx: &App) -> bool {
        let row = |r: &Row| r.column.is_some() || r.descending;
        let filled = !self.name.read(cx).value().is_empty()
            || self.rows.len() > 1
            || self.rows.iter().any(row);
        let chosen = self.unique || self.concurrently || self.method.is_some();
        !self.given && (filled || chosen)
    }

    // Copies the table's columns once they are loaded. Until then every change of the explorer
    // asks again, since a refresh may have dropped the load this waits for; asking does nothing
    // while a load is out or has failed, and a failure shows with its retry button.
    fn take_columns(&mut self, cx: &mut Context<Self>) {
        if self.columns.is_some() {
            return;
        }
        cx.notify();
        let conn = self.config.name();
        let tree = self.sidebar.read(cx).tree();
        if let Some(columns) = tree.columns(conn, &self.table) {
            self.columns = Some(columns.iter().map(|c| c.name().to_owned()).collect());
            return;
        }
        let query = CatalogQuery::Columns {
            rel: self.table.clone(),
        };
        self.sidebar
            .update(cx, |s, cx| s.ensure_loaded(conn, &[query], cx));
    }

    // Asks for the columns again after a failure. The button that was pressed goes away, so
    // focus moves to the name to keep the dialog's keys working.
    fn retry(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.name.read(cx).focus_handle(cx).focus(window, cx);
        let key = NodeKey::Relation {
            conn: self.config.name().to_owned(),
            rel: self.table.clone(),
        };
        self.sidebar.update(cx, |s, cx| s.retry(key, cx));
    }

    fn manual(&self) -> bool {
        self.config.transaction_mode() == TransactionMode::Manual
    }

    // Whether the chosen method sorts, which unique and the row orders need.
    fn orders(&self) -> bool {
        self.method.is_none_or(IndexMethod::orders)
    }

    // Chooses a method and clears what it cannot do. Extra columns stay, since they are work to
    // pick again; the statement says what is wrong until they are removed.
    fn choose_method(&mut self, method: IndexMethod, cx: &mut Context<Self>) {
        // btree is what the server picks by itself, so the common statement stays short.
        self.method = (method != IndexMethod::Btree).then_some(method);
        if !method.orders() {
            self.unique = false;
            for row in &mut self.rows {
                row.descending = false;
            }
        }
        self.changed(cx);
    }

    // Builds the statement again after an edit; an earlier refusal no longer speaks of it.
    fn changed(&mut self, cx: &mut Context<Self>) {
        let columns = self.rows.iter().map(|row| {
            let name = row.column.clone().unwrap_or_default();
            IndexColumn::new(name, row.descending)
        });
        let name = self.name.read(cx).value().to_string();
        let mut draft = IndexDraft::new(self.table.clone(), name, columns.collect());
        draft.unique = self.unique;
        draft.method = self.method;
        draft.concurrently = self.concurrently;
        self.built = ddl::create_index(self.config.engine(), &draft);
        self.refused = None;
        cx.notify();
    }

    // Applies one edit to row `n`, if it is still there.
    fn edit_row(&mut self, n: usize, edit: impl FnOnce(&mut Row), cx: &mut Context<Self>) {
        if let Some(row) = self.rows.get_mut(n) {
            edit(row);
            self.changed(cx);
        }
    }

    fn add_row(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let row = Row::new(cx);
        row.focus.focus(window, cx);
        self.rows.push(row);
        self.reveal_row(self.rows.len() - 1);
        self.changed(cx);
    }

    // Focus moves to the row that takes the removed one's place, or to the new last row.
    fn remove_row(&mut self, n: usize, window: &mut Window, cx: &mut Context<Self>) {
        if self.rows.len() < 2 || n >= self.rows.len() {
            return;
        }
        self.rows.remove(n);
        let next = n.min(self.rows.len() - 1);
        if let Some(row) = self.rows.get(next) {
            row.focus.focus(window, cx);
        }
        self.reveal_row(next);
        self.changed(cx);
    }

    // Scrolls row `n` into view at the next layout. The handle counts the form's direct
    // children: the name, then the load state while it shows, then the rows.
    fn reveal_row(&self, n: usize) {
        let above = 1 + usize::from(self.columns.is_none());
        self.scroll.scroll_to_item(above + n);
    }

    /// Hands the statement over, to run or only to open; nothing while blocked or once given.
    #[doc(hidden)]
    pub fn submit(&mut self, run: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Ok(text) = &self.built else {
            return;
        };
        if self.given {
            return;
        }
        self.given = true;
        let req = HandOver {
            config: self.config.clone(),
            sql: text.sql.clone(),
            run,
            reads_only: false,
        };
        // Closing first lets the dialog give focus back before the new tab takes it.
        let mut closed = false;
        let accepted = |window: &mut Window, cx: &mut Context<Shell>| {
            closed = true;
            window.close_dialog(cx);
        };
        let answer = self
            .shell
            .update(cx, |shell, cx| shell.hand_over(req, accepted, window, cx))
            .unwrap_or(Err(HandOverRefused::NoTab));
        self.answered(answer, closed, window, cx);
    }

    // Takes the shell's answer; `closed` is whether the dialog had closed before it came. A
    // refusal shows in the form, or as a notice once the form is gone.
    fn answered(
        &mut self,
        answer: Result<(), HandOverRefused>,
        closed: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Err(why) = answer else {
            return;
        };
        if closed {
            let (text, kind) = (why.to_string(), ui::NoticeKind::Warning);
            ui::notice(window, cx, ui::Notice { text, kind });
            return;
        }
        self.given = false;
        self.refused = Some(why);
        cx.notify();
    }
}

impl Render for NewIndexDialog {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let shown = |name: &str| ImportForm::table_column_label(name);
        let (schema, table) = (shown(self.table.schema()), shown(self.table.name()));
        let title = format!("New index on {schema}.{table}");
        let (dim, danger) = (theme::dim(cx), cx.theme().danger);
        let name = Input::new(&self.name)
            .id("new-index-name")
            .accessibility_id("new-index-name")
            .aria_label("Index name");
        let unique = Checkbox::new("new-index-unique")
            .accessibility_id("new-index-unique")
            .small()
            .label("Unique")
            .checked(self.unique)
            .disabled(!self.orders())
            .on_click(cx.listener(|dialog, &on: &bool, _, cx| {
                dialog.unique = on;
                dialog.changed(cx);
            }));
        let state = self
            .columns
            .is_none()
            .then(|| field_row("Columns", self.load_state(cx)).items_start());
        let columns = self.column_rows(window, cx);
        let method = self.method_row(window, cx);
        let concurrently = self.concurrently_row(cx);
        let manual = self.manual().then(|| {
            let text = "This connection uses manual transaction mode, so the tab leaves the \
                        index uncommitted until you press Commit.";
            note("new-index-manual", Role::Label, text, dim)
        });
        let refused = self.refused.as_ref().map(|why| {
            let why = why.to_string();
            note("new-index-refused", Role::Alert, why, danger)
        });
        v_flex()
            .id("new-index-dialog")
            .role(Role::Dialog)
            .accessibility_id("new-index-dialog")
            .aria_label(title.clone())
            .test_support()
            .key_context("NewIndex")
            .flex_1()
            .min_h_0()
            // Stops here, or a plain Enter in the name would reach the dialog as its OK.
            .on_action(|_: &Enter, _, _| {})
            .on_action(cx.listener(|dialog, _: &RunNewIndex, window, cx| {
                dialog.submit(true, window, cx);
            }))
            .child(title_row(None, title, cx).flex_none())
            .child(
                v_flex()
                    .id("new-index-body")
                    .role(Role::Group)
                    .accessibility_id("new-index-body")
                    .aria_label("Index")
                    .test_support()
                    .flex_1()
                    .min_h_0()
                    .gap(px(LINE_GAP))
                    .px_4()
                    .pt_2()
                    .pb_4()
                    .child(field_row("Name", name))
                    .children(state)
                    .children(columns)
                    .children(method)
                    // In a row of its own, so its focus ring hugs the label.
                    .child(field_row("", h_flex().child(unique)))
                    .children(concurrently)
                    .child(note(
                        "new-index-left-out",
                        Role::Label,
                        left_out(self.config.engine()),
                        dim,
                    ))
                    .child(self.statement(cx))
                    .children(manual)
                    .scrolls_with(ScrollbarAxis::Vertical, &self.scroll),
            )
            // Outside the scroll area, so a short window never hides why nothing happened.
            .children(refused.map(|why| div().flex_none().px_4().pb_3().child(why)))
            .child(self.buttons(cx))
    }
}

impl NewIndexDialog {
    // That the columns are loading, or why they did not load and a way to ask again.
    fn load_state(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let tree = self.sidebar.read(cx).tree();
        let failed = tree
            .columns_error(self.config.name(), &self.table)
            .map(str::to_owned);
        let retry = failed.is_some().then(|| {
            ui::secondary(Button::new("new-index-retry"))
                .accessibility_id("new-index-retry")
                .xsmall()
                .label("Retry")
                .on_click(cx.listener(|dialog, _, window, cx| dialog.retry(window, cx)))
        });
        let (text, role, color) = match failed {
            Some(why) => (why, Role::Alert, cx.theme().danger),
            None => (
                "Loading columns...".to_owned(),
                Role::Status,
                theme::dim(cx),
            ),
        };
        h_flex()
            .gap_3()
            .items_start()
            .child(
                div()
                    .min_w_0()
                    .child(note("new-index-state", role, text, color)),
            )
            .children(retry.map(|retry| div().flex_none().child(retry)))
    }

    // One line per indexed column, in key order. Each is a direct child of the form, so it can
    // be scrolled to; the add button shares the last one's, so both come into view together.
    fn column_rows(&self, window: &mut Window, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let last = self.rows.len().saturating_sub(1);
        let full = self.method.filter(|method| method.one_column());
        let mut add = Some(
            Button::new("new-index-add")
                .accessibility_id("new-index-add")
                .ghost()
                .xsmall()
                .icon(ui::Icons::Plus)
                .label("Add column")
                .disabled(full.is_some())
                .when_some(full, |add, method| {
                    add.tooltip(format!("A {} index takes only one column", method.name()))
                })
                .on_click(cx.listener(|dialog, _, window, cx| dialog.add_row(window, cx))),
        );
        (0..self.rows.len())
            .map(|n| {
                let label = if n == 0 && self.columns.is_some() {
                    "Columns"
                } else {
                    ""
                };
                let add = if n == last { add.take() } else { None };
                v_flex()
                    .flex_none()
                    .gap(px(ROW_GAP))
                    // Takes back most of the form's gap, so the rows read as one group.
                    .when(n > 0, |row| row.mt(px(ROW_GAP - LINE_GAP)))
                    .child(field_row(label, self.column_row(n, window, cx)))
                    .children(add.map(|add| field_row("", h_flex().child(add))))
                    .into_any_element()
            })
            .collect()
    }

    // The index methods, on an engine that has a choice, and what the chosen one cannot do.
    fn method_row(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<impl IntoElement + use<>> {
        let methods = ddl::support(self.config.engine())?.index_methods;
        if methods.is_empty() {
            return None;
        }
        let chosen = self.method.unwrap_or(IndexMethod::Btree);
        let options = methods.iter().map(|m| {
            let id = SharedString::from(format!("new-index-method-{}", m.name()));
            (id.into(), m.name().into())
        });
        let this = cx.entity().downgrade();
        let picker = ui::segmented_owned(
            "new-index-method",
            options.collect(),
            methods.iter().position(|&m| m == chosen).unwrap_or(0),
            move |&ix, _, cx| {
                if let Some(&method) = methods.get(ix) {
                    let _ = this.update(cx, |dialog, cx| dialog.choose_method(method, cx));
                }
            },
            window,
            cx,
        )
        .role(Role::Group)
        .aria_label("Index method");
        let limits = (!chosen.orders()).then(|| {
            let name = chosen.name();
            let text = if chosen.one_column() {
                format!("A {name} index takes one column, and cannot be unique or sorted.")
            } else {
                format!("A {name} index cannot be unique or sorted.")
            };
            note("new-index-method-note", Role::Status, text, theme::dim(cx))
        });
        // The note has a row of its own, so the label stays level with the picker.
        Some(
            v_flex()
                .flex_none()
                .gap_1()
                .child(field_row("Method", h_flex().child(picker)))
                .children(limits.map(|limits| field_row("", limits))),
        )
    }

    // The switch to build without blocking writes, on an engine that has it, with its price.
    fn concurrently_row(&self, cx: &mut Context<Self>) -> Option<impl IntoElement + use<>> {
        if !ddl::support(self.config.engine())?.concurrently {
            return None;
        }
        let manual = self.manual();
        let switch = Checkbox::new("new-index-concurrently")
            .accessibility_id("new-index-concurrently")
            .small()
            .label("Concurrently")
            .checked(self.concurrently)
            .disabled(manual)
            .on_click(cx.listener(|dialog, &on: &bool, _, cx| {
                dialog.concurrently = on;
                dialog.changed(cx);
            }));
        let text = if manual {
            "Not available in manual transaction mode: it cannot run inside a transaction."
        } else {
            "Does not block writes. If it fails it leaves an invalid index to drop first. \
             Postgres refuses it on a partitioned table."
        };
        let price = note(
            "new-index-concurrently-note",
            Role::Label,
            text,
            theme::dim(cx),
        );
        Some(field_row(
            "",
            v_flex().gap_1().child(h_flex().child(switch)).child(price),
        ))
    }

    fn column_row(&self, n: usize, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let Some(row) = self.rows.get(n) else {
            return div().into_any_element();
        };
        let this = cx.entity().downgrade();
        let picked = row.column.clone();
        let label: SharedString = picked
            .as_deref()
            .map_or_else(|| "Pick a column".into(), ImportForm::table_column_label)
            .into();
        // The button cuts a long name, so a picked one is whole in its tooltip.
        let tip = picked.is_some().then(|| label.clone());
        let columns = self.columns.clone().unwrap_or_default();
        let picker = this.clone();
        // The kit's menu wrapper ignores the cell's width, so the button is given its own.
        let room = content_size(window).width - px(BESIDE_COLUMN);
        let column = ui::MenuButton::new(
            Button::new(("new-index-column", n))
                .accessibility_id(format!("new-index-column-{n}"))
                .ghost()
                .xsmall()
                .label(label)
                .dropdown_caret(true)
                .max_w(room.min(px(COLUMN_WIDTH)))
                .track_focus(&row.focus)
                .disabled(self.columns.is_none()),
        )
        .dropdown_menu(move |menu, window, _| {
            // The kit stops a menu of more than 20 rows at half the window; a wide table's may
            // take all the height there is, and the kit keeps it inside the window.
            let menu = menu.max_h(window.bounds().size.height);
            column_menu(menu, &picker, n, &columns, picked.as_deref())
        });
        let order = self.orders().then(|| {
            ui::segmented_owned(
                ("new-index-order", n),
                vec![
                    (("new-index-asc", n).into(), "ASC".into()),
                    (("new-index-desc", n).into(), "DESC".into()),
                ],
                usize::from(row.descending),
                move |&ix, _, cx| {
                    let edit = |row: &mut Row| row.descending = ix == 1;
                    let _ = this.update(cx, |dialog, cx| dialog.edit_row(n, edit, cx));
                },
                window,
                cx,
            )
            .role(Role::Group)
            .aria_label(format!("Order of column {}", n + 1))
        });
        let remove = (self.rows.len() > 1).then(|| {
            Button::new(("new-index-remove", n))
                .accessibility_id(format!("new-index-remove-{n}"))
                .accessibility_label(format!("Remove column {}", n + 1))
                .ghost()
                .xsmall()
                .icon(ui::Icons::X)
                .tooltip("Remove column")
                .on_click(cx.listener(move |dialog, _, window, cx| {
                    dialog.remove_row(n, window, cx);
                }))
        });
        h_flex()
            .gap_3()
            .child(
                h_flex()
                    .id(("new-index-column-cell", n))
                    // Gives way in a narrow window, so the row's other controls stay in view.
                    .w(px(COLUMN_WIDTH))
                    .min_w_0()
                    .when_some(tip, |cell, tip| {
                        cell.tooltip(move |window, cx| column_tip(tip.clone(), window, cx))
                    })
                    .child(column),
            )
            .children(order.map(|order| div().flex_none().child(order)))
            .children(remove.map(|remove| div().flex_none().child(remove)))
            .into_any_element()
    }

    // The whole statement as it will run, its hidden characters as escapes, or the first thing
    // that keeps it from being written; what only looks like a mistake goes under it.
    fn statement(&self, cx: &App) -> impl IntoElement + use<> {
        let theme = cx.theme();
        let (text, ready) = match &self.built {
            Ok(built) => (display_sql(&built.sql), true),
            Err(problems) => {
                let first = problems.first().map(|p| p.kind.to_string());
                (first.unwrap_or_default(), false)
            }
        };
        let text: SharedString = text.into();
        let warnings = self.built.iter().flat_map(|built| &built.warnings);
        let warning = warnings.map(|w| w.kind.to_string()).next();
        let color = if ready {
            theme.foreground
        } else {
            theme::dim(cx)
        };
        let preview = div()
            .id("new-index-preview")
            .role(Role::Label)
            .accessibility_id("new-index-preview")
            .aria_label(text.clone())
            .test_support()
            .max_h(px(PREVIEW_HEIGHT))
            .p_2()
            .rounded(theme.radius)
            .border_1()
            .border_color(theme::code_edge(cx))
            .bg(theme::editor_fill(cx))
            .text_sm()
            .text_color(color)
            .when(ready, |el| {
                el.font_family(theme.mono_font_family.clone())
                    .text_size(theme.mono_font_size)
            })
            .child(text)
            .scrolls(ScrollbarAxis::Vertical);
        v_flex()
            .flex_none()
            .gap_1()
            .child(ui::section_label("Statement", cx))
            .child(preview)
            .children(warning.map(|text| {
                let color = theme.warning;
                note("new-index-warning", Role::Status, text, color)
            }))
    }

    fn buttons(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let blocked = self.built.is_err();
        let close = ui::secondary(Button::new("new-index-close"))
            .accessibility_id("new-index-close")
            .label("Close")
            .h(px(32.))
            .on_click(|_, window, cx| window.close_dialog(cx));
        let open = ui::secondary(Button::new("new-index-open"))
            .accessibility_id("new-index-open")
            .label("Open in tab")
            .h(px(32.))
            .disabled(blocked)
            .on_click(cx.listener(|dialog, _, window, cx| dialog.submit(false, window, cx)));
        let run = Button::new("new-index-run")
            .accessibility_id("new-index-run")
            .primary()
            .label("Run")
            .h(px(32.))
            .disabled(blocked)
            .on_click(cx.listener(|dialog, _, window, cx| dialog.submit(true, window, cx)));
        let keys = keys_for(&RunNewIndex, cx).map(|keys| chip_keys(&keys));
        footer(cx)
            .child(div().flex_1())
            .child(with_keys(close, Some("Esc"), ChoiceStyle::Neutral, cx))
            .child(open)
            .child(with_keys(run, keys.as_deref(), ChoiceStyle::Primary, cx))
    }
}

// What the form leaves out on `engine`, so nobody looks for it here.
fn left_out(engine: Engine) -> &'static str {
    if engine == Engine::Sqlite {
        "Not in this form: partial and expression indexes and collations. \
         Open the statement in a tab to add them."
    } else {
        "Not in this form: partial and expression indexes, INCLUDE, operator classes and \
         collations. Open the statement in a tab to add them."
    }
}

// One line of the form: its label in a fixed column, then the control.
fn field_row(label: &'static str, control: impl IntoElement) -> gpui_kit::Div {
    h_flex()
        .flex_none()
        .gap_3()
        .child(div().w(px(96.)).flex_none().text_sm().child(label))
        .child(div().flex_1().min_w_0().child(control))
}

// A picked column's whole name. The kit's own tooltip, since the app's hides under a dialog.
fn column_tip(name: SharedString, window: &mut Window, cx: &mut App) -> AnyView {
    Tooltip::element(move |_, _| {
        div()
            .id("new-index-column-tip")
            .role(Role::Label)
            .accessibility_id("new-index-column-tip")
            .aria_label(name.clone())
            .test_support()
            .max_w(px(TIP_WIDTH))
            .child(name.clone())
    })
    .build(window, cx)
}

// A line of text that carries its own name for the pilot and for screen readers.
fn note(
    id: &'static str,
    role: Role,
    text: impl Into<SharedString>,
    color: Hsla,
) -> impl IntoElement {
    let text = text.into();
    div()
        .id(id)
        .role(role)
        .accessibility_id(id)
        .aria_label(text.clone())
        .test_support()
        .flex_none()
        .text_sm()
        .text_color(color)
        .child(text)
}

// The menu of row `n`: the table's columns by their escaped names, the picked one checked.
fn column_menu(
    menu: PopupMenu,
    this: &WeakEntity<NewIndexDialog>,
    n: usize,
    columns: &[String],
    picked: Option<&str>,
) -> PopupMenu {
    columns.iter().enumerate().fold(menu, |menu, (c, name)| {
        let label: SharedString = ImportForm::table_column_label(name).into();
        let (this, choice) = (this.clone(), name.clone());
        let item = PopupMenuItem::element(move |_, _| {
            div()
                .id(("new-index-pick", c))
                .role(Role::Label)
                .accessibility_id(format!("new-index-pick-{c}"))
                .aria_label(label.clone())
                .test_support()
                .child(label.clone())
        })
        .checked(picked == Some(name.as_str()))
        .on_click(move |_, _, cx| {
            let choice = choice.clone();
            let _ = this.update(cx, |dialog, cx| {
                dialog.edit_row(n, |row| row.column = Some(choice), cx);
            });
        });
        menu.item(item)
    })
}
