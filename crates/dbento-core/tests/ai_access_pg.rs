//! verify_ai_access on Postgres: every way the login reaches a hidden column fails the check.
use crate::support::ai_pg::AiPg;
use dbento_core::AiAccessError;

const EMAIL: &[&str] = &["public.t.email"];

#[tokio::test]
async fn test_roles_go_with_their_database() {
    let db = dbento_testkit::pg_db().await;
    let other = dbento_testkit::pg_db().await;
    let role = db.role("gone", "NOLOGIN").await;
    db.admin()
        .await
        .batch_execute(&format!(
            "CREATE TABLE x(a int); GRANT SELECT ON x TO \"{role}\""
        ))
        .await
        .unwrap();
    drop(db);
    let left = other
        .scalar(&format!(
            "SELECT count(*) FROM pg_roles WHERE rolname = '{role}'"
        ))
        .await;
    assert_eq!(left.as_deref(), Some("0"));
}

#[tokio::test]
async fn a_login_with_only_the_visible_columns_passes() {
    AiPg::new().await.check(EMAIL).await.unwrap();
}

#[tokio::test]
async fn a_missing_table_or_column_fails() {
    let fx = AiPg::new().await;
    for name in ["public.t.nope", "public.nope.email", "other.t.email"] {
        let err = fx.check(&[name]).await.unwrap_err();
        assert!(
            matches!(&err, AiAccessError::MissingColumn { column } if column == name),
            "{err}"
        );
    }
}

#[tokio::test]
async fn a_name_that_is_not_a_table_fails() {
    let fx = AiPg::new().await;
    fx.admin("CREATE VIEW v AS SELECT id, email FROM t; CREATE MATERIALIZED VIEW mv AS SELECT email FROM t")
        .await;
    for (name, object) in [
        ("public.v.email", "public.v"),
        ("public.mv.email", "public.mv"),
    ] {
        let err = fx.check(&[name]).await.unwrap_err();
        assert!(
            matches!(&err, AiAccessError::NotATable { object: o, .. } if o == object),
            "{name}: {err}"
        );
    }
}

#[tokio::test]
async fn a_table_grant_with_the_column_revoked_still_fails() {
    let fx = AiPg::new().await;
    fx.admin("GRANT SELECT ON t TO {ai}; REVOKE SELECT (email) ON t FROM {ai}")
        .await;
    let err = fx.check(EMAIL).await.unwrap_err();
    assert!(
        matches!(&err, AiAccessError::ColumnPrivilege { role, table, .. } if *role == fx.login && table == "t"),
        "{err}"
    );
    assert!(err.to_string().contains("REVOKE SELECT ON t FROM"), "{err}");
}

#[tokio::test]
async fn a_public_column_grant_fails() {
    let fx = AiPg::new().await;
    fx.admin("GRANT SELECT (email) ON t TO PUBLIC").await;
    let err = fx.check(EMAIL).await.unwrap_err();
    assert!(
        matches!(err, AiAccessError::ColumnPrivilege { .. }),
        "{err}"
    );
}

#[tokio::test]
async fn pg_read_all_data_fails_naming_it() {
    let fx = AiPg::new().await;
    fx.admin("GRANT pg_read_all_data TO {ai}").await;
    let err = fx.check(EMAIL).await.unwrap_err();
    assert!(
        matches!(&err, AiAccessError::ColumnPrivilege { role, .. } if role == "pg_read_all_data"),
        "{err}"
    );
}

#[tokio::test]
async fn a_noinherit_login_that_can_set_role_to_a_reader_fails() {
    let fx = AiPg::new().await;
    let reader = fx.db.role("reader", "NOLOGIN").await;
    fx.admin(&format!(
        "ALTER ROLE {{ai}} NOINHERIT; GRANT SELECT ON t TO \"{reader}\"; GRANT \"{reader}\" TO {{ai}}"
    ))
    .await;
    let err = fx.check(EMAIL).await.unwrap_err();
    assert!(
        matches!(&err, AiAccessError::ColumnPrivilege { role, .. } if *role == reader),
        "{err}"
    );
}

