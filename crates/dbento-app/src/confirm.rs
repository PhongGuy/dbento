//! A themed in-app confirmation dialog that replaces the platform prompt: Enter answers the
//! focused button where the default holds the first focus, else the default; Escape the cancel
//! choice. Each button carries an id the pilot can see.
// Copied from Apinata (crates/apinata-app/src/confirm.rs), MIT OR Apache-2.0, without its
// dialog placement helper.

use std::cell::{Cell, RefCell};
use std::ops::Range;
use std::rc::Rc;

use dbento_core::{Engine, EnvUse, display_sql, has_hidden_sql_chars};
use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::dialog::Dialog;
use gpui_kit::component::input::{Editor, EditorState, Input, InputState};
use gpui_kit::component::scroll::ScrollbarAxis;
use gpui_kit::component::{ActiveTheme as _, Size, WindowExt, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder;
use gpui_kit::{
    App, AppContext as _, ClickEvent, Div, Entity, FocusHandle, FontWeight, Hsla,
    InteractiveElement, IntoElement, KeyboardButton, ParentElement, Pixels, SharedString,
    StatefulInteractiveElement, Styled, TestSupportExt, Window, div, px,
};

use crate::carriage_return::{Code, ReturnMarks, code_ranges, shown_ranges};
use crate::open_work::{self, DialogSlot, Work};
use crate::pick_row::{ConnectionPick, pick_row};
use crate::scroll::ScrollArea as _;
use crate::staged::PREVIEW_LINES;
use crate::{theme, ui};

/// The kit editor's row height as a multiple of its font size (gpui-component `editor.rs`).
const EDITOR_LINE_HEIGHT: f32 = 1.5;

/// The highest a dialog sits: under the 40 px title bar, the 6 px gutter, the tab strip and
/// the 40 px toolbar holding the production chip, with room to spare.
pub const DIALOG_TOP: Pixels = px(120.);
/// The width of the confirm, name and approvals dialogs.
pub const DIALOG_WIDTH: Pixels = px(480.);
/// The text width inside a dialog's SQL box: the dialog less its 16 px sides, the box's border
/// and right padding, and the editor's own 12 px inset, plus the 4 px the box pulls it left.
const PREVIEW_TEXT_WIDTH: Pixels = px(480. - 32. - 2. - 8. - 12. - 12. + 4.);

/// What a dialog says when the SQL it shows carries characters written as escapes.
pub const HIDDEN_NOTE: &str =
    "This SQL contains invisible or control characters, shown here as \\u{\u{2026}}.";

/// One answer button; `danger` paints it destructive.
#[derive(Clone)]
pub struct Choice {
    /// Element id of the button.
    pub id: &'static str,
    /// Text shown on the button.
    pub label: SharedString,
    /// Paints the button destructive.
    pub danger: bool,
}

/// `default` is the index Enter answers; when it is the first choice, which starts focused,
/// Enter follows the focus instead. `cancel` is the index Escape answers. Buttons are painted
/// by [`choice_style`], so beside a `danger` choice the destructive one is the only red button.
#[derive(Clone)]
pub struct Ask {
    /// The question, shown as the dialog title.
    pub title: SharedString,
    /// Optional explanation shown under the title.
    pub detail: Option<SharedString>,
    /// SQL shown boxed in mono under the explanation, its hidden characters as escapes. What
    /// runs never comes from here.
    pub sql: Option<SharedString>,
    /// The grammar id the boxed text is highlighted with ("sql", "javascript").
    pub language: &'static str,
    /// The buttons, left to right.
    pub choices: Vec<Choice>,
    /// Index into `choices` that Enter answers; at 0, Enter follows the focus instead.
    pub default: usize,
    /// Index into `choices` that Escape answers.
    pub cancel: usize,
}

/// How a choice's button is painted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChoiceStyle {
    /// The raised fill with the text colour.
    Neutral,
    /// The accent fill.
    Primary,
    /// The destructive fill.
    Danger,
}

/// A danger choice is Danger; beside one, every other choice is Neutral; without one, the
/// default is Primary and the rest Neutral.
pub fn choice_style(spec: &Ask, ix: usize) -> ChoiceStyle {
    let has_danger = spec.choices.iter().any(|c| c.danger);
    match spec.choices.get(ix) {
        Some(c) if c.danger => ChoiceStyle::Danger,
        _ if !has_danger && ix == spec.default => ChoiceStyle::Primary,
        _ => ChoiceStyle::Neutral,
    }
}

