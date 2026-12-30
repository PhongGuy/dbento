//! `dbento ssh trust|forget`: Dbento's own record of SSH host keys, and the environment every
//! command reads SSH from.

use std::borrow::Cow;

use anyhow::Context;
use dbento_core::{
    ConnectError, ConnectionConfig, HostKey, HostKeyProblem, HostKeyStatus, LoginFieldKind,
    MAX_JUMPS, ResolvedSsh, SshEnv, SshSecrets, StatePaths, WITHHELD, Workspace, forget_host_key,
    probe_host_key, proxy_secret_for, resolve_ssh, resolve_ssh_secrets, shown_field,
    trust_host_key, user_known_hosts_lists,
};

use crate::Exit;
use crate::confirm::{confirm, stdin_is_terminal};
use crate::interrupt::Interrupt;

/// Where SSH reads from. Debug builds with `DBENTO_TEST_SSH_HOME` set use that home and never
/// an agent from `SSH_AUTH_SOCK`, so a test cannot reach the user's keys.
pub(crate) fn ssh_env() -> Option<SshEnv> {
    let paths = StatePaths::from_env()?;
    if cfg!(debug_assertions) && std::env::var_os("DBENTO_TEST_SSH_HOME").is_some() {
        return Some(SshEnv::new(
            crate::secret::ssh_home()?,
            paths.ssh_known_hosts,
        ));
    }
    SshEnv::from_env(&paths)
}

fn state_paths() -> anyhow::Result<StatePaths> {
    StatePaths::from_env().context("cannot find a state directory; set DBENTO_STATE_DIR")
}

fn require_env() -> anyhow::Result<SshEnv> {
    ssh_env().context("cannot find the home directory or user name for ~/.ssh; set $HOME and $USER")
}

/// The connection `name` and its SSH settings merged with `~/.ssh/config`.
fn resolved(
    ws: &Workspace,
    name: &str,
    env: &SshEnv,
) -> anyhow::Result<(ConnectionConfig, ResolvedSsh)> {
    let conn = ws.resolve(name).map_err(|e| anyhow::anyhow!("{e}"))?;
    if conn.ssh().is_none() {
        anyhow::bail!("connection {name:?} has no ssh table");
    }
    let ssh = resolve_ssh(&conn, ws.dir(), env.home())?;
    Ok((conn.into_owned(), ssh))
}

/// The name known_hosts files list `host`:`port` under.
fn known_hosts_name(host: &str, port: u16) -> String {
    let host = host.to_ascii_lowercase();
    if port == 22 {
        host
    } else {
        format!("[{host}]:{port}")
    }
}

/// An SSH server's name as it may be printed; the real one is stored and compared.
fn shown_host(host: &str) -> Cow<'_, str> {
    shown_field(LoginFieldKind::SshHost, host)
}

