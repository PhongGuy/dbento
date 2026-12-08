//! Classifies `SHOW GRANTS` lines from MySQL and MariaDB into what the access check judges:
//! global privileges, object privileges with their database pattern, or lines it can ignore.
//! A line can hold a MariaDB password hash, so nothing a line says survives except privilege
//! names from a fixed list and the database pattern.

/// One privilege name: a name from the known list, or a name the list lacks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Privilege {
    Known(&'static str),
    Unknown,
}

/// What one line grants, as far as rules 4 and 5 care. Never holds the grantee or anything after
/// it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum GrantLine {
    /// `GRANT <privileges> ON *.*`, `WITH GRANT OPTION` appended as `GRANT OPTION`.
    Global(Vec<Privilege>),
    /// A database, table, column or routine grant; `database` is the unquoted pattern, wildcards
    /// and `\` escapes kept.
    Object {
        database: String,
        privileges: Vec<Privilege>,
        target: Target,
    },
    /// A role grant, a PROXY grant, a partial-revoke `REVOKE` line, or MariaDB's
    /// `SET DEFAULT ROLE`.
    Ignored,
}

/// What an object grant is on: a database or table, or one routine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Target {
    Table,
    /// `kind`: "PROCEDURE", "FUNCTION", "PACKAGE" or "PACKAGE BODY"; `name` unquoted.
    Routine {
        kind: &'static str,
        name: String,
    },
}

/// A line of no known shape. Carries nothing, so no line text can leak through it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Unrecognised;

/// The static privileges of MySQL 8.4 and MariaDB 11.4 and the MySQL 8.4 dynamic privileges,
/// plugin ones included, spelled as `SHOW GRANTS` prints them.
const KNOWN: &[&str] = &[
    "ALL PRIVILEGES",
    "ALTER",
    "ALTER ROUTINE",
    "CREATE",
    "CREATE ROLE",
    "CREATE ROUTINE",
    "CREATE TABLESPACE",
    "CREATE TEMPORARY TABLES",
    "CREATE USER",
    "CREATE VIEW",
    "DELETE",
    "DELETE HISTORY",
    "DROP",
    "DROP ROLE",
    "EVENT",
    "EXECUTE",
    "FILE",
    "GRANT OPTION",
    "INDEX",
    "INSERT",
    "LOCK TABLES",
    "PROCESS",
    "PROXY",
    "REFERENCES",
    "RELOAD",
    "REPLICATION CLIENT",
    "REPLICATION SLAVE",
    "REPLICATION REPLICA",
    "SELECT",
    "SHOW DATABASES",
    "SHOW VIEW",
    "SHUTDOWN",
    "SUPER",
    "TRIGGER",
    "UPDATE",
    "USAGE",
    // MariaDB 11.4 static privileges beyond MySQL's.
    "BINLOG ADMIN",
    "BINLOG MONITOR",
    "BINLOG REPLAY",
    "CONNECTION ADMIN",
    "FEDERATED ADMIN",
    "READ_ONLY ADMIN",
    "REPLICATION MASTER ADMIN",
    "REPLICATION SLAVE ADMIN",
    "REPLICA MONITOR",
    "SET USER",
    "SHOW CREATE ROUTINE",
    "SLAVE MONITOR",
    // MySQL 8.4 dynamic privileges.
    "ALLOW_NONEXISTENT_DEFINER",
    "APPLICATION_PASSWORD_ADMIN",
    "AUDIT_ABORT_EXEMPT",
    "AUDIT_ADMIN",
    "AUTHENTICATION_POLICY_ADMIN",
    "BACKUP_ADMIN",
    "BINLOG_ADMIN",
    "BINLOG_ENCRYPTION_ADMIN",
    "CLONE_ADMIN",
    "CONNECTION_ADMIN",
    "ENCRYPTION_KEY_ADMIN",
    "FIREWALL_ADMIN",
    "FIREWALL_EXEMPT",
    "FIREWALL_USER",
    "FLUSH_OPTIMIZER_COSTS",
    "FLUSH_PRIVILEGES",
    "FLUSH_STATUS",
    "FLUSH_TABLES",
    "FLUSH_USER_RESOURCES",
    "GROUP_REPLICATION_ADMIN",
    "GROUP_REPLICATION_STREAM",
    "INNODB_REDO_LOG_ARCHIVE",
    "INNODB_REDO_LOG_ENABLE",
    "MASKING_DICTIONARIES_ADMIN",
    "NDB_STORED_USER",
    "OPTIMIZE_LOCAL_TABLE",
    "PASSWORDLESS_USER_ADMIN",
    "PERSIST_RO_VARIABLES_ADMIN",
    "REPLICATION_APPLIER",
    "REPLICATION_SLAVE_ADMIN",
    "RESOURCE_GROUP_ADMIN",
    "RESOURCE_GROUP_USER",
    "ROLE_ADMIN",
    "SENSITIVE_VARIABLES_OBSERVER",
    "SERVICE_CONNECTION_ADMIN",
    "SESSION_VARIABLES_ADMIN",
    "SET_ANY_DEFINER",
    "SET_USER_ID",
    "SHOW_ROUTINE",
    "SKIP_QUERY_REWRITE",
    "SYSTEM_USER",
    "SYSTEM_VARIABLES_ADMIN",
    "TABLE_ENCRYPTION_ADMIN",
    "TELEMETRY_LOG_ADMIN",
    "TP_CONNECTION_ADMIN",
    "TRANSACTION_GTID_TAG",
    "VERSION_TOKEN_ADMIN",
    "XA_RECOVER_ADMIN",
];

