//! The MySQL check on each matrix server (DBENTO_MYSQL_<v>_URL, DBENTO_MARIADB_<v>_URL);
//! with none set, the shared 8.4 and 11.4 servers.
use crate::support::ai_my::AiMy;
use dbento_core::AiAccessError as E;
use dbento_testkit::{MyFlavor, my_matrix};

#[tokio::test(flavor = "multi_thread")]
async fn every_version_passes_many_harmless_grant_shapes_and_fails_a_global_one() {
    for (label, db) in my_matrix().await {
        eprintln!("matrix: {label}");
        let fx = AiMy::on(db).await;
        let (a, b) = (fx.db.role("ma").await, fx.db.role("mb").await);
        fx.admin(&format!(
            "CREATE TABLE {{db}}.u(x INT, y INT); CREATE PROCEDURE {{db}}.inv() SQL SECURITY INVOKER SELECT 1;
             GRANT SELECT, INSERT ON {{db}}.u TO {{ai}} WITH GRANT OPTION; GRANT SELECT (x), UPDATE (y) ON {{db}}.u TO {a};
             GRANT EXECUTE ON PROCEDURE {{db}}.inv TO {{ai}}; GRANT SHOW DATABASES ON *.* TO {{ai}};
             GRANT {a} TO {b}; GRANT {a} TO {{ai}}; GRANT {b} TO {{ai}}"
        ))
        .await;
        fx.check(&["t.email"])
            .await
            .unwrap_or_else(|e| panic!("{label}: {e}"));
        fx.admin("GRANT FILE ON *.* TO {ai}").await;
        let err = fx.check(&["t.email"]).await.unwrap_err();
        assert!(matches!(&err, E::ServerPrivilege { .. }), "{label}: {err}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn every_version_fails_a_definer_view_and_mysql_9_a_duality_view() {
    for (label, db) in my_matrix().await {
        let fx = AiMy::on(db).await;
        fx.admin("CREATE TABLE {db}.u(x INT); CREATE VIEW {db}.vu AS SELECT x FROM {db}.u; GRANT SELECT ON {db}.vu TO {ai}").await;
        assert!(
            matches!(fx.check(&["t.email"]).await, Err(E::View { .. })),
            "{label}"
        );
        let version = fx.db.scalar("SELECT VERSION()").await.unwrap_or_default();
        if fx.db.flavor() == MyFlavor::Mysql && version.starts_with("9.") {
            fx.admin("REVOKE SELECT ON {db}.vu FROM {ai}; CREATE JSON DUALITY VIEW {db}.dv AS SELECT JSON_DUALITY_OBJECT('_id': id, 'email': email) FROM {db}.t; GRANT SELECT ON {db}.dv TO {ai}").await;
            let err = fx.check(&["t.email"]).await.unwrap_err();
            assert!(
                matches!(&err, E::View { view, .. } if view.ends_with(".`dv`")),
                "{label}: {err}"
            );
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_unexecutable_definer_routine_is_reported_either_way() {
    for (label, db) in my_matrix().await {
        let fx = AiMy::on(db).await;
        fx.admin(
            "CREATE PROCEDURE {db}.hidden_one() SQL SECURITY DEFINER SELECT email FROM {db}.t",
        )
        .await;
        match fx.check(&["t.email"]).await {
            Ok(()) => eprintln!("routines: {label} does not list it"),
            Err(E::Routine { .. }) => eprintln!("routines: {label} lists it"),
            Err(e) => panic!("{label}: {e}"),
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn every_version_fails_a_definer_routine_granted_through_a_role() {
    for (label, db) in my_matrix().await {
        let fx = AiMy::on(db).await;
        let r = fx.db.role("rr").await;
        // MySQL hides a routine granted only through a role from ROUTINES, so even an INVOKER
        // one fails there; MariaDB lists it, so only the DEFINER one fails.
        fx.admin(&format!(
            "CREATE PROCEDURE {{db}}.peek() SQL SECURITY DEFINER SELECT email FROM {{db}}.t;
             CREATE PROCEDURE {{db}}.inv() SQL SECURITY INVOKER SELECT 1;
             GRANT EXECUTE ON PROCEDURE {{db}}.inv TO {r}; GRANT {r} TO {{ai}}"
        ))
        .await;
        let invoker = fx.check(&["t.email"]).await;
        match fx.db.flavor() {
            MyFlavor::Mysql => assert!(
                matches!(&invoker, Err(E::Routine { .. })),
                "{label}: invoker through a role: {invoker:?}"
            ),
            MyFlavor::Mariadb => {
                invoker.unwrap_or_else(|e| panic!("{label}: invoker through a role: {e}"))
            }
        }
        fx.admin(&format!("GRANT EXECUTE ON PROCEDURE {{db}}.peek TO {r}"))
            .await;
        let err = fx.check(&["t.email"]).await.unwrap_err();
        assert!(
            matches!(&err, E::Routine { remedy, .. } if remedy.starts_with("REVOKE EXECUTE ON PROCEDURE")),
            "{label}: definer through a role: {err}"
        );
    }
}
