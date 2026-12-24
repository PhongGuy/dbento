use super::*;
use crate::ssh_support::engine_tunnel;
use crate::support::{RdFixture, blocked_clients, forced, rd, text};
use dbento_core::export::{
    ExportCancel, ExportError, ExportFormat, ExportJob, ExportOptions, ExportRefusal,
    export_statement,
};
use dbento_core::message::{MessageRead, Position, SourceRef};
use dbento_core::{KeyScan, Secret, SessionOptions, Workspace, connect};
use dbento_testkit::RdUser::{self, Reader, Writer};
use dbento_testkit::{ssh_net, valkey_on};

const ENGINE: Engine = Engine::Redis;
const REASON: &str = "the connection failed";
const NEXT: &str = "GET str";
/// The second word of `CLIENT INFO` on the wire, apart from `CLIENT SETINFO`.
const CLIENT_INFO: &str = "$4\r\nINFO\r\n";
const EVAL: &str = "EVAL \"return redis.call('INCR', KEYS[1])\" 1 n";
/// A command that may write and waits on the server until it is cut.
const BLOCKED: &str = "BLPOP nosuch 0";

/// A `user` session on a fresh index, through a proxy.
async fn behind_as(user: RdUser, opts: SessionOptions) -> (RdFixture, Cutter, Session) {
    let mut fx = rd("").await;
    let cutter = Cutter::start(fx.db.host(), fx.db.port()).await;
    let name = fx.conn(user).name().to_owned();
    let toml = fx.db.connection_toml(&name, user, "");
    let toml = cutter.reroute(&toml, fx.db.host(), fx.db.port());
    std::fs::write(
        fx.dir.path().join("dbento.toml"),
        format!("dbento = 1\n{toml}"),
    )
    .unwrap();
    fx.ws = Workspace::open(fx.dir.path()).unwrap();
    let secret = fx.db.password(user).map(Secret::new);
    let opened = connect(&fx.ws, fx.conn(user), secret, opts);
    let s = within("connect", opened).await.unwrap();
    (fx, cutter, s)
}

/// A writer session on a fresh index, through a proxy.
async fn behind() -> (RdFixture, Cutter, Session) {
    behind_as(Writer, SessionOptions::default()).await
}

/// Whether the counter `n` was raised, read on a connection of its own.
async fn landed(fx: &RdFixture) -> bool {
    within("the check", fx.db.text(&["GET", "n"]))
        .await
        .is_some()
}

/// `r` must be the plain end of the session, with the reason it ended.
fn plainly_ended(r: &Result<(), ExecuteError>) {
    assert!(
        matches!(r, Err(ExecuteError::SessionEnded { reason }) if reason.contains(REASON)),
        "{r:?}"
    );
}

/// Cuts `text` under `cut` at the request holding `needle` after `before` has run. The write
/// must have landed or not as told, and must have been sent and reported once.
async fn cut_write(before: &str, text: &str, needle: &str, cut: Cut, lands: bool) {
    let (fx, cutter, mut s) = behind().await;
    if !before.is_empty() {
        last(&mut s, before).await.unwrap();
    }
    cutter.arm(needle, cut);
    let r = last(&mut s, text).await;
    let did = landed(&fx).await;
    record(ENGINE, &format!("{before} / {text}, {cut:?}"), did, &r);
    let after = aftermath(ENGINE, s, NEXT).await;
    assert_eq!(did, lands, "whether the write landed");
    assert_eq!(cutter.sent(needle).len(), 1, "sent more than once");
    must_warn(ENGINE, &r, REASON, false, &after);
    let [settled, next, closed] = after;
    plainly_ended(&settled);
    plainly_ended(&next);
    assert!(closed.is_ok(), "{closed:?}");
}

/// `cut_write` for a statement that cannot have saved anything: it ends the session plainly.
async fn cut_quietly(before: &str, text: &str, needle: &str) {
    for cut in [ANSWERED, Cut::BeforeServer] {
        let (fx, cutter, mut s) = behind().await;
        if !before.is_empty() {
            last(&mut s, before).await.unwrap();
        }
        cutter.arm(needle, cut);
        let r = last(&mut s, text).await.map(|_| ());
        // Time for a server that kept a queue to apply it after all.
        tokio::time::sleep(QUIET).await;
        let did = landed(&fx).await;
        record(ENGINE, &format!("{before} / {text}, {cut:?}"), did, &r);
        let [settled, next, closed] = aftermath(ENGINE, s, NEXT).await;
        assert!(!did, "it was saved after all");
        plainly_ended(&r);
        must_not_warn(&[&settled, &next, &closed]);
    }
}