/// The databases whose contents reach past grants: hashes, definers, other sessions' text.
const SYSTEM_DATABASES: [&str; 3] = ["mysql", "performance_schema", "sys"];

/// One lexical unit of a grant line. Quoted runs keep their unquoted text; a parenthesised
/// column list is one opaque token, so a column named `a ON b` cannot be read as a keyword.
#[derive(Debug, PartialEq, Eq)]
enum Token {
    Word(String),
    Quoted(String),
    Punct(char),
    Columns,
}

impl Token {
    fn is_word(&self, keyword: &str) -> bool {
        matches!(self, Token::Word(w) if w.eq_ignore_ascii_case(keyword))
    }

    /// The text of a name: a quoted run or a bare word.
    fn name(&self) -> Option<&str> {
        match self {
            Token::Word(s) | Token::Quoted(s) => Some(s),
            Token::Punct(_) | Token::Columns => None,
        }
    }
}

/// Reads one quoted run starting after `quote`, a doubled quote standing for itself.
fn quoted(
    chars: &mut std::iter::Peekable<std::str::Chars<'_>>,
    quote: char,
) -> Result<String, Unrecognised> {
    let mut text = String::new();
    loop {
        match chars.next() {
            None => return Err(Unrecognised),
            Some(c) if c == quote => {
                if chars.peek() == Some(&quote) {
                    chars.next();
                    text.push(quote);
                } else {
                    return Ok(text);
                }
            }
            Some(c) => text.push(c),
        }
    }
}

fn tokenize(line: &str) -> Result<Vec<Token>, Unrecognised> {
    let mut tokens = Vec::new();
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            c if c.is_whitespace() => {}
            '`' | '\'' | '"' => tokens.push(Token::Quoted(quoted(&mut chars, c)?)),
            ',' | '.' | '*' | '@' => tokens.push(Token::Punct(c)),
            // Skip the column list whole, stepping over quoted names that may hold parentheses.
            '(' => {
                let mut depth = 1;
                while depth > 0 {
                    match chars.next().ok_or(Unrecognised)? {
                        q @ ('`' | '\'' | '"') => {
                            quoted(&mut chars, q)?;
                        }
                        '(' => depth += 1,
                        ')' => depth -= 1,
                        _ => {}
                    }
                }
                tokens.push(Token::Columns);
            }
            ')' => return Err(Unrecognised),
            c => {
                let mut word = String::from(c);
                while let Some(&n) = chars.peek() {
                    if n.is_whitespace() || "`'\",.*@()".contains(n) {
                        break;
                    }
                    word.push(n);
                    chars.next();
                }
                tokens.push(Token::Word(word));
            }
        }
    }
    Ok(tokens)
}

