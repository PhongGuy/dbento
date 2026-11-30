//! How a shell answers an SSH server's keyboard-interactive questions.

use super::auth::is_format_char;
use crate::secrets::Secret;
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

/// The most questions one round may ask; a round asking more is refused unanswered.
pub(crate) const MAX_PROMPTS: usize = 16;
/// The longest server text kept, in bytes.
const MAX_TEXT: usize = 1024;

/// Something that can put a server's questions to a person: the app's modal or the CLI's
/// terminal. Dropping the `ask` future means cancelled, and a reply whose length differs
/// from the request's prompts counts as cancelled too.
pub trait SshPrompt: Send + Sync + 'static {
    /// Asks every prompt of `req`; resolves to the answers in the same order, or to the
    /// person's refusal.
    fn ask(
        &self,
        req: SshPromptRequest,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<Secret>, SshPromptCancelled>> + Send>>;
}

/// A shared [`SshPrompt`] carried in the session options. `Debug` prints only its name.
#[derive(Clone)]
pub struct SshPrompter(Arc<dyn SshPrompt>);

impl SshPrompter {
    /// Wraps a prompt.
    pub fn new(p: impl SshPrompt) -> Self {
        SshPrompter(Arc::new(p))
    }

    /// Puts `req` to the person; see [`SshPrompt::ask`].
    pub fn ask(
        &self,
        req: SshPromptRequest,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<Secret>, SshPromptCancelled>> + Send>> {
        self.0.ask(req)
    }
}

impl fmt::Debug for SshPrompter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SshPrompter")
    }
}

/// The person declined to answer, closed the prompt, or the prompt went away.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SshPromptCancelled;

/// One round of a server's questions, every text already stripped of terminal controls.
#[non_exhaustive]
#[derive(Debug, Clone)]
pub struct SshPromptRequest {
    /// The connection being opened.
    pub connection: String,
    /// The SSH login asking, as `user@host:port`.
    pub login: String,
    /// The jump host's place on the route as (n, of m); `None` for the SSH server itself.
    pub hop: Option<(usize, usize)>,
    /// The server's name for the round, often empty.
    pub name: String,
    /// The server's instructions for the round, often empty.
    pub instructions: String,
    /// The questions, in the order the answers go back.
    pub prompts: Vec<SshPromptField>,
}

/// One question of a round.
#[non_exhaustive]
#[derive(Debug, Clone)]
pub struct SshPromptField {
    /// The server's label, such as `Password: `.
    pub text: String,
    /// Whether the answer may be shown while it is typed; false masks it.
    pub echo: bool,
}

impl SshPromptRequest {
    /// The only constructor: every text sanitized; `None` for 0 or more than 16 prompts.
    #[doc(hidden)]
    pub fn new(
        connection: &str,
        login: &str,
        hop: Option<(usize, usize)>,
        name: &str,
        instructions: &str,
        prompts: &[(&str, bool)],
    ) -> Option<SshPromptRequest> {
        if prompts.is_empty() || prompts.len() > MAX_PROMPTS {
            return None;
        }
        Some(SshPromptRequest {
            connection: sanitize(connection),
            login: sanitize(login),
            hop,
            name: sanitize(name),
            instructions: sanitize(instructions),
            prompts: prompts
                .iter()
                .map(|&(text, echo)| SshPromptField {
                    text: sanitize(text),
                    echo,
                })
                .collect(),
        })
    }
}

/// Whether round `round` (from 1) takes the stored password unasked: round 1, exactly one
/// echo-off prompt containing "password" in any case, a password stored for this exact login,
/// the password method allowed in this connect, and not `refused` by a server that listed it.
pub(crate) fn fills_password(
    round: usize,
    prompts: &[SshPromptField],
    stored: bool,
    allowed: bool,
    refused: bool,
) -> bool {
    let [only] = prompts else {
        return false;
    };
    round == 1
        && stored
        && allowed
        && !refused
        && !only.echo
        && only.text.to_lowercase().contains("password")
}

/// Server text made safe to show: newlines and tabs become spaces, terminal escape
/// sequences and every other control or format character go, and the rest is cut to
/// 1024 bytes on a character boundary.
pub(crate) fn sanitize(text: &str) -> String {
    let mut out = String::new();
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        let kept = match c {
            '\x1b' => {
                skip_escape(&mut chars);
                continue;
            }
            '\n' | '\t' => ' ',
            c if c.is_control() || is_format_char(c) => continue,
            c => c,
        };
        if out.len() + kept.len_utf8() > MAX_TEXT {
            break;
        }
        out.push(kept);
    }
    out
}

