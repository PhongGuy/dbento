//! The app's SSH question queue: one modal at a time, in the order the connects asked.
use crate::support::{click_id, opened, present, wait_real};
use dbento_app::confirm::{self, Ask, Choice};
use dbento_app::ssh_prompt::{SshPromptGate, ask_ssh_prompt, prompt_view, serve_ssh_prompts};
use dbento_core::{Secret, SshPromptRequest};
use gpui_kit::AppContext as _;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

fn req(login: &str) -> SshPromptRequest {
    SshPromptRequest::new("tun", login, None, "", "", &[("Code: ", true)]).unwrap()
}

#[tokio::test]
async fn questions_are_shown_one_at_a_time_in_the_order_asked() {
    let gate = SshPromptGate::new();
    let jobs = gate.jobs();
    let p = gate.prompter();
    let first = p.ask(req("a@h:22"));
    let second = p.ask(req("b@h:22"));
    let shown = Mutex::new(Vec::new());
    let serve = serve_ssh_prompts(jobs, async |r: &SshPromptRequest| {
        shown.lock().unwrap().push(r.login.clone());
        Some(vec![Secret::new(format!("for {}", r.login))])
    });
    let both = async { (first.await.unwrap(), second.await.unwrap()) };
    tokio::select! {
        () = serve => panic!("the queue closed"),
        (a, b) = both => {
            assert_eq!(a[0].expose(), "for a@h:22");
            assert_eq!(b[0].expose(), "for b@h:22");
        }
    }
    assert_eq!(*shown.lock().unwrap(), ["a@h:22", "b@h:22"]);
}

#[tokio::test]
async fn a_cancel_or_a_missing_handler_is_a_cancel() {
    let gate = SshPromptGate::new();
    assert!(
        gate.prompter().ask(req("a@h:22")).await.is_err(),
        "no handler yet"
    );
    let jobs = gate.jobs();
    let asked = gate.prompter().ask(req("a@h:22"));
    let serve = serve_ssh_prompts(jobs, async |_: &SshPromptRequest| None);
    tokio::select! {
        () = serve => panic!("the queue closed"),
        r = asked => assert!(r.is_err(), "cancelled in the modal"),
    }
    assert!(
        gate.prompter().ask(req("a@h:22")).await.is_err(),
        "the handler went away"
    );
}

