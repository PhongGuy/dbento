//! Check AI access: opens one AI session on a connection on demand, as an MCP client would,
//! and says whether the engine kept every hidden column from it, with the fix when not.

use std::cell::Cell;
use std::rc::Rc;
use std::sync::Arc;

use dbento_core::{
    AiSecrets, ConnectError, ConnectionConfig, HiddenColumn, Secret, SecretError, SessionOptions,
    SshSecrets, ai_password_env_var, ai_session_secrets, connect, proxy_secret_for,
    resolve_key_passphrase,
};
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::{WindowExt, v_flex};
use gpui_kit::{
    App, AppContext as _, Entity, InteractiveElement, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, TestSupportExt, Window, div, px,
};

use crate::confirm::{
    Ask, Choice, ChoiceStyle, dialog_top, footer, text_frame, title_row, with_keys,
};
use crate::host_keys::{Gated, with_trust};
use crate::link::ConnectFailure;
use crate::runner::RunnerSpec;
use crate::{ssh, theme, ui};

/// What one AI session opened on a connection found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AiCheck {
    /// The session opened as the AI's; `hidden` counts the `ai.hidden` entries for its database.
    Passed {
        /// How many `ai.hidden` entries apply to the session's database.
        hidden: usize,
    },
    /// The engine still lets the AI read a hidden column.
    Refused {
        /// What the engine still lets the AI read.
        message: String,
        /// The statement or step that closes the path, when the check names one.
        remedy: Option<String>,
    },
    /// `ai.user` has no password in the keychain or `variable`.
    NoAiPassword {
        /// The environment variable the password may come from.
        variable: String,
    },
    /// Anything else that stopped the session (unreachable server, bad password, SSH).
    Failed(String),
}

// The connection and everything an AI session on it signs in with.
struct AiResolved {
    conn: ConnectionConfig,
    secrets: AiSecrets,
    key_passphrase: Option<Secret>,
    ssh_secrets: SshSecrets,
    proxy_secret: Option<Secret>,
}

/// Opens one AI session on `spec`'s connection (read-only, `SessionOptions::ai` set), closes it.
pub async fn check_ai_access(spec: &RunnerSpec) -> AiCheck {
    let AiResolved {
        conn,
        secrets,
        key_passphrase,
        ssh_secrets,
        proxy_secret,
    } = match resolve_ai(spec).await {
        Ok(resolved) => resolved,
        Err(check) => return check,
    };
    let mut options = SessionOptions::default();
    options.force_read_only = true;
    options.ai = Some(secrets.login);
    options.ca = secrets.ca;
    options.untrusted_file = spec.untrusted_file;
    options.key_passphrase = key_passphrase;
    options.proxy_secret = proxy_secret;
    spec.ssh.apply_shared(&mut options, ssh_secrets);
    let hidden = hidden_count(&conn);
    // An unknown host key waits on the app's one question for that server, as a tab's does.
    let attempt = || {
        connect(
            &spec.workspace,
            &conn,
            secrets.main.clone(),
            options.clone(),
        )
    };
    let unknown = |e: &ConnectError| ssh::unknown_key(&spec.connection, e);
    match with_trust(&spec.ssh.gate, unknown, attempt).await {
        Ok(session) => {
            // A read-only session wrote nothing, so close has nothing to report.
            let _ = session.close().await;
            AiCheck::Passed { hidden }
        }
        Err(Gated::Failed(ConnectError::AiAccess { error })) => AiCheck::Refused {
            message: error.to_string(),
            remedy: error.remedy().map(str::to_owned),
        },
        Err(Gated::Failed(e)) => {
            AiCheck::Failed(ssh::connect_message(&spec.connection, &e, &spec.ssh))
        }
        Err(Gated::NotTrusted { host, port, answer }) => {
            AiCheck::Failed(ssh::not_trusted_text(&spec.connection, &host, port, answer))
        }
    }
}

// How many `ai.hidden` entries apply to the session's database: a 4-part entry naming another
// database of a `parent/db` family hides nothing here.
fn hidden_count(conn: &ConnectionConfig) -> usize {
    let applies = |h: &&HiddenColumn| match conn.database() {
        Some(d) => h.applies_on(conn.engine(), d),
        None => h.database().is_none(),
    };
    conn.ai()
        .map_or(0, |ai| ai.hidden().iter().filter(applies).count())
}

