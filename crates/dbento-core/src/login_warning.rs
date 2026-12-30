//! Which connections hold a login in a plain field of `dbento.toml`, said without its value.

use std::fmt;

use crate::{ConnectionConfig, SecretSource, Workspace};
use dbento_workspace::LoginField;

/// A plain field that holds, or may hold, a login. Its `Display` names the connection and the
/// field and says what to do there, never what the field holds; [`login_advice`] says the rest.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoginWarning {
    connection: String,
    field: LoginField,
    // Whether `dbento secret set` stores the password that was in the field.
    settable: bool,
}

impl LoginWarning {
    /// The declared connection's name.
    pub fn connection(&self) -> &str {
        &self.connection
    }

    /// The field's key in `dbento.toml`, such as `host` or `ssh.user`.
    pub fn field(&self) -> &'static str {
        self.field.key()
    }

    /// Whether the field can hardly hold anything but a login.
    pub fn is_sure(&self) -> bool {
        self.field.is_sure()
    }
}

impl fmt::Display for LoginWarning {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let field = self.field();
        write!(f, "connection `{}`: `{field}` ", self.connection)?;
        if self.is_sure() {
            let fix = match field {
                "host" | "proxy.host" | "ssh.host" => "Keep only the address there",
                _ => "Take the login out of it",
            };
            return write!(f, "looks like it holds a login. {fix}.");
        }
        let (why, otherwise) = match login_reason(self.field) {
            Some(reason) => (format!(", because of {reason}"), "If the `:` belongs there"),
            None => (String::new(), "If it holds none"),
        };
        write!(
            f,
            "may hold a password{why}. If it does, take it out. {otherwise}, nothing needs to change."
        )
    }
}

/// What makes `field`, when it isn't sure, look like it holds a password: a phrase naming the `:`
/// that is meant, since a URI and a jump host hold others. None for a folder, which is judged by
/// more than a `:`.
pub fn login_reason(field: LoginField) -> Option<&'static str> {
    match (field.key(), field.is_encoded()) {
        ("folder", _) => None,
        ("uri" | "ssh.jump", true) => Some("the `:` (written `%3A`) in its user"),
        ("uri" | "ssh.jump", false) => Some("the `:` in its user"),
        (_, true) => Some("the `:` (written `%3A`) in it"),
        (_, false) => Some("the `:` in it"),
    }
}

/// Whether the login in `field` is the one whose password `dbento secret set` stores for `conn`.
/// SSH, proxy and AI logins have flags of their own, and the other fields are no login's place.
fn settable(conn: &ConnectionConfig, field: LoginField) -> bool {
    conn.engine().capabilities().password
        && matches!(conn.secret_source(), SecretSource::Keychain)
        && matches!(
            field.key(),
            "host" | "user" | "uri" | "database" | "namespace" | "settings" | "access_key_id"
        )
}

/// The fields of `ws` that hold a login, or with `all` also those that may: its declared
/// connections in the workspace's order, each one's fields in the order of `login_fields`.
pub fn login_warnings(ws: &Workspace, all: bool) -> Vec<LoginWarning> {
    let of = |conn: &ConnectionConfig| -> Vec<LoginWarning> {
        let fields = conn.login_fields().into_iter();
        fields
            .filter(|field| all || field.is_sure())
            .map(|field| LoginWarning {
                connection: conn.name().to_owned(),
                settable: settable(conn, field),
                field,
            })
            .collect()
    };
    ws.connections().iter().flat_map(of).collect()
}