#[tokio::test]
async fn a_write_cut_after_its_answer_warns() {
    cut_write("", "INCR n", "INCR", ANSWERED, true).await;
}

#[tokio::test]
async fn a_write_cut_before_the_server_warns() {
    cut_write("", "INCR n", "INCR", Cut::BeforeServer, false).await;
}

#[tokio::test]
async fn a_write_cut_while_the_server_works_warns() {
    let cut = Cut::After(QUIET);
    cut_write("", BLOCKED, "BLPOP", cut, false).await;
}

#[tokio::test]
async fn an_exec_cut_after_its_answer_warns() {
    cut_write("MULTI\nINCR n", "EXEC", "EXEC", ANSWERED, true).await;
}

#[tokio::test]
async fn an_exec_cut_before_the_server_warns() {
    cut_write("MULTI\nINCR n", "EXEC", "EXEC", Cut::BeforeServer, false).await;
}

#[tokio::test]
async fn a_watched_exec_warns() {
    let before = "WATCH n\nMULTI\nINCR n\nGET str";
    cut_write(before, "EXEC", "EXEC", ANSWERED, true).await;
}

#[tokio::test]
async fn a_script_that_writes_warns() {
    cut_write("", EVAL, "EVAL", ANSWERED, true).await;
}

#[tokio::test]
async fn a_cut_read_does_not_warn() {
    cut_quietly("", "GET str", "GET").await;
}

#[tokio::test]
async fn a_write_queued_after_multi_does_not_warn() {
    cut_quietly("MULTI", "INCR n", "INCR").await;
}

#[tokio::test]
async fn an_exec_that_queued_only_reads_does_not_warn() {
    cut_quietly("MULTI\nGET str", "EXEC", "EXEC").await;
}

#[tokio::test]
async fn an_exec_or_a_discard_that_applies_nothing_does_not_warn() {
    cut_quietly("WATCH n", "EXEC", "EXEC").await;
    cut_quietly("MULTI\nINCR n", "DISCARD", "DISCARD").await;
    cut_quietly("MULTI\nINCR n\nDISCARD\nMULTI", "EXEC", "EXEC").await;
}

#[tokio::test]
async fn a_write_the_server_itself_refuses_does_not_warn() {
    let (_fx, cutter, mut s) = behind_as(Reader, forced()).await;
    // A command Dbento cannot classify still goes out, since the user's rights fence it.
    cutter.arm("NOSUCHCMD", ANSWERED);
    let r = last(&mut s, "NOSUCHCMD a").await.map(|_| ());
    let [settled, next, closed] = aftermath(ENGINE, s, NEXT).await;
    assert_eq!(cutter.sent("NOSUCHCMD").len(), 1, "never sent: {r:?}");
    assert!(r.is_err(), "the cut command answered");
    must_not_warn(&[&r, &settled, &next, &closed]);
}

#[tokio::test]
async fn an_idle_cut_does_not_warn() {
    // The first statement after the cut is a read, then a write that was never sent.
    for next in ["GET str", "INCR n"] {
        let (fx, cutter, mut s) = behind().await;
        last(&mut s, "SET other 1").await.unwrap();
        cutter.cut().await;
        let r = last(&mut s, next).await.map(|_| ());
        let did = landed(&fx).await;
        record(ENGINE, &format!("idle cut, then {next}"), did, &r);
        let [settled, after, closed] = aftermath(ENGINE, s, NEXT).await;
        assert!(!did, "it was saved after all");
        assert!(cutter.sent("INCR").is_empty());
        plainly_ended(&r);
        must_not_warn(&[&settled, &after, &closed]);
    }
}

#[tokio::test]
async fn an_idle_cut_then_settle_does_not_warn() {
    let (_fx, cutter, mut s) = behind().await;
    last(&mut s, "SET other 1").await.unwrap();
    cutter.cut().await;
    let [settled, next, closed] = aftermath(ENGINE, s, NEXT).await;
    must_not_warn(&[&settled, &next, &closed]);
}