/// Classifies one `SHOW GRANTS` line, or refuses a line of no known shape.
pub(crate) fn classify(line: &str) -> Result<GrantLine, Unrecognised> {
    let tokens = tokenize(line)?;
    let Some(first) = tokens.first() else {
        return Err(Unrecognised);
    };
    if first.is_word("REVOKE") {
        return Ok(GrantLine::Ignored);
    }
    if first.is_word("SET") {
        return match tokens.get(1..3) {
            Some([d, r]) if d.is_word("DEFAULT") && r.is_word("ROLE") => Ok(GrantLine::Ignored),
            _ => Err(Unrecognised),
        };
    }
    if !first.is_word("GRANT") {
        return Err(Unrecognised);
    }
    // Keywords count only as bare words, so quoted names and column lists never split the line.
    let to = tokens
        .iter()
        .position(|t| t.is_word("TO"))
        .ok_or(Unrecognised)?;
    let grantee = tokens
        .get(to + 1)
        .and_then(Token::name)
        .ok_or(Unrecognised)?;
    if grantee.is_empty() && !matches!(tokens.get(to + 2), Some(Token::Punct('@'))) {
        return Err(Unrecognised);
    }
    let Some(on) = tokens
        .get(..to)
        .and_then(|head| head.iter().position(|t| t.is_word("ON")))
    else {
        // No ON before TO: a role grant, which needs at least one role.
        return if to > 1 {
            Ok(GrantLine::Ignored)
        } else {
            Err(Unrecognised)
        };
    };
    let head = tokens.get(1..on).ok_or(Unrecognised)?;
    if let [p] = head
        && p.is_word("PROXY")
    {
        return Ok(GrantLine::Ignored);
    }
    let mut privileges = privileges(head)?;
    let target = tokens.get(on + 1..to).ok_or(Unrecognised)?;
    // The tail past the grantee is read only for a WITH GRANT OPTION run, which MariaDB prints
    // between REQUIRE and resource limits; a quoted hash never matches a bare word.
    let tail = tokens.get(to + 2..).unwrap_or_default();
    if tail
        .windows(3)
        .any(|w| w[0].is_word("WITH") && w[1].is_word("GRANT") && w[2].is_word("OPTION"))
    {
        privileges.push(lookup("GRANT OPTION"));
    }
    match target {
        [Token::Punct('*'), Token::Punct('.'), Token::Punct('*')] => {
            Ok(GrantLine::Global(privileges))
        }
        _ => {
            let (database, target) = object_target(target)?;
            Ok(GrantLine::Object {
                database,
                privileges,
                target,
            })
        }
    }
}

/// Splits the privilege list on commas; each entry is words, optionally followed by a column list.
fn privileges(head: &[Token]) -> Result<Vec<Privilege>, Unrecognised> {
    head.split(|t| *t == Token::Punct(','))
        .map(|entry| {
            let entry = match entry {
                [rest @ .., Token::Columns] => rest,
                whole => whole,
            };
            let words = entry
                .iter()
                .map(|t| match t {
                    Token::Word(w) => Ok(w.to_ascii_uppercase()),
                    Token::Quoted(_) | Token::Punct(_) | Token::Columns => Err(Unrecognised),
                })
                .collect::<Result<Vec<_>, _>>()?;
            if words.is_empty() {
                return Err(Unrecognised);
            }
            Ok(lookup(&words.join(" ")))
        })
        .collect()
}

fn lookup(name: &str) -> Privilege {
    let name = if name == "ALL" {
        "ALL PRIVILEGES"
    } else {
        name
    };
    KNOWN
        .iter()
        .find(|k| **k == name)
        .map_or(Privilege::Unknown, |k| Privilege::Known(k))
}

