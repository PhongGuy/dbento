use super::*;
use crate::support::{DyFixture, dy};
use dbento_core::{SessionOptions, Workspace};

const ENGINE: Engine = Engine::Dynamodb;
const REASON: &str = "dispatch failure";
const NEXT: &str = "SELECT * FROM \"h\"";
const INSERT: &str = "INSERT INTO \"h\" VALUE {'id': 'lost', 'v': '1'}";
const SELECT: &str = "SELECT v FROM \"h\" WHERE id = 'x'";
/// What every PartiQL request carries, in the head that names its operation.
const STATEMENT: &str = "DynamoDB_20120810.ExecuteStatement";

/// A proxy to an HTTP server that closes after each answer, which the client must not see.
async fn keeping_alive(host: &str, port: u16) -> Cutter {
    Cutter::serve(host, port, true).await
}

/// Cuts every connection and refuses new ones.
async fn refuse(cutter: &mut Cutter) {
    cutter.accepting.abort();
    let _ = (&mut cutter.accepting).await;
    cutter.cut().await;
}

/// A session through a proxy that has run one write, so the table's keys are cached and the
/// next statement is a single request on a pooled connection.
async fn behind() -> (DyFixture, Cutter, Session) {
    let mut fx = dy("").await;
    let direct = fx.db.endpoint().to_owned();
    let address = direct.strip_prefix("http://").unwrap();
    let (host, port) = address.split_once(':').unwrap();
    let cutter = keeping_alive(host, port.parse().unwrap()).await;
    let here = format!("http://127.0.0.1:{}", cutter.port);
    let toml = fx.db.connection_toml("moto", "").replace(&direct, &here);
    std::fs::write(
        fx.dir.path().join("dbento.toml"),
        format!("dbento = 1\n{toml}"),
    )
    .unwrap();
    fx.ws = Workspace::open(fx.dir.path()).unwrap();
    let mut s = within("connect", fx.session(SessionOptions::default())).await;
    let first = "INSERT INTO \"h\" VALUE {'id': 'first', 'v': '1'}";
    last(&mut s, first).await.unwrap();
    (fx, cutter, s)
}

/// Whether the cut INSERT is there beside the first one, read by the native client.
async fn landed(fx: &DyFixture) -> bool {
    within("the check", fx.db.count("h")).await == 2
}

/// Cuts an INSERT under `cut`, on a new connection when `fresh` and on the pooled one
/// otherwise, and proves which one carried it.
async fn cut_write(cut: Cut, fresh: bool, lands: bool) {
    let (fx, cutter, mut s) = behind().await;
    if fresh {
        cutter.cut().await;
    }
    let before = cutter.sent(STATEMENT).len();
    cutter.arm(STATEMENT, cut);
    let r = last(&mut s, INSERT).await;
    let sent = cutter.sent(STATEMENT).split_off(before);
    let did = landed(&fx).await;
    let case = format!("INSERT, {cut:?}, fresh: {fresh}, sent (connection, place): {sent:?}");
    record(ENGINE, &case, did, &r);
    let after = aftermath(ENGINE, s, NEXT).await;
    assert_eq!(did, lands, "whether the write landed");
    assert_eq!(sent.len(), 1, "sent more than once");
    assert_eq!(sent[0].1 == 0, fresh, "the wrong connection carried it");
    must_warn(ENGINE, &r, REASON, true, &after);
    assert!(
        after.iter().all(Result::is_ok),
        "no longer usable: {after:?}"
    );
}

#[tokio::test]
async fn a_write_cut_after_its_answer_on_a_fresh_connection_warns() {
    cut_write(ANSWERED, true, true).await;
}

#[tokio::test]
async fn a_write_cut_before_the_server_on_a_fresh_connection_warns() {
    cut_write(Cut::BeforeServer, true, false).await;
}

#[tokio::test]
async fn a_write_cut_after_its_answer_on_a_reused_connection_warns() {
    cut_write(ANSWERED, false, true).await;
}

#[tokio::test]
async fn a_write_cut_before_the_server_on_a_reused_connection_warns() {
    cut_write(Cut::BeforeServer, false, false).await;
}

#[tokio::test]
async fn a_read_cut_once_is_sent_again_and_answers() {
    let (_fx, cutter, mut s) = behind().await;
    let before = cutter.sent(STATEMENT).len();
    cutter.arm(STATEMENT, ANSWERED);
    let r = last(&mut s, SELECT).await.map(|_| ());
    let sent = cutter.sent(STATEMENT).len() - before;
    record(ENGINE, &format!("SELECT cut once, sent {sent}"), false, &r);
    assert!(r.is_ok());
    assert_eq!(sent, 2);
}

#[tokio::test]
async fn a_read_cut_every_time_does_not_warn() {
    for cut in [ANSWERED, Cut::BeforeServer] {
        let (_fx, cutter, mut s) = behind().await;
        let before = cutter.sent(STATEMENT).len();
        cutter.arm_times(STATEMENT, cut, 3);
        let r = last(&mut s, SELECT).await.map(|_| ());
        let sent = cutter.sent(STATEMENT).len() - before;
        record(ENGINE, &format!("SELECT, {cut:?}, sent {sent}"), false, &r);
        let [settled, next, closed] = aftermath(ENGINE, s, NEXT).await;
        assert!(r.is_err());
        must_not_warn(&[&r, &settled, &next, &closed]);
    }
}

#[tokio::test]
async fn a_write_to_a_refused_endpoint_does_not_warn() {
    let (fx, mut cutter, mut s) = behind().await;
    let before = cutter.sent(STATEMENT).len();
    refuse(&mut cutter).await;
    let r = last(&mut s, INSERT).await.map(|_| ());
    let did = landed(&fx).await;
    record(ENGINE, "INSERT to a refused endpoint", did, &r);
    let [settled, next, closed] = aftermath(ENGINE, s, NEXT).await;
    assert!(!did && r.is_err());
    assert_eq!(cutter.sent(STATEMENT).len(), before);
    must_not_warn(&[&r, &settled, &next, &closed]);
}

#[tokio::test]
async fn a_write_after_an_idle_cut_is_saved_once() {
    let (fx, cutter, mut s) = behind().await;
    cutter.cut().await;
    let before = cutter.sent(STATEMENT).len();
    let r = last(&mut s, INSERT).await.map(|_| ());
    let sent = cutter.sent(STATEMENT).split_off(before);
    let did = landed(&fx).await;
    let case = format!("INSERT after an idle cut, sent {sent:?}");
    record(ENGINE, &case, did, &r);
    assert!(r.is_ok() && did);
    assert_eq!(sent.len(), 1);
}

#[tokio::test]
async fn a_dropped_write_leaves_the_session_open() {
    let (fx, cutter, mut s) = behind().await;
    let before = cutter.sent(STATEMENT).len();
    cutter.arm(STATEMENT, Cut::Stall);
    abandon(&mut s, INSERT).await;
    // Dropping the request closes its connection, so the server may still be at work.
    tokio::time::sleep(QUIET).await;
    cutter.cut().await;
    let did = landed(&fx).await;
    println!("Dynamodb | dropped INSERT, then the cut | landed: {did}");
    let after = aftermath(ENGINE, s, NEXT).await;
    assert_eq!(cutter.sent(STATEMENT).len() - before, 2, "resent");
    assert!(after[1].is_ok(), "{after:?}");
}
