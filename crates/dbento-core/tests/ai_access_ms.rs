//! SQL Server AI sessions: the main login switches to `ai.user` for good, and the check refuses
//! a session that could read a hidden column. These share one server whose master, msdb and
//! tempdb every check scans: a test that creates a module there or changes server or database
//! security settings belongs in `ai_access_ms_server.rs` on `mssql_fresh`.
use dbento_core::{AiAccessError, ConnectError, ExecuteError, Limits, ReadOnlyEnforcement};

use crate::support::ai_ms::{AI, AiMs, EMAIL};
use crate::support::ai_my::cell;
use crate::support::run;

#[tokio::test]
async fn every_ai_session_runs_as_ai_user_read_only_or_not() {
    dbento_testkit::skip_without_mssql!();
    let fx = AiMs::new().await;
    for read_only in [true, false] {
        let mut s = fx.ai(&[], read_only).await;
        assert_eq!(
            cell(&mut s, "SELECT USER_NAME()").await.as_deref(),
            Some(AI),
            "{read_only}"
        );
        let got = run(&mut s, "REVERT", Limits::default()).await.remove(0);
        assert!(
            got.is_err(),
            "REVERT ran: {:?}",
            got.as_ref().map(|r| &r.rows)
        );
        assert_eq!(
            cell(&mut s, "SELECT USER_NAME()").await.as_deref(),
            Some(AI)
        );
        s.close().await.unwrap_or_else(|e| panic!("close: {e}"));
    }
}

#[tokio::test]
async fn the_read_only_level_follows_what_ai_user_can_write() {
    dbento_testkit::skip_without_mssql!();
    let fx = AiMs::new().await;
    let s = fx.ai(&[], true).await;
    assert_eq!(
        s.read_only_enforcement(),
        Some(ReadOnlyEnforcement::Database)
    );
    s.close().await.unwrap_or_else(|e| panic!("close: {e}"));
    fx.exec("GRANT INSERT TO dbento_ai").await;
    let mut s = fx.ai(&[], true).await;
    assert_eq!(
        s.read_only_enforcement(),
        Some(ReadOnlyEnforcement::BestEffort)
    );
    let r = run(
        &mut s,
        "INSERT dbo.t (id, name) VALUES (2, N'n2')",
        Limits::default(),
    )
    .await
    .remove(0);
    assert!(
        matches!(r, Err(ExecuteError::ReadOnlyViolation { .. })),
        "{:?}",
        r.err()
    );
    assert_eq!(
        fx.db.scalar("SELECT COUNT(*) FROM dbo.t").await.as_deref(),
        Some("1")
    );
}

#[tokio::test]
async fn an_approved_write_runs_as_ai_user_and_the_database_judges_it() {
    dbento_testkit::skip_without_mssql!();
    let fx = AiMs::new().await;
    fx.exec("GRANT INSERT ON dbo.t TO dbento_ai").await;
    let mut s = fx.ai(&[], false).await;
    run(
        &mut s,
        "INSERT dbo.t (id, name) VALUES (2, N'n2')",
        Limits::default(),
    )
    .await
    .remove(0)
    .unwrap_or_else(|e| panic!("INSERT: {e}"));
    let got = run(&mut s, "DELETE dbo.t", Limits::default())
        .await
        .remove(0);
    assert!(
        got.is_err(),
        "DELETE ran: {:?}",
        got.as_ref().map(|r| &r.rows)
    );
    assert_eq!(
        fx.db.scalar("SELECT COUNT(*) FROM dbo.t").await.as_deref(),
        Some("2")
    );
}

#[tokio::test]
async fn a_missing_ai_user_is_a_connect_error_naming_the_key() {
    dbento_testkit::skip_without_mssql!();
    let fx = AiMs::new().await;
    fx.exec("DROP USER dbento_ai").await;
    match fx.try_ai("", &[], true).await {
        Err(ConnectError::Open { message, .. }) => assert!(
            message.contains("ai.user") && message.contains(AI) && message.contains("15517"),
            "{message}"
        ),
        Err(e) => panic!("{e}"),
        Ok(_) => panic!("connected without ai.user"),
    }
}

#[tokio::test]
async fn a_correct_setup_passes_and_the_server_refuses_every_read_of_the_column() {
    dbento_testkit::skip_without_mssql!();
    let fx = AiMs::new().await;
    for sql in [
        "ALTER TABLE dbo.t ADD v nvarchar(50) NULL",
        "GRANT SELECT, UPDATE ON dbo.t (v) TO dbento_ai",
        "GRANT DELETE ON dbo.t TO dbento_ai",
        "CREATE STATISTICS st_email ON dbo.t (email)",
    ] {
        fx.exec(sql).await;
    }
    fx.check(EMAIL).await.unwrap_or_else(|e| panic!("{e}"));
    let mut s = fx.ai(EMAIL, false).await;
    for sql in [
        "SELECT email FROM dbo.t",
        "SELECT * FROM dbo.t",
        "SELECT id FROM dbo.t WHERE email LIKE N'a%'",
        "SELECT id FROM dbo.t ORDER BY email",
        "SELECT COUNT(email) FROM dbo.t",
        "WITH c AS (SELECT email FROM dbo.t) SELECT * FROM c",
        "SELECT (SELECT TOP 1 email FROM dbo.t) AS e",
        "UPDATE dbo.t SET v = email",
        "DELETE dbo.t OUTPUT deleted.email WHERE id = 99",
        "DBCC SHOW_STATISTICS ('dbo.t', st_email)",
        // SQL Server refuses COUNT(*) on a table with a denied column (error 230), so the
        // row count below goes through a visible column.
        "SELECT COUNT(*) FROM dbo.t",
    ] {
        let got = run(&mut s, sql, Limits::default()).await.remove(0);
        assert!(
            got.is_err(),
            "{sql} was allowed: {:?}",
            got.as_ref().map(|r| &r.rows)
        );
    }
    let histogram = "SELECT * FROM sys.dm_db_stats_histogram(OBJECT_ID(N'dbo.t'), \
                     (SELECT stats_id FROM sys.stats WHERE name = N'st_email'))";
    if let Ok(ran) = run(&mut s, histogram, Limits::default()).await.remove(0) {
        assert!(ran.rows.is_empty(), "the histogram read {:?}", ran.rows);
    }
    assert_eq!(
        cell(&mut s, "SELECT CAST(COUNT(id) AS nvarchar(11)) FROM dbo.t")
            .await
            .as_deref(),
        Some("1"),
        "the visible row count"
    );
    s.close().await.unwrap_or_else(|e| panic!("close: {e}"));
}

