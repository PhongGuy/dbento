//! Which ssh-agent a login asks, decided from the host's IdentityAgent before any socket is
//! touched. Pure rules, so they run on every platform's tests; sign-in only executes the plan.

use super::IdentityAgent;
use super::auth::key_id_text;
use std::ffi::OsString;
use std::path::{Path, PathBuf};

/// The agent a host's IdentityAgent points at, with any `$NAME` already read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum AgentTarget {
    /// No IdentityAgent: the environment's agent socket, if any, then the platform defaults.
    Platform(Option<PathBuf>),
    /// `IdentityAgent none`.
    Off,
    /// A socket or named pipe the config names; nothing else is tried.
    Path(PathBuf),
    /// `$NAME` whose variable is unset or empty.
    Unset(String),
}

/// Resolves `choice` against the environment's agent `env_default` and its variables `var`.
pub(super) fn agent_target(
    choice: &IdentityAgent,
    env_default: Option<&Path>,
    var: &dyn Fn(&str) -> Option<OsString>,
) -> AgentTarget {
    match choice {
        IdentityAgent::Default => AgentTarget::Platform(env_default.map(Path::to_path_buf)),
        IdentityAgent::Off => AgentTarget::Off,
        IdentityAgent::Socket(path) => AgentTarget::Path(path.clone()),
        IdentityAgent::Var(name) => match var(name).filter(|v| !v.is_empty()) {
            Some(value) => AgentTarget::Path(PathBuf::from(value)),
            None => AgentTarget::Unset(name.clone()),
        },
    }
}

/// One way of reaching an agent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Dial {
    Uds(PathBuf),
    Pipe(OsString),
    Pageant,
}

/// The transports to try in order, and the step recorded when none of them answers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Plan {
    pub dials: Vec<Dial>,
    pub unreachable: String,
}

/// OpenSSH for Windows' agent pipe, tried when nothing names another.
const OPENSSH_PIPE: &str = r"\\.\pipe\openssh-ssh-agent";

/// Turns `target` into dials for this platform. A configured agent is the only one tried, so
/// `Err` (a step text) is a fail-closed refusal rather than a fallback to the default agent.
pub(super) fn dial_plan(target: &AgentTarget, windows: bool) -> Result<Plan, String> {
    match target {
        AgentTarget::Off => Err("agent: switched off by IdentityAgent none".to_owned()),
        AgentTarget::Unset(name) => Err(format!(
            "agent: ${} (IdentityAgent) is not set",
            key_id_text(name)
        )),
        AgentTarget::Platform(socket) => {
            // Windows keeps today's chain: the named socket or OpenSSH's pipe, then Pageant.
            let dials = if windows {
                let pipe = socket
                    .as_ref()
                    .map_or_else(|| OPENSSH_PIPE.into(), |s| s.as_os_str().to_owned());
                vec![Dial::Pipe(pipe), Dial::Pageant]
            } else {
                socket.iter().cloned().map(Dial::Uds).collect()
            };
            Ok(Plan {
                dials,
                unreachable: "agent: none reachable".to_owned(),
            })
        }
        AgentTarget::Path(path) => {
            let shown = key_id_text(&path.to_string_lossy());
            let dial = if windows {
                Dial::Pipe(windows_pipe(path).ok_or_else(|| {
                    format!(
                        "agent: {shown} (IdentityAgent) is not a named pipe; on Windows Dbento \
                         reaches agents only through named pipes"
                    )
                })?)
            } else {
                Dial::Uds(path.clone())
            };
            Ok(Plan {
                dials: vec![dial],
                unreachable: format!("agent: cannot reach {shown} (IdentityAgent)"),
            })
        }
    }
}