#[tokio::test]
async fn membership_without_inherit_or_set_passes_but_admin_option_fails() {
    let fx = AiPg::new().await;
    if fx.version().await < 160000 {
        return; // WITH INHERIT/SET options exist from Postgres 16
    }
    let reader = fx.db.role("reader", "NOLOGIN").await;
    fx.admin(&format!(
        "GRANT SELECT ON t TO \"{reader}\"; GRANT \"{reader}\" TO {{ai}} WITH INHERIT FALSE, SET FALSE"
    ))
    .await;
    fx.check(EMAIL).await.unwrap();
    fx.admin(&format!(
        "REVOKE \"{reader}\" FROM {{ai}}; GRANT \"{reader}\" TO {{ai}} WITH ADMIN OPTION, INHERIT FALSE, SET FALSE"
    ))
    .await;
    let err = fx.check(EMAIL).await.unwrap_err();
    assert!(
        matches!(&err, AiAccessError::ColumnPrivilege { role, .. } if *role == reader),
        "{err}"
    );
}

#[tokio::test]
async fn a_superuser_login_fails() {
    let fx = AiPg::new().await;
    fx.admin("ALTER ROLE {ai} SUPERUSER").await;
    let err = fx.check(EMAIL).await.unwrap_err();
    assert!(
        matches!(&err, AiAccessError::Superuser { role, .. } if *role == fx.login),
        "{err}"
    );
}

#[tokio::test]
async fn owner_rights_views_fail() {
    for setup in [
        "CREATE VIEW v AS SELECT id, email FROM t; GRANT SELECT ON v TO {ai}",
        "CREATE VIEW v AS SELECT row_to_json(t) AS j FROM t; GRANT SELECT ON v TO {ai}",
        "CREATE VIEW v1 AS SELECT id, email FROM t; CREATE VIEW v AS SELECT id FROM v1 WHERE email LIKE 'a%'; GRANT SELECT ON v TO {ai}",
        "CREATE VIEW v AS SELECT id FROM t; GRANT SELECT (id) ON v TO {ai}",
        "CREATE MATERIALIZED VIEW v AS SELECT email FROM t; GRANT SELECT ON v TO {ai}",
    ] {
        let fx = AiPg::new().await;
        fx.admin(setup).await;
        let err = fx.check(EMAIL).await.unwrap_err();
        assert!(
            matches!(&err, AiAccessError::View { view, .. } if view == "v"),
            "{setup}: {err}"
        );
    }
}

#[tokio::test]
async fn a_security_invoker_view_passes() {
    let fx = AiPg::new().await;
    if fx.version().await < 150000 {
        return; // security_invoker exists from Postgres 15
    }
    fx.admin("CREATE VIEW vi WITH (security_invoker = on) AS SELECT id, email FROM t; GRANT SELECT ON vi TO {ai}")
        .await;
    fx.check(EMAIL).await.unwrap();
}

#[tokio::test]
async fn a_security_definer_function_fails_until_execute_is_revoked() {
    let fx = AiPg::new().await;
    fx.admin(
        "CREATE FUNCTION peek(i int) RETURNS text LANGUAGE plpgsql SECURITY DEFINER \
         AS $$BEGIN RETURN (SELECT email FROM t WHERE id = i); END$$",
    )
    .await;
    let err = fx.check(EMAIL).await.unwrap_err();
    assert!(
        matches!(&err, AiAccessError::Routine { routine, .. } if routine == "peek(integer)"),
        "{err}"
    );
    fx.admin("REVOKE EXECUTE ON FUNCTION peek(integer) FROM PUBLIC")
        .await;
    fx.check(EMAIL).await.unwrap();
}

#[tokio::test]
async fn a_partition_or_parent_with_its_own_grant_fails() {
    let fx = AiPg::new().await;
    fx.admin(
        "CREATE TABLE p (id int, email text) PARTITION BY RANGE (id);
         CREATE TABLE p1 PARTITION OF p FOR VALUES FROM (0) TO (100);
         GRANT SELECT (id) ON p TO {ai}; GRANT SELECT ON p1 TO {ai}",
    )
    .await;
    let err = fx.check(&["public.p.email"]).await.unwrap_err();
    assert!(
        matches!(&err, AiAccessError::ColumnPrivilege { table, .. } if table == "p1"),
        "{err}"
    );
    fx.admin("REVOKE SELECT ON p1 FROM {ai}; GRANT SELECT ON p TO {ai}")
        .await;
    let err = fx.check(&["public.p1.email"]).await.unwrap_err();
    assert!(
        matches!(&err, AiAccessError::ColumnPrivilege { table, .. } if table == "p"),
        "{err}"
    );
}

