//! A typed COMMIT of a transaction that had already failed: Postgres rolls it back and answers
//! well, so only Dbento can say that nothing was saved.
use crate::dropped_first_step::{bounded, closed, settled};
use crate::support::{PgFixture, collect, named, pg_fixture, run, values};
use dbento_core::{ExecuteError, Limits, Session, SessionOptions, TxnState};

/// What the COMMIT of a failed transaction answers.
pub(crate) const ROLLED_BACK: &str = "the transaction had already failed, so Postgres rolled it back; none of its changes were \
     saved";

/// Whether `r` is the error of a COMMIT that rolled back, and tells nothing more.
pub(crate) fn rolled_back(r: &Result<(), ExecuteError>) -> bool {
    matches!(r, Err(e @ ExecuteError::Database { code, message, .. })
        if code == "25P02" && message == ROLLED_BACK && !e.write_unconfirmed())
}

async fn last(s: &mut Session, sql: &str) -> Result<(), ExecuteError> {
    let ran = run(s, sql, Limits::default()).await.pop().unwrap();
    ran.map(|_| ())
}

/// A session on a database with the table `t`, whose open transaction inserted a row; a division
/// by zero has failed it if `failed`.
async fn in_a_block(failed: bool) -> (PgFixture, Session) {
    let fx = pg_fixture("").await;
    let admin = fx.db.admin().await;
    admin.batch_execute("CREATE TABLE t(k int)").await.unwrap();
    let mut s = fx.session(SessionOptions::default()).await;
    last(&mut s, "BEGIN; INSERT INTO t VALUES (1)")
        .await
        .unwrap();
    if failed {
        let r = last(&mut s, "SELECT 1 / 0").await;
        assert!(r.is_err(), "the division answered");
        assert_eq!(s.transaction_state(), TxnState::Failed, "after {r:?}");
    }
    (fx, s)
}

async fn saved(fx: &PgFixture) -> String {
    let count = fx.db.scalar("SELECT count(*)::text FROM t").await;
    count.unwrap()
}

#[tokio::test]
async fn a_typed_commit_of_a_failed_transaction_is_an_error() {
    bounded(async {
        for (end, state) in [
            ("COMMIT", TxnState::Idle),
            ("END", TxnState::Idle),
            ("/* c */ COMMIT", TxnState::Idle),
            ("; COMMIT", TxnState::Idle),
            ("COMMIT AND CHAIN", TxnState::Open),
            ("PREPARE TRANSACTION 'never_prepared'", TxnState::Idle),
        ] {
            let (fx, mut s) = in_a_block(true).await;
            let r = last(&mut s, end).await;
            assert!(rolled_back(&r), "{end}: {r:?}");
            assert_eq!(s.transaction_state(), state, "{end}");
            settled(&mut s).await.unwrap();
            closed(s).await.unwrap();
            assert_eq!(saved(&fx).await, "0", "{end}");
        }
    })
    .await;
}

// A script with values still sends its COMMIT as written, since that holds no placeholder.
#[tokio::test]
async fn a_commit_of_a_failed_transaction_in_a_script_with_values_is_an_error() {
    bounded(async {
        let (fx, mut s) = in_a_block(false).await;
        let v = values(&[(named(":v"), Some("0"))]);
        let mut ends = Vec::new();
        {
            let mut script = s.script_with("SELECT 1 / :v::int; COMMIT", &v).unwrap();
            while let Some(next) = script.next().await {
                let ran = collect(next.unwrap(), Limits::default()).await;
                ends.push(ran.map(|_| ()));
            }
        }
        let [read, commit] = &ends[..] else {
            panic!("{ends:?}");
        };
        assert!(read.is_err(), "{read:?}");
        assert!(rolled_back(commit), "{commit:?}");
        closed(s).await.unwrap();
        assert_eq!(saved(&fx).await, "0");
    })
    .await;
}

#[tokio::test]
async fn a_commit_that_no_failed_transaction_meets_answers_as_before() {
    bounded(async {
        let (fx, mut s) = in_a_block(false).await;
        last(&mut s, "COMMIT").await.unwrap();
        assert_eq!(saved(&fx).await, "1", "a good transaction");
        last(&mut s, "COMMIT").await.unwrap();
        assert_eq!(s.transaction_state(), TxnState::Idle, "no transaction");

        let (_fx, mut s) = in_a_block(true).await;
        let r = last(&mut s, "COMMIT PREPARED 'never_prepared'").await;
        assert!(
            matches!(&r, Err(ExecuteError::Database { code, message, .. })
                if code == "25P02" && message != ROLLED_BACK),
            "{r:?}"
        );
        assert_eq!(s.transaction_state(), TxnState::Failed);
    })
    .await;
}
