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

/// What follows `ERR` when a listed command is refused, as Redis 7.0 and Valkey 9 word it. Any
/// other text may be a proxy's, sent after it passed the command on.
const REFUSED: &[&str] = &[
    "INCR option supports a single increment-element pair",
    "Invalid stream ID specified as stream command argument",
    "NX and XX, GT or LT options at the same time are not compatible",
    "The ID specified in XADD is equal or smaller than the target stream top item",
    "The ID specified in XADD must be greater than 0-0",
    "XX and NX options at the same time are not compatible",
    "decrement would overflow",
    "hash value is not an integer",
    "increment or decrement would overflow",
    "increment would produce NaN or Infinity",
    "index out of range",
    "no such key",
    "offset is out of range",
    "resulting score is not a number (NaN)",
    "string exceeds maximum allowed size (proto-max-bulk-len)",
    "syntax error",
    "value is not a valid float",
    "value is not an integer or out of range",
    "value is out of range, must be positive",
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
    let details = error.details().unwrap_or_default();
    let name = word.to_ascii_lowercase();
    let Some(entry) = table.get(&name) else {
        return code == "ERR" && is_unknown(word, details);
    };
    if entry.has_flag("module") || entry.categories.iter().any(|c| c == "@scripting") {
        return false;
    }
    if name == "exec" {
        return code == "EXECABORT";
    }
    let name = name.as_str();
    let listed = CHANGE_NOTHING.contains(&name) || (ONE_KEY.contains(&name) && args.len() <= 2);
    listed
        && (code == "WRONGTYPE"
            || NEVER_STARTED.contains(&code)
            || (code == "ERR" && is_refusal(name, args, details)))
}

/// Whether `details` is one of `REFUSED`, or one of the three texts that name a part of the call.
fn is_refusal(name: &str, args: &[Vec<u8>], details: &str) -> bool {
    REFUSED.contains(&details)
        || details == format!("wrong number of arguments for '{name}' command")
        || details == format!("invalid expire time in '{name}' command")
        || details
            .strip_prefix("Unsupported option ")
            .is_some_and(|option| args.iter().any(|a| a == option.as_bytes()))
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