/// The key that answers `spec`'s choice `ix`, for its chip: `Esc` on the cancel choice, and
/// Enter on the default when that differs from cancel. Enter answering cancel shows no chip.
pub fn choice_keys(spec: &Ask, ix: usize) -> Option<&'static str> {
    if ix == spec.cancel {
        Some("Esc")
    } else if ix == spec.default {
        Some("\u{23CE}")
    } else {
        None
    }
}

/// Dresses `dialog` as a dbento surface: `width` wide, raised fill, large radius, no kit
/// padding and no close button, so callers lay out their own [`title_row`] and [`footer`].
/// With `edge`, a 2 px top border in that colour replaces the kit's hairline. Callers set
/// `margin_top`.
///
/// Enter that no control takes does nothing. A dialog that Enter answers sets its own `on_ok`
/// after this; one with nothing to lose uses [`enter_closes`].
pub fn frame(dialog: Dialog, width: Pixels, edge: Option<Hsla>, cx: &App) -> Dialog {
    let theme = cx.theme();
    // The kit centres the popup's box in the window and then rounds the offset to the requested
    // top, so a surface in flow lands half a pixel off whenever its height's parity changes.
    // Out of flow, that box is empty and the top no longer depends on the content.
    let dialog = dialog
        .absolute()
        .w(width)
        .p_0()
        .close_button(false)
        // The kit's default closes the dialog, and typed text or running work with it.
        .on_ok(|_, _, _| false)
        .bg(theme.popover)
        .rounded(theme.radius_lg);
    match edge {
        Some(color) => dialog.border_0().border_t_2().border_color(color),
        None => dialog,
    }
}

/// Lets Enter close `dialog` where no control takes it: only for a dialog that holds no typed
/// text, no running work and no answer that would be unsafe to skip. The dialog's `on_close` is
/// not called, so one that has any does the same work in an `on_ok` of its own.
pub fn enter_closes(dialog: Dialog) -> Dialog {
    dialog.on_ok(answers(|_, _| true))
}

/// The `on_ok` of a dialog that Enter answers: `accept` sends the answer and says whether it was
/// taken, and the dialog then closes as its button closes it. The kit's own close leaves nothing
/// focused for a while, so the release of that Enter would reach no one.
pub fn answers(
    accept: impl Fn(&mut Window, &mut App) -> bool + 'static,
) -> impl Fn(&ClickEvent, &mut Window, &mut App) -> bool + 'static {
    move |_, window, cx| {
        if accept(window, cx) {
            window.close_dialog(cx);
        }
        false
    }
}

/// The frame of a dialog that asks for text, [`DIALOG_WIDTH`] wide: neutral, since asking
/// for a name is not a warning.
pub fn text_frame(dialog: Dialog, cx: &App) -> Dialog {
    frame(dialog, DIALOG_WIDTH, None, cx)
}

/// A dialog's title row: an optional 16 px glyph, then the title in SemiBold text.
pub fn title_row(icon: Option<(IconName, Hsla)>, title: impl Into<SharedString>, cx: &App) -> Div {
    h_flex()
        .gap_2()
        .px_4()
        .pt_4()
        .when_some(icon, |el, (name, color)| {
            el.child(ui::icon(name, px(16.), color))
        })
        .child(
            div()
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(cx.theme().foreground)
                .child(title.into()),
        )
}

/// A dialog's 48 px footer bar under a hairline; callers add a spacer and 32 px buttons.
pub fn footer(cx: &App) -> Div {
    h_flex()
        .flex_none()
        .h(px(48.))
        .px_4()
        .gap_2()
        .items_center()
        .border_t_1()
        .border_color(cx.theme().border)
}

/// The key text and box edge colours for a chip on a button of `style`: a filled button's
/// text with its boxes at 40 %, like Run's chip, or the plain dim chip on a neutral one.
pub fn chip_colours(style: ChoiceStyle, cx: &App) -> (Hsla, Hsla) {
    let fg = match style {
        ChoiceStyle::Neutral => return (crate::theme::dim(cx), cx.theme().border),
        ChoiceStyle::Primary => cx.theme().primary_foreground,
        ChoiceStyle::Danger => cx.theme().danger_foreground,
    };
    (fg, fg.opacity(0.4))
}

/// The choice Enter answers with `focused` holding focus: the focused button where the
/// default is the first focus, else the default.
fn enter_answer(default: usize, focused: Option<usize>) -> usize {
    match focused {
        Some(ix) if default == 0 => ix,
        _ => default,
    }
}

