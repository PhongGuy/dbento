//! Pass B rules 4, 5 and 7 and pass A's A4 on SQL Server: what reaches the column through the
//! table owner's objects, table expressions, and computed copies of it. Pass A scans every
//! database on the server, so the cases run one after another on one throwaway server, each in
//! its own database.
use dbento_core::AiAccessError;
use dbento_testkit::MsDb;

use crate::support::ai_ms::{AiMs, EMAIL, run_cases};

#[tokio::test]
async fn rule_cases_on_a_throwaway_server() {
    dbento_testkit::skip_without_mssql!();
    let server = dbento_testkit::mssql_fresh().await;
    run_cases!(&server; dbo_views_and_routines_over_the_table_fail, a_two_hop_chain_fails_only_while_the_ai_can_use_the_second_hop, a_same_owner_trigger_on_a_writable_table_fails, a_readable_computed_column_fails_until_it_is_hidden_too, a_column_only_select_on_a_same_owner_view_fails, a_column_only_update_on_a_same_owner_table_with_a_trigger_fails, a_synonym_over_the_table_fails, a_table_grant_after_the_column_deny_fails_until_the_deny_is_rerun, a_module_in_a_table_expression_or_a_bound_default_fails);
}

async fn dbo_views_and_routines_over_the_table_fail(server: &MsDb) {
    for (setup, grant, view) in [
        (
            "CREATE VIEW dbo.v AS SELECT email FROM dbo.t",
            "GRANT SELECT ON dbo.v TO dbento_ai",
            true,
        ),
        (
            "CREATE PROCEDURE dbo.p AS SELECT email FROM dbo.t",
            "GRANT EXECUTE ON dbo.p TO dbento_ai",
            false,
        ),
        (
            "CREATE FUNCTION dbo.f() RETURNS nvarchar(50) AS BEGIN RETURN (SELECT TOP 1 email FROM dbo.t) END",
            "GRANT EXECUTE ON dbo.f TO dbento_ai",
            false,
        ),
        (
            "CREATE FUNCTION dbo.tvf() RETURNS TABLE AS RETURN SELECT email FROM dbo.t",
            "GRANT SELECT ON dbo.tvf TO dbento_ai",
            false,
        ),
    ] {
        let fx = AiMs::on_server(server).await;
        fx.exec(setup).await;
        fx.exec(grant).await;
        match fx.check(EMAIL).await {
            Err(AiAccessError::View { .. }) if view => {}
            Err(AiAccessError::Routine { .. }) if !view => {}
            other => panic!("{setup}: {other:?}"),
        }
    }
}

async fn a_two_hop_chain_fails_only_while_the_ai_can_use_the_second_hop(server: &MsDb) {
    let fx = AiMs::on_server(server).await;
    for sql in [
        "CREATE USER x WITHOUT LOGIN",
        "CREATE SCHEMA xs AUTHORIZATION x",
        "CREATE VIEW dbo.v2 AS SELECT email FROM dbo.t",
        "GRANT SELECT ON dbo.v2 TO x",
        "CREATE VIEW xs.v1 AS SELECT email FROM dbo.v2",
        "GRANT SELECT ON xs.v1 TO dbento_ai",
    ] {
        fx.exec(sql).await;
    }
    // The owner changes at v2, so the server checks the AI there and the read fails.
    let got = fx.as_ai("SELECT email FROM xs.v1").await;
    assert!(got.is_err(), "the AI read through v1: {got:?}");
    fx.check(EMAIL).await.unwrap_or_else(|e| panic!("{e}"));
    fx.exec("GRANT SELECT ON dbo.v2 TO dbento_ai").await;
    let got = fx.check(EMAIL).await;
    assert!(
        matches!(got, Err(AiAccessError::View { ref view, .. }) if *view == "[dbo].[v2]"),
        "{got:?}"
    );
}

async fn a_same_owner_trigger_on_a_writable_table_fails(server: &MsDb) {
    let fx = AiMs::on_server(server).await;
    fx.exec("CREATE TABLE dbo.w (v nvarchar(50))").await;
    fx.exec("CREATE TABLE dbo.log (v nvarchar(50))").await;
    fx.exec("CREATE TRIGGER dbo.copy ON dbo.w AFTER INSERT AS INSERT dbo.log (v) SELECT email FROM dbo.t").await;
    fx.check(EMAIL).await.unwrap_or_else(|e| panic!("{e}"));
    fx.exec("GRANT INSERT ON dbo.w TO dbento_ai").await;
    let got = fx.check(EMAIL).await;
    assert!(
        matches!(got, Err(AiAccessError::Routine { ref routine, .. }) if *routine == "the triggers on [dbo].[w]"),
        "{got:?}"
    );
}

async fn a_readable_computed_column_fails_until_it_is_hidden_too(server: &MsDb) {
    let fx = AiMs::on_server(server).await;
    fx.exec("ALTER TABLE dbo.t ADD domain AS SUBSTRING(email, CHARINDEX(N'@', email) + 1, 50)")
        .await;
    fx.exec("GRANT SELECT ON dbo.t (domain) TO dbento_ai").await;
    let got = fx.check(EMAIL).await;
    assert!(
        matches!(got, Err(AiAccessError::GeneratedColumn { ref generated, .. }) if *generated == "dbo.t.domain"),
        "{got:?}"
    );
    fx.exec("DENY SELECT ON dbo.t (domain) TO dbento_ai").await;
    fx.check(&["dbo.t.email", "dbo.t.domain"])
        .await
        .unwrap_or_else(|e| panic!("{e}"));
}

