//! Keyboard-interactive sign-in decisions: when to ask, and how one round is answered.

use super::link::Budget;
use super::prompt::{SshPromptRequest, SshPrompter, fills_password};
use crate::secrets::Secret;
use crate::workspace::SshAuth;
use russh::{MethodKind, MethodSet};
use std::time::Duration;

/// The most rounds one sign-in may ask before it is given up.
pub(crate) const MAX_ROUNDS: usize = 8;
/// How long a person may take over one round.
pub(crate) const ASK_LIMIT: Duration = Duration::from_secs(300);

/// Who may answer a keyboard-interactive round.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum KbdMode {
    /// The stored password where it fits, a person for the rest.
    AskPerson,
    /// Only the stored password; a round it cannot fill ends the sign-in.
    FillOnly,
}

/// None skips keyboard-interactive: the server's methods are known and lack it, or a pinned
/// agent or key login has had no partial success. A hop or an unpinned target asks a person;
/// pinned password only fills; pinned agent or key asks after a partial success.
pub(crate) fn kbd_mode(
    hop: bool,
    pinned: Option<SshAuth>,
    partial: bool,
    remaining: Option<&MethodSet>,
) -> Option<KbdMode> {
    if remaining.is_some_and(|set| !set.contains(&MethodKind::KeyboardInteractive)) {
        return None;
    }
    if hop {
        return Some(KbdMode::AskPerson);
    }
    match pinned {
        None => Some(KbdMode::AskPerson),
        Some(SshAuth::Password) => Some(KbdMode::FillOnly),
        Some(_) => partial.then_some(KbdMode::AskPerson),
    }
}

/// What answering one round may use.
pub(crate) struct Round<'a> {
    pub connection: &'a str,
    /// The login as the person may see it.
    pub login: &'a str,
    pub hop: Option<(usize, usize)>,
    pub mode: KbdMode,
    pub stored: Option<&'a Secret>,
    pub fill_allowed: bool,
    pub password_refused: bool,
    pub prompter: Option<&'a SshPrompter>,
    pub budget: &'a Budget,
}

/// Why a round got no answers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Unanswered {
    TooManyQuestions,
    FillOnly,
    NoPrompter,
    Cancelled,
    TimedOut,
}

/// A round's answers, and whether a person gave them rather than the stored password.
pub(crate) struct Answers {
    pub secrets: Vec<Secret>,
    pub by_person: bool,
}

