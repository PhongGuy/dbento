//! What a URL's options ask of TLS, as one table from option and value to a request.
//!
//! The wording is part of the table, so a note never repeats text from the URL.

use super::UrlNote;
use crate::{Engine, TlsMode};
use Meaning::{Ask, Checks, Met, Trust, Unused};
use Request::{Off, Optional, Stricter, Verify};

/// A request for TLS; of several in one URL the greatest wins.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Request {
    Off,
    /// TLS if the server has it.
    Optional,
    /// TLS with fewer checks than Dbento makes.
    Stricter,
    Verify,
}

/// What one option means. The texts are the request in fixed words.
#[derive(Debug, Clone, Copy)]
pub(super) enum Meaning {
    Ask(Request, &'static str),
    /// Gives up the certificate check, and asks for no TLS by itself.
    Trust(&'static str),
    /// Wants the certificate checked, which any TLS here does, and asks for no TLS by itself.
    Checks,
    /// Changes nothing and needs no word.
    Met,
    /// Changes nothing, which the user is told.
    Unused,
}

impl Meaning {
    /// Whether the option had no effect, given whether the URL asks for TLS.
    pub(super) fn is_unused(self, secured: bool) -> bool {
        match self {
            Unused => true,
            Trust(_) | Checks => !secured,
            Ask(..) | Met => false,
        }
    }
}

/// One option: its values, lower case with `_` as `-`, and what any other value means.
pub(super) struct Rule {
    pub(super) option: &'static str,
    values: &'static [(&'static [&'static str], Meaning)],
    /// None when any other value is no TLS request, such as a path.
    other: Option<Meaning>,
}

impl Rule {
    pub(super) fn read(&self, value: &str) -> Option<Meaning> {
        let value = plain(value);
        let mut rows = self.values.iter();
        rows.find(|(values, _)| values.contains(&value.as_str()))
            .map(|(_, meaning)| *meaning)
            .or(self.other)
    }
}

/// A value as the tables spell it, or a name to compare.
fn plain(value: &str) -> String {
    let mut value = value.to_lowercase().replace('_', "-");
    value.retain(|c| !c.is_whitespace());
    value
}

const YES: &[&str] = &["", "1", "yes", "true"];
const NO: &[&str] = &["0", "no", "false"];

/// Whether an option's value turns it off.
pub(super) fn is_no(value: &str) -> bool {
    NO.contains(&plain(value).as_str())
}

const ON: Meaning = Ask(Verify, "");
const OFF: Meaning = Ask(Off, "");

/// What a value outside the table asks for; the text names the option but never the value.
macro_rules! unknown {
    ($option:literal) => {
        Some(Ask(
            Stricter,
            concat!($option, " value Dbento does not know"),
        ))
    };
}

const POSTGRES: &[Rule] = &[
    Rule {
        option: "sslmode",
        values: &[
            (&["verify-full"], ON),
            (&["verify-ca"], Ask(Stricter, "sslmode=verify-ca")),
            (&["require"], Ask(Stricter, "sslmode=require")),
            (&["prefer"], Ask(Optional, "sslmode=prefer")),
            (&["allow"], Ask(Optional, "sslmode=allow")),
            (&["disable"], OFF),
        ],
        other: unknown!("an sslmode"),
    },
    Rule {
        option: "ssl",
        values: &[(YES, ON), (NO, OFF)],
        other: unknown!("an ssl"),
    },
    Rule {
        option: "requiressl",
        values: &[(YES, Ask(Stricter, "requiressl=1")), (NO, Unused)],
        other: unknown!("a requiressl"),
    },
    Rule {
        option: "sslrootcert",
        values: &[(&["system"], ON)],
        other: None,
    },
];

/// Connector/J and MariaDB take the same modes, under two spellings of one option.
macro_rules! mysql_modes {
    ($option:literal) => {
        Rule {
            option: $option,
            values: &[
                (&["verify-identity", "verify-full"], ON),
                (
                    &["verify-ca"],
                    Ask(Stricter, concat!($option, "=VERIFY_CA")),
                ),
                (&["required"], Ask(Stricter, concat!($option, "=REQUIRED"))),
                (&["require"], Ask(Stricter, concat!($option, "=require"))),
                (&["trust"], Ask(Stricter, concat!($option, "=trust"))),
                (
                    &["preferred"],
                    Ask(Optional, concat!($option, "=PREFERRED")),
                ),
                (&["prefer"], Ask(Optional, concat!($option, "=prefer"))),
                (&["disabled", "disable"], OFF),
            ],
            other: Some(Ask(
                Stricter,
                concat!("an ", $option, " value Dbento does not know"),
            )),
        }
    };
}

const MYSQL: &[Rule] = &[
    mysql_modes!("sslMode"),
    mysql_modes!("ssl-mode"),
    Rule {
        option: "ssl",
        values: &[
            (YES, ON),
            (NO, OFF),
            (&["{\"rejectunauthorized\":true}"], ON),
            (
                &["{\"rejectunauthorized\":false}"],
                Ask(Stricter, "ssl={\"rejectUnauthorized\":false}"),
            ),
        ],
        other: unknown!("an ssl"),
    },
    Rule {
        option: "tls",
        values: &[
            (YES, ON),
            (NO, OFF),
            (&["skip-verify"], Ask(Stricter, "tls=skip-verify")),
            (&["preferred"], Ask(Optional, "tls=preferred")),
        ],
        other: unknown!("a tls"),
    },
    Rule {
        option: "useSSL",
        values: &[(YES, ON), (NO, OFF)],
        other: unknown!("a useSSL"),
    },
    Rule {
        option: "requireSSL",
        values: &[(YES, ON), (NO, Unused)],
        other: unknown!("a requireSSL"),
    },
    Rule {
        option: "verifyServerCertificate",
        values: &[(YES, ON), (NO, Trust("verifyServerCertificate=false"))],
        other: unknown!("a verifyServerCertificate"),
    },
    Rule {
        option: "sslaccept",
        values: &[
            (&["strict"], ON),
            (
                &["accept-invalid-certs"],
                Ask(Stricter, "sslaccept=accept_invalid_certs"),
            ),
        ],
        other: unknown!("an sslaccept"),
    },
    TRUST_SERVER_CERTIFICATE,
];

const TRUST_SERVER_CERTIFICATE: Rule = Rule {
    option: "trustServerCertificate",
    values: &[(YES, Trust("trustServerCertificate=true")), (NO, Met)],
    other: Some(Unused),
};

const MSSQL: &[Rule] = &[
    Rule {
        option: "encrypt",
        values: &[
            (YES, ON),
            (&["strict", "mandatory"], ON),
            (NO, OFF),
            (&["disable", "optional"], OFF),
        ],
        other: unknown!("an encrypt"),
    },
    TRUST_SERVER_CERTIFICATE,
];

/// The scheme already asks, so a `false` beside it changes nothing.
const REDIS: &[Rule] = &[
    Rule {
        option: "tls",
        values: &[(YES, ON), (NO, Met)],
        other: unknown!("a tls"),
    },
    Rule {
        option: "ssl",
        values: &[(YES, ON), (NO, Met)],
        other: unknown!("an ssl"),
    },
    Rule {
        option: "ssl_cert_reqs",
        values: &[(&["none"], Trust("ssl_cert_reqs=none"))],
        other: Some(Checks),
    },
];

/// What the scheme itself asks for: a Redis URL always says whether to use TLS.
fn scheme_asks(engine: Engine, scheme: &str) -> Option<Meaning> {
    let secure = matches!(scheme, "rediss" | "valkeys");
    (engine == Engine::Redis).then_some(if secure { ON } else { OFF })
}

/// The rule for an option of `engine`, its name in any case and with `_` as `-`.
pub(super) fn rule(engine: Engine, option: &str) -> Option<&'static Rule> {
    let rules = match engine {
        Engine::Postgres => POSTGRES,
        Engine::Mysql => MYSQL,
        Engine::Mssql => MSSQL,
        Engine::Redis => REDIS,
        Engine::Mongodb
        | Engine::Libsql
        | Engine::Sqlite
        | Engine::Duckdb
        | Engine::Surrealdb
        | Engine::Dynamodb
        | Engine::S3 => &[],
    };
    let option = plain(option);
    rules.iter().find(|r| plain(r.option) == option)
}

/// The `tls` value to write, or None for the default, and what to tell the user.
pub(super) struct Verdict {
    pub(super) mode: Option<TlsMode>,
    pub(super) notes: Vec<UrlNote>,
    /// Whether the URL asks for TLS, so that giving up the check means something.
    pub(super) secured: bool,
}

/// Weighs the scheme and every option of one URL. An absent `tls` is off on a `local` server,
/// so a request for TLS is always written out.
pub(super) fn settle(engine: Engine, scheme: &str, options: &[Meaning], local: bool) -> Verdict {
    let mut top: Option<(Request, &'static str)> = None;
    for meaning in scheme_asks(engine, scheme)
        .into_iter()
        .chain(options.iter().copied())
    {
        if let Ask(request, asked) = meaning
            && top.is_none_or(|(best, _)| request > best)
        {
            top = Some((request, asked));
        }
    }
    let (mode, note) = match top {
        None => (None, None),
        Some((Verify, _)) => (Some(TlsMode::Verify), None),
        Some((Stricter, asked)) => (Some(TlsMode::Verify), Some(UrlNote::TlsStricter { asked })),
        Some((Optional, asked)) if local => (None, Some(UrlNote::TlsOptional { asked })),
        Some((Optional, asked)) => (None, Some(UrlNote::TlsStricter { asked })),
        // SQL Server still encrypts the login, on any host.
        Some((Off, _)) if engine == Engine::Mssql => {
            (Some(TlsMode::Off), Some(UrlNote::LoginOnlyTls))
        }
        Some((Off, _)) => (Some(TlsMode::Off), (!local).then_some(UrlNote::TlsOff)),
    };
    let secured = top.is_some_and(|(request, _)| request >= Stricter);
    let mut notes: Vec<UrlNote> = note.into_iter().collect();
    if secured {
        for meaning in options {
            if let Trust(asked) = *meaning {
                notes.push(UrlNote::TlsStricter { asked });
            }
        }
    }
    Verdict {
        mode,
        notes,
        secured,
    }
}