async fn a_column_only_select_on_a_same_owner_view_fails(server: &MsDb) {
    let fx = AiMs::on_server(server).await;
    fx.exec("CREATE VIEW dbo.v AS SELECT id, email FROM dbo.t")
        .await;
    fx.exec("GRANT SELECT ON dbo.v (id) TO dbento_ai").await;
    let got = fx.check(EMAIL).await;
    assert!(
        matches!(got, Err(AiAccessError::View { ref view, .. }) if *view == "[dbo].[v]"),
        "{got:?}"
    );
}

async fn a_column_only_update_on_a_same_owner_table_with_a_trigger_fails(server: &MsDb) {
    let fx = AiMs::on_server(server).await;
    fx.exec("CREATE TABLE dbo.w (v nvarchar(50))").await;
    fx.exec("CREATE TABLE dbo.log (v nvarchar(50))").await;
    fx.exec("CREATE TRIGGER dbo.copy ON dbo.w AFTER UPDATE AS INSERT dbo.log (v) SELECT email FROM dbo.t").await;
    fx.check(EMAIL).await.unwrap_or_else(|e| panic!("{e}"));
    fx.exec("GRANT UPDATE ON dbo.w (v) TO dbento_ai").await;
    let got = fx.check(EMAIL).await;
    assert!(
        matches!(got, Err(AiAccessError::Routine { ref routine, .. }) if *routine == "the triggers on [dbo].[w]"),
        "{got:?}"
    );
}

// A synonym chains to its base table, so any synonym the AI can use fails the check.
async fn a_synonym_over_the_table_fails(server: &MsDb) {
    let fx = AiMs::on_server(server).await;
    fx.exec("CREATE SYNONYM dbo.s FOR dbo.t").await;
    fx.check(EMAIL).await.unwrap_or_else(|e| panic!("{e}"));
    fx.exec("GRANT SELECT ON dbo.s TO dbento_ai").await;
    match fx.check(EMAIL).await {
        Err(AiAccessError::View { view, .. }) => assert_eq!(view, "[dbo].[s]", "the synonym"),
        other => panic!("{other:?}"),
    }
}

// A table-wide GRANT made after the column DENY undoes it, so the check refuses until the DENY
// is run again.
async fn a_table_grant_after_the_column_deny_fails_until_the_deny_is_rerun(server: &MsDb) {
    let fx = AiMs::on_server(server).await;
    fx.exec("GRANT SELECT ON dbo.t TO dbento_ai").await;
    let got = fx.check(EMAIL).await;
    assert!(
        matches!(got, Err(AiAccessError::ColumnPrivilege { .. })),
        "a column DENY then a table GRANT: {got:?}"
    );
    fx.exec("DENY SELECT ON dbo.t (email) TO dbento_ai").await;
    fx.check(EMAIL).await.unwrap_or_else(|e| panic!("{e}"));
}

// A4: a module in any table's expression, or a bound old-style default, runs in that table's
// owner chain, so it fails the check whether or not the AI can use the module.
async fn a_module_in_a_table_expression_or_a_bound_default_fails(server: &MsDb) {
    let fx = AiMs::on_server(server).await;
    let db = fx.db.database().to_owned();
    fx.exec("CREATE FUNCTION dbo.f_email(@id int) RETURNS nvarchar(50) AS BEGIN RETURN (SELECT email FROM dbo.t WHERE id = @id) END").await;
    let routine = async |sql: &str, drop: &str, want: String| {
        fx.exec(sql).await;
        match fx.check(EMAIL).await {
            Err(AiAccessError::Routine { routine, .. }) => assert_eq!(routine, want, "{sql}"),
            other => panic!("{sql}: {other:?}"),
        }
        fx.exec(drop).await;
    };
    routine(
        "CREATE TABLE dbo.u (id int, e AS dbo.f_email(id))",
        "DROP TABLE dbo.u",
        format!("[dbo].[f_email] in computed column [e] of [{db}].[dbo].[u]"),
    )
    .await;
    routine(
        "CREATE TABLE dbo.u (id int, e nvarchar(50) CONSTRAINT df_e DEFAULT dbo.f_email(1))",
        "DROP TABLE dbo.u",
        format!("[dbo].[f_email] in DEFAULT constraint [df_e] of [{db}].[dbo].[u]"),
    )
    .await;
    fx.check(EMAIL).await.unwrap_or_else(|e| panic!("{e}"));
    fx.exec("CREATE DEFAULT dbo.d_old AS 1").await;
    fx.exec("CREATE TABLE dbo.w3 (v int)").await;
    routine(
        "EXEC sp_bindefault N'dbo.d_old', N'dbo.w3.v'",
        "EXEC sp_unbindefault N'dbo.w3.v'",
        format!("default [dbo].[d_old] bound to [{db}].[dbo].[w3].[v]"),
    )
    .await;
    fx.check(EMAIL).await.unwrap_or_else(|e| panic!("{e}"));
}