/// Gives a dialog button its key chip, each key boxed in [`chip_colours`] for `style`.
pub fn with_keys(button: Button, keys: Option<&str>, style: ChoiceStyle, cx: &App) -> Button {
    let Some(keys) = keys else {
        return button;
    };
    let (text, edge) = chip_colours(style, cx);
    button.child(ui::key_chip_colored(keys.to_owned(), text, edge, cx))
}

/// Where a dialog's surface starts: the kit's tenth of the height, never above DIALOG_TOP.
pub fn dialog_top(window: &Window) -> Pixels {
    (crate::shell::content_size(window).height / 10.).max(DIALOG_TOP)
}

/// The space a capped dialog keeps under itself: the kit's window margin and the frame.
const FOOT_GAP: Pixels = px(32.);
/// The surface a capped dialog keeps above its foot gap on a short window: a title, a few
/// body rows and the footer.
const CAPPED_ROOM: Pixels = px(224.);
/// The highest a capped dialog's surface ever climbs, clear of the title bar.
const CAPPED_HIGHEST: Pixels = px(64.);

/// Where a [`capped`] dialog's surface starts: [`dialog_top`], raised on a short window so
/// [`CAPPED_ROOM`] of surface still fits, but never above [`CAPPED_HIGHEST`].
pub fn capped_top(window: &Window) -> Pixels {
    let viewport = crate::shell::content_size(window).height;
    dialog_top(window)
        .min(viewport - FOOT_GAP - CAPPED_ROOM)
        .max(CAPPED_HIGHEST)
}

/// Places `dialog` at `top` and fills it with the column `build` returns, capped to end above
/// the window's foot. The column is the kit's unscrolled content, so the cap reaches it: a
/// view gives its title and footer `flex_none` and its body `flex_1().min_h_0()` and a scroll.
pub fn capped(
    dialog: Dialog,
    top: Pixels,
    window: &Window,
    build: impl Fn(Div, &mut Window, &mut App) -> Div + 'static,
) -> Dialog {
    let viewport = crate::shell::content_size(window).height;
    let tallest = (viewport - top - FOOT_GAP).max(px(0.));
    dialog.margin_top(top).content(move |content, window, cx| {
        let column = v_flex().flex_1().min_h_0().max_h(tallest);
        content.min_h_0().child(build(column, window, cx))
    })
}

/// A read-only SQL editor holding `sql`: highlighted, no line numbers, folding or soft wrap.
pub fn sql_preview(sql: &str, window: &mut Window, cx: &mut App) -> Entity<EditorState> {
    preview_editor(sql, "sql", Vec::new(), false, window, cx)
}

/// A read-only editor holding `text` highlighted as `language`, with no line numbers or
/// folding, wrapping long lines at the confirm dialog's width. `code` is the ranges of `text`
/// to colour as code where the grammar reads a comment.
pub fn code_preview(
    text: &str,
    language: &'static str,
    code: Vec<Range<usize>>,
    window: &mut Window,
    cx: &mut App,
) -> Entity<EditorState> {
    preview_editor(text, language, code, true, window, cx)
}

fn preview_editor(
    text: &str,
    language: &'static str,
    code: Vec<Range<usize>>,
    wrap: bool,
    window: &mut Window,
    cx: &mut App,
) -> Entity<EditorState> {
    let text = text.to_owned();
    let (font, size) = (
        cx.theme().mono_font_family.clone(),
        cx.theme().mono_font_size,
    );
    let editor = cx.new(|cx| {
        let mut state = EditorState::new(window, cx)
            .language(language)
            .line_number(false)
            .folding(false)
            .soft_wrap(wrap)
            .default_value(text);
        state.set_readonly(true, cx);
        // Wrapped before the first layout, so the box is as tall as its rows from the start.
        if wrap {
            state.prewrap(gpui_kit::font(font), size, PREVIEW_TEXT_WIDTH, cx);
        }
        state
    });
    ReturnMarks::attach(&editor, Code::Fixed(code), cx);
    editor
}

