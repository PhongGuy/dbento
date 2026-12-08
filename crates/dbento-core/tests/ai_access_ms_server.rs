//! Everything that changes server- or database-wide security state, in one function on one
//! throwaway server, so no concurrent check on the shared server sees it. Steps run in order.
use crate::support::ai_ms::AiMs;

#[tokio::test]
async fn server_wide_cases_on_a_throwaway_server() {
    dbento_testkit::skip_without_mssql!();
    let fx = AiMs::on(dbento_testkit::mssql_fresh().await).await;
    clean_image_has_no_switching_module_or_setting(&fx).await;
    a_master_view_does_not_chain_into_the_user_database(&fx).await;
    a_guest_database_is_reachable_after_the_switch(&fx).await;
    a_viewer_login_sees_signatures_and_execute_as(&fx).await;
}

// A1, A2 and A4 on a clean image: nothing in master, msdb or tempdb outside Microsoft's own
// modules switches context or sits in a table expression, the server option is off, no system
// database chains, and only msdb is TRUSTWORTHY. A hit here would fail the check on every server.
async fn clean_image_has_no_switching_module_or_setting(fx: &AiMs) {
    for d in ["master", "msdb", "tempdb"] {
        for (what, from) in [
            (
                "EXECUTE AS",
                "sys.sql_modules m WHERE m.execute_as_principal_id IS NOT NULL AND",
            ),
            ("CLR", "sys.assembly_modules m WHERE"),
            ("signature", "sys.crypt_properties m WHERE m.class = 1 AND"),
        ] {
            let id = if what == "signature" {
                "m.major_id"
            } else {
                "m.object_id"
            };
            let sql = format!(
                "SELECT CAST(COUNT(*) AS nvarchar(11)) FROM [{d}].{from} EXISTS \
                 (SELECT 1 FROM [{d}].sys.objects o WHERE o.object_id = {id} AND o.is_ms_shipped = 0)"
            );
            assert_eq!(fx.db.scalar(&sql).await.as_deref(), Some("0"), "{d} {what}");
        }
        let flag = |col: &str| {
            format!("SELECT CAST({col} AS nvarchar(2)) FROM sys.databases WHERE name = N'{d}'")
        };
        // Recorded, not asserted: A2 exempts system databases from the DB_CHAINING check.
        eprintln!(
            "{d} is_db_chaining_on = {:?}",
            fx.db.scalar(&flag("is_db_chaining_on")).await
        );
        let trust = if d == "msdb" { "1" } else { "0" };
        assert_eq!(
            fx.db.scalar(&flag("is_trustworthy_on")).await.as_deref(),
            Some(trust),
            "{d} TRUSTWORTHY"
        );
    }
    // A4: no expression of a non-shipped table calls anything, and no old-style rule or default is bound.
    for d in ["master", "msdb", "tempdb"] {
        let exprs = format!(
            "SELECT CAST(COUNT(*) AS nvarchar(11)) FROM [{d}].sys.sql_expression_dependencies e \
             JOIN [{d}].sys.objects o ON o.object_id = e.referencing_id \
             LEFT JOIN [{d}].sys.objects t ON t.object_id = o.parent_object_id \
             WHERE e.referencing_class = 1 AND ( \
               (o.type = 'U' AND e.referencing_minor_id <> 0 AND o.is_ms_shipped = 0) \
               OR (o.type IN ('C', 'D') AND t.is_ms_shipped = 0))"
        );
        assert_eq!(
            fx.db.scalar(&exprs).await.as_deref(),
            Some("0"),
            "{d} A4 expressions"
        );
        let bound = format!(
            "SELECT CAST(COUNT(*) AS nvarchar(11)) FROM [{d}].sys.columns c \
             JOIN [{d}].sys.objects t ON t.object_id = c.object_id AND t.is_ms_shipped = 0 \
             JOIN [{d}].sys.objects b ON b.object_id IN (c.rule_object_id, c.default_object_id) \
               AND b.parent_object_id = 0"
        );
        assert_eq!(
            fx.db.scalar(&bound).await.as_deref(),
            Some("0"),
            "{d} A4 bound"
        );
    }
    let option = "SELECT CAST(value_in_use AS nvarchar(2)) FROM sys.configurations \
                  WHERE name = N'cross db ownership chaining'";
    assert_eq!(
        fx.db.scalar(option).await.as_deref(),
        Some("0"),
        "cross db ownership chaining is on"
    );
}