/// The database and target of an object grant: an optional object kind, then `<db>.<object>`.
fn object_target(target: &[Token]) -> Result<(String, Target), Unrecognised> {
    let (kind, rest) = match target {
        [p, b, rest @ ..] if p.is_word("PACKAGE") && b.is_word("BODY") => {
            (Some("PACKAGE BODY"), rest)
        }
        [k, rest @ ..] if k.is_word("TABLE") => (None, rest),
        [k, rest @ ..] => match ["PROCEDURE", "FUNCTION", "PACKAGE"]
            .into_iter()
            .find(|kind| k.is_word(kind))
        {
            Some(kind) => (Some(kind), rest),
            None => (None, target),
        },
        [] => (None, target),
    };
    let [db, Token::Punct('.'), object] = rest else {
        return Err(Unrecognised);
    };
    let database = db.name().map(str::to_owned).ok_or(Unrecognised)?;
    match (kind, object.name()) {
        (None, Some(_)) => Ok((database, Target::Table)),
        (None, None) if *object == Token::Punct('*') => Ok((database, Target::Table)),
        (Some(kind), Some(name)) => Ok((
            database,
            Target::Routine {
                kind,
                name: name.to_owned(),
            },
        )),
        (None | Some(_), None) => Err(Unrecognised),
    }
}

/// Whether grant pattern `pattern` (`%`, `_`, `\` escapes; ASCII case ignored) matches `mysql`,
/// `performance_schema` or `sys`.
pub(crate) fn reaches_system_database(pattern: &str) -> bool {
    let pattern: Vec<char> = pattern.chars().collect();
    SYSTEM_DATABASES.iter().any(|name| {
        let name: Vec<char> = name.chars().collect();
        like(&pattern, &name)
    })
}

/// LIKE matching with `\` escaping the next character; a trailing `\` is literal.
fn like(pattern: &[char], name: &[char]) -> bool {
    match pattern {
        [] => name.is_empty(),
        ['%', rest @ ..] => {
            (0..=name.len()).any(|i| name.get(i..).is_some_and(|tail| like(rest, tail)))
        }
        ['_', rest @ ..] => name.split_first().is_some_and(|(_, tail)| like(rest, tail)),
        ['\\', c, rest @ ..] => literal(*c, rest, name),
        [c, rest @ ..] => literal(*c, rest, name),
    }
}

fn literal(c: char, rest: &[char], name: &[char]) -> bool {
    name.split_first()
        .is_some_and(|(n, tail)| n.eq_ignore_ascii_case(&c) && like(rest, tail))
}

/// Rules 4 and 5: the privilege at fault and whether it is global, or None.
pub(crate) fn server_privilege(line: &GrantLine) -> Option<(Privilege, bool)> {
    match line {
        GrantLine::Global(privileges) => privileges
            .iter()
            .find(|p| !matches!(p, Privilege::Known("USAGE" | "SHOW DATABASES")))
            .map(|p| (*p, true)),
        GrantLine::Object {
            database,
            privileges,
            ..
        } if reaches_system_database(database) => privileges.first().map(|p| (*p, false)),
        GrantLine::Object { .. } | GrantLine::Ignored => None,
    }
}

#[cfg(test)]
mod tests {
    use super::{
        GrantLine, Privilege, Target, classify, reaches_system_database, server_privilege,
    };
    use Privilege::{Known, Unknown};

    const HASH: &str = "*3A9B8D0F2C2C1A2B3C4D5E6F7A8B9C0D1E2F3A4B";

    fn obj(database: &str, privileges: &[Privilege]) -> GrantLine {
        GrantLine::Object {
            database: database.to_owned(),
            privileges: privileges.to_vec(),
            target: Target::Table,
        }
    }

    fn routine(
        database: &str,
        kind: &'static str,
        name: &str,
        privileges: &[Privilege],
    ) -> GrantLine {
        GrantLine::Object {
            database: database.to_owned(),
            privileges: privileges.to_vec(),
            target: Target::Routine {
                kind,
                name: name.to_owned(),
            },
        }
    }

