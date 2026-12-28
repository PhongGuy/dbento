//! What a failed Redis write saved, on a real server: the errors the driver calls proof really
//! changed nothing, and the ones a script or a transaction can give after a write prove nothing.
#![cfg(feature = "redis")]

use std::collections::BTreeSet;

use crate::support::{Cell, RdFixture, code_of, failure, rd, rd_on, read};
use dbento_core::{Engine, Session, SessionOptions, WriteFate};
use dbento_testkit::{RdUser, RedisDb, private_redis_db};
use redis::Value;

const REFUSALS: &str = include_str!("fixtures/redis/refusals.txt");

/// The refused command lines, without the notes above them.
fn refusals() -> impl Iterator<Item = &'static str> {
    REFUSALS
        .lines()
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
}

/// Every command `refusals` names.
fn names() -> BTreeSet<&'static str> {
    refusals()
        .filter_map(|l| l.split_whitespace().next())
        .collect()
}

/// An index that holds only the keys the refusals name, one of each type.
async fn laid_out() -> RdFixture {
    lay_out(rd("").await).await
}

async fn lay_out(fx: RdFixture) -> RdFixture {
    let lines: [&[&str]; 11] = [
        &["FLUSHDB"],
        &["SET", "str", "x"],
        &["SET", "max", "9223372036854775807"],
        &["HSET", "hash", "f", "x", "max", "9223372036854775807"],
        &["RPUSH", "list", "a", "b"],
        &["SADD", "set", "m"],
        &["ZADD", "zset", "1", "a", "inf", "top"],
        &["XADD", "stream", "1-1", "f", "v"],
        &["XADD", "stream", "5-0", "f", "v"],
        &["XGROUP", "CREATE", "stream", "g", "0"],
        &[
            "XREADGROUP",
            "GROUP",
            "g",
            "c",
            "COUNT",
            "1",
            "STREAMS",
            "stream",
            ">",
        ],
    ];
    for args in lines {
        admin(&fx.db, args).await;
    }
    fx
}

/// Runs `args` as the admin; it must not fail.
async fn admin(db: &RedisDb, args: &[&str]) -> Value {
    let reply = db.cmd(args).await;
    assert!(
        !matches!(reply, Value::ServerError(_)),
        "{args:?}: {reply:?}"
    );
    reply
}

async fn writer(fx: &RdFixture) -> Session {
    fx.session(RdUser::Writer, SessionOptions::default()).await
}

/// Every key with its serialized value and its expiry.
async fn snapshot(db: &RedisDb) -> Vec<(Vec<u8>, Vec<u8>, i64)> {
    let mut conn = db.connection(RdUser::Admin).await;
    let mut keys = redis::cmd("KEYS")
        .arg("*")
        .query_async::<Vec<Vec<u8>>>(&mut conn)
        .await
        .unwrap();
    keys.sort();
    let mut all = Vec::new();
    for key in keys {
        let dump = redis::cmd("DUMP")
            .arg(key.as_slice())
            .query_async::<Vec<u8>>(&mut conn)
            .await
            .unwrap();
        let expires = redis::cmd("PEXPIRETIME")
            .arg(key.as_slice())
            .query_async::<i64>(&mut conn)
            .await
            .unwrap();
        all.push((key, dump, expires));
    }
    all
}

/// The code `line` fails with, and what its error says of the write.
async fn fails(s: &mut Session, line: &str) -> (String, WriteFate) {
    let e = failure(s, line).await;
    let fate = e.write_fate(Engine::Redis, line);
    let told = e.unsure_write(Engine::Redis, line);
    assert_eq!(
        told.is_some(),
        fate == WriteFate::Unknown,
        "{line}: {told:?}"
    );
    (code_of(e), fate)
}

fn failed_for_sure(code: &str) -> (String, WriteFate) {
    (code.to_owned(), WriteFate::NotSaved)
}

fn unsure(code: &str) -> (String, WriteFate) {
    (code.to_owned(), WriteFate::Unknown)
}

