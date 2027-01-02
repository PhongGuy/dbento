//! The prompt for a run's parameter values: one text field and one NULL toggle per placeholder.

use std::cell::Cell;
use std::rc::Rc;

use dbento_core::ParamValue;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::{WindowExt as _, h_flex, v_flex};
use gpui_kit::{
    App, AppContext as _, Entity, InteractiveElement, ParentElement, Role, SharedString,
    StatefulInteractiveElement as _, Styled, TestSupportExt as _, Window, div, px,
};

use crate::confirm::{ChoiceStyle, answers, dialog_top, footer, text_frame, title_row, with_keys};
use crate::open_work::{self, DialogSlot, Work};
use crate::ui;

/// One placeholder to ask for: its label as written and the value it starts with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParamRow {
    /// The placeholder as written: `:id`, `$2`, `?3`.
    pub label: String,
    /// The value last run with, if any; `Null` starts the row toggled.
    pub prefill: Option<ParamValue>,
}

// One row's state for the dialog's life: the field, whether NULL is ticked and how both began.
struct Field {
    label: SharedString,
    input: Entity<InputState>,
    null: Rc<Cell<bool>>,
    first: (String, bool),
}

impl Field {
    fn touched(&self, cx: &App) -> bool {
        let (text, null) = &self.first;
        self.null.get() != *null || self.input.read(cx).value() != text.as_str()
    }

    // A ticked row is NULL whatever its text; otherwise its text, the empty string included.
    fn value(&self, cx: &App) -> ParamValue {
        if self.null.get() {
            ParamValue::Null
        } else {
            ParamValue::Text(self.input.read(cx).value().to_string())
        }
    }
}

/// The prompt: `params-dialog`; per row n `param-field-<n>` (labelled as written) and `param-null-<n>`;
/// `params-run` (Enter) and `params-cancel` (Escape). Yields one value per row, or closes on
/// cancel; the slot closes it unanswered.
pub fn ask_params(
    rows: Vec<ParamRow>,
    window: &mut Window,
    cx: &mut App,
) -> (async_channel::Receiver<Vec<ParamValue>>, DialogSlot) {
    let (tx, rx) = async_channel::bounded(1);
    // The fields are made once, here: the builder runs every frame and must not reset them.
    let fields: Rc<Vec<Field>> = Rc::new(
        rows.into_iter()
            .map(|row| {
                let (text, null) = match row.prefill {
                    Some(ParamValue::Text(t)) => (t, false),
                    Some(ParamValue::Null) => (String::new(), true),
                    Some(_) | None => (String::new(), false),
                };
                Field {
                    label: row.label.into(),
                    input: cx.new(|cx| InputState::new(window, cx).default_value(text.clone())),
                    null: Rc::new(Cell::new(null)),
                    first: (text, null),
                }
            })
            .collect(),
    );
    let focused = Rc::new(Cell::new(false));
    // Values already sent are with the run, not in the dialog.
    let at_risk = {
        let (tx, fields) = (tx.clone(), Rc::clone(&fields));
        move |cx: &App| tx.is_empty() && !tx.is_closed() && fields.iter().any(|f| f.touched(cx))
    };
    let held = open_work::hold(Work::Params, at_risk, window, cx);
    let slot = held.dialog();
    window.defer(cx, move |window, cx| {
        held.open(window, cx, move |dialog, window, cx| {
            if !focused.replace(true)
                && let Some(first) = fields.first()
            {
                first.input.update(cx, |i, cx| {
                    i.focus(window, cx);
                    i.select_all(window, cx);
                });
            }
            // Enter in any single-line field reaches the dialog's OK, as does the Run button.
            let send = {
                let (tx, fields) = (tx.clone(), Rc::clone(&fields));
                move |cx: &App| {
                    let _ = tx.try_send(fields.iter().map(|f| f.value(cx)).collect());
                }
            };
            let ok = {
                let send = send.clone();
                move |_: &mut Window, cx: &mut App| {
                    send(cx);
                    true
                }
            };
            let body = fields
                .iter()
                .enumerate()
                .fold(v_flex().gap_2().px_4().pt_2().pb_4(), |body, (n, f)| {
                    body.child(row(n, f))
                });
            let cancel = ui::accessibility_id(Button::new("params-cancel"), "params-cancel");
            let cancel = ui::secondary(cancel)
                .label("Cancel")
                .h(px(32.))
                .on_click(|_, window, cx| window.close_dialog(cx));
            let run = ui::accessibility_id(Button::new("params-run"), "params-run")
                .primary()
                .label("Run")
                .h(px(32.))
                .on_click(move |_, window, cx| {
                    send(cx);
                    window.close_dialog(cx);
                });
            text_frame(dialog, cx)
                .margin_top(dialog_top(window))
                .on_ok(answers(ok))
                .child(
                    v_flex()
                        .id("params-dialog")
                        .role(Role::Dialog)
                        .accessibility_id("params-dialog")
                        .aria_label("Query parameters")
                        .test_support()
                        .child(title_row(None, "Query parameters", cx))
                        .child(body)
                        .child(
                            footer(cx)
                                .child(div().flex_1())
                                .child(with_keys(cancel, Some("Esc"), ChoiceStyle::Neutral, cx))
                                .child(with_keys(run, Some("\u{23CE}"), ChoiceStyle::Primary, cx)),
                        ),
                )
        });
    });
    (rx, slot)
}

// One placeholder's line: its label, the field it is named by, and the NULL toggle.
fn row(n: usize, f: &Field) -> gpui_kit::Div {
    let field_id = SharedString::from(format!("param-field-{n}"));
    let null_id = SharedString::from(format!("param-null-{n}"));
    let null = Rc::clone(&f.null);
    h_flex()
        .gap_3()
        .items_center()
        .child(
            div()
                .w(px(96.))
                .flex_none()
                .text_sm()
                .overflow_hidden()
                .child(f.label.clone()),
        )
        .child(
            div().flex_1().min_w_0().child(
                Input::new(&f.input)
                    .id(field_id.clone())
                    .accessibility_id(field_id)
                    .aria_label(f.label.clone())
                    .disabled(null.get()),
            ),
        )
        .child(
            Checkbox::new(null_id.clone())
                .accessibility_id(null_id)
                .label("NULL")
                .checked(null.get())
                .on_click(move |checked: &bool, window, _| {
                    null.set(*checked);
                    window.refresh();
                }),
        )
}
