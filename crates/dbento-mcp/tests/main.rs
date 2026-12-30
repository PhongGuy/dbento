//! The dbento-mcp integration suite.
//!
//! Each file beside this one is a module of this single binary, so the
//! suite links once. A new test file must be declared below, or it never runs.
//! Only `aws_target.rs` is a binary of its own, since it changes the process environment.
// Test helpers may panic on a broken fixture too; clippy's in-tests exemption covers only
// #[test] functions, not the helpers they call.
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod ai_hidden;
mod ai_tuning;
mod cancel;
mod common;
mod derived;
mod duckdb;
mod dynamo;
mod envelope;
mod execute;
mod execute_file;
mod execute_grant;
mod execute_pg;
mod execute_save;
mod execute_target;
mod execute_wait;
mod explain;
mod export;
mod export_engines;
mod history;
mod introspect;
mod libsql;
mod libsql_execute;
mod list_connections;
mod login_canary;
mod login_in_field;
mod mongo;
mod mssql;
mod mysql;
mod query;
mod redis;
mod s3;
mod saved_queries;
mod secret_hint;
mod ssh;
mod ssh_target;
mod surreal;
