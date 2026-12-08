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
        assert!(
            run(&mut s, "REVERT", Limits::default())
                .await
                .remove(0)
                .is_err()
        );
        assert_eq!(
            cell(&mut s, "SELECT USER_NAME()").await.as_deref(),
            Some(AI)
        );
        s.close().await.unwrap();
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
    s.close().await.unwrap();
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
    .unwrap();
    assert!(
        run(&mut s, "DELETE dbo.t", Limits::default())
            .await
            .remove(0)
            .is_err()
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
async fn hidden_columns_are_refused_until_the_check_exists() {
    dbento_testkit::skip_without_mssql!();
    let fx = AiMs::new().await;
    assert!(matches!(
        fx.check(EMAIL).await,
        Err(AiAccessError::CheckFailed { .. })
    ));
}