// Resolves the AI session's secrets as the runner resolves a tab's, on the blocking pool, with
// `ai_session_secrets` in place of the main secret, so an `ai.user` never reads the main one
// (except on SQL Server, whose main login impersonates `ai.user`).
async fn resolve_ai(spec: &RunnerSpec) -> Result<AiResolved, AiCheck> {
    let (ws, store, env, name, ssh) = (
        Arc::clone(&spec.workspace),
        Arc::clone(&spec.store),
        Arc::clone(&spec.env),
        spec.connection.clone(),
        spec.ssh.clone(),
    );
    tokio::task::spawn_blocking(move || {
        let conn = ws
            .connection(&name)
            .ok_or_else(|| AiCheck::Failed(format!("no connection `{name}` in dbento.toml")))?;
        let lookup = |v: &str| env(v);
        let ssh_failure = |e: SecretError| ssh::failure_for(&e, &ws, &conn, &ssh, &lookup);
        let failed = |e: SecretError| failure_text(ssh_failure(e));
        let ai_variable = ai_password_env_var(conn.secret_owner());
        let secrets =
            ai_session_secrets(&ws, &conn, &*store, &lookup, &*ssh.env_targets).map_err(|e| {
                // Only the AI login's own variable missing is a password to ask for.
                if let SecretError::Missing { variable } = &e
                    && *variable == ai_variable
                {
                    return AiCheck::NoAiPassword {
                        variable: variable.clone(),
                    };
                }
                failed(e)
            })?;
        let key_passphrase =
            resolve_key_passphrase(&ws, &conn, &*store, &lookup).map_err(failed)?;
        let ssh_secrets = ssh::ssh_secrets_or(&ws, &conn, &ssh, &*store, &lookup, &ssh_failure)
            .map_err(failure_text)?;
        let proxy_secret =
            proxy_secret_for(&ws, &conn, &*store, &lookup, &*ssh.env_targets).map_err(failed)?;
        Ok(AiResolved {
            conn: conn.into_owned(),
            secrets,
            key_passphrase,
            ssh_secrets,
            proxy_secret,
        })
    })
    .await
    .map_err(|_| AiCheck::Failed("the secret lookup stopped".to_owned()))?
}

// A secret failure as one text, its fix on a hint line.
fn failure_text(f: ConnectFailure) -> AiCheck {
    AiCheck::Failed(match f.fix {
        Some(fix) => format!("{}\nhint: {fix}", f.message),
        None => f.message,
    })
}

/// The result dialog, `sql` always None. Ids: close `ai-check-close` always (index 0, default
/// and cancel). Refused: detail is the message, a blank line, then `Fix: <remedy>` as plain text,
/// with `ai-check-copy` "Copy fix" when there is a remedy. NoAiPassword: detail names
/// `dbento secret set <conn> --ai-password` and the variable, with `ai-check-password`
/// "Enter password…". Failed: detail is the text, with `ai-check-retry` "Check again".
pub fn ai_check_ask(connection: &str, check: &AiCheck) -> Ask {
    let choice = |id: &'static str, label: &'static str| Choice {
        id,
        label: label.into(),
        danger: false,
    };
    let close = choice("ai-check-close", "Close");
    let (title, detail, extra) = match check {
        AiCheck::Passed { hidden } => {
            let columns = if *hidden == 1 { "column" } else { "columns" };
            (
                "AI access is safe",
                format!(
                    "An AI session on `{connection}` opened, and the database keeps its {hidden} hidden {columns} from it."
                ),
                None,
            )
        }
        AiCheck::Refused { message, remedy } => match remedy {
            Some(remedy) => (
                "The AI can still read a hidden column",
                format!("{}\n\nFix: {remedy}", without_remedy(message, remedy)),
                Some(choice("ai-check-copy", "Copy fix")),
            ),
            None => (
                "The AI can still read a hidden column",
                message.clone(),
                None,
            ),
        },
        AiCheck::NoAiPassword { variable } => (
            "The AI login has no password",
            format!(
                "Save it here, run `dbento secret set {connection} --ai-password`, or set {variable}."
            ),
            Some(choice("ai-check-password", "Enter password\u{2026}")),
        ),
        AiCheck::Failed(text) => (
            "AI access could not be checked",
            text.clone(),
            Some(choice("ai-check-retry", "Check again")),
        ),
    };
    Ask {
        title: title.into(),
        detail: Some(detail.into()),
        sql: None,
        language: "sql",
        choices: std::iter::once(close).chain(extra).collect(),
        default: 0,
        cancel: 0,
    }
}

// The finding without the remedy core's message ends with ("; run: <remedy>" or "; <remedy>"),
// since the dialog shows the remedy on its own Fix line. Any other message is kept whole.
fn without_remedy<'a>(message: &'a str, remedy: &str) -> &'a str {
    message
        .strip_suffix(remedy)
        .and_then(|m| m.strip_suffix("; run: ").or_else(|| m.strip_suffix("; ")))
        .unwrap_or(message)
}