#[tokio::test]
async fn a_cut_after_an_answered_exec_keeps_its_answer() {
    for cut in [ANSWERED, Cut::BeforeServer] {
        let (fx, cutter, mut s) = behind().await;
        last(&mut s, "MULTI\nINCR n").await.unwrap();
        cutter.arm(CLIENT_INFO, cut);
        let r = last(&mut s, "EXEC").await;
        let did = landed(&fx).await;
        record(ENGINE, &format!("CLIENT INFO after EXEC, {cut:?}"), did, &r);
        let after = aftermath(ENGINE, s, NEXT).await;
        assert!(did, "the EXEC did not land");
        assert_eq!(cutter.sent(CLIENT_INFO).len(), 1);
        assert_eq!(r.unwrap().rows, vec![vec![text("1")]]);
        plainly_ended(&after[0]);
        plainly_ended(&after[1]);
        assert!(after[2].is_ok(), "{after:?}");
    }
}

#[tokio::test]
async fn a_timed_out_write_is_not_reported_again() {
    let mut opts = SessionOptions::default();
    opts.statement_timeout = Some(QUIET);
    let (_fx, _cutter, mut s) = behind_as(Writer, opts).await;
    let r = last(&mut s, BLOCKED).await.map(|_| ());
    assert!(matches!(r, Err(ExecuteError::Timeout)), "{r:?}");
    let [settled, next, closed] = aftermath(ENGINE, s, NEXT).await;
    must_not_warn(&[&settled, &next, &closed]);
}

#[tokio::test]
async fn a_cancelled_write_is_not_reported_again() {
    let (_fx, _cutter, mut s) = behind().await;
    let handle = s.cancel_handle();
    let (r, ()) = tokio::join!(last(&mut s, BLOCKED), async {
        tokio::time::sleep(QUIET).await;
        handle.cancel();
    });
    let r = r.map(|_| ());
    assert!(matches!(r, Err(ExecuteError::Cancelled)), "{r:?}");
    let [settled, next, closed] = aftermath(ENGINE, s, NEXT).await;
    must_not_warn(&[&settled, &next, &closed]);
}

/// Leaves a blocking write behind, then stops `text`, which waits after it, by the statement
/// timeout or by a cancel. The stop keeps its own answer, and what is left of the session.
async fn stopped_behind_a_dropped_write(text: &str, cancel: bool) -> Session {
    let mut opts = SessionOptions::default();
    if !cancel {
        opts.statement_timeout = Some(Duration::from_secs(1));
    }
    let (_fx, _cutter, mut s) = behind_as(Writer, opts).await;
    abandon(&mut s, BLOCKED).await;
    let handle = s.cancel_handle();
    let (r, ()) = tokio::join!(last(&mut s, text), async {
        if cancel {
            tokio::time::sleep(QUIET).await;
            handle.cancel();
        }
    });
    let r = r.map(|_| ());
    match cancel {
        true => assert!(matches!(r, Err(ExecuteError::Cancelled)), "{r:?}"),
        false => assert!(matches!(r, Err(ExecuteError::Timeout)), "{r:?}"),
    }
    s
}

#[tokio::test]
async fn a_write_dropped_before_a_timed_out_statement_is_told_by_the_settle() {
    for text in ["GET str", "INCR n"] {
        let s = stopped_behind_a_dropped_write(text, false).await;
        let after = aftermath(ENGINE, s, NEXT).await;
        must_warn(ENGINE, &after[0], "timed out", false, &after[1..]);
    }
}

#[tokio::test]
async fn a_write_dropped_before_a_cancelled_statement_is_told_by_the_settle() {
    for text in ["GET str", "INCR n"] {
        let s = stopped_behind_a_dropped_write(text, true).await;
        let after = aftermath(ENGINE, s, NEXT).await;
        must_warn(ENGINE, &after[0], "was cancelled", false, &after[1..]);
    }
}