/// The prompt's boxed SQL, `confirm-sql` labelled by `sql`, holding the read-only `state` in
/// `confirm-sql-editor`: as tall as its statements (one per line), capped at the preview's
/// lines plus the "and N more" line.
pub fn sql_box(
    sql: SharedString,
    state: &Entity<EditorState>,
    cx: &App,
) -> impl IntoElement + use<> {
    let theme = cx.theme();
    // A wrapping editor counts its wrapped rows; before its first wrap it has none.
    let rows = state.read(cx).display_map().wrap_row_count();
    let lines = rows.max(sql.lines().count()).clamp(1, PREVIEW_LINES + 1);
    // The kit's multi-line editor pads its text by the Medium input padding above and below.
    let height =
        theme.mono_font_size * EDITOR_LINE_HEIGHT * lines as f32 + Size::Medium.input_py() * 2.;
    div()
        .id("confirm-sql")
        .aria_label(sql)
        .test_support()
        .py_2()
        .pr_2()
        .rounded(theme.radius)
        .border_1()
        .border_color(theme::code_edge(cx))
        .bg(theme::editor_fill(cx))
        .child(
            // The tab group at index 1 comes after the dialog's buttons, so Cancel keeps the first
            // focus. The kit sets code 12 px into the editor; starting it 4 px left inside this
            // clip sets the code 9 px in, like the approval dialog's plain box.
            div()
                .id("confirm-sql-editor")
                .test_support()
                .tab_group()
                .tab_index(1)
                .h(height)
                .overflow_hidden()
                .child(
                    div()
                        .ml(px(-4.))
                        .h_full()
                        .child(Editor::new(state).readonly(true).appearance(false).h_full()),
                ),
        )
}

/// Writes the hidden characters of a dialog's `sql` as escapes, since the box and its label would
/// show them as spaces or as nothing; true when it had any.
pub(crate) fn reveal_hidden(sql: &mut Option<SharedString>) -> bool {
    let hidden = sql.as_ref().is_some_and(|sql| has_hidden_sql_chars(sql));
    if let Some(sql) = sql {
        *sql = display_sql(sql).into();
    }
    hidden
}

/// [`HIDDEN_NOTE`] as `confirm-hidden`, above the SQL it speaks of.
pub(crate) fn hidden_note(cx: &App) -> impl IntoElement + use<> {
    div()
        .id("confirm-hidden")
        .aria_label(HIDDEN_NOTE)
        .test_support()
        .text_sm()
        .text_color(cx.theme().warning)
        .child(HIDDEN_NOTE)
}

/// An open [`ask_closable`] question: its answer, and a way to take it off screen unanswered.
pub struct Asked {
    /// Yields the chosen index once; errs when the dialog goes away unanswered.
    pub answer: async_channel::Receiver<usize>,
    /// The ranges of the shown SQL coloured as code where the grammar reads a comment.
    pub code: Vec<Range<usize>>,
    /// Closes the dialog unanswered, wherever it is on the stack.
    pub dialog: DialogSlot,
}

/// Opens the modal over `window` on the next effect cycle, so a popup menu that restores focus
/// after its click handler cannot pull focus out of it. The receiver yields the chosen index
/// once; it errs when the dialog goes away unanswered (window closed).
pub fn ask(spec: Ask, window: &mut Window, cx: &mut App) -> async_channel::Receiver<usize> {
    ask_closable(spec, window, cx).answer
}

/// [`ask_closable`] for a statement about to run on `engine`, coloured as that engine reads it.
pub fn ask_on(engine: Engine, spec: Ask, window: &mut Window, cx: &mut App) -> Asked {
    open_ask(spec, Some(engine), window, cx)
}

/// [`ask`], also returning a way to close the dialog unanswered.
pub fn ask_closable(spec: Ask, window: &mut Window, cx: &mut App) -> Asked {
    open_ask(spec, None, window, cx)
}

