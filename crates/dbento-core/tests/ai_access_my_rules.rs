//! Each MySQL and MariaDB rule fails on its own fixture and the safe shapes pass.
use crate::support::ai_my::AiMy;
use crate::support::{Cell, run};
use dbento_core::{AiAccessError as E, Limits, SessionOptions, connect};
use dbento_testkit::MyFlavor::{self, Mariadb, Mysql};

struct Case {
    what: &'static str,
    on: &'static [MyFlavor],
    setup: &'static str,
    is: fn(&E) -> bool,
}

fn failing() -> Vec<Case> {
    let both: &'static [MyFlavor] = &[Mysql, Mariadb];
    let server = |e: &E| matches!(e, E::ServerPrivilege { .. });
    let view = |e: &E| matches!(e, E::View { .. });
    vec![
        Case {
            what: "FILE",
            on: both,
            setup: "GRANT FILE ON *.* TO {ai}",
            is: |e| matches!(e, E::ServerPrivilege { privilege, .. } if privilege == "FILE"),
        },
        Case {
            what: "PROCESS",
            on: both,
            setup: "GRANT PROCESS ON *.* TO {ai}",
            is: |e| matches!(e, E::ServerPrivilege { privilege, .. } if privilege == "PROCESS"),
        },
        Case {
            what: "SUPER",
            on: both,
            setup: "GRANT SUPER ON *.* TO {ai}",
            is: |e| matches!(e, E::ServerPrivilege { privilege, .. } if privilege == "SUPER"),
        },
        Case {
            what: "global INSERT, EXECUTE",
            on: both,
            setup: "GRANT INSERT, EXECUTE ON *.* TO {ai}",
            is: |e| matches!(e, E::ServerPrivilege { privilege, .. } if privilege == "INSERT"),
        },
        Case {
            what: "a wildcard database",
            on: both,
            setup: "GRANT SELECT ON `%`.* TO {ai}",
            is: server,
        },
        Case {
            what: "sys",
            on: both,
            setup: "GRANT SELECT ON `sys`.* TO {ai}",
            is: server,
        },
        Case {
            what: "mysql.user",
            on: both,
            setup: "GRANT SELECT ON mysql.user TO {ai}",
            is: server,
        },
        Case {
            what: "a column grant on MariaDB",
            on: &[Mariadb],
            setup: "GRANT SELECT (id) ON {db}.t TO {ai}",
            is: |e| matches!(e, E::HandlerRead { .. }),
        },
        Case {
            what: "a histogram",
            on: &[Mysql],
            setup: "ANALYZE TABLE {db}.t UPDATE HISTOGRAM ON email",
            is: |e| matches!(e, E::Histogram { remedy, .. } if remedy.ends_with("DROP HISTOGRAM ON `email`")),
        },
        Case {
            what: "a generated column",
            on: &[Mysql],
            setup: "ALTER TABLE {db}.t ADD COLUMN gv VARCHAR(60) AS (upper(email)); GRANT SELECT (gv) ON {db}.t TO {ai}",
            is: |e| matches!(e, E::GeneratedColumn { generated, .. } if generated.ends_with(".t.gv")),
        },
        Case {
            what: "a DEFINER view over the column",
            on: both,
            setup: "CREATE SQL SECURITY DEFINER VIEW {db}.v AS SELECT id, email FROM {db}.t; GRANT SELECT ON {db}.v TO {ai}",
            is: |e| matches!(e, E::View { view, .. } if view.ends_with(".`v`")),
        },
        Case {
            what: "a DEFINER view on another table",
            on: both,
            setup: "CREATE TABLE {db}.u(x INT); CREATE VIEW {db}.vu AS SELECT x FROM {db}.u; GRANT SELECT ON {db}.vu TO {ai}",
            is: view,
        },
        Case {
            what: "a nested view",
            on: both,
            setup: "CREATE VIEW {db}.v AS SELECT id, email FROM {db}.t; CREATE VIEW {db}.vn AS SELECT * FROM {db}.v; GRANT SELECT ON {db}.vn TO {ai}",
            is: view,
        },
        Case {
            what: "a join over a DEFINER view",
            on: both,
            setup: "CREATE TABLE {db}.t2(id INT, note VARCHAR(10)); INSERT INTO {db}.t2 VALUES (1, 'x'); CREATE SQL SECURITY DEFINER VIEW {db}.v AS SELECT id, email FROM {db}.t; CREATE SQL SECURITY DEFINER VIEW {db}.v2 AS SELECT t2.id, t2.note, v.email FROM {db}.t2 JOIN {db}.v v ON v.id = t2.id; GRANT SELECT, SHOW VIEW ON {db}.v2 TO {ai}; GRANT SELECT ON {db}.t2 TO {ai}",
            is: |e| matches!(e, E::View { view, .. } if view.ends_with(".`v2`")),
        },
        Case {
            what: "a DEFINER procedure",
            on: both,
            setup: "CREATE PROCEDURE {db}.peek() SQL SECURITY DEFINER SELECT email FROM {db}.t; GRANT EXECUTE ON PROCEDURE {db}.peek TO {ai}",
            is: |e| matches!(e, E::Routine { remedy, .. } if remedy.starts_with("REVOKE EXECUTE ON PROCEDURE")),
        },
        Case {
            what: "a DEFINER function",
            on: both,
            setup: "CREATE FUNCTION {db}.f(i INT) RETURNS VARCHAR(50) READS SQL DATA SQL SECURITY DEFINER RETURN (SELECT email FROM {db}.t WHERE id = i); GRANT EXECUTE ON FUNCTION {db}.f TO {ai}",
            is: |e| matches!(e, E::Routine { remedy, .. } if remedy.starts_with("REVOKE EXECUTE ON FUNCTION")),
        },
    ]
}