#[tokio::test]
async fn quoted_names_and_four_part_names() {
    let fx = AiPg::new().await;
    fx.admin(r#"CREATE TABLE "My.T" ("E.mail" text, x int); GRANT SELECT (x) ON "My.T" TO {ai}"#)
        .await;
    fx.check(&[r#"public."My.T"."E.mail""#]).await.unwrap();
    fx.admin(r#"GRANT SELECT ON "My.T" TO {ai}"#).await;
    let err = fx.check(&[r#"public."My.T"."E.mail""#]).await.unwrap_err();
    assert!(
        matches!(&err, AiAccessError::ColumnPrivilege { table, .. } if table == "\"My.T\""),
        "{err}"
    );
    // A four-part name applies only in its own database.
    fx.admin("GRANT SELECT ON t TO {ai}").await;
    fx.check(&["elsewhere.public.t.email"]).await.unwrap();
    let here = format!("{}.public.t.email", fx.db.database());
    assert!(fx.check(&[here.as_str()]).await.is_err());
}

#[tokio::test]
async fn a_catalog_the_login_cannot_read_refuses_the_session() {
    let fx = AiPg::new().await;
    fx.admin("REVOKE SELECT ON pg_catalog.pg_proc FROM PUBLIC")
        .await;
    let err = fx.check(EMAIL).await.unwrap_err();
    assert!(matches!(err, AiAccessError::CheckFailed { .. }), "{err}");
}

#[tokio::test]
async fn every_matrix_server_runs_the_check_for_its_version() {
    for (label, db) in dbento_testkit::matrix().await {
        let fx = AiPg::on(db).await;
        fx.check(EMAIL)
            .await
            .unwrap_or_else(|e| panic!("{label}: {e}"));
        let reader = fx.db.role("reader", "NOLOGIN").await;
        fx.admin(&format!(
            "ALTER ROLE {{ai}} NOINHERIT; GRANT SELECT ON t TO \"{reader}\"; GRANT \"{reader}\" TO {{ai}}"
        ))
        .await;
        let err = fx.check(EMAIL).await.unwrap_err();
        assert!(
            matches!(&err, AiAccessError::ColumnPrivilege { role, .. } if *role == reader),
            "{label}: {err}"
        );
        // The pre-16 grant form: before 16 it is caught through ADMIN OPTION; on 16+ the grant
        // also carries SET TRUE, so it is caught through SET (ADMIN alone is tested separately).
        fx.admin(&format!(
            "REVOKE \"{reader}\" FROM {{ai}}; GRANT \"{reader}\" TO {{ai}} WITH ADMIN OPTION"
        ))
        .await;
        let err = fx.check(EMAIL).await.unwrap_err();
        assert!(
            matches!(&err, AiAccessError::ColumnPrivilege { role, .. } if *role == reader),
            "{label}: {err}"
        );
        if fx.version().await < 160000 {
            fx.admin(&format!(
                "REVOKE \"{reader}\" FROM {{ai}}; ALTER ROLE {{ai}} CREATEROLE"
            ))
            .await;
            let err = fx.check(EMAIL).await.unwrap_err();
            assert!(
                matches!(err, AiAccessError::CreateRole { .. }),
                "{label}: {err}"
            );
        }
    }
}

#[tokio::test]
async fn a_login_whose_name_needs_quoting_keeps_its_own_remedies() {
    let fx = AiPg::named(dbento_testkit::pg_db().await, "Ai").await;
    let quoted = format!("\"{}\"", fx.login);
    // The login's own grant is not the one to name while another role also reads the column.
    fx.admin("GRANT SELECT ON t TO {ai}; GRANT pg_read_all_data TO {ai}")
        .await;
    let err = fx.check(EMAIL).await.unwrap_err();
    assert!(
        matches!(&err, AiAccessError::ColumnPrivilege { role, .. } if role == "pg_read_all_data"),
        "{err}"
    );
    fx.admin("REVOKE pg_read_all_data FROM {ai}").await;
    let err = fx.check(EMAIL).await.unwrap_err();
    assert!(
        matches!(&err, AiAccessError::ColumnPrivilege { role, .. } if *role == quoted),
        "{err}"
    );
    assert!(
        err.to_string()
            .contains(&format!("REVOKE SELECT ON t FROM {quoted}, PUBLIC")),
        "{err}"
    );
    // A superuser can act as every role, so the login's own attribute must win the tie.
    fx.admin("ALTER ROLE {ai} SUPERUSER").await;
    let err = fx.check(EMAIL).await.unwrap_err();
    assert!(
        matches!(&err, AiAccessError::Superuser { role, .. } if *role == quoted),
        "{err}"
    );
    assert!(
        err.to_string()
            .contains(&format!("ALTER ROLE {quoted} NOSUPERUSER")),
        "{err}"
    );
}

#[tokio::test]
async fn a_definer_routine_whose_owner_reads_through_a_view_fails() {
    let fx = AiPg::new().await;
    let owner = fx.db.role("owner", "NOLOGIN").await;
    fx.admin(&format!(
        "CREATE VIEW v AS SELECT id, email FROM t; GRANT SELECT ON v TO \"{owner}\";
         CREATE FUNCTION peek() RETURNS text LANGUAGE sql SECURITY DEFINER AS 'SELECT email FROM v';
         ALTER FUNCTION peek() OWNER TO \"{owner}\""
    ))
    .await;
    let err = fx.check(EMAIL).await.unwrap_err();
    assert!(
        matches!(&err, AiAccessError::Routine { routine, .. } if routine == "peek()"),
        "{err}"
    );
}

#[tokio::test]
async fn a_definer_routine_calling_another_definer_routine_fails() {
    let fx = AiPg::new().await;
    let inner = fx.db.role("inner", "NOLOGIN").await;
    let outer = fx.db.role("outer", "NOLOGIN").await;
    // Only the outer routine's owner may run the inner one, and the AI login may run the outer.
    fx.admin(&format!(
        "GRANT SELECT ON t TO \"{inner}\";
         CREATE FUNCTION peek_in() RETURNS text LANGUAGE sql SECURITY DEFINER AS 'SELECT email FROM t';
         ALTER FUNCTION peek_in() OWNER TO \"{inner}\";
         REVOKE EXECUTE ON FUNCTION peek_in() FROM PUBLIC;
         GRANT EXECUTE ON FUNCTION peek_in() TO \"{outer}\";
         CREATE FUNCTION peek_out() RETURNS text LANGUAGE sql SECURITY DEFINER AS 'SELECT peek_in()';
         ALTER FUNCTION peek_out() OWNER TO \"{outer}\""
    ))
    .await;
    let err = fx.check(EMAIL).await.unwrap_err();
    assert!(
        matches!(&err, AiAccessError::Routine { routine, .. } if routine == "peek_out()"),
        "{err}"
    );
}

#[tokio::test]
async fn a_server_file_role_reached_through_a_chain_fails() {
    let fx = AiPg::new().await;
    let mid = fx.db.role("mid", "NOLOGIN").await;
    let top = fx.db.role("top", "NOLOGIN").await;
    fx.admin(&format!(
        "GRANT \"{mid}\" TO \"{top}\"; GRANT \"{top}\" TO {{ai}}"
    ))
    .await;
    for server in [
        "pg_execute_server_program",
        "pg_read_server_files",
        "pg_write_server_files",
    ] {
        fx.admin(&format!("GRANT {server} TO \"{mid}\"")).await;
        let err = fx.check(EMAIL).await.unwrap_err();
        assert!(
            matches!(&err, AiAccessError::ServerFiles { role, server_role, .. }
                if *role == mid && server_role == server),
            "{server}: {err}"
        );
        assert!(
            err.to_string()
                .contains(&format!("REVOKE {server} FROM {mid}")),
            "{server}: {err}"
        );
        fx.admin(&format!("REVOKE {server} FROM \"{mid}\"")).await;
    }
    fx.check(EMAIL).await.unwrap();
}