fn open_ask(mut spec: Ask, engine: Option<Engine>, window: &mut Window, cx: &mut App) -> Asked {
    // Found before the escapes are written, which leave no carriage return to end a comment.
    let code = spec
        .sql
        .as_ref()
        .map(|sql| shown_ranges(sql, &code_ranges(engine, sql)))
        .unwrap_or_default();
    let hidden = reveal_hidden(&mut spec.sql);
    // A one-slot channel and try_send: whichever answer lands first wins, later ones drop.
    let (tx, rx) = async_channel::bounded(1);
    let focused = Rc::new(Cell::new(false));
    // One focus handle per button for the dialog's life, so Enter can tell which one holds focus.
    let handles: Rc<Vec<FocusHandle>> =
        Rc::new(spec.choices.iter().map(|_| cx.focus_handle()).collect());
    let slot = DialogSlot::default();
    let asked = Asked {
        answer: rx,
        code: code.clone(),
        dialog: slot.clone(),
    };
    window.defer(cx, move |window, cx| {
        // The builder runs every frame, so the preview's editor is made once, here, and each
        // handler clones what it captures.
        let language = spec.language;
        let preview = spec
            .sql
            .as_ref()
            .map(|sql| code_preview(sql, language, code, window, cx));
        slot.open(window, cx, move |dialog, window, cx| {
            // Once the first frame holding the buttons is drawn, focus the first button (Cancel
            // beside a danger choice), so Space never answers Run.
            if !focused.replace(true) {
                let first = handles.first().cloned();
                window.defer(cx, move |window, cx| {
                    if let Some(handle) = first {
                        handle.focus(window, cx);
                    }
                });
            }
            let key = |ix: usize| {
                let tx = tx.clone();
                move |_: &_, _: &mut Window, _: &mut App| {
                    let _ = tx.try_send(ix);
                    true
                }
            };
            // Where the default is the first focus, Enter answers whichever button holds focus,
            // so the ring is always on what Enter presses. A later default keeps Enter on
            // itself while the first choice holds focus.
            let default = spec.default;
            let ok = {
                let (tx, handles) = (tx.clone(), Rc::clone(&handles));
                move |window: &mut Window, _: &mut App| {
                    let focused = handles.iter().position(|h| h.is_focused(window));
                    let _ = tx.try_send(enter_answer(default, focused));
                    true
                }
            };
            let buttons: Vec<_> = spec
                .choices
                .iter()
                .enumerate()
                .map(|(ix, c)| {
                    let tx = tx.clone();
                    let style = choice_style(&spec, ix);
                    let button = ui::accessibility_id(Button::new(c.id), c.id)
                        .label(c.label.clone())
                        .h(px(32.))
                        .track_focus(&handles[ix]);
                    let button = match style {
                        ChoiceStyle::Neutral => ui::secondary(button),
                        ChoiceStyle::Primary => button.primary(),
                        ChoiceStyle::Danger => button.danger(),
                    };
                    // A focused button keeps Enter for itself, so its Enter click answers by
                    // the dialog's Enter rule; Space and the pointer answer the button.
                    with_keys(button, choice_keys(&spec, ix), style, cx).on_click(
                        move |event, window, cx| {
                            let enter = matches!(
                                event,
                                ClickEvent::Keyboard(k) if k.button == KeyboardButton::Enter
                            );
                            let answer = if enter {
                                enter_answer(default, Some(ix))
                            } else {
                                ix
                            };
                            let _ = tx.try_send(answer);
                            window.close_dialog(cx);
                        },
                    )
                })
                .collect();
            let theme = cx.theme();
            let danger = theme.danger;
            // The top never rises above DIALOG_TOP, so the danger edge clears the title bar,
            // tab strip and the toolbar's production chip instead of covering them.
            frame(dialog, DIALOG_WIDTH, Some(danger), cx)
                .margin_top(dialog_top(window))
                .on_ok(answers(ok))
                .on_cancel(key(spec.cancel))
                .child(
                    v_flex()
                        .id("confirm-dialog")
                        .test_support()
                        .child(title_row(
                            Some((ui::Icons::TriangleAlert, danger)),
                            spec.title.clone(),
                            cx,
                        ))
                        .child(
                            v_flex()
                                .gap_3()
                                .px_4()
                                .pt_2()
                                .pb_4()
                                .when_some(spec.detail.clone(), |el, detail| {
                                    el.child(
                                        div()
                                            .id("confirm-detail")
                                            .aria_label(detail.clone())
                                            .test_support()
                                            .text_sm()
                                            .text_color(theme::dim(cx))
                                            .child(detail),
                                    )
                                })
                                .children(hidden.then(|| hidden_note(cx)))
                                .when_some(
                                    spec.sql.clone().zip(preview.clone()),
                                    |el, (sql, state)| el.child(sql_box(sql, &state, cx)),
                                ),
                        )
                        // Cancel stays the first focusable element, after the spacer.
                        .child(footer(cx).child(div().flex_1()).children(buttons)),
                )
        });
    });
    asked
}

/// How the connection picker presents itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PickTone {
    /// Something went wrong first: a warning glyph and an amber top edge.
    Warning,
    /// An ordinary choice: no glyph, the plain dialog edge.
    Plain,
}

/// What the connection picker shows: a title, a dim detail, the SQL boxed, and one row per
/// connection as `(name, engine label)`.
pub struct PickAsk {
    /// Whether the picker reads as a warning or a plain choice.
    pub tone: PickTone,
    /// The dialog title.
    pub title: SharedString,
    /// A dim line under the title.
    pub detail: SharedString,
    /// The SQL the pick will open, boxed in mono with its hidden characters as escapes; None
    /// shows no box.
    pub sql: Option<SharedString>,
    /// The connections offered, in order.
    pub rows: Vec<ConnectionPick>,
}

