//! The New index dialog: a form around one [`IndexDraft`] that shows the whole statement and
//! hands it to a query tab. It never runs anything itself.

use std::rc::Rc;

use dbento_core::ddl::{self, DdlProblem, DdlText, IndexColumn, IndexDraft};
use dbento_core::{ConnectionConfig, Engine, RelationRef, display_sql};
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::input::{Enter, Input, InputEvent, InputState};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenu, PopupMenuItem};
use gpui_kit::component::scroll::ScrollbarAxis;
use gpui_kit::component::{ActiveTheme as _, Disableable as _, Sizable as _, WindowExt as _};
use gpui_kit::component::{h_flex, v_flex};
use gpui_kit::{
    AnyElement, App, AppContext as _, Context, Entity, FocusHandle, Focusable as _, Hsla,
    InteractiveElement as _, IntoElement, KeyDownEvent, ParentElement as _, Render, Role,
    SharedString, StatefulInteractiveElement as _, Styled as _, Subscription, TestSupportExt as _,
    WeakEntity, Window, div, prelude::FluentBuilder as _, px,
};

use crate::catalog::CatalogQuery;
use crate::confirm::{ChoiceStyle, capped, capped_top, footer, frame, title_row, with_keys};
use crate::ddl_handover::{HandOver, HandOverRefused};
use crate::import_data::ImportForm;
use crate::keymap::chip_keys;
use crate::scroll::ScrollArea as _;
use crate::shell::Shell;
use crate::sidebar::Sidebar;
use crate::{theme, ui};

/// The dialog's width, the import dialog's: a column row fits its name, order and remove button.
const WIDTH: f32 = 560.;

/// The tallest the statement's box grows before it scrolls.
const PREVIEW_HEIGHT: f32 = 120.;

/// The width a picked column's button may take, so the orders line up from row to row.
const COLUMN_WIDTH: f32 = 200.;

/// The room the kit's focus ring takes outside a button.
const RING: f32 = 3.;

/// The keys that run the statement from anywhere in the dialog.
const RUN_KEYS: &str = "secondary-enter";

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
    rows: Vec<Row>,
    unique: bool,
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
                rows: vec![Row::new(cx)],
                unique: false,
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
        window.defer(cx, move |window, cx| {
            let first = view.read(cx).name.focus_handle(cx);
            window.open_dialog(cx, move |dialog, window, cx| {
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

    // Copies the table's columns once they are loaded. Until then every change of the explorer
    // asks again, since a refresh may have dropped the load this waits for; asking does nothing
    // while a load is out or has failed.
    fn take_columns(&mut self, cx: &mut Context<Self>) {
        if self.columns.is_some() {
            return;
        }
        let conn = self.config.name();
        let tree = self.sidebar.read(cx).tree();
        if let Some(columns) = tree.columns(conn, &self.table) {
            self.columns = Some(columns.iter().map(|c| c.name().to_owned()).collect());
            cx.notify();
            return;
        }
        let query = CatalogQuery::Columns {
            rel: self.table.clone(),
        };
        self.sidebar
            .update(cx, |s, cx| s.ensure_loaded(conn, &[query], cx));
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
        self.changed(cx);
    }

    // Focus moves to the row that takes the removed one's place, or to the new last row.
    fn remove_row(&mut self, n: usize, window: &mut Window, cx: &mut Context<Self>) {
        if self.rows.len() < 2 || n >= self.rows.len() {
            return;
        }
        self.rows.remove(n);
        if let Some(next) = self.rows.get(n).or(self.rows.last()) {
            next.focus.focus(window, cx);
        }
        self.changed(cx);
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
        };
        // Closing first lets the dialog give focus back before the new tab takes it.
        let answer = self
            .shell
            .update(cx, |shell, cx| {
                shell.hand_over(req, |window, cx| window.close_dialog(cx), window, cx)
            })
            .unwrap_or(Err(HandOverRefused::NoTab));
        if let Err(why) = answer {
            self.given = false;
            self.refused = Some(why);
            cx.notify();
        }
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
            .on_click(cx.listener(|dialog, &on: &bool, _, cx| {
                dialog.unique = on;
                dialog.changed(cx);
            }));
        let columns = self.column_rows(window, cx);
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
            .flex_1()
            .min_h_0()
            // Stops here, or a plain Enter in the name would reach the dialog as its OK.
            .on_action(cx.listener(|dialog, enter: &Enter, window, cx| {
                if enter.secondary {
                    dialog.submit(true, window, cx);
                }
            }))
            // A focused button turns no key into the input's action. Actions run first, so one
            // press never submits through both.
            .on_key_down(cx.listener(|dialog, event: &KeyDownEvent, window, cx| {
                let stroke = &event.keystroke;
                if stroke.key == "enter" && stroke.modifiers.secondary(cx) {
                    cx.stop_propagation();
                    dialog.submit(true, window, cx);
                }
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
                    .gap_3()
                    .px_4()
                    .pt_2()
                    .pb_4()
                    .child(field_row("Name", name))
                    .child(field_row("Columns", columns).items_start())
                    .child(field_row("", unique))
                    .child(note(
                        "new-index-left-out",
                        Role::Label,
                        left_out(self.config.engine()),
                        dim,
                    ))
                    .child(self.statement(cx))
                    .children(refused)
                    .scrolls(ScrollbarAxis::Vertical),
            )
            .child(self.buttons(cx))
    }
}

impl NewIndexDialog {
    // One line per indexed column, in key order: the column, its order, and a way to remove it.
    fn column_rows(&self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let loading = self.columns.is_none().then(|| {
            let text = "Loading columns...";
            note("new-index-state", Role::Status, text, theme::dim(cx))
        });
        let rows: Vec<_> = (0..self.rows.len())
            .map(|n| self.column_row(n, window, cx))
            .collect();
        let add = Button::new("new-index-add")
            .accessibility_id("new-index-add")
            .ghost()
            .xsmall()
            .icon(ui::Icons::Plus)
            .label("Add column")
            .on_click(cx.listener(|dialog, _, window, cx| dialog.add_row(window, cx)));
        v_flex()
            .gap_1()
            .children(loading)
            .children(rows)
            .child(h_flex().child(add))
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
        let columns = self.columns.clone().unwrap_or_default();
        let picker = this.clone();
        let column = ui::MenuButton::new(
            Button::new(("new-index-column", n))
                .accessibility_id(format!("new-index-column-{n}"))
                .ghost()
                .xsmall()
                .label(label)
                .dropdown_caret(true)
                .track_focus(&row.focus)
                .disabled(self.columns.is_none()),
        )
        .dropdown_menu(move |menu, window, _| {
            // The kit never shortens a menu, so a wide table's scrolls within the window.
            let fit = window.bounds().size.height - px(2. * 8.);
            let menu = menu.max_h(fit).scrollable(true);
            column_menu(menu, &picker, n, &columns, picked.as_deref())
        });
        let order = ui::segmented_owned(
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
        .aria_label(format!("Order of column {}", n + 1));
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
            // A long name is cut at the column's edge; the padding leaves the focus ring whole.
            .child(
                h_flex()
                    .flex_none()
                    .w(px(COLUMN_WIDTH))
                    .p(px(RING))
                    .m(px(-RING))
                    .overflow_hidden()
                    .child(column),
            )
            .child(order)
            .children(remove)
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
        let keys = chip_keys(RUN_KEYS);
        footer(cx)
            .child(div().flex_1())
            .child(with_keys(close, Some("Esc"), ChoiceStyle::Neutral, cx))
            .child(open)
            .child(with_keys(run, Some(&keys), ChoiceStyle::Primary, cx))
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