#[tokio::test]
async fn a_typo_or_a_table_the_ai_cannot_see_is_unseen() {
    dbento_testkit::skip_without_mssql!();
    let fx = AiMs::new().await;
    assert_eq!(
        fx.check(&["dbo.t.emial"]).await,
        Err(AiAccessError::UnseenColumn {
            column: "dbo.t.emial".into(),
            remedy: "fix the column name in `ai.hidden`".into()
        })
    );
    fx.exec("CREATE TABLE dbo.secret (k int)").await;
    assert_eq!(
        fx.check(&["dbo.secret.k"]).await,
        Err(AiAccessError::UnseenColumn {
            column: "dbo.secret.k".into(),
            remedy: "GRANT VIEW DEFINITION ON OBJECT::[dbo].[secret] TO [dbento_ai], or fix the name in `ai.hidden`".into(),
        })
    );
}

#[tokio::test]
async fn a_readable_column_an_owner_or_a_database_permission_fails() {
    dbento_testkit::skip_without_mssql!();
    let fx = AiMs::new().await;
    fx.exec("REVOKE SELECT ON dbo.t (email) FROM dbento_ai")
        .await;
    fx.exec("GRANT SELECT ON dbo.t TO dbento_ai").await;
    let got = fx.check(EMAIL).await;
    assert!(
        matches!(got, Err(AiAccessError::ColumnPrivilege { .. })),
        "{got:?}"
    );
    let fx = AiMs::new().await;
    fx.exec("ALTER ROLE db_owner ADD MEMBER dbento_ai").await;
    let got = fx.check(EMAIL).await;
    assert!(
        matches!(got, Err(AiAccessError::Superuser { .. })),
        "{got:?}"
    );
    let fx = AiMs::new().await;
    fx.exec("GRANT SHOWPLAN TO dbento_ai").await;
    let got = fx.check(EMAIL).await;
    assert!(
        matches!(got, Err(AiAccessError::DatabasePrivilege { ref privilege, .. }) if *privilege == "SHOWPLAN"),
        "{got:?}"
    );
}

#[tokio::test]
async fn db_datareader_with_a_column_deny_passes() {
    dbento_testkit::skip_without_mssql!();
    let fx = AiMs::new().await;
    fx.exec("ALTER ROLE db_datareader ADD MEMBER dbento_ai")
        .await;
    fx.check(EMAIL).await.unwrap_or_else(|e| panic!("{e}"));
}

#[tokio::test]
async fn a_temporal_tables_history_is_held_to_the_same_rule() {
    dbento_testkit::skip_without_mssql!();
    let fx = AiMs::new().await;
    fx.exec(
        "CREATE TABLE dbo.tt (id int PRIMARY KEY, email nvarchar(50), \
         vf datetime2 GENERATED ALWAYS AS ROW START NOT NULL, vt datetime2 GENERATED ALWAYS AS ROW END NOT NULL, \
         PERIOD FOR SYSTEM_TIME (vf, vt)) WITH (SYSTEM_VERSIONING = ON (HISTORY_TABLE = dbo.tt_history))",
    )
    .await;
    fx.exec("GRANT SELECT ON dbo.tt (id) TO dbento_ai").await;
    fx.exec("DENY SELECT ON dbo.tt (email) TO dbento_ai").await;
    let tt = &["dbo.tt.email"];
    fx.check(tt).await.unwrap_or_else(|e| panic!("{e}"));
    let mut s = fx.ai(tt, true).await;
    let sql = "SELECT email FROM dbo.tt FOR SYSTEM_TIME ALL";
    let got = run(&mut s, sql, Limits::default()).await.remove(0);
    assert!(
        got.is_err(),
        "{sql} was allowed: {:?}",
        got.as_ref().map(|r| &r.rows)
    );
    s.close().await.unwrap_or_else(|e| panic!("close: {e}"));
    fx.exec("GRANT SELECT ON dbo.tt_history TO dbento_ai").await;
    let got = fx.check(tt).await;
    assert!(
        matches!(got, Err(AiAccessError::ColumnPrivilege { ref table, .. }) if *table == "[dbo].[tt_history]"),
        "{got:?}"
    );
}
