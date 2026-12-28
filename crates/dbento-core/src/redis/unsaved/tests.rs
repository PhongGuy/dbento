use std::collections::BTreeSet;

use ::redis::{Value, parse_redis_value};

use super::{CHANGE_NOTHING, NEVER_STARTED, ONE_KEY, saved_nothing};
use crate::redis::table::CommandTable;

const COMMAND: &[u8] = include_bytes!("../../../tests/fixtures/redis/valkey-9.0.7-command.resp3");
/// The command lines a real server refuses in the integration tests.
const REFUSALS: &str = include_str!("../../../tests/fixtures/redis/refusals.txt");

fn table() -> CommandTable {
    CommandTable::from_value(&parse_redis_value(COMMAND).unwrap()).unwrap()
}

/// A table whose one command is `set`, with this flag and this ACL category.
fn only_set(flag: &str, category: &str) -> CommandTable {
    let reply = format!(
        "*1\r\n*10\r\n+set\r\n:-3\r\n*2\r\n+write\r\n+{flag}\r\n:1\r\n:1\r\n:1\r\n\
         *2\r\n+@write\r\n+{category}\r\n*0\r\n*0\r\n*0\r\n"
    );
    CommandTable::from_value(&parse_redis_value(reply.as_bytes()).unwrap()).unwrap()
}

fn proven_in(table: &CommandTable, line: &str, error: &str) -> bool {
    let args: Vec<Vec<u8>> = line.split(' ').map(|w| w.as_bytes().to_vec()).collect();
    let reply = parse_redis_value(format!("-{error}\r\n").as_bytes()).unwrap();
    assert!(matches!(reply, Value::ServerError(_)), "{error}");
    saved_nothing(table, &args, &reply)
}

fn proven(line: &str, error: &str) -> bool {
    proven_in(&table(), line, error)
}

#[test]
fn every_listed_command_has_a_refusal_measured_on_a_server() {
    let measured: BTreeSet<String> = REFUSALS
        .lines()
        .filter(|l| !l.starts_with('#'))
        .filter_map(|l| l.split_whitespace().next())
        .map(str::to_ascii_lowercase)
        .collect();
    let listed: BTreeSet<String> = CHANGE_NOTHING
        .iter()
        .chain(ONE_KEY)
        .map(|n| (*n).to_owned())
        .collect();
    assert_eq!(listed, measured);
}

#[test]
fn a_listed_command_is_proven_by_its_own_errors_and_by_a_refusal_to_start() {
    for line in ["SET a b", "set a b", "LPUSH a b", "DEL a"] {
        for code in NEVER_STARTED.iter().chain(&["WRONGTYPE"]) {
            assert!(proven(line, &format!("{code} no")), "{line}: {code}");
        }
        assert!(proven(line, "ERR syntax error"), "{line}");
    }
    // A code nobody measured, and words that only start like one.
    for error in ["BUSYKEY no", "EXECABORT no", "NOSCRIPT no", "ERRONEOUS no"] {
        assert!(!proven("SET a b", error), "{error}");
    }
}

#[test]
fn an_err_is_proof_only_with_a_text_of_the_servers_own() {
    for error in [
        "ERR value is not an integer or out of range",
        "ERR wrong number of arguments for 'set' command",
        "ERR invalid expire time in 'set' command",
        "ERR Unsupported option BOGUS",
    ] {
        assert!(proven("SET a b BOGUS", error), "{error}");
    }
    // A proxy's own words, a known text with more behind it, and parts that are not this call's.
    for error in [
        "ERR handle response, backend conn reset",
        "ERR no",
        "ERR",
        "ERR syntax error, backend conn reset",
        "ERR wrong number of arguments for 'get' command",
        "ERR wrong number of arguments for 'set' command, or not",
        "ERR invalid expire time in 'get' command",
        "ERR Unsupported option OTHER",
    ] {
        assert!(!proven("SET a b BOGUS", error), "{error}");
    }
}

#[test]
fn several_keys_prove_nothing() {
    for line in ["DEL a b", "UNLINK a b", "MSET a 1 b 2", "MSET a 1"] {
        assert!(!proven(line, "NOPERM no"), "{line}");
    }
}

#[test]
fn a_command_that_is_not_listed_proves_nothing_whatever_its_code() {
    for line in [
        "EVAL x 0",
        "EVALSHA x 0",
        "FCALL f 0",
        "MIGRATE h 1 k 0 10",
        "HINCRBYFLOAT h f 1",
        "RENAME a b",
        "FLUSHDB",
        "XGROUP NOSUCH s",
    ] {
        for error in [
            "ERR syntax error",
            "WRONGTYPE no",
            "READONLY no",
            "OOM no",
            "NOPERM no",
        ] {
            assert!(!proven(line, error), "{line}: {error}");
        }
    }
}

#[test]
fn a_listed_name_counts_only_as_the_servers_own_plain_command() {
    assert!(proven_in(
        &only_set("denyoom", "@string"),
        "SET a b",
        "ERR syntax error"
    ));
    let scripted = only_set("noscript", "@scripting");
    assert!(!proven_in(&scripted, "SET a b", "ERR syntax error"));
    let module = only_set("module", "@string");
    assert!(!proven_in(&module, "SET a b", "ERR syntax error"));
    // Listed here, but the server's table has no such command.
    assert!(!proven_in(&module, "GETSET a b", "WRONGTYPE no"));
}

#[test]
fn a_word_the_server_does_not_know_never_ran() {
    let unknown = "ERR unknown command 'NoSuch', with args beginning with: 'a' ";
    assert!(proven("NoSuch a", unknown));
    assert!(proven(
        "NoSuch",
        "ERR unknown command 'NoSuch', with args beginning with: "
    ));
    // Another word's refusal, another error, and a command the table does have.
    assert!(!proven("Other a", unknown));
    assert!(!proven("NoSuch a", "ERR no"));
    assert!(!proven("NoSuch a", "READONLY no"));
    let eval = "ERR unknown command 'EVAL', with args beginning with: 'x' ";
    assert!(!proven("EVAL x 0", eval));
}

#[test]
fn an_exec_is_proven_only_by_its_abort() {
    let aborted = "EXECABORT Transaction discarded because of previous errors.";
    assert!(proven("EXEC", aborted));
    for error in ["ERR EXEC without MULTI", "MOVED 1 h:1", "READONLY no"] {
        assert!(!proven("EXEC", error), "{error}");
    }
    assert!(!proven("EVAL x 0", aborted));
}

#[test]
fn only_a_top_level_error_counts() {
    let args = [b"EXEC".to_vec()];
    let nested = parse_redis_value(b"*2\r\n+OK\r\n-WRONGTYPE no\r\n").unwrap();
    assert!(!saved_nothing(&table(), &args, &nested));
    assert!(!saved_nothing(&table(), &args, &Value::Okay));
    assert!(!saved_nothing(&table(), &[], &Value::Okay));
    let word = [vec![0xff]];
    let error = parse_redis_value(b"-ERR no\r\n").unwrap();
    assert!(!saved_nothing(&table(), &word, &error));
}