/// The connection picker: `pick-connection-dialog` labelled by its title, `pick-warning` in
/// the warning tone, `pick-detail`, rows `("pick-connection", n)` each labelled by its name, and `pick-cancel`. The receiver
/// yields the picked row's index once; Cancel or Escape closes it with nothing sent.
pub fn pick(
    mut spec: PickAsk,
    window: &mut Window,
    cx: &mut App,
) -> async_channel::Receiver<usize> {
    let hidden = reveal_hidden(&mut spec.sql);
    let (tx, rx) = async_channel::bounded(1);
    window.defer(cx, move |window, cx| {
        // Made once here: the builder runs every frame and must not rebuild the preview.
        let preview = (spec.sql.clone()).map(|sql| (sql_preview(&sql, window, cx), sql));
        window.open_dialog(cx, move |dialog, window, cx| {
            let dim = theme::dim(cx);
            let rows: Vec<_> = (spec.rows.iter().enumerate())
                .map(|(ix, pick)| {
                    let tx = tx.clone();
                    Button::new(("pick-connection", ix))
                        .ghost()
                        .w_full()
                        .h(px(28.))
                        .accessibility_label(SharedString::from(pick.name.clone()))
                        .child(pick_row("pick-connection", ix, pick, true, cx).w_full())
                        .on_click(move |_, window, cx| {
                            let _ = tx.try_send(ix);
                            window.close_dialog(cx);
                        })
                })
                .collect();
            let cancel = ui::secondary(Button::new("pick-cancel"))
                .label("Cancel")
                .h(px(32.))
                .on_click(|_, window, cx| window.close_dialog(cx));
            let warning = (spec.tone == PickTone::Warning).then_some(cx.theme().warning);
            let glyph = warning.map(|color| (ui::Icons::TriangleAlert, color));
            let title = title_row(glyph, spec.title.clone(), cx);
            enter_closes(frame(dialog, DIALOG_WIDTH, warning, cx))
                .margin_top(dialog_top(window))
                .child(
                    v_flex()
                        .id("pick-connection-dialog")
                        .aria_label(spec.title.clone())
                        .test_support()
                        .map(|el| match warning {
                            Some(_) => el.child(
                                div()
                                    .id("pick-warning")
                                    .aria_label("Warning")
                                    .test_support()
                                    .child(title),
                            ),
                            None => el.child(title),
                        })
                        .child(
                            v_flex()
                                .gap_3()
                                .px_4()
                                .pt_2()
                                .pb_4()
                                .child(
                                    div()
                                        .id("pick-detail")
                                        .aria_label(spec.detail.clone())
                                        .test_support()
                                        .text_sm()
                                        .text_color(dim)
                                        .child(spec.detail.clone()),
                                )
                                .children(hidden.then(|| hidden_note(cx)))
                                .when_some(preview.clone(), |el, (state, sql)| {
                                    el.child(sql_box(sql, &state, cx))
                                })
                                .child(
                                    v_flex()
                                        .id("pick-connection-list")
                                        .max_h(px(240.))
                                        .children(rows)
                                        .scrolls(ScrollbarAxis::Vertical),
                                ),
                        )
                        .child(footer(cx).child(div().flex_1()).child(cancel)),
                )
        });
    });
    rx
}