#[tokio::test]
async fn a_listed_command_that_fails_changed_nothing_and_says_so() {
    let fx = laid_out().await;
    let mut s = writer(&fx).await;
    let before = snapshot(&fx.db).await;
    assert_eq!(before.len(), 7);
    // The bare names add a wrong number of words for each command.
    for line in names().into_iter().chain(refusals()) {
        let (code, fate) = fails(&mut s, line).await;
        assert!(
            matches!(code.as_str(), "ERR" | "WRONGTYPE"),
            "{line}: {code}"
        );
        assert_eq!(snapshot(&fx.db).await, before, "{line} changed something");
        assert_eq!(fate, WriteFate::NotSaved, "{line}: {code}");
    }
}

/// `name` with as many words as it needs at least, and whether it is refused out of memory.
async fn shortest(db: &RedisDb, name: &str) -> (String, bool) {
    let reply = admin(db, &["COMMAND", "INFO", name]).await;
    let Value::Array(infos) = reply else {
        panic!("{name}: {reply:?}")
    };
    let Some(Value::Array(entry)) = infos.first() else {
        panic!("{name}: {infos:?}")
    };
    let (Value::Int(arity), Value::Array(flags) | Value::Set(flags)) = (&entry[1], &entry[2])
    else {
        panic!("{name}: {entry:?}")
    };
    let words = usize::try_from(arity.unsigned_abs()).unwrap();
    let line = format!("{name}{}", " str".repeat(words - 1));
    let needs_memory = flags.contains(&Value::SimpleString("denyoom".to_owned()));
    (line, needs_memory)
}

#[tokio::test]
async fn a_listed_command_the_server_never_started_changed_nothing_and_says_so() {
    // Both settings are the whole server's, so it runs on one of its own.
    let fx = lay_out(rd_on(private_redis_db().await, "")).await;
    let mut s = writer(&fx).await;
    let mut lines = Vec::new();
    for name in names() {
        lines.push(shortest(&fx.db, name).await);
    }
    let before = snapshot(&fx.db).await;

    admin(&fx.db, &["CONFIG", "SET", "maxmemory", "1"]).await;
    let mut refused = 0;
    for (line, _) in lines.iter().filter(|(_, needs_memory)| *needs_memory) {
        assert_eq!(fails(&mut s, line).await, failed_for_sure("OOM"), "{line}");
        refused += 1;
    }
    assert!(refused > 10, "only {refused} commands need memory");
    admin(&fx.db, &["CONFIG", "SET", "maxmemory", "0"]).await;
    assert_eq!(snapshot(&fx.db).await, before);

    // A replica of a server that is not there keeps its keys and refuses every write.
    admin(&fx.db, &["REPLICAOF", "127.0.0.1", "1"]).await;
    for (line, _) in &lines {
        let got = fails(&mut s, line).await;
        assert_eq!(got, failed_for_sure("READONLY"), "{line}");
    }
    assert_eq!(snapshot(&fx.db).await, before);
}

#[tokio::test]
async fn a_write_the_acl_refuses_is_proven_only_with_one_key() {
    let fx = laid_out().await;
    let (name, pw) = fx.db.create_user("nowrite", "~* &* +@all -set -del").await;
    let mut s = fx
        .session_for(&name, &pw, SessionOptions::default())
        .await
        .unwrap();
    let before = snapshot(&fx.db).await;
    for line in ["SET gone v", "DEL str"] {
        let got = fails(&mut s, line).await;
        assert_eq!(got, failed_for_sure("NOPERM"), "{line}");
    }
    // Something between Dbento and the server may split the keys of one command.
    assert_eq!(fails(&mut s, "DEL str list").await, unsure("NOPERM"));
    assert_eq!(snapshot(&fx.db).await, before);
}

#[tokio::test]
async fn a_command_the_server_does_not_know_never_ran() {
    let fx = laid_out().await;
    let mut s = writer(&fx).await;
    for line in ["NOSUCHCMD str v", "nosuchcmd"] {
        assert_eq!(fails(&mut s, line).await, failed_for_sure("ERR"), "{line}");
    }
    // The command exists, only its second word does not.
    assert_eq!(fails(&mut s, "XGROUP NOSUCH stream").await, unsure("ERR"));
}