/// Consumes the rest of an escape sequence whose ESC was just read: a CSI up to its final
/// byte, an OSC up to BEL or `ESC \`, or any other ESC with its one following character.
fn skip_escape(chars: &mut std::str::Chars<'_>) {
    match chars.next() {
        Some('[') => {
            for c in chars.by_ref() {
                if ('\x40'..='\x7e').contains(&c) {
                    break;
                }
            }
        }
        Some(']') => loop {
            match chars.next() {
                None | Some('\x07') => break,
                Some('\x1b') => {
                    chars.next();
                    break;
                }
                Some(_) => {}
            }
        },
        Some(_) | None => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn server_text_loses_controls_and_escapes_and_is_cut_at_one_kib() {
        assert_eq!(sanitize("Code\x1b[31m red\x1b[0m:\x07"), "Code red:");
        assert_eq!(sanitize("a\x1b]0;title\x07b\x1bXc"), "abc");
        assert_eq!(sanitize("line one\nline\ttwo\r"), "line one line two");
        let cut = sanitize(&"é".repeat(700));
        assert_eq!(cut.len(), 1024);
        assert!(cut.chars().all(|c| c == 'é'));
    }

    #[test]
    fn server_text_loses_bidi_overrides_and_zero_width_marks() {
        assert_eq!(sanitize("ok\u{202e}x\u{200b}y\u{feff}"), "okxy");
    }

    #[test]
    fn a_request_holds_one_to_sixteen_sanitized_prompts() {
        let req = SshPromptRequest::new(
            "pg",
            "ops@bastion:22",
            Some((1, 2)),
            "Duo\x1b[1m",
            "Enter\nboth",
            &[("Password: ", false), ("Code:\x07 ", true)],
        )
        .unwrap();
        assert_eq!(
            (req.connection.as_str(), req.login.as_str(), req.hop),
            ("pg", "ops@bastion:22", Some((1, 2)))
        );
        assert_eq!(
            (req.name.as_str(), req.instructions.as_str()),
            ("Duo", "Enter both")
        );
        let fields: Vec<(&str, bool)> = req
            .prompts
            .iter()
            .map(|f| (f.text.as_str(), f.echo))
            .collect();
        assert_eq!(fields, [("Password: ", false), ("Code: ", true)]);
        assert!(SshPromptRequest::new("pg", "l", None, "", "", &[]).is_none());
        let many = vec![("Q:", true); 17];
        assert!(SshPromptRequest::new("pg", "l", None, "", "", &many).is_none());
        let sixteen = SshPromptRequest::new("pg", "l", None, "", "", &many[..16]).unwrap();
        assert_eq!(sixteen.prompts.len(), 16);
    }

    #[test]
    fn a_prompter_prints_none_of_its_contents() {
        struct Never;
        impl SshPrompt for Never {
            fn ask(
                &self,
                _: SshPromptRequest,
            ) -> Pin<Box<dyn Future<Output = Result<Vec<Secret>, SshPromptCancelled>> + Send>>
            {
                Box::pin(async { Err(SshPromptCancelled) })
            }
        }
        assert_eq!(format!("{:?}", SshPrompter::new(Never)), "SshPrompter");
    }

    #[test]
    fn the_stored_password_fills_only_a_lone_hidden_password_question_in_round_one() {
        let hidden = |t: &str| {
            vec![SshPromptField {
                text: t.to_owned(),
                echo: false,
            }]
        };
        let ok = hidden("Password: ");
        assert!(fills_password(1, &ok, true, true, false));
        assert!(fills_password(
            1,
            &hidden("ops's PASSWORD for db:"),
            true,
            true,
            false
        ));
        assert!(!fills_password(2, &ok, true, true, false), "round two");
        assert!(
            !fills_password(1, &ok, false, true, false),
            "nothing stored"
        );
        assert!(
            !fills_password(1, &ok, true, false, false),
            "password method not allowed"
        );
        assert!(
            !fills_password(1, &ok, true, true, true),
            "refused by a server that listed password"
        );
        assert!(!fills_password(
            1,
            &hidden("Verification code: "),
            true,
            true,
            false
        ));
        assert!(
            !fills_password(1, &hidden("Passwort: "), true, true, false),
            "localized goes to a person"
        );
        let shown = vec![SshPromptField {
            text: "Password: ".into(),
            echo: true,
        }];
        assert!(!fills_password(1, &shown, true, true, false), "echo on");
        let two = vec![
            ok[0].clone(),
            SshPromptField {
                text: "Code: ".into(),
                echo: true,
            },
        ];
        assert!(!fills_password(1, &two, true, true, false), "two questions");
    }
}