#[tokio::test]
async fn a_write_dropped_before_a_timed_out_statement_is_told_without_a_settle() {
    let s = stopped_behind_a_dropped_write("GET str", false).await;
    let closed = within("close", s.close()).await;
    must_warn(ENGINE, &closed, "timed out", false, &[]);
    let mut s = stopped_behind_a_dropped_write("GET str", false).await;
    let r = last(&mut s, NEXT).await;
    let after = aftermath(ENGINE, s, NEXT).await;
    must_warn(ENGINE, &r, "timed out", false, &after);
}

/// Redis keeps the first transaction open here and its EXEC saves; Valkey aborts it. The refusal
/// does not tell which, so a cut EXEC warns on both.
#[tokio::test]
async fn an_exec_after_a_dropped_multi_and_a_refused_one_warns() {
    let (_fx, cutter, mut s) = behind().await;
    // The server reaches the dropped MULTI only once this has ended.
    abandon(&mut s, "BLPOP nosuch 2").await;
    abandon(&mut s, "MULTI").await;
    let second = last(&mut s, "MULTI").await.map(|_| ());
    assert!(
        matches!(second, Err(ExecuteError::Database { .. })),
        "{second:?}"
    );
    last(&mut s, "INCR n").await.unwrap();
    cutter.arm("EXEC", ANSWERED);
    let r = last(&mut s, "EXEC").await;
    let after = aftermath(ENGINE, s, NEXT).await;
    must_warn(ENGINE, &r, REASON, false, &after);
}

#[tokio::test]
async fn an_exec_after_a_refused_command_does_not_warn() {
    let (fx, cutter, mut s) = behind().await;
    last(&mut s, "MULTI\nINCR n").await.unwrap();
    let refused = last(&mut s, "NOSUCHCMD a").await.map(|_| ());
    assert!(
        matches!(refused, Err(ExecuteError::Database { .. })),
        "{refused:?}"
    );
    assert_eq!(cutter.sent("NOSUCHCMD").len(), 1, "never sent");
    cutter.arm("EXEC", ANSWERED);
    let r = last(&mut s, "EXEC").await.map(|_| ());
    let did = landed(&fx).await;
    let [settled, next, closed] = aftermath(ENGINE, s, NEXT).await;
    assert!(!did, "it was saved after all");
    plainly_ended(&r);
    must_not_warn(&[&settled, &next, &closed]);
}

/// A session whose INCR landed after its caller had gone; its answer never came, and the
/// connection is still up.
async fn dropped_write() -> (RdFixture, Cutter, Session) {
    let (fx, cutter, mut s) = behind().await;
    cutter.arm("INCR", Cut::Stall);
    abandon(&mut s, "INCR n").await;
    cutter.stalled_answer().await;
    assert!(landed(&fx).await, "the dropped write did not land");
    (fx, cutter, s)
}

#[tokio::test]
async fn a_dropped_write_then_a_cut_warns_once() {
    let (_fx, cutter, s) = dropped_write().await;
    cutter.cut().await;
    let after = aftermath(ENGINE, s, NEXT).await;
    warned_once(&after);
}

#[tokio::test]
async fn a_dropped_write_warns_at_the_next_statement_without_a_settle() {
    let (_fx, cutter, mut s) = dropped_write().await;
    cutter.cut().await;
    let r = last(&mut s, NEXT).await;
    let after = aftermath(ENGINE, s, NEXT).await;
    must_warn(ENGINE, &r, REASON, false, &after);
}

#[tokio::test]
async fn a_dropped_write_then_a_cut_and_only_a_close_warns() {
    let (_fx, cutter, s) = dropped_write().await;
    cutter.cut().await;
    let closed = within("close", s.close()).await;
    must_warn(ENGINE, &closed, REASON, false, &[]);
}

#[tokio::test]
async fn a_close_that_gives_up_a_dropped_writes_answer_warns() {
    let (_fx, _cutter, s) = dropped_write().await;
    let closed = within("close", s.close()).await;
    must_warn(ENGINE, &closed, "before the server answered", false, &[]);
}

