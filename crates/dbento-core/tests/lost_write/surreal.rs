use super::*;
use dbento_core::{Secret, SessionOptions, Workspace, connect};
use dbento_testkit::{SrDb, surreal_db};

const ENGINE: Engine = Engine::Surrealdb;
const REASON: &str = "the connection to the server was lost";
const NEXT: &str = "RETURN 1";
/// One unit whose COMMIT comes a second after its write.
const SLOW_TXN: &str = "BEGIN; CREATE a:1; SLEEP 1s; COMMIT";

/// A root session on a fresh database, through a proxy.
async fn behind() -> (SrDb, Cutter, Session) {
    behind_with("").await
}

/// `behind`, with `extra` settings on the connection.
async fn behind_with(extra: &str) -> (SrDb, Cutter, Session) {
    let db = surreal_db().await;
    let cutter = Cutter::start(db.host(), db.port()).await;
    let toml = db.connection_toml("sr", Some(("root", "root")), extra);
    let toml = toml.replace(
        &format!("port = {}\n", db.port()),
        &format!("port = {}\n", cutter.port),
    );
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("dbento.toml"),
        format!("dbento = 1\n{toml}"),
    )
    .unwrap();
    let ws = Workspace::open(dir.path()).unwrap();
    let conn = ws.declared("sr").unwrap();
    let secret = Some(Secret::new(db.password()));
    let opened = connect(&ws, conn, secret, SessionOptions::default());
    let s = within("connect", opened).await.unwrap();
    (db, cutter, s)
}

async fn rows(db: &SrDb, table: &str) -> u64 {
    within("the check", db.count(table)).await
}

/// Runs `text` with its request cut under `cut`; `a` must then hold `lands` rows, read
/// after `settling` has passed.
async fn cut_write(text: &str, cut: Cut, settling: Duration, lands: u64) {
    let (db, cutter, mut s) = behind().await;
    let before = cutter.sent("").len();
    cutter.arm("", cut);
    let r = last(&mut s, text).await;
    let requests = cutter.sent("").len() - before;
    tokio::time::sleep(settling).await;
    let held = rows(&db, "a").await;
    record(ENGINE, &format!("{text}, {cut:?}"), held > 0, &r);
    let after = aftermath(ENGINE, s, NEXT).await;
    assert_eq!(held, lands, "the rows that landed");
    assert_eq!(requests, 1, "sent more than once");
    must_warn(ENGINE, &r, REASON, false, &after);
}

#[tokio::test]
async fn a_write_cut_after_its_answer_warns() {
    cut_write("CREATE a:1", ANSWERED, Duration::ZERO, 1).await;
}

#[tokio::test]
async fn a_write_cut_before_the_server_warns() {
    cut_write("CREATE a:1", Cut::BeforeServer, Duration::ZERO, 0).await;
}

#[tokio::test]
async fn a_committed_transaction_cut_after_its_answer_warns() {
    let text = "BEGIN; CREATE a:1; COMMIT";
    cut_write(text, ANSWERED, Duration::ZERO, 1).await;
}

#[tokio::test]
async fn a_committed_transaction_cut_in_its_last_answer_warns() {
    // What the server says before the COMMIT passes; what it says at the COMMIT is lost.
    let cut = Cut::AfterAnswer(Duration::from_millis(500));
    cut_write(SLOW_TXN, cut, Duration::ZERO, 1).await;
}

/// Nothing is saved, yet a cut at the COMMIT itself looks the same from here, so it warns too.
#[tokio::test]
async fn a_transaction_cut_before_its_commit_saves_nothing_but_warns() {
    let (db, cutter, mut s) = behind().await;
    cutter.arm("", Cut::After(Duration::from_millis(300)));
    let r = last(&mut s, SLOW_TXN).await.map(|_| ());
    // Long past the sleep, so a server that ran on would have committed by now.
    tokio::time::sleep(Duration::from_secs(3)).await;
    let held = rows(&db, "a").await;
    record(ENGINE, "transaction cut before COMMIT", held > 0, &r);
    let after = aftermath(ENGINE, s, NEXT).await;
    assert_eq!(held, 0);
    must_warn(ENGINE, &r, REASON, false, &after);
}

#[tokio::test]
async fn a_cut_read_does_not_warn() {
    for cut in [ANSWERED, Cut::BeforeServer] {
        let (db, cutter, mut s) = behind().await;
        within("the seed", db.admin("CREATE a:1")).await;
        cutter.arm("", cut);
        let r = last(&mut s, "SELECT * FROM a").await.map(|_| ());
        record(ENGINE, &format!("SELECT, {cut:?}"), false, &r);
        let [settled, next, closed] = aftermath(ENGINE, s, NEXT).await;
        assert!(r.is_err());
        must_not_warn(&[&r, &settled, &next, &closed]);
    }
}