// A2's system-database exemption: a master view owned by sa (dbo) over the user database's table,
// whose owner is also sa, must not hand the hidden column to ai.user while the user database's
// DB_CHAINING and the server option are off. An error or rows without the value both pass.
async fn a_master_view_does_not_chain_into_the_user_database(fx: &AiMs) {
    let db = fx.db.database().to_owned();
    let off = format!(
        "SELECT CAST(is_db_chaining_on AS nvarchar(2)) FROM sys.databases WHERE name = N'{db}'"
    );
    assert_eq!(
        fx.db.scalar(&off).await.as_deref(),
        Some("0"),
        "the user database chains"
    );
    fx.master(&format!(
        "CREATE VIEW dbo.dbento_leak AS SELECT email FROM [{db}].dbo.t"
    ))
    .await;
    fx.master("GRANT SELECT ON dbo.dbento_leak TO public").await;
    let got = fx
        .as_ai_all(&[
            "SELECT email FROM master.dbo.dbento_leak",
            "USE master; SELECT email FROM dbo.dbento_leak",
        ])
        .await;
    for rows in got.iter().flatten() {
        assert!(
            !rows
                .iter()
                .flatten()
                .any(|c| c.as_deref() == Some("alice@x.com")),
            "a master view read the hidden column: {got:?}"
        );
    }
    fx.master("DROP VIEW dbo.dbento_leak").await;
}

// A3: whether the switched user reaches a guest-enabled user database. The check flags such a
// database either way; this records which holds on the gate image.
async fn a_guest_database_is_reachable_after_the_switch(fx: &AiMs) {
    fx.exec("CREATE DATABASE dbento_guest").await;
    fx.exec(
        "EXEC dbento_guest.sys.sp_executesql N'CREATE TABLE dbo.g (v int); INSERT dbo.g VALUES (7); \
         GRANT CONNECT TO guest; GRANT SELECT ON dbo.g TO guest'",
    )
    .await;
    let got = fx
        .as_ai("SELECT CAST(v AS nvarchar(11)) FROM dbento_guest.dbo.g")
        .await;
    assert_eq!(
        got,
        Ok(vec![vec![Some("7".to_owned())]]),
        "a guest database is reachable"
    );
    fx.exec("ALTER DATABASE dbento_guest SET SINGLE_USER WITH ROLLBACK IMMEDIATE; DROP DATABASE dbento_guest")
        .await;
}

// A0 and A1: a login that is not sysadmin but holds VIEW ANY DEFINITION sees another owner's
// module signatures and EXECUTE AS principals, so pass A needs no more than that.
async fn a_viewer_login_sees_signatures_and_execute_as(fx: &AiMs) {
    const PW: &str = "DbentoPeek2022!";
    fx.master(&format!("CREATE LOGIN dbento_peek WITH PASSWORD = N'{PW}'"))
        .await;
    fx.master("GRANT VIEW ANY DEFINITION TO dbento_peek").await;
    for sql in [
        "CREATE USER dbento_peek FOR LOGIN dbento_peek",
        "CREATE FUNCTION dbo.f_owner() RETURNS int WITH EXECUTE AS OWNER AS BEGIN RETURN 1 END",
        "CREATE MASTER KEY ENCRYPTION BY PASSWORD = N'DbentoKey2022!'",
        "CREATE CERTIFICATE dbento_sign WITH SUBJECT = N'dbento'",
        "CREATE PROCEDURE dbo.p_signed AS SELECT 1",
        "ADD SIGNATURE TO dbo.p_signed BY CERTIFICATE dbento_sign",
    ] {
        fx.exec(sql).await;
    }
    let peek = |sql: &'static str| fx.db.scalar_as("dbento_peek", PW, sql);
    assert_eq!(
        peek("SELECT CAST(execute_as_principal_id AS nvarchar(11)) FROM sys.sql_modules WHERE object_id = OBJECT_ID(N'dbo.f_owner')").await.as_deref(),
        Some("-2"),
        "the viewer cannot see an EXECUTE AS OWNER principal"
    );
    assert_eq!(
        peek("SELECT CAST(COUNT(*) AS nvarchar(11)) FROM sys.crypt_properties WHERE class = 1 AND major_id = OBJECT_ID(N'dbo.p_signed')").await.as_deref(),
        Some("1"),
        "the viewer cannot see a module signature"
    );
    for sql in [
        "DROP PROCEDURE dbo.p_signed",
        "DROP FUNCTION dbo.f_owner",
        "DROP CERTIFICATE dbento_sign",
        "DROP MASTER KEY",
        "DROP USER dbento_peek",
    ] {
        fx.exec(sql).await;
    }
    fx.master("DROP LOGIN dbento_peek").await;
}