/// Probes the route's keys outermost first and stores each unknown one once it is checked:
/// by a matching `--fingerprint`, which decides one key per run, or by a yes at the terminal.
/// A refused key is never stored.
pub(crate) async fn trust(
    ws: &Workspace,
    name: &str,
    fingerprint: Option<&str>,
) -> anyhow::Result<Exit> {
    let env = require_env()?;
    let (conn, ssh) = resolved(ws, name, &env)?;
    let paths = state_paths()?;
    // Jump hosts are signed in to on the way, so a chained route needs the key passphrase;
    // a direct one signs in nowhere. Either way a proxy with a user needs its password.
    let store = crate::secret::store();
    let env_var = |v: &str| std::env::var(v).ok();
    let targets = crate::secret::env_targets();
    let secrets = if ssh.jumps.is_empty() {
        SshSecrets::default()
    } else {
        resolve_ssh_secrets(ws, &conn, &ssh, &store, &env_var, &targets)
            .map_err(crate::secret::explain)?
    }
    .with_proxy_password(
        proxy_secret_for(ws, &conn, &store, &env_var, &targets).map_err(crate::secret::explain)?,
    );
    let interrupt =
        Interrupt::install().map_err(|e| anyhow::Error::new(e).context("cannot handle Ctrl-C"))?;
    let mut given = fingerprint;
    let probe = async || -> anyhow::Result<Probed<HostKey>> {
        let status = tokio::select! {
            s = probe_host_key(ws, &conn, &env, &secrets) => s?,
            () = interrupt.wait() => {
                eprintln!("interrupted");
                return Ok(Probed::Stop(Exit::Failed));
            }
        };
        match status {
            HostKeyStatus::Trusted => Ok(Probed::AllTrusted),
            HostKeyStatus::Unknown(key) => Ok(Probed::Untrusted(key)),
            HostKeyStatus::Changed {
                host,
                port,
                fingerprint,
                file,
                line,
                problem,
            } => {
                let e = ConnectError::SshHostKeyChanged {
                    host,
                    port,
                    fingerprint,
                    file,
                    line,
                    problem,
                };
                let hint = refusal_hint(name, &paths, &e, (&shown_host(&ssh.host_name), ssh.port));
                Err(crate::secret::with_hint(e, hint))
            }
            _ => anyhow::bail!(
                "the SSH host key of {}:{} cannot be judged",
                shown_host(&ssh.host_name),
                ssh.port
            ),
        }
    };
    let store = async |key: HostKey| -> anyhow::Result<Option<Exit>> {
        let presented = key.fingerprint();
        let host = shown_host(key.host());
        let shown = format!("{host}:{}{}", key.port(), route(&key));
        eprintln!(
            "{host}:{} {} {presented}{}",
            key.port(),
            key.algorithm(),
            route(&key)
        );
        // A given fingerprint decides the first key alone, and a later key never borrows it;
        // without one only a person at a terminal can decide.
        match given.take() {
            Some(given) if given != presented => anyhow::bail!(
                "the fingerprint {given} does not match the key of {shown}, which is {presented}"
            ),
            Some(_) => {}
            None if fingerprint.is_some() => anyhow::bail!(
                "--fingerprint decides one key per run; check {presented}, the key of {shown}, then run `dbento ssh trust {name} --fingerprint {presented}`"
            ),
            None if stdin_is_terminal() => {
                if !confirm(&format!("trust this key for '{name}'?"), false, &interrupt).await {
                    return Ok(Some(Exit::Refused));
                }
            }
            None => anyhow::bail!(
                "no terminal to confirm the key of {shown}; check {presented} with the server's admin, then pass --fingerprint {presented}"
            ),
        }
        trust_host_key(&paths, &key)?;
        eprintln!(
            "trusted {presented} for {}",
            known_hosts_name(&host, key.port())
        );
        Ok(None)
    };
    let place = |key: &HostKey| (key.host().to_owned(), key.port());
    match trust_each(probe, place, store).await? {
        Walked::Stopped(exit) => Ok(exit),
        Walked::Trusted { stored } => {
            if stored == 0 {
                eprintln!(
                    "{}:{} already trusted",
                    shown_host(&ssh.host_name),
                    ssh.port
                );
            }
            Ok(Exit::Ok)
        }
    }
}

/// What one probe of the route found.
enum Probed<K> {
    AllTrusted,
    Untrusted(K),
    Stop(Exit),
}

/// How a walk over the route ended.
#[derive(Debug, PartialEq)]
enum Walked {
    Stopped(Exit),
    Trusted { stored: usize },
}

/// Probes the route and hands each untrusted key to `store` until every host is trusted.
/// `store` returns `Some` to stop early. A host whose key is still untrusted after it was
/// stored fails, which also bounds the walk.
async fn trust_each<K>(
    mut probe: impl AsyncFnMut() -> anyhow::Result<Probed<K>>,
    place: impl Fn(&K) -> (String, u16),
    mut store: impl AsyncFnMut(K) -> anyhow::Result<Option<Exit>>,
) -> anyhow::Result<Walked> {
    let mut stored: Vec<(String, u16)> = Vec::new();
    // Each pass stores at most one key, so the route's hosts plus the probe that confirms
    // them all is enough passes.
    for _ in 0..=MAX_JUMPS + 1 {
        let key = match probe().await? {
            Probed::AllTrusted => {
                return Ok(Walked::Trusted {
                    stored: stored.len(),
                });
            }
            Probed::Stop(exit) => return Ok(Walked::Stopped(exit)),
            Probed::Untrusted(key) => key,
        };
        let (host, port) = place(&key);
        if stored.contains(&(host.clone(), port)) {
            anyhow::bail!(
                "{}:{port} still presents an untrusted key after it was stored",
                shown_host(&host)
            );
        }
        if let Some(exit) = store(key).await? {
            return Ok(Walked::Stopped(exit));
        }
        stored.push((host, port));
    }
    anyhow::bail!(
        "the route presented more untrusted keys than it has hosts ({})",
        MAX_JUMPS + 1
    )
}

