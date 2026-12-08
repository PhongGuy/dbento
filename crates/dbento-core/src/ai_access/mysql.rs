//! The MySQL and MariaDB hidden-column check: typed findings, the verdict that ranks them,
//! the remedies they name, and the session checks around the role walk.

use crate::ai_access::AiAccessError;
use crate::ai_access::my_grants::Privilege;
use crate::introspect::quote_ident;
use crate::workspace::{Engine, HiddenColumn};
use crate::{Flavor, ServerInfo};

/// One finding in one role state; `column` indexes `ai.hidden`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum MyFinding {
    Missing {
        column: usize,
    },
    Unseen {
        column: usize,
    },
    Server {
        privilege: Privilege,
        global: bool,
    },
    Handler {
        column: usize,
    },
    Column {
        column: usize,
    },
    View {
        schema: String,
        name: String,
    },
    /// `kind`: "PROCEDURE", "FUNCTION", "PACKAGE" or "PACKAGE BODY".
    Routine {
        schema: String,
        name: String,
        kind: &'static str,
    },
    Histogram {
        column: usize,
    },
    Generated {
        column: usize,
        name: String,
    },
}

impl MyFinding {
    /// The verdict's sort key: rank, `ai.hidden` index (0 for state-wide findings), kind
    /// (unseen before missing on one column), then the object's `schema.name`.
    fn key(&self) -> (u8, usize, u8, String) {
        match self {
            MyFinding::Unseen { column } => (0, *column, 0, String::new()),
            MyFinding::Missing { column } => (0, *column, 1, String::new()),
            MyFinding::Server { .. } => (1, 0, 0, String::new()),
            MyFinding::Handler { column } => (2, *column, 0, String::new()),
            MyFinding::Column { column } => (3, *column, 0, String::new()),
            MyFinding::View { schema, name } => (4, 0, 0, format!("{schema}.{name}")),
            MyFinding::Routine { schema, name, .. } => (5, 0, 0, format!("{schema}.{name}")),
            MyFinding::Histogram { column } => (6, *column, 0, String::new()),
            MyFinding::Generated { column, .. } => (7, *column, 0, String::new()),
        }
    }
}