#[tokio::test]
async fn an_asker_that_left_is_never_shown_and_one_leaving_ends_its_question() {
    let gate = SshPromptGate::new();
    let jobs = gate.jobs();
    let p = gate.prompter();
    drop(p.ask(req("gone@h:22")));
    let kept = p.ask(req("kept@h:22"));
    let leaving = p.ask(req("leaving@h:22"));
    let shown = Mutex::new(Vec::new());
    let ended = AtomicBool::new(false);
    struct Flag<'a>(&'a AtomicBool);
    impl Drop for Flag<'_> {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }
    let serve = serve_ssh_prompts(jobs, async |r: &SshPromptRequest| {
        shown.lock().unwrap().push(r.login.clone());
        if r.login == "leaving@h:22" {
            let _flag = Flag(&ended);
            std::future::pending::<()>().await;
        }
        Some(vec![Secret::new("1")])
    });
    let check = async {
        assert!(kept.await.is_ok());
        // Wait until the third question is up, then leave it.
        for _ in 0..200 {
            if shown.lock().unwrap().len() == 2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        drop(leaving);
        for _ in 0..200 {
            if ended.load(Ordering::SeqCst) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("still asking after its asker left");
    };
    tokio::select! {
        () = serve => panic!("the queue closed"),
        () = check => {}
    }
    assert_eq!(*shown.lock().unwrap(), ["kept@h:22", "leaving@h:22"]);
}

#[test]
fn the_modal_masks_hidden_answers_and_names_the_hop() {
    let r = SshPromptRequest::new(
        "tun",
        "ops@bastion:22",
        Some((1, 2)),
        "Duo",
        "Enter both",
        &[("Password: ", false), ("Code: ", true)],
    )
    .unwrap();
    let v = prompt_view(&r);
    assert_eq!(v.title, "The SSH server asks");
    assert_eq!(v.login, "ops@bastion:22 (jump host 1 of 2)");
    assert_eq!(
        (v.name.as_str(), v.instructions.as_str()),
        ("Duo", "Enter both")
    );
    let fields: Vec<_> = v
        .fields
        .iter()
        .map(|f| {
            (
                f.id.as_str(),
                f.label_id.as_str(),
                f.label.as_str(),
                f.masked,
            )
        })
        .collect();
    assert_eq!(
        fields,
        [
            (
                "ssh-prompt-field-0",
                "ssh-prompt-label-0",
                "Password: ",
                true
            ),
            ("ssh-prompt-field-1", "ssh-prompt-label-1", "Code: ", false),
        ]
    );
}

#[test]
fn line_and_paragraph_separators_never_break_the_modal_text() {
    let r = SshPromptRequest::new(
        "tun",
        "a@h:22",
        None,
        "One\u{2028}name",
        "Two\u{2029}lines",
        &[("Code\u{2028}now: ", false)],
    )
    .unwrap();
    let v = prompt_view(&r);
    assert_eq!(
        (
            v.name.as_str(),
            v.instructions.as_str(),
            v.fields[0].label.as_str()
        ),
        ("One name", "Two lines", "Code now: ")
    );
}

/// Another dialog the SSH question can sit under, answered by `other-yes`.
fn other_ask() -> Ask {
    Ask {
        title: "Other".into(),
        detail: None,
        sql: None,
        language: "sql",
        choices: vec![Choice {
            id: "other-yes",
            label: "Yes".into(),
            danger: false,
        }],
        default: 0,
        cancel: 0,
    }
}

#[gpui_kit::test]
fn a_question_whose_asker_left_closes_when_it_is_on_top(cx: &mut gpui_kit::TestAppContext) {
    let o = opened(cx, "", "", 0);
    let r = req("a@h:22");
    let reply = cx
        .update_window(o.win, |_, w, cx| ask_ssh_prompt(&r, w, cx))
        .unwrap();
    wait_real(cx, "the SSH question", |cx| {
        present(cx, o.win, "ssh-prompt-field-0")
    });
    drop(reply);
    wait_real(cx, "the question to close", |cx| {
        !present(cx, o.win, "ssh-prompt-login")
    });
}

#[gpui_kit::test]
fn a_withdrawn_question_under_another_dialog_never_closes_it(cx: &mut gpui_kit::TestAppContext) {
    let o = opened(cx, "", "", 0);
    let r = req("a@h:22");
    let reply = cx
        .update_window(o.win, |_, w, cx| ask_ssh_prompt(&r, w, cx))
        .unwrap();
    wait_real(cx, "the SSH question", |cx| {
        present(cx, o.win, "ssh-prompt-field-0")
    });
    let other = cx
        .update_window(o.win, |_, w, cx| confirm::ask(other_ask(), w, cx))
        .unwrap();
    wait_real(cx, "the dialog above it", |cx| {
        present(cx, o.win, "other-yes")
    });
    drop(reply);
    wait_real(cx, "the withdrawn line", |cx| {
        present(cx, o.win, "ssh-prompt-withdrawn")
    });
    assert!(
        present(cx, o.win, "other-yes"),
        "the dialog above stays open"
    );
    assert!(
        !present(cx, o.win, "ssh-prompt-field-0"),
        "nothing is left to type into"
    );
    click_id(cx, o.win, "other-yes");
    assert_eq!(
        other.try_recv(),
        Ok(0),
        "the dialog above got its own answer"
    );
    wait_real(cx, "the Close button", |cx| {
        present(cx, o.win, "ssh-prompt-close")
    });
    click_id(cx, o.win, "ssh-prompt-close");
    wait_real(cx, "the withdrawn question to close", |cx| {
        !present(cx, o.win, "ssh-prompt-withdrawn")
    });
}