/// ` (reached through ProxyCommand `<cmd>`, a, b)` for a key met behind a ProxyCommand or
/// jump hosts, the command first since it dials the outermost hop; empty for a direct key.
fn route(key: &HostKey) -> String {
    let hops: Vec<String> = key
        .proxy_command()
        .map(|command| format!("ProxyCommand `{command}`"))
        .into_iter()
        .chain(key.via().iter().cloned())
        .collect();
    if hops.is_empty() {
        String::new()
    } else {
        format!(" (reached through {})", hops.join(", "))
    }
}

/// The next step for a refused key, by the rule and the file that refused it. A revoked key
/// gets no forget advice, since forgetting must never be the way past a revocation. `forget`
/// clears only `target`, the final SSH server, so a jump host's line is named instead.
fn refusal_hint(
    name: &str,
    paths: &StatePaths,
    refusal: &ConnectError,
    target: (&str, u16),
) -> Option<String> {
    let ConnectError::SshHostKeyChanged {
        host,
        port,
        fingerprint,
        file,
        line,
        problem,
    } = refusal
    else {
        return None;
    };
    let retrust = format!("`dbento ssh trust {name}`");
    let rotated = format!("if the key was rotated, check {fingerprint} with the server's admin");
    let ours = *file == paths.ssh_known_hosts;
    let fix_line = format!(
        "fix or delete line {line} of {}, then run {retrust}",
        file.display()
    );
    match problem {
        HostKeyProblem::Changed if ours && (host.as_str(), *port) != target => {
            Some(format!("{rotated}, then {fix_line}"))
        }
        HostKeyProblem::Changed if ours => Some(format!(
            "{rotated}, run `dbento ssh forget {name}`, then {retrust}"
        )),
        // `ssh-keygen` would need the name, which holds a login.
        HostKeyProblem::Changed if host == WITHHELD => Some(format!("{rotated}, then {fix_line}")),
        HostKeyProblem::Changed => Some(format!(
            "{rotated}, run ssh-keygen -R '{}', then {retrust}",
            known_hosts_name(host, *port)
        )),
        HostKeyProblem::Revoked => Some(
            "a revoked key is never trusted; ask the server's admin why it was revoked".to_owned(),
        ),
        HostKeyProblem::Unreadable => Some(fix_line),
        HostKeyProblem::RevokedCa => Some(
            "a certificate from a revoked CA is never trusted; ask the server's admin for a host certificate from another CA"
                .to_owned(),
        ),
        // A failed certificate is never offered for trust, so the fix lies with the admin or
        // the `@cert-authority` line, never with forget or trust.
        HostKeyProblem::CertExpired
        | HostKeyProblem::CertNotYetValid
        | HostKeyProblem::CertWrongPrincipal
        | HostKeyProblem::CertNotHost
        | HostKeyProblem::CertUnknownOption
        | HostKeyProblem::CertUntrustedCa
        | HostKeyProblem::CertSha1Signature => Some(format!(
            "ask the server's admin to fix the host certificate, or correct line {line} of {} if that CA line is wrong",
            file.display()
        )),
        _ => None,
    }
}

