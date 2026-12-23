//! What a script says when its connection closes between the results of one batch, on the two
//! engines where a batch gives several. The test plays the driver's worker.

use tokio::sync::mpsc;

use super::*;

/// The worker's answer to one `Next`.
#[derive(Clone, Copy)]
enum Next {
    /// A new batch.
    First(&'static str),
    /// A later result of the batch running.
    Later(&'static str),
    End,
    Closed,
}
use Next::{Closed, End, First, Later};

/// Answers each `Next` from a list and ends every executed result at once, without rows.
macro_rules! hand_fed {
    ($name:ident, $script:path, $inner:path, $wire:path, $classify:path) => {
        fn $name(answers: &'static [Next]) -> ScriptInner {
            use $wire::{Ctl, Event};
            let (ctl, mut asked) = mpsc::unbounded_channel();
            tokio::spawn(async move {
                let mut answers = answers.iter();
                while let Some(msg) = asked.recv().await {
                    match msg {
                        Ctl::Next { reply } => {
                            let handed = |sql: &str, continues| Handed {
                                prepared: Prepared {
                                    sql: sql.to_owned(),
                                    classification: $classify(sql),
                                    column_count: None,
                                },
                                continues,
                            };
                            let answer = match answers.next().unwrap() {
                                First(sql) => Some(Ok(handed(sql, false))),
                                Later(sql) => Some(Ok(handed(sql, true))),
                                End => None,
                                Closed => Some(Err(ExecuteError::SessionClosed)),
                            };
                            drop(reply.send(answer));
                        }
                        Ctl::IsLast { reply } => drop(reply.send(false)),
                        Ctl::Execute { reply, events, .. } => {
                            drop(reply.send(Ok(Vec::new())));
                            drop(events.send(Event::Done(Outcome::complete(0))).await);
                        }
                    }
                }
            });
            $inner($script(ctl))
        }
    };
}

hand_fed!(
    mssql,
    crate::mssql::MssqlScript::hand_fed,
    ScriptInner::Mssql,
    crate::mssql::conn,
    crate::classify::mssql::mssql_classification
);
#[cfg(feature = "surrealdb")]
hand_fed!(
    surreal,
    crate::surreal::driver::SurrealScript::hand_fed,
    ScriptInner::Surreal,
    crate::surreal::serve,
    crate::surreal::classify::surreal_classification
);

/// Runs `script` until it answers with an error, reading every result or, past the first,
/// skipping it when `skip`.
async fn first_error(engine: Engine, inner: ScriptInner, skip: bool) -> ExecuteError {
    let mut unconfirmed = Unconfirmed::new(engine, false);
    let mut script = Script {
        inner,
        unconfirmed: &mut unconfirmed,
    };
    let mut read = 0;
    loop {
        match script.next().await {
            None => {}
            Some(Err(e)) => return e,
            Some(Ok(pending)) if skip && read > 0 => pending.skip(),
            Some(Ok(pending)) => {
                let mut rows = pending.execute(Limits::default()).await.unwrap();
                while rows.next_batch().await.unwrap().is_some() {}
                read += 1;
            }
        }
    }
}

/// Checks both engines over `answers`: whether the loss at the end warns of a write.
async fn check(answers: &'static [Next], skip: bool, warns: bool) {
    let ran = [
        first_error(Engine::Mssql, mssql(answers), skip).await,
        #[cfg(feature = "surrealdb")]
        first_error(Engine::Surrealdb, surreal(answers), skip).await,
    ];
    for e in ran {
        let as_wanted = if warns {
            matches!(e, ExecuteError::WriteUnconfirmed)
        } else {
            matches!(e, ExecuteError::SessionClosed)
        };
        assert!(as_wanted, "{e:?}");
    }
}

/// Batches both engines classify alike.
const WRITES: &str = "SELECT 1; DELETE t WHERE a = 1";
const READS: &str = "SELECT 1; SELECT 2";

#[tokio::test]
async fn a_loss_after_the_first_result_of_a_writing_batch_warns() {
    check(&[First(WRITES), Closed], false, true).await;
}

#[tokio::test]
async fn a_loss_after_the_first_result_of_a_reading_batch_is_plain() {
    check(&[First(READS), Closed], false, false).await;
}

#[tokio::test]
async fn a_loss_after_the_script_ended_is_plain() {
    check(&[First(WRITES), End, Closed], false, false).await;
}

#[tokio::test]
async fn a_loss_in_a_reading_batch_after_a_writing_one_is_plain() {
    check(&[First(WRITES), First(READS), Closed], false, false).await;
}

#[tokio::test]
async fn a_loss_after_a_later_result_was_skipped_warns() {
    check(&[First(WRITES), Later(WRITES), Closed], true, true).await;
}

// The parked write has no known end past the bound, and the read behind it is what hears so.
#[cfg(feature = "mongodb")]
#[tokio::test]
async fn a_mongodb_write_parked_past_the_drain_bound_warns_at_the_next_read() {
    use std::time::Duration;
    let drain = Duration::from_millis(50);
    let mut driver = MongoDriver::unreachable(Duration::from_secs(60), drain).await;
    let mut unconfirmed = Unconfirmed::new(Engine::Mongodb, false);
    let statements = driver.start_script("db.t.insertOne({a: 1})\ndb.t.find()");
    let mut script = Script {
        inner: ScriptInner::Mongodb(Box::new(statements)),
        unconfirmed: &mut unconfirmed,
    };
    let write = script.next().await.unwrap().unwrap();
    let waited = tokio::time::timeout(drain, write.execute(Limits::default())).await;
    assert!(waited.is_err(), "the write answered without a server");
    let read = script.next().await.unwrap().unwrap();
    let failure = read.execute(Limits::default()).await.err();
    assert!(
        matches!(failure, Some(ExecuteError::WriteUnconfirmed)),
        "{failure:?}"
    );
}
