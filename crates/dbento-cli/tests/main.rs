//! The dbento-cli integration suite.
//!
//! Each file beside this one is a module of this single binary, so the
//! suite links once. A new test file must be declared below, or it never runs.
// Test helpers may panic on a broken fixture too; clippy's in-tests exemption covers only
// #[test] functions, not the helpers they call.
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod cli_aws_profiles;
mod cli_chinook;
mod cli_completions;
mod cli_cut_off;
mod cli_derived;
mod cli_duckdb;
mod cli_dynamo;
mod cli_env_pins;
mod cli_export_formats;
mod cli_formats;
mod cli_import;
mod cli_import_beekeeper;
mod cli_import_beekeeper_e2e;
mod cli_import_data;
mod cli_import_dbeaver;
mod cli_import_dbeaver_e2e;
mod cli_import_e2e;
mod cli_import_mysql_e2e;
mod cli_import_secrets;
mod cli_interrupt;
mod cli_libsql;
mod cli_login_warnings;
mod cli_mcp;
mod cli_mcp_wait;
mod cli_mongo;
mod cli_mssql_safety;
mod cli_mssql_scripts;
mod cli_mssql_torture;
mod cli_mysql;
mod cli_mysql_safety;
mod cli_mysql_torture;
mod cli_open;
mod cli_output;
mod cli_params;
mod cli_pg_torture;
mod cli_postgres;
mod cli_production;
mod cli_proxy;
mod cli_query;
mod cli_redis;
mod cli_route_proxy;
mod cli_run_secret;
mod cli_s3;
mod cli_safety;
mod cli_ssh;
mod cli_surreal;
#[cfg(feature = "team")]
mod cli_team_account;
#[cfg(all(feature = "team", unix))]
mod cli_team_conflicts;
#[cfg(all(feature = "team", unix))]
mod cli_team_folder;
#[cfg(all(feature = "team", unix))]
mod cli_team_held_back;
#[cfg(all(feature = "team", unix))]
mod cli_team_left_out;
#[cfg(all(feature = "team", unix))]
mod cli_team_submodules;
mod cli_torture;
mod cli_update;
mod cli_workspace;
mod common;
mod login_canary;