/// The dialog that allows refused environment secrets their new targets:
/// `env-retarget-dialog` labelled by its title, one `env-retarget-row-{i}` per use labelled
/// `"{variable} → {target}"` (never a value), `env-retarget-cancel` and `env-retarget-confirm`.
/// The receiver yields true once on Confirm; Cancel, Enter and Escape close it with nothing sent.
pub fn ask_retarget(
    uses: Vec<EnvUse>,
    window: &mut Window,
    cx: &mut App,
) -> async_channel::Receiver<bool> {
    let (tx, rx) = async_channel::bounded(1);
    let title: SharedString = "Send to a new target?".into();
    let rows: Vec<SharedString> = (uses.iter())
        .map(|u| format!("{} → {}", u.variable, u.target.readable()).into())
        .collect();
    // Cancel takes the first focus once the first frame is drawn, so Space can only cancel.
    let (cancel_focus, focused) = (cx.focus_handle(), Rc::new(Cell::new(false)));
    window.defer(cx, move |window, cx| {
        window.open_dialog(cx, move |dialog, window, cx| {
            if !focused.replace(true) {
                let handle = cancel_focus.clone();
                window.defer(cx, move |window, cx| handle.focus(window, cx));
            }
            let danger = cx.theme().danger;
            let cancel = with_keys(
                ui::secondary(Button::new("env-retarget-cancel"))
                    .label("Cancel")
                    .h(px(32.))
                    .track_focus(&cancel_focus),
                Some("Esc"),
                ChoiceStyle::Neutral,
                cx,
            )
            .on_click(|_, window, cx| window.close_dialog(cx));
            let confirm = {
                let tx = tx.clone();
                Button::new("env-retarget-confirm")
                    .label("Allow and connect")
                    .h(px(32.))
                    .danger()
                    .on_click(move |_, window, cx| {
                        let _ = tx.try_send(true);
                        window.close_dialog(cx);
                    })
            };
            let row_list = (rows.iter().enumerate()).map(|(i, row)| {
                div()
                    .id(SharedString::from(format!("env-retarget-row-{i}")))
                    .aria_label(row.clone())
                    .test_support()
                    .text_sm()
                    .child(row.clone())
            });
            // Enter and Escape both answer Cancel, closing with nothing sent: allowing a new
            // target takes a click.
            enter_closes(frame(dialog, DIALOG_WIDTH, Some(danger), cx))
                .margin_top(dialog_top(window))
                .child(
                    v_flex()
                        .id("env-retarget-dialog")
                        .aria_label(title.clone())
                        .test_support()
                        .child(title_row(
                            Some((ui::Icons::TriangleAlert, danger)),
                            title.clone(),
                            cx,
                        ))
                        .child(
                            v_flex()
                                .gap_3()
                                .px_4()
                                .pt_2()
                                .pb_4()
                                .child(div().text_sm().text_color(theme::dim(cx)).child(
                                    "On this machine these were only sent to other servers. \
                                     Allow each to go to the target shown, then connect again.",
                                ))
                                .child(v_flex().gap_1().children(row_list)),
                        )
                        .child(
                            footer(cx)
                                .child(div().flex_1())
                                .child(cancel)
                                .child(confirm),
                        ),
                )
        });
    });
    rx
}

/// Why a name dialog's trimmed text cannot be used; None accepts it.
pub type TextCheck = Rc<dyn Fn(&str) -> Option<SharedString>>;

/// The text a name dialog asks for and how it judges it.
pub struct TextAsk {
    /// The dialog title.
    pub title: SharedString,
    /// A dim line above the input.
    pub hint: SharedString,
    /// The OK button's label.
    pub ok: SharedString,
    /// The input's starting text, selected.
    pub initial: String,
    /// Why the trimmed text cannot be used; None accepts it.
    pub check: TextCheck,
}

/// The name dialog: `save-name` input, `save-name-error`, `save-cancel`, `save-ok` (Enter).
/// OK on text `check` refuses keeps the dialog open with the reason in `save-name-error`
/// until the text is edited; else the receiver yields the trimmed text once.
pub fn ask_text(
    spec: TextAsk,
    window: &mut Window,
    cx: &mut App,
) -> async_channel::Receiver<String> {
    ask_text_confirming(spec, Rc::new(|_| None), window, cx)
}

/// A text the name dialog takes only on a second, explicit choice.
pub struct TextConfirm {
    /// Why the text needs the choice, shown in `save-name-error`.
    pub says: SharedString,
    /// The label of `save-name-confirm`, which accepts the text anyway.
    pub accept: SharedString,
}

/// Which accepted texts need a [`TextConfirm`]; None takes the text as it is.
pub type TextConfirmCheck = Rc<dyn Fn(&str) -> Option<TextConfirm>>;

