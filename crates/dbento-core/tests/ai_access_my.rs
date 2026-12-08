//! verify_ai_access on MySQL and MariaDB: the login, the rules and the role states.
use crate::support::ai_my::{AiMy, ai_options, cell, current_role, refused};
use dbento_core::{AiAccessError, SessionOptions, connect};
use dbento_testkit::MyFlavor;

const BOTH: [MyFlavor; 2] = [MyFlavor::Mysql, MyFlavor::Mariadb];

#[tokio::test(flavor = "multi_thread")]
async fn the_fixture_login_reads_only_what_its_flavor_grants() {
    for flavor in BOTH {
        let fx = AiMy::new(flavor).await;
        let ws = fx.workspace(&fx.login, &[]);
        let mut s = connect(
            &ws,
            ws.declared("my").unwrap(),
            Some(fx.secret()),
            SessionOptions::default(),
        )
        .await
        .unwrap();
        assert_eq!(
            cell(&mut s, "SELECT CURRENT_USER()").await,
            Some(fx.current_user()),
            "{flavor:?}"
        );
        assert!(
            refused(&mut s, "SELECT email FROM t")
                .await
                .contains("denied"),
            "{flavor:?}"
        );
        if flavor == MyFlavor::Mysql {
            assert_eq!(
                cell(&mut s, "SELECT name FROM t").await.as_deref(),
                Some("n1")
            );
        }
        assert_eq!(
            current_role(&mut s).await,
            if flavor == MyFlavor::Mysql {
                Some("NONE".to_owned())
            } else {
                None
            }
        );
        s.close().await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_ai_session_logs_in_as_the_ai_user_and_the_users_own_does_not() {
    for flavor in BOTH {
        let fx = AiMy::new(flavor).await;
        let ws = fx.workspace(fx.db.user(), &["t.email"]);
        let conn = ws.declared("my").unwrap();
        let mut s = connect(
            &ws,
            conn,
            Some(fx.main_secret()),
            ai_options(Some(fx.secret())),
        )
        .await
        .unwrap_or_else(|e| panic!("{flavor:?}: {e}"));
        assert_eq!(
            cell(&mut s, "SELECT CURRENT_USER()").await,
            Some(fx.current_user()),
            "{flavor:?}"
        );
        let e = refused(&mut s, "SELECT email FROM t").await;
        assert!(e.contains("denied"), "{flavor:?}: {e}");
        if flavor == MyFlavor::Mysql {
            assert_eq!(
                cell(&mut s, "SELECT CAST(count(*) AS CHAR) FROM t")
                    .await
                    .as_deref(),
                Some("1")
            );
        }
        s.close().await.unwrap();
        let mut own = connect(&ws, conn, Some(fx.main_secret()), SessionOptions::default())
            .await
            .unwrap();
        assert_eq!(
            cell(&mut own, "SELECT email FROM t").await.as_deref(),
            Some("alice@x.com")
        );
        own.close().await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_flavors_grants_with_the_marker_pass_and_the_column_name_ignores_case() {
    for flavor in BOTH {
        let fx = AiMy::new(flavor).await;
        fx.check(&["t.email"])
            .await
            .unwrap_or_else(|e| panic!("{flavor:?}: {e}"));
        fx.check(&["t.EMAIL"])
            .await
            .unwrap_or_else(|e| panic!("{flavor:?}: {e}"));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_typo_in_any_part_or_a_missing_marker_is_unseen() {
    for flavor in BOTH {
        let fx = AiMy::new(flavor).await;
        let db = fx.db.database().to_owned();
        for name in [
            format!("{db}.t.emial"),
            format!("{db}.nosuch.email"),
            "nosuch_db.t.email".to_owned(),
            format!("{}.t.email", db.to_uppercase()),
            format!("{db}.T.email"),
        ] {
            let err = fx
                .check_names(std::slice::from_ref(&name))
                .await
                .unwrap_err();
            assert!(
                matches!(&err, AiAccessError::UnseenColumn { column, .. } if *column == name),
                "{flavor:?} {name}: {err}"
            );
        }
        // MariaDB keeps a second marker so the login still has a grant on the database and
        // can connect; MySQL keeps its SELECT (id, name).
        if flavor == MyFlavor::Mariadb {
            fx.admin("GRANT REFERENCES (id) ON {db}.t TO {ai}").await;
        }
        fx.admin("REVOKE REFERENCES (email) ON {db}.t FROM {ai}")
            .await;
        let err = fx.check(&["t.email"]).await.unwrap_err();
        assert!(
            matches!(&err, AiAccessError::UnseenColumn { .. }),
            "{flavor:?}: {err}"
        );
        assert!(
            err.to_string().contains("GRANT REFERENCES (`email`)"),
            "{flavor:?}: {err}"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_mariadb_login_without_its_only_marker_cannot_connect() {
    let fx = AiMy::new(MyFlavor::Mariadb).await;
    fx.admin("REVOKE REFERENCES (email) ON {db}.t FROM {ai}")
        .await;
    let ws = fx.workspace(fx.db.user(), &["t.email"]);
    let conn = ws.declared("my").unwrap();
    match connect(
        &ws,
        conn,
        Some(fx.main_secret()),
        ai_options(Some(fx.secret())),
    )
    .await
    {
        Ok(s) => {
            s.close().await.unwrap();
            panic!("connected with no grant left on the database");
        }
        Err(e) => assert!(e.to_string().contains("denied"), "{e}"),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_column_or_table_grant_fails_on_mysql() {
    for grant in [
        "GRANT SELECT (email) ON {db}.t TO {ai}",
        "GRANT SELECT ON {db}.t TO {ai}",
    ] {
        let fx = AiMy::new(MyFlavor::Mysql).await;
        fx.admin(grant).await;
        let err = fx.check(&["t.email"]).await.unwrap_err();
        assert!(
            matches!(&err, AiAccessError::ColumnPrivilege { role, .. } if *role == fx.current_user()),
            "{grant}: {err}"
        );
        assert!(
            err.to_string().contains(&format!(
                "REVOKE SELECT ON `{}`.`t` FROM `{}`@`%`",
                fx.db.database(),
                fx.login
            )),
            "{err}"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_non_default_mysql_role_that_reads_the_column_fails_and_the_role_is_put_back() {
    let fx = AiMy::new(MyFlavor::Mysql).await;
    let r = fx.db.role("read").await;
    fx.admin(&format!(
        "GRANT SELECT ON {{db}}.t TO {r}; GRANT {r} TO {{ai}}"
    ))
    .await;
    let (mut s, checked) = fx.checked(&fx.names(&["t.email"])).await;
    assert!(
        matches!(checked, Err(AiAccessError::ColumnPrivilege { .. })),
        "{checked:?}"
    );
    assert_eq!(current_role(&mut s).await.as_deref(), Some("NONE"));
    s.close().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn the_check_leaves_the_session_on_its_default_role() {
    for flavor in BOTH {
        let fx = AiMy::new(flavor).await;
        let (on, off) = (fx.db.role("on").await, fx.db.role("off").await);
        fx.admin(&format!("CREATE TABLE {{db}}.u(x INT); GRANT SELECT ON {{db}}.u TO {on}; GRANT SELECT ON {{db}}.u TO {off}; GRANT {on} TO {{ai}}; GRANT {off} TO {{ai}}")).await;
        fx.admin(&match flavor {
            MyFlavor::Mysql => format!("SET DEFAULT ROLE {on} TO {{ai}}"),
            MyFlavor::Mariadb => format!("SET DEFAULT ROLE {on} FOR {{ai}}"),
        })
        .await;
        let ws = fx.workspace(fx.db.user(), &["t.email"]);
        let mut s = connect(
            &ws,
            ws.declared("my").unwrap(),
            Some(fx.main_secret()),
            ai_options(Some(fx.secret())),
        )
        .await
        .unwrap_or_else(|e| panic!("{flavor:?}: {e}"));
        let want = match flavor {
            MyFlavor::Mysql => on.clone(),
            MyFlavor::Mariadb => on.trim_matches('`').to_owned(),
        };
        assert_eq!(current_role(&mut s).await, Some(want), "{flavor:?}");
        assert!(!s.settings_changed(), "{flavor:?}");
        s.close().await.unwrap();
    }
}
