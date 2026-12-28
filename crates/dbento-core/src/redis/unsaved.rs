//! Which error replies prove that a command changed nothing. A code alone proves nothing, because
//! a script can write and then return any of them, so the command has to be known as well.

use ::redis::Value;

use super::table::CommandTable;

/// Built-in commands on one key that check everything before they change anything. HINCRBYFLOAT
/// is left out: servers before 7.0.11 keep an empty hash behind one of its errors.
const CHANGE_NOTHING: &[&str] = &[
    "set",
    "setnx",
    "setex",
    "psetex",
    "getset",
    "getdel",
    "getex",
    "append",
    "setrange",
    "incr",
    "incrby",
    "incrbyfloat",
    "decr",
    "decrby",
    "hset",
    "hsetnx",
    "hmset",
    "hdel",
    "hincrby",
    "lpush",
    "rpush",
    "lpushx",
    "rpushx",
    "lpop",
    "rpop",
    "lset",
    "linsert",
    "lrem",
    "ltrim",
    "sadd",
    "srem",
    "zadd",
    "zincrby",
    "zrem",
    "expire",
    "pexpire",
    "expireat",
    "pexpireat",
    "persist",
    "xadd",
    "xdel",
    "xtrim",
    "xack",
];

/// As `CHANGE_NOTHING`, but only with a single key: a proxy may split several over servers.
const ONE_KEY: &[&str] = &["del", "unlink"];

/// Codes of a server that refused to start the command.
const NEVER_STARTED: &[&str] = &[
    "NOAUTH",
    "NOPERM",
    "MOVED",
    "ASK",
    "CLUSTERDOWN",
    "CROSSSLOT",
    "TRYAGAIN",
    "OOM",
    "MISCONF",
    "NOREPLICAS",
    "READONLY",
    "MASTERDOWN",
    "LOADING",
    "BUSY",
];

/// Whether `reply` is an error that proves the command `args` saved nothing. `table` is the
/// server's own, so a script or module command under a listed name proves nothing.
pub(crate) fn saved_nothing(table: &CommandTable, args: &[Vec<u8>], reply: &Value) -> bool {
    let Value::ServerError(error) = reply else {
        return false;
    };
    let Some(word) = args.first().and_then(|w| std::str::from_utf8(w).ok()) else {
        return false;
    };
    let code = error.code();
    let name = word.to_ascii_lowercase();
    let Some(entry) = table.get(&name) else {
        return code == "ERR" && is_unknown(word, error.details().unwrap_or_default());
    };
    if entry.has_flag("module") || entry.categories.iter().any(|c| c == "@scripting") {
        return false;
    }
    if name == "exec" {
        return code == "EXECABORT";
    }
    let name = name.as_str();
    let listed = CHANGE_NOTHING.contains(&name) || (ONE_KEY.contains(&name) && args.len() <= 2);
    listed && (matches!(code, "ERR" | "WRONGTYPE") || NEVER_STARTED.contains(&code))
}

/// Whether `details` is the server's whole answer to a first word it has no command for.
fn is_unknown(word: &str, details: &str) -> bool {
    details
        .strip_prefix("unknown command '")
        .and_then(|rest| rest.strip_prefix(word))
        .is_some_and(|rest| rest.starts_with("', with args beginning with:"))
}

#[cfg(test)]
mod tests;
