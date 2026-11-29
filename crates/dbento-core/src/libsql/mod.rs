//! Remote libSQL (Turso Cloud, sqld) over Hrana 3: JSON pipelines and NDJSON cursors on HTTP/1.1.
#![cfg_attr(not(test), allow(dead_code))] // removed in Task 5
pub(crate) mod client;
#[cfg(test)]
pub(crate) mod fake;
pub(crate) mod probe;