#[tokio::test]
async fn a_command_that_is_not_listed_stays_unknown() {
    let fx = laid_out().await;
    let mut s = writer(&fx).await;
    for (line, code) in [
        ("RENAME gone other", "ERR"),
        ("LMOVE str list LEFT LEFT", "WRONGTYPE"),
        // Servers before 7.0.11 leave an empty hash behind one of its errors.
        ("HINCRBYFLOAT hash f 1", "ERR"),
    ] {
        assert_eq!(fails(&mut s, line).await, unsure(code), "{line}");
    }
}

#[tokio::test]
async fn a_script_that_wrote_and_then_failed_stays_unknown_whatever_its_error_says() {
    let fx = laid_out().await;
    let mut s = writer(&fx).await;
    for (n, (error, code)) in [
        ("READONLY copied", "READONLY"),
        ("WRONGTYPE copied", "WRONGTYPE"),
        ("EXECABORT copied", "EXECABORT"),
        (
            "ERR unknown command 'EVAL', with args beginning with: ",
            "ERR",
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let key = format!("wrote:{n}");
        let eval = format!(
            "EVAL \"redis.call('SET', KEYS[1], 'v') return redis.error_reply(ARGV[1])\" 1 {key} \
             \"{error}\""
        );
        assert_eq!(fails(&mut s, &eval).await, unsure(code), "{error}");
        assert_eq!(fx.db.text(&["GET", &key]).await.as_deref(), Some("v"));
    }
}

#[tokio::test]
async fn a_function_that_wrote_and_then_failed_stays_unknown() {
    let fx = laid_out().await;
    let mut s = writer(&fx).await;
    let library = "#!lua name=dbento_fate\n\
                   redis.register_function('dbento_fate', function(keys)\n\
                   redis.call('SET', keys[1], 'v')\n\
                   return redis.error_reply('OOM copied')\n\
                   end)";
    admin(&fx.db, &["FUNCTION", "LOAD", "REPLACE", library]).await;
    let got = fails(&mut s, "FCALL dbento_fate 1 wrote").await;
    admin(&fx.db, &["FUNCTION", "DELETE", "dbento_fate"]).await;
    assert_eq!(got, unsure("OOM"));
    assert_eq!(fx.db.text(&["GET", "wrote"]).await.as_deref(), Some("v"));
}

#[tokio::test]
async fn a_transaction_the_server_aborted_saved_nothing() {
    let fx = laid_out().await;
    let mut s = writer(&fx).await;
    let before = snapshot(&fx.db).await;
    read(&mut s, "MULTI").await;
    read(&mut s, "SET gone v").await;
    assert_eq!(fails(&mut s, "SET gone").await, failed_for_sure("ERR"));
    assert_eq!(fails(&mut s, "EXEC").await, failed_for_sure("EXECABORT"));
    assert_eq!(snapshot(&fx.db).await, before);
    // No transaction is open, so this error is not the one that aborts one.
    assert_eq!(fails(&mut s, "EXEC").await, unsure("ERR"));
}

/// The server answers such an EXEC with a list, not an error, so the write counts as run and its
/// failed command is a row of the result.
#[tokio::test]
async fn a_transaction_with_one_failing_command_is_not_a_failure() {
    let fx = laid_out().await;
    let mut s = writer(&fx).await;
    for line in ["MULTI", "SET gone v", "LPUSH str v"] {
        read(&mut s, line).await;
    }
    let ran = read(&mut s, "EXEC").await;
    assert_eq!(ran.rows.len(), 2, "{:?}", ran.rows);
    let Cell::Text(second) = &ran.rows[1][0] else {
        panic!("{:?}", ran.rows)
    };
    assert!(second.contains("WRONGTYPE"), "{second}");
    assert_eq!(fx.db.text(&["GET", "gone"]).await.as_deref(), Some("v"));
}