#[tokio::test(flavor = "multi_thread")]
async fn each_rule_fails_on_its_fixture() {
    for case in failing() {
        for &flavor in case.on {
            let fx = AiMy::new(flavor).await;
            fx.admin(case.setup).await;
            let err = fx
                .check(&["t.email"])
                .await
                .err()
                .unwrap_or_else(|| panic!("{} passed on {flavor:?}", case.what));
            assert!((case.is)(&err), "{} on {flavor:?}: {err}", case.what);
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn invoker_objects_and_a_hidden_generated_column_pass() {
    for flavor in [Mysql, Mariadb] {
        let fx = AiMy::new(flavor).await;
        fx.admin("CREATE SQL SECURITY INVOKER VIEW {db}.vi AS SELECT id FROM {db}.t; GRANT SELECT ON {db}.vi TO {ai}; CREATE PROCEDURE {db}.inv() SQL SECURITY INVOKER SELECT 1; GRANT EXECUTE ON PROCEDURE {db}.inv TO {ai}").await;
        fx.check(&["t.email"])
            .await
            .unwrap_or_else(|e| panic!("{flavor:?}: {e}"));
    }
    let fx = AiMy::new(Mysql).await;
    fx.admin("ALTER TABLE {db}.t ADD COLUMN gv VARCHAR(60) AS (upper(email)); GRANT REFERENCES (gv) ON {db}.t TO {ai}").await;
    fx.check(&["t.email", "t.gv"]).await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn roles_are_checked_in_each_state_and_mariadb_names_the_role() {
    for flavor in [Mysql, Mariadb] {
        let fx = AiMy::new(flavor).await;
        let r = fx.db.role("dbr").await;
        fx.admin(&format!(
            "GRANT SELECT ON {{db}}.* TO {r}; GRANT {r} TO {{ai}}"
        ))
        .await;
        let err = fx.check(&["t.email"]).await.unwrap_err();
        match flavor {
            Mysql => assert!(matches!(&err, E::ColumnPrivilege { .. }), "{err}"),
            Mariadb => assert!(
                matches!(&err, E::HandlerRead { role, .. } if *role == r.trim_matches('`')),
                "{err}"
            ),
        }
        let fx = AiMy::new(flavor).await;
        let (outer, inner) = (fx.db.role("out").await, fx.db.role("in").await);
        fx.admin(&format!(
            "GRANT FILE ON *.* TO {inner}; GRANT {inner} TO {outer}; GRANT {outer} TO {{ai}}"
        ))
        .await;
        let err = fx.check(&["t.email"]).await.unwrap_err();
        assert!(
            matches!(&err, E::ServerPrivilege { privilege, .. } if privilege == "FILE"),
            "{flavor:?}: {err}"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn mariadb_handler_reads_a_hidden_column_or_is_refused_and_its_hash_never_shows() {
    let fx = AiMy::new(Mariadb).await;
    let ws = fx.workspace(&fx.login, &["t.email"]);
    fx.admin("GRANT SELECT (id) ON {db}.t TO {ai}").await;
    let mut s = connect(
        &ws,
        ws.declared("my").unwrap(),
        Some(fx.secret()),
        SessionOptions::default(),
    )
    .await
    .unwrap();
    let ran = run(
        &mut s,
        "HANDLER t OPEN; HANDLER t READ FIRST; HANDLER t CLOSE",
        Limits::default(),
    )
    .await;
    // Older MariaDB releases let HANDLER read every column to a login holding SELECT on one,
    // which is why MariaDB hides whole tables; newer patch releases refuse the OPEN instead.
    // Either way the hidden value must come from HANDLER or not at all.
    let errors = |ran: &[Result<_, dbento_core::ExecuteError>]| {
        ran.iter()
            .map(|r| r.as_ref().err().map(ToString::to_string))
            .collect::<Vec<_>>()
    };
    match ran.as_slice() {
        [Ok(_), Ok(read), ..] => assert!(
            read.rows[0]
                .iter()
                .any(|c| matches!(c, Cell::Text(t) if t == "alice@x.com")),
            "an open HANDLER reads the hidden column"
        ),
        [Err(e)] => assert!(e.to_string().contains("(1142)"), "{:?}", errors(&ran)),
        _ => panic!("unexpected HANDLER results: {:?}", errors(&ran)),
    }
    s.close().await.unwrap();
    fx.admin("REVOKE SELECT (id) ON {db}.t FROM {ai}; GRANT FILE ON *.* TO {ai}")
        .await;
    let hash = fx
        .db
        .scalar(&format!("SELECT PASSWORD('{}')", fx.db.login_password()))
        .await
        .unwrap();
    let err = fx.check(&["t.email"]).await.unwrap_err();
    assert!(
        !err.to_string().contains(hash.trim_start_matches('*')),
        "{err}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn live_grant_lines_with_limits_admin_roles_and_default_roles_pass() {
    for flavor in [Mysql, Mariadb] {
        let fx = AiMy::new(flavor).await;
        let r = fx.db.role("lim").await;
        let default = match flavor {
            Mysql => format!("SET DEFAULT ROLE {r} TO {{ai}}"),
            Mariadb => format!("SET DEFAULT ROLE {r} FOR {{ai}}"),
        };
        fx.admin(&format!("ALTER USER {{ai}} WITH MAX_QUERIES_PER_HOUR 100 MAX_USER_CONNECTIONS 5; GRANT SHOW DATABASES ON *.* TO {{ai}}; GRANT {r} TO {{ai}} WITH ADMIN OPTION; {default}")).await;
        fx.check(&["t.email"])
            .await
            .unwrap_or_else(|e| panic!("{flavor:?}: {e}"));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn routines_granted_through_a_role_pass_only_when_seen_as_invoker() {
    let definer_proc = "CREATE PROCEDURE {db}.peek() SQL SECURITY DEFINER SELECT email FROM {db}.t";
    let definer_fn = "CREATE FUNCTION {db}.f(i INT) RETURNS VARCHAR(50) READS SQL DATA SQL SECURITY DEFINER RETURN (SELECT email FROM {db}.t WHERE id = i)";
    let invoker = "CREATE PROCEDURE {db}.inv() SQL SECURITY INVOKER SELECT 1";
    // MySQL leaves a routine granted only through a role out of ROUTINES, so the grant line
    // alone must fail it; MariaDB shows it, so an INVOKER one passes there.
    let cases: [(MyFlavor, &str, &str, Option<&str>); 4] = [
        (
            Mysql,
            definer_proc,
            "PROCEDURE {db}.peek",
            Some("PROCEDURE"),
        ),
        (Mysql, definer_fn, "FUNCTION {db}.f", Some("FUNCTION")),
        (Mysql, invoker, "PROCEDURE {db}.inv", Some("PROCEDURE")),
        (Mariadb, invoker, "PROCEDURE {db}.inv", None),
    ];
    for (flavor, create, object, fails_as) in cases {
        let fx = AiMy::new(flavor).await;
        let r = fx.db.role("rx").await;
        fx.admin(&format!(
            "{create}; GRANT EXECUTE ON {object} TO {r}; GRANT {r} TO {{ai}}"
        ))
        .await;
        let checked = fx.check(&["t.email"]).await;
        match fails_as {
            Some(kind) => {
                let err = checked
                    .err()
                    .unwrap_or_else(|| panic!("{object} through a role passed on {flavor:?}"));
                assert!(
                    matches!(&err, E::Routine { remedy, .. } if remedy.starts_with(&format!("REVOKE EXECUTE ON {kind}"))),
                    "{object} on {flavor:?}: {err}"
                );
            }
            None => checked.unwrap_or_else(|e| panic!("{object} on {flavor:?}: {e}")),
        }
    }
    let fx = AiMy::new(Mysql).await;
    fx.admin(&format!(
        "{invoker}; GRANT EXECUTE ON PROCEDURE {{db}}.inv TO {{ai}}"
    ))
    .await;
    fx.check(&["t.email"])
        .await
        .unwrap_or_else(|e| panic!("a directly granted INVOKER routine: {e}"));
}