/// What to do about the passwords behind `warnings`, said once for all of them. None without any.
pub fn login_advice(warnings: &[LoginWarning]) -> Option<String> {
    let first = warnings.first()?;
    // The command is left out where it would store none of these passwords.
    let how = if warnings.iter().any(|w| w.settable) {
        let one = warnings.iter().all(|w| w.connection == first.connection);
        let name = if one { first.connection() } else { "<name>" };
        format!(" (`dbento secret set {name}`)")
    } else {
        String::new()
    };
    Some(format!(
        "A password belongs in the keychain{how}, never in dbento.toml. If this file was ever shared, by git or team sync, change the password too: the history keeps the old one."
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::{Path, PathBuf};

    fn ws(tables: &str) -> Workspace {
        let text = format!("dbento = 1\n{tables}");
        Workspace::from_text(PathBuf::from("/w"), Path::new("/w/dbento.toml"), &text)
            .unwrap_or_else(|e| panic!("{text}: {e}"))
    }

    /// The connection `prod` on Postgres, with `rest` in its table.
    fn prod(rest: &str) -> Workspace {
        ws(&format!(
            "[connections.prod]\nengine = \"postgres\"\n{rest}"
        ))
    }

    fn told(ws: &Workspace, all: bool) -> Vec<String> {
        let warnings = login_warnings(ws, all);
        warnings.iter().map(ToString::to_string).collect()
    }

    const ADDRESSES: &str = "host = \"u:hunter2@h\"\ndatabase = \"d\"\nuser = \"u\"\nproxy = { type = \"http\", host = \"u:hunter2@p\", port = 1 }\nssh = { host = \"u:hunter2@b\", user = \"me\" }\n";
    const OTHERS: &str = "host = \"h\"\ndatabase = \"u:hunter2@d\"\nuser = \"u:hunter2\"\nfolder = \"u:hunter2@f\"\n";

    #[test]
    fn each_kind_of_field_has_its_text() {
        let address = |field: &str| {
            format!(
                "connection `prod`: `{field}` looks like it holds a login. Keep only the address there."
            )
        };
        assert_eq!(
            told(&prod(ADDRESSES), true),
            ["host", "proxy.host", "ssh.host"].map(address)
        );
        assert_eq!(
            told(&prod(OTHERS), true),
            [
                "connection `prod`: `user` may hold a password, because of the `:` in it. If it does, take it out. If the `:` belongs there, nothing needs to change.",
                "connection `prod`: `database` looks like it holds a login. Take the login out of it.",
                "connection `prod`: `folder` may hold a password. If it does, take it out. If it holds none, nothing needs to change.",
            ]
        );
    }

    /// A user's `:` is named as the file writes it, so that it can be found there.
    #[test]
    fn an_encoded_colon_is_named_as_written() {
        for (user, jump, in_it, in_its_user) in [
            (
                "me:pw",
                "me:pw@j:22",
                "the `:` in it",
                "the `:` in its user",
            ),
            (
                "me%3Apw",
                "me%3apw@j:22",
                "the `:` (written `%3A`) in it",
                "the `:` (written `%3A`) in its user",
            ),
            (
                "me:pw%3A",
                "me:pw%3A@j:22",
                "the `:` in it",
                "the `:` in its user",
            ),
        ] {
            let ws = prod(&format!(
                "host = \"h\"\ndatabase = \"d\"\nuser = \"{user}\"\nssh = {{ host = \"b\", user = \"me\", jump = [\"{jump}\"] }}\n"
            ));
            let fields = ws.connections()[0].login_fields();
            let reasons: Vec<Option<&str>> = fields.into_iter().map(login_reason).collect();
            assert_eq!(reasons, [Some(in_it), Some(in_its_user)], "{user}");
        }
    }

    #[test]
    fn the_advice_is_said_once_for_all() {
        let bad = "host = \"h\"\nuser = \"u\"\ndatabase = \"u:hunter2@d\"\n";
        let table = |name: &str, rest: &str| {
            format!("[connections.{name}]\nengine = \"postgres\"\n{bad}{rest}")
        };
        let advice = |how: &str| {
            Some(format!(
                "A password belongs in the keychain{how}, never in dbento.toml. If this file was ever shared, by git or team sync, change the password too: the history keeps the old one."
            ))
        };
        let none = "secret = \"none\"\n";
        for (tables, expected) in [
            (String::new(), None),
            (
                table("a", "folder = \"pwd=x\"\n"),
                advice(" (`dbento secret set a`)"),
            ),
            (
                table("a", "") + &table("b", none),
                advice(" (`dbento secret set <name>`)"),
            ),
            (table("a", none) + &table("b", none), advice("")),
            (table("a", none), advice("")),
        ] {
            let said = login_advice(&login_warnings(&ws(&tables), true));
            assert_eq!(said, expected, "{tables}");
        }
    }

    #[test]
    fn the_reason_points_at_the_colon_that_is_meant() {
        let ws = ws(
            "[connections.m]\nengine = \"mongodb\"\nuri = \"mongodb://app%3Ahunter2@h/d\"\n[connections.p]\nengine = \"postgres\"\nhost = \"h\"\ndatabase = \"d\"\nuser = \"a:b\"\nai = { user = \"a:b\" }\nssh = { host = \"h\", user = \"a:b\", jump = [\"a:b@j:22\"] }\nfolder = \"pwd=x\"\n[connections.s]\nengine = \"mssql\"\nhost = \"h\"\nuser = \"sa\"\nread_only_user = \"a:b\"\n",
        );
        let reasons: Vec<(&str, Option<&str>)> = (ws.connections().iter())
            .flat_map(|c| c.login_fields())
            .map(|field| (field.key(), login_reason(field)))
            .collect();
        assert_eq!(
            reasons,
            [
                ("uri", Some("the `:` (written `%3A`) in its user")),
                ("user", Some("the `:` in it")),
                ("ai.user", Some("the `:` in it")),
                ("ssh.user", Some("the `:` in it")),
                ("ssh.jump", Some("the `:` in its user")),
                ("folder", None),
                ("read_only_user", Some("the `:` in it")),
            ]
        );
        for (warning, (field, reason)) in login_warnings(&ws, true).iter().zip(reasons) {
            let why = reason.map_or(String::new(), |r| format!(", because of {r}"));
            let says = format!("`{field}` may hold a password{why}. If it does");
            assert!(warning.to_string().contains(&says), "{warning}");
        }
    }

    /// The command is named only where it takes the password that was in the field.
    #[test]
    fn the_command_is_named_only_where_it_leads_somewhere() {
        let pg = |rest: &str| format!("engine = \"postgres\"\nhost = \"h\"\nuser = \"u\"\n{rest}");
        let bad = "database = \"u:hunter2@d\"\n";
        for (body, named) in [
            (pg(bad), true),
            (
                pg("database = \"d\"\nsettings = { application_name = \"password=x\" }\n"),
                true,
            ),
            (pg(&format!("{bad}secret = \"none\"\n")), false),
            (
                pg(&format!("{bad}secret = {{ env = \"DBENTO_SECRET_X\" }}\n")),
                false,
            ),
            (pg("database = \"d\"\nfolder = \"pwd=x\"\n"), false),
            (
                pg("database = \"d\"\nssh = { host = \"h\", user = \"a:b\" }\n"),
                false,
            ),
            (pg("database = \"d\"\nai = { user = \"a:b\" }\n"), false),
            (
                "engine = \"mssql\"\nhost = \"h\"\nuser = \"sa\"\nread_only_user = \"a:b\"\n"
                    .to_owned(),
                false,
            ),
            (
                "engine = \"mongodb\"\nuri = \"mongodb://a%3Ab@h/d\"\n".to_owned(),
                true,
            ),
            (
                "engine = \"s3\"\naccess_key_id = \"AKIAEXAMPLE:hunter2\"\n".to_owned(),
                true,
            ),
            (
                "engine = \"s3\"\nprofile = \"u:hunter2@h\"\n".to_owned(),
                false,
            ),
            (
                "engine = \"sqlite\"\npath = \"postgres://u:hunter2@h/d\"\n".to_owned(),
                false,
            ),
        ] {
            let warnings = login_warnings(&ws(&format!("[connections.c]\n{body}")), true);
            assert_eq!(warnings.len(), 1, "{body}");
            let advice = login_advice(&warnings).unwrap();
            assert_eq!(
                advice.contains("(`dbento secret set c`)"),
                named,
                "{body}{advice}"
            );
        }
    }

    #[test]
    fn without_all_only_sure_fields_are_told() {
        let ws = prod(OTHERS);
        let [warning] = &login_warnings(&ws, false)[..] else {
            panic!("one warning: {:?}", told(&ws, false));
        };
        assert_eq!(
            (warning.connection(), warning.field(), warning.is_sure()),
            ("prod", "database", true)
        );
        let sure: Vec<bool> = (login_warnings(&ws, true).iter())
            .map(LoginWarning::is_sure)
            .collect();
        assert_eq!(sure, [false, true, false]);
    }

    #[test]
    fn a_folder_is_never_sure() {
        for folder in ["Clients: a@b", "password=hunter2", "u:hunter2@h"] {
            let ws = prod(&format!(
                "host = \"h\"\ndatabase = \"d\"\nuser = \"u\"\nfolder = \"{folder}\"\n"
            ));
            assert_eq!(told(&ws, false), Vec::<String>::new(), "{folder}");
            assert_eq!(told(&ws, true).len(), 1, "{folder}");
        }
    }

    #[test]
    fn the_order_is_the_workspaces_own_and_stable() {
        let table = |name: &str| format!("[connections.{name}]\nengine = \"postgres\"\n{OTHERS}");
        let ws = ws(&["zeta", "alpha", "mid"].map(table).concat());
        let pairs = |all| -> Vec<(String, &'static str)> {
            let warnings = login_warnings(&ws, all);
            (warnings.iter())
                .map(|w| (w.connection().to_owned(), w.field()))
                .collect()
        };
        let sure = ["alpha", "mid", "zeta"].map(|name| (name.to_owned(), "database"));
        assert_eq!(pairs(false), sure);
        let fields: Vec<&str> = pairs(true).iter().map(|(_, field)| *field).collect();
        assert_eq!(fields, ["user", "database", "folder"].repeat(3));
        assert_eq!(pairs(true), pairs(true));
    }

    #[test]
    fn a_child_of_a_parent_is_not_told_again() {
        let ws = prod(
            "host = \"u:hunter2@h\"\nuser = \"u\"\ndatabase = \"d\"\ndatabases = [\"a\", \"b\"]\n",
        );
        assert!(ws.connection("prod/a").is_some());
        assert_eq!(told(&ws, true).len(), 1);
    }

    #[test]
    fn a_clean_workspace_has_no_warning() {
        for (host, user) in [
            ("db.example", "user@server"),
            ("db", "DOMAIN\\\\u"),
            ("::1", "u"),
            ("[fe80::1%eth0]", "u"),
            ("/run/postgresql", "u"),
        ] {
            let ws = prod(&format!(
                "host = \"{host}\"\ndatabase = \"d\"\nuser = \"{user}\"\nfolder = \"Clients\"\n"
            ));
            assert_eq!(told(&ws, true), Vec::<String>::new(), "{host} {user}");
        }
    }
}