/// Removes the connection's host from Dbento's known_hosts, and says when the user's own
/// `~/.ssh/known_hosts` still lists it, since only that file's owner may edit it.
pub(crate) fn forget(ws: &Workspace, name: &str) -> anyhow::Result<Exit> {
    let env = require_env()?;
    let (_, ssh) = resolved(ws, name, &env)?;
    let paths = state_paths()?;
    let id = known_hosts_name(&shown_host(&ssh.host_name), ssh.port);
    match forget_host_key(&paths, &ssh.host_name, ssh.port)? {
        0 => eprintln!("no stored key for {id}"),
        n => eprintln!("removed {n} stored key(s) for {id}"),
    }
    if user_known_hosts_lists(env.home(), &ssh.host_name, ssh.port) {
        let remedy = if shown_host(&ssh.host_name) == WITHHELD {
            "delete its line there".to_owned()
        } else {
            format!("remove it with ssh-keygen -R '{id}'")
        };
        eprintln!("~/.ssh/known_hosts still lists {id}; {remedy}");
    }
    Ok(Exit::Ok)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A route of `hosts` servers whose keys are untrusted until stored, and how often the
    /// walk probed it.
    async fn walk(hosts: usize) -> (anyhow::Result<Walked>, usize) {
        let trusted = std::cell::Cell::new(0);
        let probes = std::cell::Cell::new(0);
        let probe = async || {
            probes.set(probes.get() + 1);
            Ok(if trusted.get() == hosts {
                Probed::AllTrusted
            } else {
                Probed::Untrusted(trusted.get())
            })
        };
        let store = async |_: usize| {
            trusted.set(trusted.get() + 1);
            Ok(None)
        };
        let walked = trust_each(probe, |n: &usize| (format!("h{n}"), 22), store).await;
        (walked, probes.get())
    }

    #[tokio::test]
    async fn the_longest_route_stores_every_key_then_confirms_it() {
        let (walked, probes) = walk(MAX_JUMPS + 1).await;
        assert_eq!(
            walked.map_err(|e| e.to_string()),
            Ok(Walked::Trusted {
                stored: MAX_JUMPS + 1
            }),
            "every jump host and the final host"
        );
        assert_eq!(
            probes,
            MAX_JUMPS + 2,
            "one probe per host and one to confirm"
        );
    }

    #[tokio::test]
    async fn a_key_still_untrusted_after_storing_fails() {
        let probe = async || Ok(Probed::Untrusted(0_usize));
        let walked = trust_each(probe, |_: &usize| ("h".to_owned(), 22), async |_| Ok(None)).await;
        let message = walked.map(|_| ()).unwrap_err().to_string();
        assert!(message.contains("h:22 still presents"), "{message}");
    }

    #[test]
    fn a_withheld_host_is_never_handed_to_ssh_keygen() {
        let paths = StatePaths::in_dir(std::path::Path::new("/s"));
        let changed = |host: &str| ConnectError::SshHostKeyChanged {
            host: host.into(),
            port: 22,
            fingerprint: "SHA256:k".into(),
            file: "/h/.ssh/known_hosts".into(),
            line: 4,
            problem: HostKeyProblem::Changed,
        };
        let hint = |host| refusal_hint("pg", &paths, &changed(host), (host, 22)).unwrap();
        assert!(hint("db").contains("ssh-keygen -R 'db'"));
        assert_eq!(
            hint(WITHHELD),
            "if the key was rotated, check SHA256:k with the server's admin, then fix or delete line 4 of /h/.ssh/known_hosts, then run `dbento ssh trust pg`"
        );
    }

    #[test]
    fn a_refused_host_certificate_points_at_the_admin_never_at_forget() {
        let paths = StatePaths::in_dir(std::path::Path::new("/s"));
        let refused = |problem| ConnectError::SshHostKeyChanged {
            host: "db".into(),
            port: 22,
            fingerprint: "SHA256:k".into(),
            file: "/h/.ssh/known_hosts".into(),
            line: 4,
            problem,
        };
        let hint = |problem| refusal_hint("pg", &paths, &refused(problem), ("db", 22)).unwrap();
        assert_eq!(
            hint(HostKeyProblem::RevokedCa),
            "a certificate from a revoked CA is never trusted; ask the server's admin for a host certificate from another CA"
        );
        for problem in [
            HostKeyProblem::CertExpired,
            HostKeyProblem::CertNotYetValid,
            HostKeyProblem::CertWrongPrincipal,
            HostKeyProblem::CertNotHost,
            HostKeyProblem::CertUnknownOption,
            HostKeyProblem::CertUntrustedCa,
            HostKeyProblem::CertSha1Signature,
        ] {
            let h = hint(problem);
            assert_eq!(
                h,
                "ask the server's admin to fix the host certificate, or correct line 4 of /h/.ssh/known_hosts if that CA line is wrong",
                "{problem:?}"
            );
            assert!(!h.contains("forget") && !h.contains("trust"), "{h}");
        }
    }

    const KEY: &str =
        "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAILY84+Y52dK/APwNyrey10YmkTK3XSb2Yat+Dg2fiIr5";

    #[test]
    fn the_trust_line_names_the_proxy_command_before_the_jump_hosts() {
        let key = HostKey::from_openssh("db", 22, KEY).unwrap();
        assert_eq!(route(&key), "", "direct");
        let via = key.clone().with_via(vec!["ops@bastion:22".to_owned()]);
        assert_eq!(route(&via), " (reached through ops@bastion:22)");
        let proxied =
            via.with_proxy_command(Some("aws ssm start-session --target i-0abc".to_owned()));
        assert_eq!(
            route(&proxied),
            " (reached through ProxyCommand `aws ssm start-session --target i-0abc`, ops@bastion:22)"
        );
        let only = key.with_proxy_command(Some("nc 10.0.0.5 22".to_owned()));
        assert_eq!(
            route(&only),
            " (reached through ProxyCommand `nc 10.0.0.5 22`)"
        );
    }
}
