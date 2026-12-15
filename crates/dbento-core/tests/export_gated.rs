//! Whole-result export on the stores that gate every request themselves: Redis, DynamoDB and
//! S3 re-run a read on a writable session, and never a write or a command they cannot classify.
#![cfg(any(feature = "redis", feature = "dynamodb", feature = "s3"))]
use std::path::Path;

use dbento_core::Session;
use dbento_core::export::{
    ExportCancel, ExportError, ExportFormat, ExportJob, ExportOptions, ExportProgress,
    ExportRefusal, export_statement,
};

fn csv(sql: &str, path: &Path) -> ExportJob {
    let options = ExportOptions::default()
        .with_headers(true)
        .with_trailing_newline(true);
    ExportJob::new(sql, ExportFormat::Csv, path, options)
}

fn quiet(_: ExportProgress) {}

/// Exports `sql` and expects the refusal `want`, with no file written.
async fn refused(s: &mut Session, out: &Path, sql: &str, want: ExportRefusal) {
    let r = export_statement(s, csv(sql, out), &ExportCancel::new(), &quiet).await;
    assert!(
        matches!(&r, Err(ExportError::Refused(got)) if *got == want),
        "{sql}: {r:?}"
    );
    assert!(!out.exists(), "{sql} wrote the file");
}

#[cfg(feature = "redis")]
mod redis {
    use std::time::Duration;

    use super::{csv, quiet, refused};
    use crate::support::{rd, read};
    use dbento_core::export::{ExportCancel, ExportError, ExportRefusal, export_statement};
    use dbento_core::{ExecuteError, SessionOptions};
    use dbento_testkit::RdUser::Writer;

    #[tokio::test]
    async fn a_writable_redis_session_exports_a_read_and_refuses_the_rest() {
        let fx = rd("").await;
        let mut s = fx.session(Writer, SessionOptions::default()).await;
        let out = fx.dir.path().join("hash.csv");
        let summary = export_statement(
            &mut s,
            csv("HGETALL hash", &out),
            &ExportCancel::new(),
            &quiet,
        )
        .await
        .unwrap();
        assert_eq!(summary.rows, 2);
        assert!(
            std::fs::read_to_string(&out)
                .unwrap()
                .starts_with("key,value\n")
        );
        std::fs::remove_file(&out).unwrap();
        refused(&mut s, &out, "SET export:k v", ExportRefusal::Writes).await;
        refused(&mut s, &out, "NOSUCHCOMMAND x", ExportRefusal::NotEnforced).await;
        assert_eq!(
            fx.db.cmd(&["EXISTS", "export:k"]).await,
            ::redis::Value::Int(0)
        );
        // The session is still writable after the refusals.
        read(&mut s, "SET export:k v").await;
        assert_eq!(
            fx.db.cmd(&["EXISTS", "export:k"]).await,
            ::redis::Value::Int(1)
        );
    }

    #[tokio::test]
    async fn an_export_refuses_a_session_inside_multi() {
        let fx = rd("").await;
        let mut s = fx.session(Writer, SessionOptions::default()).await;
        read(&mut s, "MULTI").await;
        let out = fx.dir.path().join("multi.csv");
        refused(&mut s, &out, "GET str", ExportRefusal::OpenTransaction).await;
    }

    #[tokio::test]
    async fn a_cancel_interrupts_a_blocking_read() {
        // XREAD BLOCK 0 is flagged read-only, so it is admitted and waits forever for an entry.
        let fx = rd("").await;
        let mut s = fx.session(Writer, SessionOptions::default()).await;
        let out = fx.dir.path().join("block.csv");
        let cancel = ExportCancel::new();
        let job = csv("XREAD BLOCK 0 STREAMS export:none $", &out);
        let fire = async {
            tokio::time::sleep(Duration::from_millis(500)).await;
            cancel.cancel();
        };
        let (r, ()) = tokio::time::timeout(Duration::from_secs(20), async {
            tokio::join!(export_statement(&mut s, job, &cancel, &quiet), fire)
        })
        .await
        .expect("the cancel ended the blocking read");
        // Redis cancels by dropping the connection, so the session is reported lost.
        assert!(
            matches!(
                r,
                Err(ExportError::SessionLost(
                    ExecuteError::SessionClosed | ExecuteError::SessionEnded { .. }
                ))
            ),
            "{r:?}"
        );
        assert!(!out.exists());
    }
}

#[cfg(feature = "dynamodb")]
mod dynamo {
    use super::{csv, quiet, refused};
    use crate::support::{dy, read};
    use dbento_core::SessionOptions;
    use dbento_core::export::{ExportCancel, ExportRefusal, export_statement};
    use dbento_testkit::ORDERS;

    #[tokio::test]
    async fn a_writable_dynamo_session_exports_a_select_and_refuses_a_write() {
        let fx = dy("").await;
        let mut s = fx.session(SessionOptions::default()).await;
        let out = fx.dir.path().join("orders.csv");
        let sql = "SELECT * FROM \"orders\" WHERE pk = 'cust1'";
        let summary = export_statement(&mut s, csv(sql, &out), &ExportCancel::new(), &quiet)
            .await
            .unwrap();
        assert_eq!(summary.rows, (ORDERS / 5) as u64);
        std::fs::remove_file(&out).unwrap();
        let insert = "INSERT INTO \"orders\" VALUE {'pk': 'export', 'sk': 1}";
        refused(&mut s, &out, insert, ExportRefusal::Writes).await;
        let none = read(&mut s, "SELECT * FROM \"orders\" WHERE pk = 'export'").await;
        assert!(none.rows.is_empty(), "the insert ran");
        read(&mut s, insert).await;
    }
}

#[cfg(feature = "s3")]
mod s3 {
    use super::{csv, quiet};
    use crate::s3_session::s3fx;
    use crate::support::read;
    use dbento_core::export::{ExportCancel, export_statement};

    #[tokio::test]
    async fn an_s3_listing_exports_every_entry() {
        let fx = s3fx("").await;
        let mut s = fx.session().await;
        assert_eq!(s.read_only_enforcement(), None);
        let shown = read(&mut s, "ls").await.rows.len();
        let out = fx.dir.path().join("ls.csv");
        let summary = export_statement(&mut s, csv("ls", &out), &ExportCancel::new(), &quiet)
            .await
            .unwrap();
        assert_eq!(summary.rows, shown as u64);
        assert_eq!(
            std::fs::read_to_string(&out).unwrap().lines().count(),
            shown + 1
        );
    }
}