    #[test]
    fn each_server_line_shape_classifies() {
        let maria_usage = format!("GRANT USAGE ON *.* TO `ai`@`%` IDENTIFIED BY PASSWORD '{HASH}'");
        let maria_option = format!("{maria_usage} WITH GRANT OPTION");
        let maria_limits = format!(
            "{maria_usage} REQUIRE SSL WITH GRANT OPTION MAX_QUERIES_PER_HOUR 10 MAX_USER_CONNECTIONS 3"
        );
        let cases: Vec<(&str, GrantLine)> = vec![
            (
                "GRANT USAGE ON *.* TO `ai`@`%`",
                GrantLine::Global(vec![Known("USAGE")]),
            ),
            (&maria_usage, GrantLine::Global(vec![Known("USAGE")])),
            (
                &maria_option,
                GrantLine::Global(vec![Known("USAGE"), Known("GRANT OPTION")]),
            ),
            (
                &maria_limits,
                GrantLine::Global(vec![Known("USAGE"), Known("GRANT OPTION")]),
            ),
            (
                "GRANT PROCESS, FILE ON *.* TO `ai7`@`%`",
                GrantLine::Global(vec![Known("PROCESS"), Known("FILE")]),
            ),
            (
                "GRANT SHOW DATABASES ON *.* TO 'ai'@'%'",
                GrantLine::Global(vec![Known("SHOW DATABASES")]),
            ),
            (
                "GRANT APPLICATION_PASSWORD_ADMIN,SET_USER_ID,FUTURE_THING_ADMIN ON *.* TO `root`@`%`",
                GrantLine::Global(vec![
                    Known("APPLICATION_PASSWORD_ADMIN"),
                    Known("SET_USER_ID"),
                    Unknown,
                ]),
            ),
            (
                "GRANT ALL PRIVILEGES ON `p`.* TO `ai`@`%`",
                obj("p", &[Known("ALL PRIVILEGES")]),
            ),
            (
                "GRANT ALL ON `p`.* TO `ai`@`%`",
                obj("p", &[Known("ALL PRIVILEGES")]),
            ),
            (
                "GRANT SELECT (`id`, `name`), REFERENCES (`ssn`) ON `p`.`u` TO `ai2`@`%`",
                obj("p", &[Known("SELECT"), Known("REFERENCES")]),
            ),
            (
                "GRANT SELECT (`a ON b`, `c TO d`) ON `p`.`t` TO `ai`@`%`",
                obj("p", &[Known("SELECT")]),
            ),
            (
                "GRANT EXECUTE, ALTER ROUTINE ON PROCEDURE `p`.`peek` TO `ai`@`%`",
                routine(
                    "p",
                    "PROCEDURE",
                    "peek",
                    &[Known("EXECUTE"), Known("ALTER ROUTINE")],
                ),
            ),
            (
                "GRANT EXECUTE ON FUNCTION `p`.`f` TO `ai`@`%`",
                routine("p", "FUNCTION", "f", &[Known("EXECUTE")]),
            ),
            (
                "GRANT EXECUTE ON PACKAGE BODY `p`.`k` TO `ai`@`%`",
                routine("p", "PACKAGE BODY", "k", &[Known("EXECUTE")]),
            ),
            (
                "GRANT EXECUTE ON PACKAGE p.k TO `ai`@`%`",
                routine("p", "PACKAGE", "k", &[Known("EXECUTE")]),
            ),
            (
                "GRANT EXECUTE ON PROCEDURE `p`.`peek` TO `r_exec`@`%` WITH GRANT OPTION",
                routine(
                    "p",
                    "PROCEDURE",
                    "peek",
                    &[Known("EXECUTE"), Known("GRANT OPTION")],
                ),
            ),
            (
                "GRANT SELECT ON TABLE `p`.`t` TO `ai`@`%`",
                obj("p", &[Known("SELECT")]),
            ),
            (
                "GRANT SELECT, INSERT ON `p`.`u` TO `ai`@`%` WITH GRANT OPTION",
                obj(
                    "p",
                    &[Known("SELECT"), Known("INSERT"), Known("GRANT OPTION")],
                ),
            ),
            (
                "GRANT SELECT ON `p`.`u` TO PUBLIC",
                obj("p", &[Known("SELECT")]),
            ),
            (
                "GRANT SELECT ON `p`.`t` TO `r_read`",
                obj("p", &[Known("SELECT")]),
            ),
            (
                "GRANT SELECT ON `we``ird`.* TO `ai`@`%`",
                obj("we`ird", &[Known("SELECT")]),
            ),
            (
                "GRANT SELECT ON `my\\_db`.* TO `ai`@`%`",
                obj("my\\_db", &[Known("SELECT")]),
            ),
            (
                "GRANT `r_read`@`%`,`r_db`@`%` TO `ai`@`%`",
                GrantLine::Ignored,
            ),
            (
                "GRANT `r_outer` TO `ai`@`%` WITH ADMIN OPTION",
                GrantLine::Ignored,
            ),
            (
                "GRANT PROXY ON ''@'%' TO 'root'@'localhost' WITH GRANT OPTION",
                GrantLine::Ignored,
            ),
            (
                "REVOKE INSERT ON `mysql`.* FROM `ai`@`%`",
                GrantLine::Ignored,
            ),
            (
                "SET DEFAULT ROLE `r_outer` FOR `ai`@`%`",
                GrantLine::Ignored,
            ),
        ];
        for (line, want) in cases {
            assert_eq!(classify(line), Ok(want), "{line}");
        }
    }