#[tokio::test]
async fn an_idle_cut_does_not_warn() {
    for next in ["SELECT * FROM a", "CREATE a:2"] {
        let (db, cutter, mut s) = behind().await;
        last(&mut s, "CREATE a:1").await.unwrap();
        cutter.cut().await;
        let r = last(&mut s, next).await.map(|_| ());
        let held = rows(&db, "a").await;
        record(ENGINE, &format!("idle cut, then {next}"), held > 1, &r);
        let [settled, after, closed] = aftermath(ENGINE, s, NEXT).await;
        assert!(r.is_err());
        assert_eq!(held, 1);
        must_not_warn(&[&r, &settled, &after, &closed]);
    }
}

#[tokio::test]
async fn an_idle_cut_then_settle_does_not_warn() {
    let (_db, cutter, mut s) = behind().await;
    last(&mut s, "CREATE a:1").await.unwrap();
    cutter.cut().await;
    println!("Surrealdb | idle cut, then settle");
    let [settled, next, closed] = aftermath(ENGINE, s, NEXT).await;
    must_not_warn(&[&settled, &next, &closed]);
}

#[tokio::test]
async fn a_transaction_cannot_stay_open_past_its_unit() {
    let (db, _cutter, mut s) = behind().await;
    let begun = last(&mut s, "BEGIN").await.map(|_| ());
    record(ENGINE, "BEGIN alone", false, &begun);
    let created = last(&mut s, "CREATE a:1").await.map(|_| ());
    let held = rows(&db, "a").await;
    record(ENGINE, "CREATE in the next script", held > 0, &created);
    let open = last(&mut s, "BEGIN; CREATE b:1").await.map(|_| ());
    let kept = rows(&db, "b").await;
    record(ENGINE, "BEGIN; CREATE without COMMIT", kept > 0, &open);
    let late = last(&mut s, "COMMIT").await.map(|_| ());
    let kept_late = rows(&db, "b").await;
    record(ENGINE, "COMMIT in a later script", kept_late > 0, &late);
    // The write after a lone BEGIN is saved at once, and an unfinished span never is.
    assert_eq!((held, kept, kept_late), (1, 0, 0));
}

#[tokio::test]
async fn a_second_unit_cut_after_the_first_result_warns() {
    let (db, cutter, mut s) = behind().await;
    let mut script = s.script("CREATE a:1; CREATE b:1");
    let first = within("next", script.next()).await.unwrap().unwrap();
    within(
        "the first",
        crate::support::collect(first, Limits::default()),
    )
    .await
    .unwrap();
    cutter.arm("", ANSWERED);
    let second = within("next", script.next()).await.unwrap().unwrap();
    let r = within(
        "the second",
        crate::support::collect(second, Limits::default()),
    )
    .await;
    drop(script);
    let held = (rows(&db, "a").await, rows(&db, "b").await);
    record(ENGINE, "second of two units", held.1 > 0, &r);
    let after = aftermath(ENGINE, s, NEXT).await;
    assert_eq!(held, (1, 1));
    must_warn(ENGINE, &r, REASON, false, &after);
}

#[tokio::test]
async fn a_unit_cut_between_its_writes_warns() {
    // The LET keeps all of it in one unit; the cut falls in the sleep between the writes.
    let text = "LET $x = 1; CREATE a:1; SLEEP 1s; CREATE b:1";
    let (db, cutter, mut s) = behind().await;
    cutter.arm("", Cut::After(Duration::from_millis(500)));
    let ran = within(text, run(&mut s, text, Limits::default())).await;
    for (at, r) in ran.iter().enumerate() {
        println!("  result {at}: {}", shown(ENGINE, r));
    }
    tokio::time::sleep(Duration::from_secs(3)).await;
    let held = (rows(&db, "a").await, rows(&db, "b").await);
    println!("Surrealdb | unit cut between two writes | a, b: {held:?}");
    let after = aftermath(ENGINE, s, NEXT).await;
    assert_eq!(held.0, 1);
    must_warn(ENGINE, ran.last().unwrap(), REASON, false, &after);
}

#[tokio::test]
async fn a_dropped_write_then_a_cut_warns_once() {
    let (db, cutter, mut s) = behind().await;
    cutter.arm("", Cut::Stall);
    abandon(&mut s, "CREATE a:1").await;
    cutter.stalled_answer().await;
    cutter.cut().await;
    let held = rows(&db, "a").await;
    println!("Surrealdb | dropped CREATE, then the cut | rows: {held}");
    let after = aftermath(ENGINE, s, NEXT).await;
    assert_eq!(held, 1);
    must_warn(ENGINE, &after[0], REASON, false, &after[1..]);
}

