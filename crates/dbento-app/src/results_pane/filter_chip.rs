//! The buttons beside a browse's filters: the ones that take filters away, the one that adds them
//! to the query, and the one that hides the filter row.

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::{ActiveTheme as _, Sizable as _};
use gpui_kit::{
    App, ClickEvent, Context, Div, EventEmitter, Focusable as _, ParentElement as _, Styled as _,
    Window, div, px,
};

use super::{ResultView, ResultsPane, keyed_tip};
use crate::ddl_handover::HandOver;
use crate::{settings_store, theme, ui};

/// A request from a result's footer to open its query with the column filters in it in a new tab.
pub struct AddToQuery(pub HandOver);

impl EventEmitter<AddToQuery> for ResultsPane {}

const ADD_TIP: &str = "Add to query: opens a new tab with this query and the column filters as conditions. Nothing runs. The grid's sort is not included.";

/// "2 column filters".
pub fn filters_text(n: usize) -> String {
    match n {
        1 => "1 column filter".to_owned(),
        n => format!("{n} column filters"),
    }
}

impl ResultsPane {
    /// Browses without any filter, neither the WHERE text nor one of a column.
    pub(super) fn clear_all_filters(
        &mut self,
        e: &ClickEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.leave_button(e, window, cx);
        self.filter.update(cx, |s, cx| s.set_value("", window, cx));
        self.model
            .update(cx, |m, cx| m.replace_filters("", Vec::new(), cx));
    }

    /// The chip that counts the applied column filters and clears them, typed texts included,
    /// but not the WHERE text; None without any. A `short` one shows the count and a cross.
    pub(super) fn column_filters_chip(&self, short: bool, cx: &Context<Self>) -> Option<Button> {
        let n = self.model.read(cx).column_filters().len();
        (n > 0).then(|| {
            let chip = filters_chip("column-filters-clear", n, short, cx);
            chip.on_click(cx.listener(|this, e, window, cx| {
                this.leave_button(e, window, cx);
                this.model.update(cx, |m, cx| m.clear_column_filters(cx));
            }))
        })
    }

    /// The same chip for the filters over the loaded rows of result `stmt`, after the button that
    /// adds them to the query where the engine allows it; None while its rows follow none. A
    /// WHERE bar with a chip of its own may show beside it.
    pub(super) fn loaded_filters_chip(
        &self,
        stmt: usize,
        short: bool,
        cx: &Context<Self>,
    ) -> Option<Div> {
        let m = self.model.read(cx);
        let store = &m.results().get(stmt)?.store;
        store.is_filtered().then(|| {
            let n = store.column_filters().count();
            let chip = filters_chip("loaded-filters-clear", n, short, cx);
            let clear = chip.on_click(
                cx.listener(move |this, e, window, cx| this.clear_loaded(stmt, e, window, cx)),
            );
            let add = m.offers_add_to_query(stmt).then(|| {
                let id = "loaded-filters-add";
                let color = theme::affordance(cx);
                let button = ui::tool_button(id, ui::Icons::FileCode, "Add to query", color)
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.add_loaded_to_query(stmt, window, cx);
                    }));
                // The kit button's own tooltip does not wrap a text this long.
                keyed_tip(id, ADD_TIP, None, ui::accessibility_id(button, id))
            });
            let row = div().flex().flex_none().items_center().gap_1();
            row.children(add).child(clear)
        })
    }

    /// Asks for a new tab with result `stmt`'s query and its filters, or warns why not.
    fn add_loaded_to_query(&mut self, stmt: usize, window: &mut Window, cx: &mut Context<Self>) {
        match self.model.read(cx).add_to_query(stmt) {
            Ok(req) => cx.emit(AddToQuery(req)),
            Err(why) => {
                let (text, kind) = (why.to_string(), ui::NoticeKind::Warning);
                ui::notice(window, cx, ui::Notice { text, kind });
            }
        }
    }

    /// Shows every loaded row of result `stmt` again and empties the open field.
    pub(super) fn clear_loaded(
        &mut self,
        stmt: usize,
        e: &ClickEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // A record stays where it is, so it takes the keys at once.
        if self.view == ResultView::Record && matches!(e, ClickEvent::Keyboard(_)) {
            self.record.read(cx).focus_handle(cx).focus(window, cx);
        } else {
            self.leave_button(e, window, cx);
        }
        self.model
            .update(cx, |m, cx| m.clear_loaded_filters(stmt, cx));
        self.reset_field(window, cx);
    }

    /// The button that takes away only the filters a held tab's table did not take; None when
    /// there are none.
    pub(super) fn remove_misfits_button(&self, cx: &Context<Self>) -> Option<Button> {
        let label = match self.model.read(cx).removable_misfits() {
            0 => return None,
            1 => "Remove filter".to_owned(),
            n => format!("Remove {n} filters"),
        };
        let button = text_button("browse-filter-remove", label).on_click(cx.listener(
            |this, e, window, cx| {
                this.leave_button(e, window, cx);
                this.model.update(cx, |m, cx| m.remove_misfits(cx));
            },
        ));
        Some(button)
    }

    // These buttons go away with their filters. One pressed by key would take the focus along, so
    // the pane holds it until there are rows to hand it to.
    fn leave_button(&self, e: &ClickEvent, window: &mut Window, cx: &mut Context<Self>) {
        if matches!(e, ClickEvent::Keyboard(_)) {
            self.keys.focus(window, cx);
        }
    }

    /// Whether the shown grid has a filter row to show or hide.
    pub(super) fn offers_filter_row(&self, cx: &App) -> bool {
        let stmt = self.table.read(cx).delegate().stmt;
        self.draws_grid(cx) && self.model.read(cx).can_filter_columns(stmt)
    }

    /// The footer button that shows or hides the filter row in every tab; the filters stay.
    pub(super) fn filter_row_toggle(&self, cx: &App) -> Option<Button> {
        let store = settings_store::store(cx).filter(|_| self.offers_filter_row(cx))?;
        let on = store.read(cx).get().column_filters;
        let (color, tip) = match on {
            true => (cx.theme().primary, "Hide filter row"),
            false => (theme::affordance(cx), "Show filter row"),
        };
        let button = ui::tool_button(
            "column-filters-toggle",
            ui::Icons::Search,
            "Filter row",
            color,
        )
        .toggled(on)
        .tooltip(tip)
        .on_click(move |_, _, cx| {
            store.update(cx, |s, cx| s.change(cx, |v| v.column_filters = !on));
        });
        Some(button)
    }
}

/// "Clear 2 column filters", or when `short` the count and a cross with those words as tooltip.
fn filters_chip(id: &'static str, n: usize, short: bool, cx: &App) -> Button {
    let words = format!("Clear {}", filters_text(n));
    if !short {
        return text_button(id, words);
    }
    let cross = ui::icon(ui::Icons::X, px(12.), cx.theme().muted_foreground);
    let counted = div().flex().items_center().gap_1();
    ghost_button(id, words.clone())
        .child(counted.child(n.to_string()).child(cross))
        .tooltip(words)
}

/// A ghost text button as tall as the tool buttons.
fn text_button(id: &'static str, label: String) -> Button {
    ghost_button(id, label.clone()).label(label)
}

/// A ghost button as tall as the tool buttons, read out as `label`.
fn ghost_button(id: &'static str, label: String) -> Button {
    ui::accessibility_id(Button::new(id), id)
        .ghost()
        .xsmall()
        .h(ui::TOOL_HEIGHT)
        .flex_none()
        .accessibility_label(label)
}
