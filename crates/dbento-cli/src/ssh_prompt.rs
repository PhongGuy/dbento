//! Answers an SSH server's keyboard-interactive questions at the terminal.

use std::future::Future;
use std::io::{self, BufRead, IsTerminal, Write};
use std::pin::Pin;

use dbento_core::{Secret, SshPrompt, SshPromptCancelled, SshPromptRequest, SshPrompter};

/// Answers `req` at a terminal: a header naming the login and its place, the name and
/// instructions when not empty, then each prompt's label on `out`; echo-on answers are one line
/// of `input`, echo-off answers come from `hidden(label)`. Answers are never written to `out`.
pub(crate) fn answer<R: BufRead, W: Write>(
    req: &SshPromptRequest,
    input: &mut R,
    out: &mut W,
    hidden: &mut dyn FnMut(&str) -> io::Result<String>,
) -> io::Result<Vec<Secret>> {
    let place = req
        .hop
        .map(|(n, m)| format!(" (jump host {n} of {m})"))
        .unwrap_or_default();
    writeln!(out, "The SSH server for {}{place} asks:", req.login)?;
    for text in [&req.name, &req.instructions] {
        if !text.trim().is_empty() {
            writeln!(out, "{text}")?;
        }
    }
    // A masked answer's label is shown by `hidden` itself, so only shown answers print theirs.
    let mut answers = Vec::with_capacity(req.prompts.len());
    for field in &req.prompts {
        let typed = if field.echo {
            write!(out, "{}", field.text)?;
            out.flush()?;
            let mut line = String::new();
            if input.read_line(&mut line)? == 0 {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            line.truncate(line.trim_end_matches(['\r', '\n']).len());
            line
        } else {
            out.flush()?;
            hidden(&field.text)?
        };
        answers.push(Secret::new(typed));
    }
    Ok(answers)
}

/// Puts a server's questions to the person at this process's terminal.
pub(crate) struct TerminalPrompter;

impl SshPrompt for TerminalPrompter {
    fn ask(
        &self,
        req: SshPromptRequest,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<Secret>, SshPromptCancelled>> + Send>> {
        // If the connect is dropped mid-question, this thread stays parked in the terminal read
        // until a line comes or `dbento` exits; it holds nothing the connect needs.
        Box::pin(async move {
            tokio::task::spawn_blocking(move || {
                answer(
                    &req,
                    &mut io::stdin().lock(),
                    &mut io::stderr(),
                    &mut |label: &str| rpassword::prompt_password(label),
                )
            })
            .await
            .ok()
            .and_then(Result::ok)
            .ok_or_else(SshPromptCancelled::default)
        })
    }
}

/// A prompter only when stdin and stderr are both real terminals (`is_terminal`, never
/// DBENTO_TEST_ASSUME_TTY).
pub(crate) fn terminal_prompter() -> Option<SshPrompter> {
    (io::stdin().is_terminal() && io::stderr().is_terminal())
        .then(|| SshPrompter::new(TerminalPrompter))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn req(prompts: &[(&str, bool)]) -> SshPromptRequest {
        SshPromptRequest::new(
            "pg",
            "ops@bastion:22",
            Some((1, 2)),
            "Duo",
            "Enter both",
            prompts,
        )
        .unwrap()
    }

    #[test]
    fn shown_answers_come_from_the_line_and_hidden_ones_from_the_terminal() {
        let mut out = Vec::new();
        let mut asked = Vec::new();
        let got = answer(
            &req(&[("Password: ", false), ("Code: ", true)]),
            &mut "424242\n".as_bytes(),
            &mut out,
            &mut |label: &str| {
                asked.push(label.to_owned());
                Ok("hunter2".to_owned())
            },
        )
        .unwrap();
        assert_eq!(
            got.iter().map(Secret::expose).collect::<Vec<_>>(),
            ["hunter2", "424242"]
        );
        assert_eq!(asked, ["Password: "]);
        let shown = String::from_utf8(out).unwrap();
        for part in [
            "ops@bastion:22 (jump host 1 of 2)",
            "Duo",
            "Enter both",
            "Code: ",
        ] {
            assert!(shown.contains(part), "{part}: {shown}");
        }
        assert!(
            !shown.contains("hunter2") && !shown.contains("424242"),
            "{shown}"
        );
    }

    #[test]
    fn the_end_of_input_is_no_answer() {
        let e = answer(
            &req(&[("Code: ", true)]),
            &mut "".as_bytes(),
            &mut Vec::new(),
            &mut |_: &str| Ok(String::new()),
        )
        .unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::UnexpectedEof);
    }
}