// Ends the prompt with the typed password or a cancel, emptying the input first.
type Finish = dyn Fn(Option<Secret>, &mut Window, &mut App);

/// A masked one-field modal (`ai-password-field`, `ai-password-ok`, `ai-password-cancel`) for the
/// AI login of `connection`; yields Some(secret) on OK, None on cancel; its input is emptied on close.
pub fn ask_ai_password(
    connection: &str,
    login: &str,
    window: &mut Window,
    cx: &mut App,
) -> async_channel::Receiver<Option<Secret>> {
    let (tx, rx) = async_channel::bounded(1);
    let input: Entity<InputState> = cx.new(|cx| InputState::new(window, cx).masked(true));
    let says = SharedString::from(format!(
        "The password of `{login}`, the AI's login on `{connection}`"
    ));
    // Every way out empties the input first, so the password never stays in it after the dialog.
    let finish: Rc<Finish> = {
        let input = input.clone();
        Rc::new(move |answer, window, cx| {
            input.update(cx, |i, cx| i.set_value("", window, cx));
            let _ = tx.try_send(answer);
        })
    };
    let focused = Rc::new(Cell::new(false));
    window.defer(cx, move |window, cx| {
        window.open_dialog(cx, move |dialog, window, cx| {
            if !focused.replace(true) {
                input.update(cx, |i, cx| i.focus(window, cx));
            }
            let answer = {
                let (finish, input) = (Rc::clone(&finish), input.clone());
                move |window: &mut Window, cx: &mut App| {
                    let typed = Secret::new(input.read(cx).value().to_string());
                    finish(Some(typed), window, cx);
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
            let cancel_button = {
                let refuse = refuse.clone();
                ui::secondary(Button::new("ai-password-cancel"))
                    .label("Cancel")
                    .h(px(32.))
                    .on_click(move |_, window, cx| {
                        refuse(window, cx);
                        window.close_dialog(cx);
                    })
            };
            let ok_button = {
                let answer = answer.clone();
                Button::new("ai-password-ok")
                    .primary()
                    .label("Save")
                    .h(px(32.))
                    .on_click(move |_, window, cx| {
                        answer(window, cx);
                        window.close_dialog(cx);
                    })
            };
            let body = v_flex()
                .gap_3()
                .px_4()
                .pt_2()
                .pb_4()
                .child(
                    div()
                        .id("ai-password-login")
                        .aria_label(says.clone())
                        .test_support()
                        .text_sm()
                        .text_color(theme::dim(cx))
                        .child(says.clone()),
                )
                .child(
                    div()
                        .id("ai-password-field")
                        .test_support()
                        .child(Input::new(&input)),
                );
            // A stray click beside a masked prompt must not dismiss it; Escape still cancels.
            text_frame(dialog, cx)
                .margin_top(dialog_top(window))
                .overlay_closable(false)
                .on_ok(move |_, window, cx| answer(window, cx))
                .on_cancel(move |_, window, cx| refuse(window, cx))
                .child(
                    v_flex()
                        .child(title_row(None, "AI login password", cx))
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

#[cfg(test)]
mod tests {
    use super::{AiCheck, ai_check_ask, hidden_count};
    use dbento_core::Workspace;

    #[test]
    fn a_refused_detail_names_the_fix_once() {
        let remedy = "REVOKE SELECT ON public.t FROM \"ai\";";
        let check = AiCheck::Refused {
            message: format!(
                "hidden column public.t.email is readable by role ai on table public.t; run: {remedy}"
            ),
            remedy: Some(remedy.to_owned()),
        };
        let detail = ai_check_ask("pg", &check).detail.unwrap();
        assert_eq!(detail.matches(remedy).count(), 1, "{detail}");
        assert!(
            detail.starts_with(
                "hidden column public.t.email is readable by role ai on table public.t\n\nFix: "
            ),
            "{detail}"
        );
    }

    #[test]
    fn only_entries_for_the_session_database_are_counted() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("dbento.toml"),
            "dbento = 1\n[connections.c]\nengine = \"postgres\"\nhost = \"db.internal\"\n\
             database = \"d\"\nuser = \"u\"\ndatabases = [\"app\", \"crm\"]\n\
             [connections.c.ai]\nuser = \"dbento_ai\"\n\
             hidden = [\"app.public.t.email\", \"app.public.t.phone\", \"crm.public.t.ssn\"]\n",
        )
        .unwrap();
        let ws = Workspace::open(dir.path()).unwrap();
        let count = |name: &str| hidden_count(&ws.connection(name).unwrap());
        assert_eq!(count("c/app"), 2);
        assert_eq!(count("c/crm"), 1);
        assert_eq!(count("c"), 0);
    }
}