/// The worst finding of one state, ranked by [`MyFinding::key`]. `account` is CURRENT_USER()
/// (`user@host`); `role` the MariaDB role this state set.
pub(crate) fn verdict(
    findings: Vec<MyFinding>,
    hidden: &[HiddenColumn],
    account: &str,
    role: Option<&str>,
) -> Option<AiAccessError> {
    let worst = findings.into_iter().min_by(|a, b| a.key().cmp(&b.key()))?;
    let login = account_sql(account);
    // A role state names the bare role and revokes from it; otherwise the login itself.
    let (holder, who) = match role {
        Some(r) => (r.to_owned(), quote_ident(Engine::Mysql, r)),
        None => (account.to_owned(), login.clone()),
    };
    // A privilege held only through the role is closed by taking the role away.
    let drop_role = role.map(|r| format!("REVOKE {} FROM {login}", quote_ident(Engine::Mysql, r)));
    // State-wide findings name the first hidden column; an index the check did not take from
    // `ai.hidden` refuses rather than guesses.
    let at = |i: usize| hidden.get(i);
    let Some(first) = at(0) else {
        return Some(failed("no hidden column to report"));
    };
    let index = match &worst {
        MyFinding::Missing { column }
        | MyFinding::Unseen { column }
        | MyFinding::Handler { column }
        | MyFinding::Column { column }
        | MyFinding::Histogram { column }
        | MyFinding::Generated { column, .. } => *column,
        MyFinding::Server { .. } | MyFinding::View { .. } | MyFinding::Routine { .. } => 0,
    };
    let Some(h) = at(index) else {
        return Some(failed("a finding names a column outside `ai.hidden`"));
    };
    let column = h.to_string();
    let database = h.schema().unwrap_or_default();
    let table = format!(
        "{}.{}",
        quote_ident(Engine::Mysql, database),
        quote_ident(Engine::Mysql, h.table())
    );
    let c = quote_ident(Engine::Mysql, h.column());
    let object = |schema: &str, name: &str| {
        format!(
            "{}.{}",
            quote_ident(Engine::Mysql, schema),
            quote_ident(Engine::Mysql, name)
        )
    };
    Some(match worst {
        MyFinding::Missing { .. } => AiAccessError::MissingColumn { column },
        MyFinding::Unseen { .. } => AiAccessError::UnseenColumn {
            column,
            remedy: format!(
                "GRANT REFERENCES ({c}) ON {table} TO {login}, or fix the name in `ai.hidden`"
            ),
        },
        MyFinding::Server { privilege, global } => {
            let remedy = match (global, &privilege) {
                (true, Privilege::Known(p)) => format!(
                    "REVOKE {p} ON *.* FROM {who}; grant data privileges per database or table instead"
                ),
                (true, Privilege::Unknown) => format!(
                    "revoke every global privilege except USAGE and SHOW DATABASES from {who}"
                ),
                (false, Privilege::Known(_) | Privilege::Unknown) => format!(
                    "revoke every grant to {who} on the mysql, performance_schema and sys databases, wildcard database grants that match them included"
                ),
            };
            AiAccessError::ServerPrivilege {
                column: first.to_string(),
                role: holder,
                privilege: match privilege {
                    Privilege::Known(p) => p.to_owned(),
                    Privilege::Unknown => "an unrecognised privilege".to_owned(),
                },
                remedy,
            }
        }
        MyFinding::Handler { .. } => AiAccessError::HandlerRead {
            column,
            role: holder,
            remedy: drop_role.unwrap_or_else(|| {
                format!(
                    "REVOKE SELECT ON {table} FROM {who}, then GRANT REFERENCES ({c}) ON {table} TO {who}; on MariaDB the AI login may select no column of a table that holds a hidden one"
                )
            }),
            table,
        },
        MyFinding::Column { .. } => AiAccessError::ColumnPrivilege {
            column,
            role: holder,
            remedy: drop_role.unwrap_or_else(|| {
                format!(
                    "REVOKE SELECT ON {table} FROM {who}, then GRANT SELECT (the visible columns), REFERENCES ({c}) ON {table} TO {who}"
                )
            }),
            table,
        },
        MyFinding::View { schema, name } => {
            let view = object(&schema, &name);
            AiAccessError::View {
                column: first.to_string(),
                role: holder,
                remedy: format!(
                    "recreate {view} with SQL SECURITY INVOKER, or REVOKE SELECT ON {view} FROM {who}"
                ),
                view,
            }
        }
        MyFinding::Routine { schema, name, kind } => {
            let routine = object(&schema, &name);
            AiAccessError::Routine {
                column: first.to_string(),
                role: holder,
                remedy: format!(
                    "REVOKE EXECUTE ON {kind} {routine} FROM {who}, or ALTER {kind} {routine} SQL SECURITY INVOKER"
                ),
                routine,
            }
        }
        MyFinding::Histogram { .. } => AiAccessError::Histogram {
            column,
            remedy: format!("ANALYZE TABLE {table} DROP HISTOGRAM ON {c}"),
            table,
        },
        MyFinding::Generated { name, .. } => {
            let generated =
                HiddenColumn::new(None, Some(database.to_owned()), h.table(), name).to_string();
            AiAccessError::GeneratedColumn {
                column,
                remedy: format!(
                    "add `{generated}` to `ai.hidden` and revoke its SELECT from {who}"
                ),
                generated,
            }
        }
    })
}

/// Rule 0: MySQL before 8.0.13, or CURRENT_USER()'s user part (before its last `@`) not `ai_user`.
pub(crate) fn rule_zero(
    server: ServerInfo,
    current_user: &str,
    ai_user: &str,
) -> Result<(), AiAccessError> {
    // Older MySQL lacks the role and histogram catalogs the check reads, so it cannot judge them.
    if server.flavor == Flavor::Mysql && server.version < (8, 0, 13) {
        let (major, minor, patch) = server.version;
        return Err(failed(&format!(
            "MySQL {major}.{minor}.{patch} is older than 8.0.13, which the check needs"
        )));
    }
    match current_user.rsplit_once('@') {
        Some((user, _)) if user == ai_user => Ok(()),
        Some(_) | None => Err(failed(&format!(
            "the server matched this login to account {current_user}, not the `ai.user` login"
        ))),
    }
}