#[tokio::test]
async fn a_failed_browse_leaves_the_warning_for_the_settle() {
    let (_db, cutter, mut s) = behind().await;
    cutter.arm("", Cut::Stall);
    abandon(&mut s, "CREATE a:1").await;
    cutter.stalled_answer().await;
    cutter.cut().await;
    let browsed = within("the browse", s.schemas()).await;
    assert!(browsed.is_err());
    let after = aftermath(ENGINE, s, NEXT).await;
    must_warn(ENGINE, &after[0], REASON, false, &after[1..]);
}

/// The caller hears its own statement's error, and the settle tells of the write behind it.
#[tokio::test]
async fn a_cut_behind_a_failed_statement_is_told_by_the_settle() {
    let text = "LET $x = 1; THROW 'early'; SLEEP 1s; CREATE a:1";
    let (_db, cutter, mut s) = behind().await;
    cutter.arm("", Cut::After(Duration::from_millis(500)));
    let r = last(&mut s, text).await.map(|_| ());
    record(ENGINE, text, false, &r);
    let after = aftermath(ENGINE, s, NEXT).await;
    assert!(
        matches!(&r, Err(ExecuteError::Database { message, .. }) if message.contains("early")),
        "{r:?}"
    );
    must_warn(ENGINE, &after[0], REASON, false, &after[1..]);
}

/// A read-only session runs each unit in a transaction it always cancels, so nothing is saved.
#[tokio::test]
async fn a_fenced_call_cut_while_it_runs_does_not_warn() {
    let (db, cutter, mut s) = behind_with("read_only = true").await;
    let define = "DEFINE FUNCTION fn::w() { CREATE a:1; SLEEP 1s; RETURN 1; }";
    within("the seed", db.admin(define)).await;
    // The first request opens the fence, so the cut is timed to fall in the call after it.
    cutter.arm("", Cut::After(Duration::from_millis(500)));
    let r = last(&mut s, "RETURN fn::w()").await.map(|_| ());
    let held = rows(&db, "a").await;
    record(ENGINE, "fenced call", held > 0, &r);
    let [settled, next, closed] = aftermath(ENGINE, s, NEXT).await;
    assert!(r.is_err());
    assert_eq!(held, 0);
    must_not_warn(&[&r, &settled, &next, &closed]);
}

#[tokio::test]
async fn a_cut_use_does_not_warn() {
    let (db, cutter, mut s) = behind().await;
    cutter.arm("", ANSWERED);
    let r = last(&mut s, &format!("USE DB {}", db.database())).await;
    let r = r.map(|_| ());
    record(ENGINE, "USE", false, &r);
    let [settled, next, closed] = aftermath(ENGINE, s, NEXT).await;
    assert!(r.is_err());
    must_not_warn(&[&r, &settled, &next, &closed]);
}

#[tokio::test]
async fn a_dropped_write_then_a_cut_and_only_a_close_warns() {
    let (db, cutter, mut s) = behind().await;
    cutter.arm("", Cut::Stall);
    abandon(&mut s, "CREATE a:1").await;
    cutter.stalled_answer().await;
    cutter.cut().await;
    let held = rows(&db, "a").await;
    let closed = within("close", s.close()).await;
    record(
        ENGINE,
        "dropped CREATE, the cut, then close",
        held > 0,
        &closed,
    );
    assert_eq!(held, 1);
    must_warn(ENGINE, &closed, REASON, false, &[]);
}

#[tokio::test]
async fn a_dropped_read_then_a_cut_does_not_warn() {
    let (_db, cutter, mut s) = behind().await;
    cutter.arm("", Cut::Stall);
    abandon(&mut s, "RETURN 2").await;
    cutter.stalled_answer().await;
    cutter.cut().await;
    println!("Surrealdb | dropped RETURN, then the cut");
    let [settled, next, closed] = aftermath(ENGINE, s, NEXT).await;
    must_not_warn(&[&settled, &next, &closed]);
}

/// Three statements to the server and one to Dbento, whose class names no write. What the
/// uncounted ones did is unknown, so a cut warns once the server has told its count.
#[tokio::test]
async fn a_cut_warns_when_the_server_ran_more_than_was_counted() {
    let text = "RETURN true || 1.. / 2; SLEEP 1s; RETURN 7 / 2";
    let (_db, _cutter, mut s) = behind().await;
    let ran = last(&mut s, text).await.unwrap();
    assert_eq!(ran.outcome.extra_results, 2);
    let cut = Cut::After(Duration::from_millis(500));
    cut_write(text, cut, Duration::ZERO, 0).await;
}
