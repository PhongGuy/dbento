//! The app's answer to an SSH server's keyboard-interactive questions: every connect's
//! questions join one queue, served as one masked modal at a time in the order asked.

use std::cell::Cell;
use std::future::Future;
use std::pin::{Pin, pin};
use std::rc::Rc;
use std::sync::{Arc, Mutex, PoisonError};

use dbento_core::{Secret, SshPrompt, SshPromptCancelled, SshPromptRequest, SshPrompter};
use futures_util::future::{Either, select};
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::dialog::Dialog;
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::{WindowExt, v_flex};
use gpui_kit::{
    App, AppContext as _, Entity, InteractiveElement, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, TestSupportExt, Window, div, px,
};
use tokio::sync::oneshot;

use crate::confirm::{ChoiceStyle, dialog_top, footer, text_frame, title_row, with_keys};
use crate::{theme, ui};

/// One question for the person; dropping `answer` cancels it, and its closing means the asker left.
#[non_exhaustive]
pub struct PromptJob {
    /// The server's round, already sanitized by core.
    pub request: SshPromptRequest,
    /// Where the answers go, in the request's order.
    pub answer: oneshot::Sender<Vec<Secret>>,
}

/// The app's one queue of SSH questions, served one modal at a time in the order asked.
#[non_exhaustive]
pub struct SshPromptGate {
    /// The registered handler's end of the queue; None until the shell registers one.
    jobs: Mutex<Option<async_channel::Sender<PromptJob>>>,
}

impl SshPromptGate {
    /// A gate with no handler: every question is cancelled at once.
    pub fn new() -> Arc<Self> {
        Arc::new(SshPromptGate {
            jobs: Mutex::new(None),
        })
    }

    /// A core prompter feeding this queue. A request joins the queue when `ask` is called,
    /// not when its future is first polled; with no handler it is cancelled at once.
    pub fn prompter(self: &Arc<Self>) -> SshPrompter {
        SshPrompter::new(GatePrompt(Arc::clone(self)))
    }

    /// Registers the one handler, replacing an earlier one; dropping the receiver unregisters it.
    pub fn jobs(self: &Arc<Self>) -> async_channel::Receiver<PromptJob> {
        let (tx, rx) = async_channel::unbounded();
        *self.jobs.lock().unwrap_or_else(PoisonError::into_inner) = Some(tx);
        rx
    }

    // Queues `request` now and hands back its answer's end, or None when nobody serves the queue.
    fn enqueue(&self, request: SshPromptRequest) -> Option<oneshot::Receiver<Vec<Secret>>> {
        let (answer, rx) = oneshot::channel();
        let jobs = self.jobs.lock().unwrap_or_else(PoisonError::into_inner);
        jobs.as_ref()?
            .try_send(PromptJob { request, answer })
            .ok()?;
        Some(rx)
    }
}

struct GatePrompt(Arc<SshPromptGate>);

