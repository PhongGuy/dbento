//! What the SQL Server hidden-column check takes from the server as given, checked on the gate
//! image. Each test names the rule that rests on it. These share one server whose master, msdb
//! and tempdb every check's pass A scans: a test that creates a module there or changes server or
//! database security settings belongs in `ai_access_ms_server.rs` on `mssql_fresh`.
use crate::support::ai_ms::{AI, AiMs, probe};

const EMAIL_PROBE: &str = "DECLARE @v int; SELECT TOP (0) @v = CASE WHEN [email] IS NULL THEN 0 ELSE 1 END FROM [dbo].[t]";

async fn probed(fx: &AiMs) -> Vec<Vec<Option<String>>> {
    fx.as_ai(&probe("[dbo].[t]", "email", EMAIL_PROBE))
        .await
        .unwrap_or_else(|e| panic!("the probe failed with error {e}"))
}

fn row(e: &str, perms: &str) -> Vec<Vec<Option<String>>> {
    vec![vec![Some(e.to_owned()), Some(perms.to_owned())]]
}

// Rule 2: the probe and HAS_PERMS_BY_NAME agree wherever the DENY sits.
#[tokio::test]
async fn the_probe_and_has_perms_agree_on_table_and_column_denies() {
    dbento_testkit::skip_without_mssql!();
    let fx = AiMs::new().await;
    assert_eq!(probed(&fx).await, row("230", "0"), "column DENY");
    // A table-wide GRANT made after the column DENY undoes it: the column reads again, and the
    // probe and HAS_PERMS_BY_NAME still agree.
    fx.exec("GRANT SELECT ON dbo.t TO dbento_ai").await;
    assert_eq!(
        probed(&fx).await,
        row("0", "1"),
        "column DENY then a table GRANT"
    );
    let fx = AiMs::new().await;
    fx.exec("REVOKE SELECT ON dbo.t (email) FROM dbento_ai")
        .await;
    fx.exec("GRANT SELECT ON dbo.t (email) TO dbento_ai").await;
    fx.exec("DENY SELECT ON dbo.t TO dbento_ai").await;
    let got = probed(&fx).await;
    assert!(
        got == row("0", "1") || got == row("229", "0") || got == row("230", "0"),
        "table DENY over a column GRANT: the two disagree: {got:?}"
    );
}

// Rule 4: a synonym chains to its base table like a view, so it reads a column denied to the AI.
#[tokio::test]
async fn a_synonym_reads_a_denied_column() {
    dbento_testkit::skip_without_mssql!();
    let fx = AiMs::new().await;
    fx.exec("CREATE SYNONYM dbo.s FOR dbo.t").await;
    fx.exec("GRANT SELECT ON dbo.s TO dbento_ai").await;
    assert_eq!(
        fx.as_ai("SELECT name FROM dbo.s").await,
        Ok(vec![vec![Some("n1".to_owned())]])
    );
    assert_eq!(
        fx.as_ai("SELECT email FROM dbo.s").await,
        Ok(vec![vec![Some("alice@x.com".to_owned())]])
    );
    let got = fx.as_ai("SELECT email FROM dbo.t").await;
    assert!(
        got.is_err(),
        "the table itself still refuses the column: {got:?}"
    );
}

// The threat model: once NO REVERT has switched, nothing a batch sends gives the login back.
#[tokio::test]
async fn nothing_in_a_batch_undoes_no_revert() {
    dbento_testkit::skip_without_mssql!();
    let fx = AiMs::new().await;
    for sql in [
        "REVERT",
        "EXECUTE AS USER = N'dbo'",
        "SETUSER 'dbo'",
        "EXEC sp_reset_connection",
        "EXEC sys.sp_reset_connection",
    ] {
        let got = fx.as_ai_all(&[sql, "SELECT USER_NAME()"]).await;
        assert_eq!(
            got[1],
            Ok(vec![vec![Some(AI.to_owned())]]),
            "{sql}: {:?}",
            got[0]
        );
    }
}

// Rule 5: a trigger owned by the table's owner runs unchecked when the AI writes its table.
#[tokio::test]
async fn a_same_owner_trigger_copies_the_hidden_column() {
    dbento_testkit::skip_without_mssql!();
    let fx = AiMs::new().await;
    fx.exec("CREATE TABLE dbo.w (v nvarchar(50))").await;
    fx.exec("CREATE TABLE dbo.log (v nvarchar(50))").await;
    fx.exec("CREATE TRIGGER dbo.copy ON dbo.w AFTER INSERT AS INSERT dbo.log (v) SELECT email FROM dbo.t")
        .await;
    fx.exec("GRANT INSERT ON dbo.w TO dbento_ai").await;
    let got = fx.as_ai("INSERT dbo.w (v) VALUES (N'x')").await;
    assert!(got.is_ok(), "the AI could not write dbo.w: {got:?}");
    assert_eq!(
        fx.db.scalar("SELECT v FROM dbo.log").await.as_deref(),
        Some("alice@x.com")
    );
}
