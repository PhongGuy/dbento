//! The dbento-testkit integration suite.
//!
//! Each file beside this one is a module of this single binary, so the
//! suite links once. A new test file must be declared below, or it never runs.
#![warn(clippy::wildcard_enum_match_arm)]
// Test helpers may panic on a broken fixture too; clippy's in-tests exemption covers only
// #[test] functions, not the helpers they call.
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod dynamo_harness;
mod harness;
mod libsql_harness;
mod mongo_harness;
mod mssql_harness;
mod mysql_sweep;
mod mysql_wire;
mod potluck_stub;
mod redis_harness;
mod s3_harness;
mod ssh_harness;
mod ssh_inner_harness;
mod state_dir;