/// [`ask_text`], except that OK on a text `confirm` flags keeps the dialog open with its line
/// and a `save-name-confirm` button, which yields the text.
pub fn ask_text_confirming(
    spec: TextAsk,
    confirm: TextConfirmCheck,
    window: &mut Window,
    cx: &mut App,
) -> async_channel::Receiver<String> {
    let (tx, rx) = async_channel::bounded(1);
    // One input for the dialog's life: the builder runs every frame and must not reset it.
    let input = cx.new(|cx| InputState::new(window, cx).default_value(spec.initial.clone()));
    let focused = Rc::new(Cell::new(false));
    let problem: Rc<RefCell<Option<Shown>>> = Rc::default();
    // A text already sent is with whoever asked, not in the dialog.
    let at_risk = {
        let (tx, input, initial) = (tx.clone(), input.clone(), spec.initial.clone());
        move |cx: &App| {
            tx.is_empty() && !tx.is_closed() && input.read(cx).value() != initial.as_str()
        }
    };
    let held = open_work::hold(Work::Name(spec.title.clone()), at_risk, window, cx);
    window.defer(cx, move |window, cx| {
        held.open(window, cx, move |dialog, window, cx| {
            if !focused.replace(true) {
                input.update(cx, |i, cx| {
                    i.focus(window, cx);
                    i.select_all(window, cx);
                });
            }
            // A line belongs to the text it judged: any edit drops it, and its button with it.
            let typed = input.read(cx).value().to_string();
            if problem.borrow().as_ref().is_some_and(|p| p.text != typed) {
                *problem.borrow_mut() = None;
            }
            // Enter reaches the dialog's OK through the single-line input, as does the button.
            // A refused or flagged text stays in the dialog with its line, and the input keeps
            // the keys; `confirmed` is the flagged text's own button, which skips the flag only.
            let send = {
                let (tx, input, problem) = (tx.clone(), input.clone(), Rc::clone(&problem));
                let (check, confirm) = (Rc::clone(&spec.check), Rc::clone(&confirm));
                move |confirmed: bool, window: &mut Window, cx: &mut App| -> bool {
                    let raw = input.read(cx).value().to_string();
                    let text = raw.trim().to_owned();
                    let shown = match check(&text) {
                        Some(says) => Some((says, None)),
                        None if confirmed => None,
                        None => confirm(&text).map(|c| (c.says, Some(c.accept))),
                    };
                    let Some((says, accept)) = shown else {
                        *problem.borrow_mut() = None;
                        let _ = tx.try_send(text);
                        return true;
                    };
                    *problem.borrow_mut() = Some(Shown {
                        text: raw,
                        says,
                        accept,
                    });
                    input.update(cx, |i, cx| i.focus(window, cx));
                    window.refresh();
                    false
                }
            };
            let ok = {
                let send = send.clone();
                move |window: &mut Window, cx: &mut App| send(false, window, cx)
            };
            let dim = theme::dim(cx);
            let danger = cx.theme().danger;
            let error = problem.borrow().as_ref().map(|shown| {
                let accept = shown.accept.clone().map(|label| {
                    let send = send.clone();
                    ui::secondary(Button::new("save-name-confirm"))
                        .label(label)
                        .h(px(24.))
                        .on_click(move |_, window, cx| {
                            if send(true, window, cx) {
                                window.close_dialog(cx);
                            }
                        })
                });
                h_flex()
                    .gap_2()
                    .child(
                        div()
                            .id("save-name-error")
                            .aria_label(shown.says.clone())
                            .test_support()
                            .flex_1()
                            .min_w_0()
                            .text_sm()
                            .text_color(danger)
                            .child(shown.says.clone()),
                    )
                    .children(accept)
            });
            let cancel = ui::secondary(Button::new("save-cancel"))
                .label("Cancel")
                .h(px(32.))
                .on_click(|_, window, cx| window.close_dialog(cx));
            let ok_button = Button::new("save-ok")
                .primary()
                .label(spec.ok.clone())
                .h(px(32.))
                .on_click(move |_, window, cx| {
                    if send(false, window, cx) {
                        window.close_dialog(cx);
                    }
                });
            text_frame(dialog, cx)
                .margin_top(dialog_top(window))
                .on_ok(answers(ok))
                .child(
                    v_flex()
                        .child(title_row(None, spec.title.clone(), cx))
                        .child(
                            v_flex()
                                .gap_3()
                                .px_4()
                                .pt_2()
                                .pb_4()
                                .child(
                                    div()
                                        .id("save-hint")
                                        .aria_label(spec.hint.clone())
                                        .test_support()
                                        .text_sm()
                                        .text_color(dim)
                                        .child(spec.hint.clone()),
                                )
                                .child(
                                    div()
                                        .id("save-name")
                                        .test_support()
                                        .child(Input::new(&input)),
                                )
                                .children(error),
                        )
                        .child(
                            footer(cx)
                                .child(div().flex_1())
                                .child(with_keys(cancel, Some("Esc"), ChoiceStyle::Neutral, cx))
                                .child(with_keys(
                                    ok_button,
                                    Some("\u{23CE}"),
                                    ChoiceStyle::Primary,
                                    cx,
                                )),
                        ),
                )
        });
    });
    rx
}

/// The line under a name dialog's input and the exact text it judged.
struct Shown {
    text: String,
    says: SharedString,
    accept: Option<SharedString>,
}