impl SshPrompt for GatePrompt {
    fn ask(
        &self,
        req: SshPromptRequest,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<Secret>, SshPromptCancelled>> + Send>> {
        // Queued here rather than inside the future, so questions keep the order they were asked.
        let queued = self.0.enqueue(req);
        Box::pin(async move {
            match queued {
                Some(rx) => rx.await.map_err(|_| SshPromptCancelled::default()),
                None => Err(SshPromptCancelled::default()),
            }
        })
    }
}

/// Serves `jobs` in order until the channel closes. A job whose asker left is skipped; an asker
/// leaving while `show` runs drops `show`'s future. `show` returns the answers, or None to cancel.
pub async fn serve_ssh_prompts(
    jobs: async_channel::Receiver<PromptJob>,
    mut show: impl AsyncFnMut(&SshPromptRequest) -> Option<Vec<Secret>>,
) {
    while let Ok(mut job) = jobs.recv().await {
        if job.answer.is_closed() {
            continue;
        }
        // The modal races its asker: whichever ends first, the other is dropped.
        let answers = {
            let shown = pin!(show(&job.request));
            let left = pin!(job.answer.closed());
            match select(shown, left).await {
                Either::Left((answers, _)) => answers,
                Either::Right(((), _)) => None,
            }
        };
        if let Some(answers) = answers {
            let _ = job.answer.send(answers);
        }
    }
}

/// What the modal shows for one request.
#[non_exhaustive]
pub struct PromptView {
    /// The dialog's title.
    pub title: &'static str,
    /// The login asking, with the jump host's place when it is one.
    pub login: String,
    /// The server's name for the round, often empty.
    pub name: String,
    /// The server's instructions, often empty.
    pub instructions: String,
    /// One per question, in order.
    pub fields: Vec<FieldView>,
}

/// One question's label and input.
#[non_exhaustive]
pub struct FieldView {
    /// The input's element id.
    pub id: String,
    /// The label's element id.
    pub label_id: String,
    /// The server's label.
    pub label: String,
    /// Whether the answer is hidden while typed.
    pub masked: bool,
}

/// title "The SSH server asks"; login "<login><place>"; field i: "ssh-prompt-field-<i>",
/// "ssh-prompt-label-<i>", masked when echo is off.
pub fn prompt_view(req: &SshPromptRequest) -> PromptView {
    let place = req
        .hop
        .map(|(n, m)| format!(" (jump host {n} of {m})"))
        .unwrap_or_default();
    PromptView {
        title: TITLE,
        login: one_line(&format!("{}{place}", req.login)),
        name: one_line(&req.name),
        instructions: one_line(&req.instructions),
        fields: req
            .prompts
            .iter()
            .enumerate()
            .map(|(i, p)| FieldView {
                id: format!("ssh-prompt-field-{i}"),
                label_id: format!("ssh-prompt-label-{i}"),
                label: one_line(&p.text),
                masked: !p.echo,
            })
            .collect(),
    }
}

/// The modal's title.
const TITLE: &str = "The SSH server asks";

// Core's sanitizing keeps the Unicode line and paragraph separators, which text layout breaks on.
fn one_line(text: &str) -> String {
    text.replace(['\u{2028}', '\u{2029}'], " ")
}

// Ends the modal with the answers or a cancel, emptying its inputs first.
type Finish = dyn Fn(Option<Vec<Secret>>, &mut Window, &mut App);

/// The modal (ids ssh-prompt-login, ssh-prompt-label-<i>, ssh-prompt-field-<i>, ssh-prompt-ok,
/// ssh-prompt-cancel); yields the answers once, or None on Cancel or Escape. OK closes it at
/// once; its inputs are cleared on close. When the receiver is dropped it closes if it is the
/// top dialog, else it shows `ssh-prompt-withdrawn` with only `ssh-prompt-close`.
pub fn ask_ssh_prompt(
    req: &SshPromptRequest,
    window: &mut Window,
    cx: &mut App,
) -> async_channel::Receiver<Option<Vec<Secret>>> {
    let (tx, rx) = async_channel::bounded(1);
    let view = prompt_view(req);
    // One input per question for the dialog's life: the builder runs every frame.
    let inputs: Rc<Vec<Entity<InputState>>> = Rc::new(
        view.fields
            .iter()
            .map(|f| cx.new(|cx| InputState::new(window, cx).masked(f.masked)))
            .collect(),
    );
    // Every way out empties the inputs first, so no answer stays in them after the dialog.
    // `done` keeps a dialog already on its way out from closing whatever opens above it.
    let done = Rc::new(Cell::new(false));
    let withdrawn = Rc::new(Cell::new(false));
    // Focus inside the modal's own content is the sign it is the top dialog, since the kit gives
    // every newer dialog the focus. The kit's `active_dialog` would say so too.
    let mine = cx.focus_handle();
    let finish: Rc<Finish> = {
        let (tx, inputs, done) = (tx.clone(), Rc::clone(&inputs), Rc::clone(&done));
        Rc::new(move |answers, window, cx| {
            done.set(true);
            for input in inputs.iter() {
                input.update(cx, |i, cx| i.set_value("", window, cx));
            }
            let _ = tx.try_send(answers);
        })
    };
    let focused = Rc::new(Cell::new(false));
    window.defer(cx, move |window, cx| {
        window.open_dialog(cx, move |dialog, window, cx| {
            if !focused.replace(true)
                && let Some(first) = inputs.first()
            {
                first.update(cx, |i, cx| i.focus(window, cx));
            }
            // The asker left: empty the inputs, then close only when this is the top dialog,
            // since closing closes the newest one. Under another it stays, withdrawn.
            if tx.is_closed() && !done.get() {
                finish(None, window, cx);
                if mine.contains_focused(window, cx) {
                    let mine = mine.clone();
                    window.defer(cx, move |window, cx| {
                        if mine.contains_focused(window, cx) {
                            window.close_dialog(cx);
                        }
                    });
                } else {
                    withdrawn.set(true);
                }
            }
            if withdrawn.get() {
                return withdrawn_frame(dialog, window, cx);
            }
            let answer = {
                let (finish, inputs) = (Rc::clone(&finish), Rc::clone(&inputs));
                move |window: &mut Window, cx: &mut App| {
                    let answers = inputs
                        .iter()
                        .map(|i| Secret::new(i.read(cx).value().to_string()))
                        .collect();
                    finish(Some(answers), window, cx);
                    true
                }
            };
            let refuse = {
                let finish = Rc::clone(&finish);
                move |window: &mut Window, cx: &mut App| {
                    finish(None, window, cx);
                    true
                }
            };
            let dim = theme::dim(cx);
            let line = |id: SharedString, text: &str| {
                let text = SharedString::from(text.to_owned());
                div()
                    .id(id)
                    .aria_label(text.clone())
                    .test_support()
                    .text_sm()
                    .text_color(dim)
                    .child(text)
            };
            let mut body = v_flex()
                .gap_3()
                .px_4()
                .pt_2()
                .pb_4()
                .child(line("ssh-prompt-login".into(), &view.login));
            for text in [&view.name, &view.instructions] {
                if !text.is_empty() {
                    body = body.child(div().text_sm().child(SharedString::from(text.clone())));
                }
            }
            for (field, input) in view.fields.iter().zip(inputs.iter()) {
                body = body.child(
                    v_flex()
                        .gap_1()
                        .child(line(field.label_id.clone().into(), &field.label))
                        .child(
                            div()
                                .id(SharedString::from(field.id.clone()))
                                .test_support()
                                .child(Input::new(input)),
                        ),
                );
            }
            let cancel_button = {
                let refuse = refuse.clone();
                ui::secondary(Button::new("ssh-prompt-cancel"))
                    .label("Cancel")
                    .h(px(32.))
                    .on_click(move |_, window, cx| {
                        refuse(window, cx);
                        window.close_dialog(cx);
                    })
            };
            let ok_button = {
                let answer = answer.clone();
                Button::new("ssh-prompt-ok")
                    .primary()
                    .label("OK")
                    .h(px(32.))
                    .on_click(move |_, window, cx| {
                        answer(window, cx);
                        window.close_dialog(cx);
                    })
            };
            // A stray click beside a masked prompt must not dismiss it; Escape still cancels.
            text_frame(dialog, cx)
                .margin_top(dialog_top(window))
                .overlay_closable(false)
                .on_ok(move |_, window, cx| answer(window, cx))
                .on_cancel(move |_, window, cx| refuse(window, cx))
                .child(
                    v_flex()
                        .track_focus(&mine)
                        .child(title_row(None, view.title, cx))
                        .child(body)
                        .child(
                            footer(cx)
                                .child(div().flex_1())
                                .child(with_keys(
                                    cancel_button,
                                    Some("Esc"),
                                    ChoiceStyle::Neutral,
                                    cx,
                                ))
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

// A question whose asker left while another dialog sat above it: no field to type into, and
// only a Close button, so it never closes the dialog above it.
fn withdrawn_frame(dialog: Dialog, window: &mut Window, cx: &mut App) -> Dialog {
    let says = SharedString::from("The SSH server no longer waits for this answer.");
    let close = Button::new("ssh-prompt-close")
        .primary()
        .label("Close")
        .h(px(32.))
        .on_click(|_, window, cx| window.close_dialog(cx));
    text_frame(dialog, cx)
        .margin_top(dialog_top(window))
        .overlay_closable(false)
        .on_ok(|_, _, _| true)
        .child(
            v_flex()
                .child(title_row(None, TITLE, cx))
                .child(
                    div()
                        .id("ssh-prompt-withdrawn")
                        .aria_label(says.clone())
                        .test_support()
                        .px_4()
                        .pt_2()
                        .pb_4()
                        .text_sm()
                        .child(says),
                )
                .child(footer(cx).child(div().flex_1()).child(with_keys(
                    close,
                    Some("\u{23CE}"),
                    ChoiceStyle::Primary,
                    cx,
                ))),
        )
}
