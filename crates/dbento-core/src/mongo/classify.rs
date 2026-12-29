//! Write detection for parsed MongoDB statements.
use bson::{Bson, Document};

use super::parse::MongoOp;
use crate::session::{Classification, Unguarded, Writes};

// Server command names, matched case-sensitively as the server does.
const READS: [&str; 18] = [
    "find",
    "aggregate",
    "count",
    "distinct",
    "listCollections",
    "listIndexes",
    "listDatabases",
    "dbStats",
    "collStats",
    "buildInfo",
    "hello",
    "isMaster",
    "ping",
    "connectionStatus",
    "serverStatus",
    "hostInfo",
    "getParameter",
    "explain",
];
// The lower-case names are aliases the server still takes.
const WRITES: [&str; 19] = [
    "insert",
    "update",
    "delete",
    "bulkWrite",
    "findAndModify",
    "findandmodify",
    "create",
    "drop",
    "dropDatabase",
    "createIndexes",
    "dropIndexes",
    "deleteIndexes",
    "renameCollection",
    "collMod",
    "convertToCapped",
    "cloneCollectionAsCapped",
    "mapReduce",
    "mapreduce",
    "applyOps",
];

/// What `op` does, known before it runs; `transaction_control` is always false.
pub(crate) fn mongo_classification(op: &MongoOp) -> Classification {
    // Every method is already built into its server command, so methods and
    // `runCommand` share one first-key judgement.
    let command = match op {
        MongoOp::Use(_) => return classification(Writes::No, vec![]),
        MongoOp::Method { command, .. } | MongoOp::RunCommand(command) => command,
    };
    let Some(name) = command.keys().next().map(String::as_str) else {
        return classification(Writes::Unknown, vec![]);
    };
    let writes = if name == "aggregate" {
        if command.get("pipeline").is_some_and(holds_out_or_merge) {
            Writes::Yes
        } else {
            Writes::No
        }
    } else if READS.contains(&name) {
        Writes::No
    } else if WRITES.contains(&name) {
        Writes::Yes
    } else {
        Writes::Unknown
    };
    classification(writes, unguarded(name, command))
}

fn classification(writes: Writes, unguarded: Vec<Unguarded>) -> Classification {
    Classification {
        writes,
        unguarded,
        transaction_control: false,
        categories: Vec::new(),
        implicit_commit: false,
        session_only: false,
    }
}

// A `$`-prefixed key can never name a field, so `$out` or `$merge` anywhere in
// the pipeline is a stage; a false positive only asks for confirmation.
fn holds_out_or_merge(value: &Bson) -> bool {
    #[allow(
        clippy::wildcard_enum_match_arm,
        reason = "Bson has too many variants to list; the rest share one arm"
    )]
    match value {
        Bson::Document(d) => d
            .iter()
            .any(|(k, v)| k == "$out" || k == "$merge" || holds_out_or_merge(v)),
        Bson::Array(items) => items.iter().any(holds_out_or_merge),
        _ => false,
    }
}

// One entry per many-document statement with an empty or missing filter, in
// statement order, plus `Drop` for a command that removes a collection or a database.
fn unguarded(name: &str, command: &Document) -> Vec<Unguarded> {
    let statements = |key| match command.get(key) {
        Some(Bson::Array(items)) => items.iter().filter_map(Bson::as_document).collect(),
        _ => Vec::new(),
    };
    match name {
        "update" => statements("updates")
            .into_iter()
            .filter(|s| empty_filter(s, "q") && multi(s))
            .map(|_| Unguarded::UpdateAllDocuments)
            .collect(),
        "delete" => statements("deletes")
            .into_iter()
            .filter(|s| {
                empty_filter(s, "q") && s.get("limit").is_some_and(|l| !is_nonzero_number(l))
            })
            .map(|_| Unguarded::DeleteAllDocuments)
            .collect(),
        "bulkWrite" => statements("ops")
            .into_iter()
            .filter(|op| empty_filter(op, "filter") && multi(op))
            .filter_map(|op| {
                if op.contains_key("delete") {
                    Some(Unguarded::DeleteAllDocuments)
                } else if op.contains_key("update") {
                    Some(Unguarded::UpdateAllDocuments)
                } else {
                    None
                }
            })
            .collect(),
        // `true`, or the UUID of the collection in the way, drops what already has the new name.
        "renameCollection" => match command.get("dropTarget") {
            None | Some(Bson::Boolean(false) | Bson::Null) => vec![],
            Some(_) => vec![Unguarded::Drop],
        },
        "drop" | "dropDatabase" => vec![Unguarded::Drop],
        _ => vec![],
    }
}

// The server takes nothing but a boolean here, and reads null as false.
fn multi(statement: &Document) -> bool {
    statement.get("multi") == Some(&Bson::Boolean(true))
}

fn empty_filter(statement: &Document, key: &str) -> bool {
    match statement.get(key) {
        None => true,
        Some(Bson::Document(q)) => q.is_empty(),
        Some(_) => false,
    }
}

// The server deletes one document only for a non-zero number; every other
// `limit` type, however odd, deletes them all.
fn is_nonzero_number(value: &Bson) -> bool {
    #[allow(
        clippy::wildcard_enum_match_arm,
        reason = "Bson has too many variants to list; the rest share one arm"
    )]
    match value {
        Bson::Int32(n) => *n != 0,
        Bson::Int64(n) => *n != 0,
        Bson::Double(n) => *n != 0.0,
        Bson::Decimal128(d) => d.to_string().parse::<f64>() != Ok(0.0),
        _ => false,
    }
}

#[cfg(test)]
mod tests;