/// Answers round `n` (from 1). Zero prompts get an empty answer; round `n > MAX_ROUNDS` or more
/// than `MAX_PROMPTS` prompts are `TooManyQuestions`; `fills_password` gives the stored password;
/// a person is needed: `FillOnly` mode is `FillOnly`, no prompter is `NoPrompter`, otherwise the
/// prompter is asked (sanitized request, `budget` paused, `ASK_LIMIT` cap: `TimedOut`); a cancel
/// or an answer count unlike the prompts' is `Cancelled`.
pub(crate) async fn answer_round(
    n: usize,
    r: &Round<'_>,
    name: &str,
    instructions: &str,
    prompts: &[(&str, bool)],
) -> Result<Answers, Unanswered> {
    // Servers end a sign-in with an empty round; it needs no one and counts against no limit.
    if prompts.is_empty() {
        return Ok(Answers {
            secrets: Vec::new(),
            by_person: false,
        });
    }
    if n > MAX_ROUNDS {
        return Err(Unanswered::TooManyQuestions);
    }
    let req = SshPromptRequest::new(r.connection, r.login, r.hop, name, instructions, prompts)
        .ok_or(Unanswered::TooManyQuestions)?;
    if let Some(pw) = r.stored
        && fills_password(n, &req.prompts, true, r.fill_allowed, r.password_refused)
    {
        return Ok(Answers {
            secrets: vec![pw.clone()],
            by_person: false,
        });
    }
    if r.mode == KbdMode::FillOnly {
        return Err(Unanswered::FillOnly);
    }
    let prompter = r.prompter.ok_or(Unanswered::NoPrompter)?;
    let asked = req.prompts.len();
    // The connect timeout waits for the person; only the ask's own cap bounds them.
    let _pause = r.budget.pause();
    match tokio::time::timeout(ASK_LIMIT, prompter.ask(req)).await {
        Err(_) => Err(Unanswered::TimedOut),
        Ok(Ok(secrets)) if secrets.len() == asked => Ok(Answers {
            secrets,
            by_person: true,
        }),
        Ok(Ok(_) | Err(_)) => Err(Unanswered::Cancelled),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ssh::prompt::{MAX_PROMPTS, SshPrompt, SshPromptCancelled, SshPromptRequest};
    use russh::MethodKind;
    use std::future::Future;
    use std::pin::Pin;
    use std::sync::{Arc, Mutex};

    #[test]
    fn keyboard_interactive_asks_a_person_only_where_the_order_allows() {
        let kbd = MethodSet::from(&[MethodKind::KeyboardInteractive][..]);
        let key_only = MethodSet::from(&[MethodKind::PublicKey][..]);
        assert_eq!(kbd_mode(false, None, false, None), Some(KbdMode::AskPerson));
        assert_eq!(kbd_mode(false, None, false, Some(&key_only)), None);
        assert_eq!(
            kbd_mode(true, None, false, Some(&kbd)),
            Some(KbdMode::AskPerson)
        );
        assert_eq!(
            kbd_mode(false, Some(SshAuth::Password), false, None),
            Some(KbdMode::FillOnly)
        );
        assert_eq!(
            kbd_mode(false, Some(SshAuth::Password), true, Some(&kbd)),
            Some(KbdMode::FillOnly)
        );
        assert_eq!(kbd_mode(false, Some(SshAuth::Key), false, None), None);
        assert_eq!(
            kbd_mode(false, Some(SshAuth::Key), true, Some(&kbd)),
            Some(KbdMode::AskPerson)
        );
        assert_eq!(
            kbd_mode(false, Some(SshAuth::Agent), true, Some(&kbd)),
            Some(KbdMode::AskPerson)
        );
    }

    type Reply = Option<Result<Vec<&'static str>, SshPromptCancelled>>;

    /// Answers every request with `reply` (`None`: never answers) and keeps what it was asked.
    #[derive(Clone)]
    struct Fixed {
        reply: Reply,
        seen: Arc<Mutex<Vec<SshPromptRequest>>>,
    }

    impl Fixed {
        fn new(reply: Reply) -> Fixed {
            Fixed {
                reply,
                seen: Arc::default(),
            }
        }
        fn asked(&self) -> Vec<SshPromptRequest> {
            self.seen.lock().unwrap().clone()
        }
    }

    impl SshPrompt for Fixed {
        fn ask(
            &self,
            req: SshPromptRequest,
        ) -> Pin<Box<dyn Future<Output = Result<Vec<Secret>, SshPromptCancelled>> + Send>> {
            self.seen.lock().unwrap().push(req);
            let reply = self.reply.clone();
            Box::pin(async move {
                match reply {
                    Some(r) => r.map(|a| a.into_iter().map(Secret::new).collect()),
                    None => std::future::pending().await,
                }
            })
        }
    }

    fn round<'a>(
        prompter: Option<&'a SshPrompter>,
        stored: Option<&'a Secret>,
        mode: KbdMode,
        budget: &'a Budget,
    ) -> Round<'a> {
        Round {
            connection: "pg",
            login: "ops@db:22",
            hop: None,
            mode,
            stored,
            fill_allowed: true,
            password_refused: false,
            prompter,
            budget,
        }
    }

    const PASSWORD: &[(&str, bool)] = &[("Password: ", false)];
    const CODE: &[(&str, bool)] = &[("Verification code: ", true)];

    /// The answers in clear, with whether a person gave them.
    fn exposed(got: Result<Answers, Unanswered>) -> Result<(Vec<String>, bool), Unanswered> {
        got.map(|a| {
            let texts = a.secrets.iter().map(|s| s.expose().to_owned()).collect();
            (texts, a.by_person)
        })
    }

    #[tokio::test]
    async fn a_round_without_questions_is_answered_empty_and_asks_nobody() {
        let (budget, f) = (Budget::default(), Fixed::new(Some(Ok(vec!["x"]))));
        let p = SshPrompter::new(f.clone());
        let got = answer_round(
            1,
            &round(Some(&p), None, KbdMode::AskPerson, &budget),
            "",
            "",
            &[],
        )
        .await;
        assert_eq!(exposed(got), Ok((Vec::new(), false)));
        assert!(f.asked().is_empty());
    }

    #[tokio::test]
    async fn too_many_rounds_or_questions_end_it_unasked() {
        let (budget, f) = (Budget::default(), Fixed::new(Some(Ok(vec!["x"]))));
        let p = SshPrompter::new(f.clone());
        let r = round(Some(&p), None, KbdMode::AskPerson, &budget);
        let late = answer_round(MAX_ROUNDS + 1, &r, "", "", CODE).await;
        assert_eq!(exposed(late), Err(Unanswered::TooManyQuestions));
        let many = vec![("Q: ", true); MAX_PROMPTS + 1];
        assert_eq!(
            exposed(answer_round(1, &r, "", "", &many).await),
            Err(Unanswered::TooManyQuestions)
        );
        assert!(f.asked().is_empty());
        let last = answer_round(MAX_ROUNDS, &r, "", "", &many[..MAX_PROMPTS]).await;
        assert_eq!(
            exposed(last),
            Err(Unanswered::Cancelled),
            "round 8 with 16 questions is asked"
        );
        assert_eq!(f.asked().len(), 1);
    }

    #[tokio::test]
    async fn the_stored_password_fills_round_one_and_fill_only_never_asks() {
        let (budget, f) = (Budget::default(), Fixed::new(Some(Ok(vec!["typed"]))));
        let p = SshPrompter::new(f.clone());
        let pw = Secret::new("kbd-pw");
        let fill_only = round(Some(&p), Some(&pw), KbdMode::FillOnly, &budget);
        assert_eq!(
            exposed(answer_round(1, &fill_only, "", "", PASSWORD).await),
            Ok((vec!["kbd-pw".to_owned()], false))
        );
        assert_eq!(
            exposed(answer_round(2, &fill_only, "", "", CODE).await),
            Err(Unanswered::FillOnly)
        );
        assert!(f.asked().is_empty());
        let mut refused = round(Some(&p), Some(&pw), KbdMode::AskPerson, &budget);
        refused.password_refused = true;
        assert_eq!(
            exposed(answer_round(1, &refused, "", "", PASSWORD).await),
            Ok((vec!["typed".to_owned()], true))
        );
        assert_eq!(f.asked().len(), 1, "a refused password goes to the person");
    }

    #[tokio::test]
    async fn no_prompter_a_cancel_or_a_wrong_count_leave_the_round_unanswered() {
        let budget = Budget::default();
        let none = answer_round(
            1,
            &round(None, None, KbdMode::AskPerson, &budget),
            "",
            "",
            CODE,
        )
        .await;
        assert_eq!(exposed(none), Err(Unanswered::NoPrompter));
        let cancel = SshPrompter::new(Fixed::new(Some(Err(SshPromptCancelled::default()))));
        let got = answer_round(
            1,
            &round(Some(&cancel), None, KbdMode::AskPerson, &budget),
            "",
            "",
            CODE,
        )
        .await;
        assert_eq!(exposed(got), Err(Unanswered::Cancelled));
        let two = SshPrompter::new(Fixed::new(Some(Ok(vec!["1", "2"]))));
        let got = answer_round(
            1,
            &round(Some(&two), None, KbdMode::AskPerson, &budget),
            "",
            "",
            CODE,
        )
        .await;
        assert_eq!(
            exposed(got),
            Err(Unanswered::Cancelled),
            "two answers to one question"
        );
    }

    #[tokio::test]
    async fn the_person_sees_only_sanitized_text_and_where_it_is_asked() {
        let (budget, f) = (Budget::default(), Fixed::new(Some(Ok(vec!["1"]))));
        let p = SshPrompter::new(f.clone());
        let mut r = round(Some(&p), None, KbdMode::AskPerson, &budget);
        r.hop = Some((1, 2));
        let long = format!("\x1b[2J{}", "a".repeat(2000));
        let got = answer_round(1, &r, "Duo\x07", "line\none", &[(long.as_str(), true)]).await;
        assert_eq!(exposed(got), Ok((vec!["1".to_owned()], true)));
        let seen = f.asked();
        assert_eq!(
            (
                seen[0].connection.as_str(),
                seen[0].login.as_str(),
                seen[0].hop
            ),
            ("pg", "ops@db:22", Some((1, 2)))
        );
        assert_eq!(
            (seen[0].name.as_str(), seen[0].instructions.as_str()),
            ("Duo", "line one")
        );
        assert_eq!(seen[0].prompts[0].text, "a".repeat(1024));
    }

    #[tokio::test(start_paused = true)]
    async fn an_unanswered_question_times_out_after_five_minutes() {
        let budget = Budget::default();
        let p = SshPrompter::new(Fixed::new(None));
        let started = tokio::time::Instant::now();
        let got = answer_round(
            1,
            &round(Some(&p), None, KbdMode::AskPerson, &budget),
            "",
            "",
            CODE,
        )
        .await;
        assert_eq!(exposed(got), Err(Unanswered::TimedOut));
        assert!(started.elapsed() >= ASK_LIMIT);
    }
}