/// The statement restoring what CURRENT_ROLE() read before the check (None = SQL NULL).
pub(crate) fn restore_sql(flavor: Flavor, recorded: Option<&str>) -> String {
    match recorded {
        None | Some("NONE") => "SET ROLE NONE".to_owned(),
        // MySQL's CURRENT_ROLE() is already a quoted `role`@`host` list; MariaDB's is one bare name.
        Some(roles) if flavor == Flavor::Mysql => format!("SET ROLE {roles}"),
        Some(role) => format!("SET ROLE {}", quote_ident(Engine::Mysql, role)),
    }
}

/// `'user'@'host'`, quotes doubled, from CURRENT_USER()'s `user@host`.
pub(crate) fn account_sql(current_user: &str) -> String {
    let quote = |s: &str| format!("'{}'", s.replace('\'', "''"));
    match current_user.rsplit_once('@') {
        Some((user, host)) => format!("{}@{}", quote(user), quote(host)),
        None => quote(current_user),
    }
}

fn failed(message: &str) -> AiAccessError {
    AiAccessError::CheckFailed {
        message: message.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::{MyFinding, account_sql, restore_sql, rule_zero, verdict};
    use crate::ai_access::AiAccessError;
    use crate::ai_access::my_grants::Privilege;
    use crate::workspace::{Engine, HiddenColumn};
    use crate::{Flavor, ServerInfo};

    const ME: &str = "dbento_ai@%";
    fn hidden() -> Vec<HiddenColumn> {
        ["shop.users.email", "shop.users.ssn"]
            .iter()
            .map(|n| HiddenColumn::parse(n, Engine::Mysql).unwrap())
            .collect()
    }
    fn one(f: MyFinding) -> AiAccessError {
        verdict(vec![f], &hidden(), ME, None).unwrap()
    }
    fn view() -> MyFinding {
        MyFinding::View {
            schema: "shop".into(),
            name: "v".into(),
        }
    }

    #[test]
    fn the_verdict_follows_the_rule_order() {
        // Worst last, so each pop removes the finding just reported.
        let mut left = vec![
            MyFinding::Generated {
                column: 0,
                name: "gv".into(),
            },
            MyFinding::Histogram { column: 0 },
            MyFinding::Routine {
                schema: "shop".into(),
                name: "peek".into(),
                kind: "PROCEDURE",
            },
            view(),
            MyFinding::Column { column: 0 },
            MyFinding::Handler { column: 0 },
            MyFinding::Server {
                privilege: Privilege::Known("FILE"),
                global: true,
            },
            MyFinding::Unseen { column: 1 },
        ];
        let order: [fn(&AiAccessError) -> bool; 8] = [
            |e| matches!(e, AiAccessError::UnseenColumn { .. }),
            |e| matches!(e, AiAccessError::ServerPrivilege { .. }),
            |e| matches!(e, AiAccessError::HandlerRead { .. }),
            |e| matches!(e, AiAccessError::ColumnPrivilege { .. }),
            |e| matches!(e, AiAccessError::View { .. }),
            |e| matches!(e, AiAccessError::Routine { .. }),
            |e| matches!(e, AiAccessError::Histogram { .. }),
            |e| matches!(e, AiAccessError::GeneratedColumn { .. }),
        ];
        for is in order {
            let e = verdict(left.clone(), &hidden(), ME, None).unwrap();
            assert!(is(&e), "{e}");
            left.pop();
        }
        assert_eq!(verdict(vec![], &hidden(), ME, None), None);
        assert_eq!(
            verdict(
                vec![
                    MyFinding::Unseen { column: 1 },
                    MyFinding::Missing { column: 0 }
                ],
                &hidden(),
                ME,
                None
            ),
            Some(AiAccessError::MissingColumn {
                column: "shop.users.email".into()
            })
        );
        // The same column found both ways reports as unseen, in either input order.
        for both in [
            vec![
                MyFinding::Missing { column: 0 },
                MyFinding::Unseen { column: 0 },
            ],
            vec![
                MyFinding::Unseen { column: 0 },
                MyFinding::Missing { column: 0 },
            ],
        ] {
            let e = verdict(both, &hidden(), ME, None).unwrap();
            assert!(
                matches!(&e, AiAccessError::UnseenColumn { column, .. } if column == "shop.users.email"),
                "{e}"
            );
        }
        // Equal rank and column: the object name decides.
        let routine = |name: &str| MyFinding::Routine {
            schema: "shop".into(),
            name: name.into(),
            kind: "FUNCTION",
        };
        let e = verdict(vec![routine("zz"), routine("aa")], &hidden(), ME, None).unwrap();
        assert!(
            matches!(&e, AiAccessError::Routine { routine, .. } if routine == "`shop`.`aa`"),
            "{e}"
        );
    }

    #[test]
    fn each_finding_names_the_column_and_its_fix() {
        let e = one(MyFinding::Unseen { column: 0 });
        assert!(e.to_string().contains("shop.users.email"), "{e}");
        assert_eq!(
            e.remedy(),
            Some(
                "GRANT REFERENCES (`email`) ON `shop`.`users` TO 'dbento_ai'@'%', or fix the name in `ai.hidden`"
            )
        );
        let e = one(MyFinding::Column { column: 1 });
        assert!(
            matches!(&e, AiAccessError::ColumnPrivilege { role, table, .. } if role == ME && table == "`shop`.`users`"),
            "{e}"
        );
        assert_eq!(
            e.remedy(),
            Some(
                "REVOKE SELECT ON `shop`.`users` FROM 'dbento_ai'@'%', then GRANT SELECT (the visible columns), REFERENCES (`ssn`) ON `shop`.`users` TO 'dbento_ai'@'%'"
            )
        );
        assert_eq!(
            one(MyFinding::Handler { column: 0 }).remedy(),
            Some(
                "REVOKE SELECT ON `shop`.`users` FROM 'dbento_ai'@'%', then GRANT REFERENCES (`email`) ON `shop`.`users` TO 'dbento_ai'@'%'; on MariaDB the AI login may select no column of a table that holds a hidden one"
            )
        );
        let e = one(MyFinding::Server {
            privilege: Privilege::Known("FILE"),
            global: true,
        });
        assert!(
            matches!(&e, AiAccessError::ServerPrivilege { privilege, .. } if privilege == "FILE"),
            "{e}"
        );
        assert_eq!(
            e.remedy(),
            Some(
                "REVOKE FILE ON *.* FROM 'dbento_ai'@'%'; grant data privileges per database or table instead"
            )
        );
        let e = one(MyFinding::Server {
            privilege: Privilege::Unknown,
            global: true,
        });
        assert!(
            matches!(&e, AiAccessError::ServerPrivilege { privilege, .. } if privilege == "an unrecognised privilege"),
            "{e}"
        );
        assert_eq!(
            e.remedy(),
            Some(
                "revoke every global privilege except USAGE and SHOW DATABASES from 'dbento_ai'@'%'"
            )
        );
        assert_eq!(
            one(MyFinding::Server {
                privilege: Privilege::Known("SELECT"),
                global: false
            })
            .remedy(),
            Some(
                "revoke every grant to 'dbento_ai'@'%' on the mysql, performance_schema and sys databases, wildcard database grants that match them included"
            )
        );
        let e = one(view());
        assert!(
            matches!(&e, AiAccessError::View { view, .. } if view == "`shop`.`v`"),
            "{e}"
        );
        assert_eq!(
            e.remedy(),
            Some(
                "recreate `shop`.`v` with SQL SECURITY INVOKER, or REVOKE SELECT ON `shop`.`v` FROM 'dbento_ai'@'%'"
            )
        );
        for kind in ["PROCEDURE", "FUNCTION"] {
            let e = one(MyFinding::Routine {
                schema: "shop".into(),
                name: "peek".into(),
                kind,
            });
            assert!(
                matches!(&e, AiAccessError::Routine { routine, .. } if routine == "`shop`.`peek`"),
                "{e}"
            );
            assert_eq!(
                e.remedy().unwrap(),
                format!(
                    "REVOKE EXECUTE ON {kind} `shop`.`peek` FROM 'dbento_ai'@'%', or ALTER {kind} `shop`.`peek` SQL SECURITY INVOKER"
                )
            );
        }
        let e = one(MyFinding::Histogram { column: 0 });
        assert!(
            matches!(&e, AiAccessError::Histogram { table, .. } if table == "`shop`.`users`"),
            "{e}"
        );
        assert_eq!(
            e.remedy(),
            Some("ANALYZE TABLE `shop`.`users` DROP HISTOGRAM ON `email`")
        );
        let e = one(MyFinding::Generated {
            column: 0,
            name: "gv".into(),
        });
        assert!(
            matches!(&e, AiAccessError::GeneratedColumn { generated, .. } if generated == "shop.users.gv"),
            "{e}"
        );
        assert_eq!(
            e.remedy(),
            Some("add `shop.users.gv` to `ai.hidden` and revoke its SELECT from 'dbento_ai'@'%'")
        );
    }

    #[test]
    fn a_mariadb_role_state_names_the_role() {
        let in_role = |f| verdict(vec![f], &hidden(), ME, Some("r_outer")).unwrap();
        let e = in_role(MyFinding::Handler { column: 0 });
        assert!(
            matches!(&e, AiAccessError::HandlerRead { role, .. } if role == "r_outer"),
            "{e}"
        );
        assert_eq!(e.remedy(), Some("REVOKE `r_outer` FROM 'dbento_ai'@'%'"));
        assert_eq!(
            in_role(MyFinding::Column { column: 0 }).remedy(),
            Some("REVOKE `r_outer` FROM 'dbento_ai'@'%'")
        );
        assert_eq!(
            in_role(view()).remedy(),
            Some(
                "recreate `shop`.`v` with SQL SECURITY INVOKER, or REVOKE SELECT ON `shop`.`v` FROM `r_outer`"
            )
        );
        assert_eq!(
            in_role(MyFinding::Server {
                privilege: Privilege::Known("FILE"),
                global: true
            })
            .remedy(),
            Some(
                "REVOKE FILE ON *.* FROM `r_outer`; grant data privileges per database or table instead"
            )
        );
    }

    #[test]
    fn rule_zero_refuses_old_mysql_and_any_other_account() {
        let my = |version| ServerInfo {
            flavor: Flavor::Mysql,
            version,
        };
        let maria = ServerInfo {
            flavor: Flavor::Mariadb,
            version: (10, 11, 19),
        };
        assert_eq!(rule_zero(my((8, 0, 13)), "ai@%", "ai"), Ok(()));
        assert_eq!(rule_zero(maria, "ai@10.0.%", "ai"), Ok(()));
        assert_eq!(rule_zero(my((8, 4, 13)), "a@b@%", "a@b"), Ok(()));
        for (server, user) in [
            (my((8, 0, 12)), "ai@%"),
            (my((5, 7, 44)), "ai@%"),
            (my((8, 4, 13)), "@%"),
            (maria, "@localhost"),
            (my((8, 4, 13)), "Ai@%"),
        ] {
            let e = rule_zero(server, user, "ai").unwrap_err();
            assert!(
                matches!(e, AiAccessError::CheckFailed { .. }),
                "{user}: {e}"
            );
        }
    }

    #[test]
    fn the_restore_puts_back_what_current_role_read() {
        assert_eq!(restore_sql(Flavor::Mysql, Some("NONE")), "SET ROLE NONE");
        assert_eq!(restore_sql(Flavor::Mysql, None), "SET ROLE NONE");
        assert_eq!(
            restore_sql(Flavor::Mysql, Some("`ra`@`%`,`rb`@`%`")),
            "SET ROLE `ra`@`%`,`rb`@`%`"
        );
        assert_eq!(restore_sql(Flavor::Mariadb, None), "SET ROLE NONE");
        assert_eq!(
            restore_sql(Flavor::Mariadb, Some("r_out`er")),
            "SET ROLE `r_out``er`"
        );
        assert_eq!(account_sql("o'brien@10.0.%"), "'o''brien'@'10.0.%'");
        assert_eq!(account_sql("a@b@%"), "'a@b'@'%'");
    }
}