/// `path` as a local named pipe (`\\.\pipe\<name>`, either slash, `pipe` in any case), with
/// slashes turned to backslashes; `None` for anything else, a remote server's pipe included.
pub(super) fn windows_pipe(path: &Path) -> Option<OsString> {
    let text = path.to_str()?.replace('/', "\\");
    let rest = text.strip_prefix(r"\\.\")?;
    let (pipe, name) = rest.split_once('\\')?;
    (pipe.eq_ignore_ascii_case("pipe") && !name.is_empty()).then(|| OsString::from(text))
}

#[cfg(test)]
mod tests {
    use super::{AgentTarget, Dial, agent_target, dial_plan, windows_pipe};
    use crate::ssh::IdentityAgent;
    use std::ffi::OsString;
    use std::path::{Path, PathBuf};

    #[test]
    fn each_identity_agent_choice_names_its_target() {
        let vars = |n: &str| match n {
            "MYSOCK" => Some(OsString::from("/run/my.sock")),
            "EMPTY" => Some(OsString::new()),
            _ => None,
        };
        let d = Some(Path::new("/run/default.sock"));
        let t = |c: IdentityAgent, d: Option<&Path>| agent_target(&c, d, &vars);
        assert_eq!(
            t(IdentityAgent::Default, d),
            AgentTarget::Platform(Some(PathBuf::from("/run/default.sock")))
        );
        assert_eq!(t(IdentityAgent::Default, None), AgentTarget::Platform(None));
        assert_eq!(t(IdentityAgent::Off, d), AgentTarget::Off);
        assert_eq!(
            t(IdentityAgent::Socket("/x/a.sock".into()), d),
            AgentTarget::Path("/x/a.sock".into())
        );
        assert_eq!(
            t(IdentityAgent::Var("MYSOCK".into()), d),
            AgentTarget::Path("/run/my.sock".into())
        );
        assert_eq!(
            t(IdentityAgent::Var("GONE".into()), d),
            AgentTarget::Unset("GONE".into())
        );
        assert_eq!(
            t(IdentityAgent::Var("EMPTY".into()), d),
            AgentTarget::Unset("EMPTY".into())
        );
    }

    #[test]
    fn unix_dials_only_the_chosen_socket() {
        let p = dial_plan(&AgentTarget::Platform(Some("/d.sock".into())), false).unwrap();
        assert_eq!(p.dials, [Dial::Uds("/d.sock".into())]);
        assert_eq!(p.unreachable, "agent: none reachable");
        assert!(
            dial_plan(&AgentTarget::Platform(None), false)
                .unwrap()
                .dials
                .is_empty()
        );
        let p = dial_plan(&AgentTarget::Path("/x/a.sock".into()), false).unwrap();
        assert_eq!(
            p.dials,
            [Dial::Uds("/x/a.sock".into())],
            "never the default agent too"
        );
        assert_eq!(
            p.unreachable,
            "agent: cannot reach /x/a.sock (IdentityAgent)"
        );
        let p = dial_plan(
            &AgentTarget::Path("/x/\u{1b}[31m\u{202e}a.sock".into()),
            false,
        )
        .unwrap();
        assert_eq!(
            p.unreachable,
            "agent: cannot reach /x/[31ma.sock (IdentityAgent)"
        );
    }

    #[test]
    fn off_and_unset_fail_closed_on_every_platform() {
        for windows in [false, true] {
            assert_eq!(
                dial_plan(&AgentTarget::Off, windows).unwrap_err(),
                "agent: switched off by IdentityAgent none"
            );
            assert_eq!(
                dial_plan(&AgentTarget::Unset("MYSOCK".into()), windows).unwrap_err(),
                "agent: $MYSOCK (IdentityAgent) is not set"
            );
        }
    }

    #[test]
    fn windows_keeps_its_default_chain_but_an_identity_agent_is_one_pipe_only() {
        let p = dial_plan(&AgentTarget::Platform(None), true).unwrap();
        assert_eq!(
            p.dials,
            [
                Dial::Pipe(r"\\.\pipe\openssh-ssh-agent".into()),
                Dial::Pageant
            ]
        );
        let p = dial_plan(
            &AgentTarget::Platform(Some(r"\\.\pipe\custom".into())),
            true,
        )
        .unwrap();
        assert_eq!(
            p.dials,
            [Dial::Pipe(r"\\.\pipe\custom".into()), Dial::Pageant]
        );
        let p = dial_plan(&AgentTarget::Path(r"\\.\pipe\pageant.me.abc".into()), true).unwrap();
        assert_eq!(
            p.dials,
            [Dial::Pipe(r"\\.\pipe\pageant.me.abc".into())],
            "no OpenSSH pipe, no Pageant"
        );
        assert_eq!(
            p.unreachable,
            r"agent: cannot reach \\.\pipe\pageant.me.abc (IdentityAgent)"
        );
        assert_eq!(
            dial_plan(&AgentTarget::Path("/tmp/agent.sock".into()), true).unwrap_err(),
            "agent: /tmp/agent.sock (IdentityAgent) is not a named pipe; on Windows Dbento reaches agents only through named pipes"
        );
    }

    #[test]
    fn a_named_pipe_is_recognised_by_its_prefix_alone() {
        for (p, want) in [
            (
                r"\\.\pipe\openssh-ssh-agent",
                Some(r"\\.\pipe\openssh-ssh-agent"),
            ),
            (r"\\.\PIPE\x", Some(r"\\.\PIPE\x")),
            ("//./pipe/x", Some(r"\\.\pipe\x")),
            (r"\\.\pipe\", None),
            (r"\\server\pipe\x", None),
            ("/tmp/agent.sock", None),
            (r"C:\Users\me\agent.sock", None),
            ("pipe", None),
        ] {
            assert_eq!(windows_pipe(Path::new(p)), want.map(OsString::from), "{p}");
        }
    }
}