#[tokio::test]
async fn a_failed_browse_leaves_the_warning_to_the_session() {
    for call in ["keys", "catalog", "messages"] {
        let (fx, cutter, mut s) = dropped_write().await;
        cutter.cut().await;
        let failed = match call {
            "keys" => {
                let scan = KeyScan::new(fx.db.index());
                within(call, s.scan_keys(&scan)).await.is_err()
            }
            "catalog" => within(call, s.schemas()).await.is_err(),
            _ => {
                let from = SourceRef::redis(fx.db.index(), b"stream".to_vec());
                let read = MessageRead::follow(from, Position::Start, Duration::ZERO);
                within(call, s.read_messages(&read)).await.is_err()
            }
        };
        assert!(failed, "{call} answered over a cut connection");
        let after = aftermath(ENGINE, s, NEXT).await;
        must_warn(ENGINE, &after[0], REASON, false, &after[1..]);
    }
}

#[tokio::test]
async fn a_dropped_write_answered_since_does_not_warn() {
    let (_fx, cutter, mut s) = behind().await;
    // The server unblocks the dropped command itself, and the read's answer comes after its.
    abandon(&mut s, "BLPOP nosuch 1").await;
    last(&mut s, "GET str").await.unwrap();
    cutter.cut().await;
    let [settled, next, closed] = aftermath(ENGINE, s, NEXT).await;
    must_not_warn(&[&settled, &next, &closed]);
}

#[tokio::test]
async fn a_dropped_read_then_a_cut_does_not_warn() {
    let (_fx, cutter, mut s) = behind().await;
    cutter.arm("GET", Cut::Stall);
    abandon(&mut s, "GET str").await;
    cutter.stalled_answer().await;
    cutter.cut().await;
    let [settled, next, closed] = aftermath(ENGINE, s, NEXT).await;
    must_not_warn(&[&settled, &next, &closed]);
}

#[tokio::test]
async fn a_gated_script_never_warns() {
    let (fx, cutter, mut s) = behind().await;
    let job = |text: &str| {
        let out = fx.dir.path().join("out.csv");
        ExportJob::new(text, ExportFormat::Csv, &out, ExportOptions::default())
    };
    let stop = ExportCancel::new();
    let refused = export_statement(&mut s, job("INCR n"), &stop, &|_| {});
    let refused = within("the refused export", refused).await;
    assert!(
        matches!(refused, Err(ExportError::Refused(ExportRefusal::Writes))),
        "{refused:?}"
    );
    cutter.arm("GET", ANSWERED);
    let cut = export_statement(&mut s, job("GET str"), &stop, &|_| {});
    let cut = within("the cut export", cut).await;
    match cut {
        Err(ExportError::Execute(e) | ExportError::SessionLost(e)) => {
            assert!(!e.write_unconfirmed(), "{e:?}");
        }
        other => panic!("{other:?}"),
    }
    let [settled, next, closed] = aftermath(ENGINE, s, NEXT).await;
    must_not_warn(&[&settled, &next, &closed]);
}

#[tokio::test]
async fn over_ssh_a_cut_write_warns_and_an_idle_cut_does_not() {
    let net = ssh_net().await;
    let (db, on) = valkey_on(net.network(), false).await;
    let body = format!(
        "engine = \"redis\"\nhost = \"{}\"\nport = 6379\ndatabase = \"0\"\nsecret = \"none\"\ntls = \"off\"",
        on.alias
    );
    let tunnel = engine_tunnel(&net, "rd", &body, &[]);
    tunnel.trust(&net);
    // The server closes the connections itself, the asking one excepted.
    let kill = || async {
        let killed = db.int(&["CLIENT", "KILL", "TYPE", "normal"]);
        assert!(within("the kill", killed).await > 0);
        tokio::time::sleep(QUIET).await;
    };

    let mut s = within("connect", tunnel.session("rd", None)).await.unwrap();
    last(&mut s, "SET other 1").await.unwrap();
    kill().await;
    let r = last(&mut s, "INCR n").await.map(|_| ());
    plainly_ended(&r);
    let [settled, next, closed] = aftermath(ENGINE, s, NEXT).await;
    must_not_warn(&[&settled, &next, &closed]);

    let mut s = within("connect", tunnel.session("rd", None)).await.unwrap();
    let (r, ()) = tokio::join!(last(&mut s, BLOCKED), async {
        within("the block", blocked_clients(&db, 1)).await;
        kill().await;
    });
    let after = aftermath(ENGINE, s, NEXT).await;
    must_warn(ENGINE, &r, REASON, false, &after);
}