    #[test]
    fn an_unknown_shape_is_refused_and_no_line_text_leaks() {
        for line in [
            "",
            "SHOW ME",
            "GRANT SELECT ON",
            "GRANT SELECT ON `p`.`t`",
            "GRANT SELECT ON `p`.`t` TO",
            "GRANT SELECT ON `p TO `ai`@`%`",
            "DENY SELECT ON *.* TO x",
        ] {
            assert!(classify(line).is_err(), "{line:?}");
        }
        for line in [
            format!("GRANT USAGE ON *.* TO `ai`@`%` IDENTIFIED BY PASSWORD '{HASH}'"),
            format!("GRANT FROB ON *.* TO `ai`@`%` IDENTIFIED BY PASSWORD '{HASH}'"),
            format!("GARBLED '{HASH}'"),
            format!(
                "GRANT EXECUTE ON FUNCTION `p`.`f` TO `ai`@`%` IDENTIFIED BY PASSWORD '{HASH}'"
            ),
        ] {
            let shown = format!("{:?}", classify(&line));
            assert!(!shown.contains("3A9B8D"), "{shown}");
        }
        // A routine target keeps its kind, database and name, and nothing of the grantee.
        let shown = format!(
            "{:?}",
            classify("GRANT EXECUTE ON PROCEDURE `p`.`peek` TO `granteex`@`hostx`")
        );
        assert!(
            !shown.contains("granteex") && !shown.contains("hostx"),
            "{shown}"
        );
    }

    #[test]
    fn grant_patterns_match_the_system_databases_as_the_server_would() {
        for p in [
            "mysql",
            "MYSQL",
            "performance_schema",
            "sys",
            "%",
            "s%",
            "my_ql",
            "perf%",
            "_ys",
            "%schema",
        ] {
            assert!(reaches_system_database(p), "{p}");
        }
        for p in [
            "shop",
            "my\\_ql",
            "mysqlx",
            "sys_",
            "sy\\%",
            "information_schema",
        ] {
            assert!(!reaches_system_database(p), "{p}");
        }
    }

    #[test]
    fn only_usage_and_show_databases_pass_at_the_server_level() {
        assert_eq!(
            server_privilege(&GrantLine::Global(vec![
                Known("USAGE"),
                Known("SHOW DATABASES")
            ])),
            None
        );
        assert_eq!(
            server_privilege(&GrantLine::Global(vec![Known("USAGE"), Known("FILE")])),
            Some((Known("FILE"), true))
        );
        assert_eq!(
            server_privilege(&GrantLine::Global(vec![Unknown])),
            Some((Unknown, true))
        );
        assert_eq!(
            server_privilege(&GrantLine::Global(vec![Known("INSERT"), Known("EXECUTE")])),
            Some((Known("INSERT"), true))
        );
        assert_eq!(
            server_privilege(&obj("%", &[Known("SELECT")])),
            Some((Known("SELECT"), false))
        );
        assert_eq!(
            server_privilege(&obj("sys", &[Known("EXECUTE")])),
            Some((Known("EXECUTE"), false))
        );
        assert_eq!(
            server_privilege(&obj("shop", &[Known("ALL PRIVILEGES")])),
            None
        );
        assert_eq!(server_privilege(&GrantLine::Ignored), None);
    }
}
