//! The places where the app's own code catches a panic, and the thread each runs on.
//!
//! A panic on the app's main thread ends the process inside the panic hook, before any catch is
//! reached. So a catch only works on another thread, and each one is listed with its own.
use crate::direct_opens::product_code;

/// The crates whose code runs in the app's process.
const CRATES: [&str; 4] = [
    "dbento-app",
    "dbento-core",
    "dbento-rules",
    "dbento-workspace",
];

/// Calls that catch a panic or tell of a caught one. The two runtimes are among them, since they
/// run their tasks, and catch what those panic with, on the thread that drives them.
const CATCHES: [&str; 5] = [
    "catch_unwind(",
    "is_panic(",
    "new_current_thread(",
    "LocalSet::",
    "remote_handle(",
];

/// Each file with catches, how many, and why none of them runs on the app's main thread.
const ALLOWED: &[(&str, usize, &str)] = &[
    (
        "dbento-app/src/catalog.rs",
        1,
        "a tokio task of spawn_catalog",
    ),
    (
        "dbento-app/src/exit.rs",
        2,
        "the threads dbento-panic-stop and dbento-signals",
    ),
    (
        "dbento-app/src/quit_save.rs",
        1,
        "the thread dbento-quit-save",
    ),
    (
        "dbento-app/src/runner.rs",
        1,
        "a tokio task of the statement runner",
    ),
    (
        "dbento-app/src/shell.rs",
        1,
        "a background job that hands memory back",
    ),
    (
        "dbento-app/src/value_view.rs",
        1,
        "the background job that prepares a value; nothing else decodes a picture",
    ),
    (
        "dbento-core/src/duckdb/worker.rs",
        2,
        "the thread dbento-duckdb, which alone runs what reaches its connection",
    ),
    (
        "dbento-core/src/export/whole.rs",
        2,
        "a tokio task; it passes on the panic of a blocking one",
    ),
    (
        "dbento-core/src/mssql/conn.rs",
        1,
        "the thread of one SQL Server session",
    ),
    (
        "dbento-core/src/mysql.rs",
        1,
        "the thread of one MySQL session",
    ),
    (
        "dbento-core/src/parse_stack/pg.rs",
        1,
        "the thread dbento-pg-parse",
    ),
    (
        "dbento-core/src/s3/download.rs",
        1,
        "a tokio task; it passes on the panic of a blocking one",
    ),
    (
        "dbento-core/src/ssh/mod.rs",
        1,
        "stopping_proxies, which only the CLI calls",
    ),
];

#[test]
fn every_catch_is_listed_with_its_thread() {
    let found: Vec<(String, usize)> = product_code(&CRATES)
        .into_iter()
        .map(|(path, text)| (path, count(&text, &CATCHES)))
        .filter(|(_, n)| *n > 0)
        .collect();
    let listed: Vec<_> = ALLOWED
        .iter()
        .map(|(path, n, _)| ((*path).to_owned(), *n))
        .collect();
    let new: Vec<_> = found.iter().filter(|f| !listed.contains(f)).collect();
    let gone: Vec<_> = listed.iter().filter(|l| !found.contains(l)).collect();
    assert!(
        new.is_empty() && gone.is_empty(),
        "found but not listed: {new:#?}\nlisted but not found: {gone:#?}\n\
         A panic on the app's main thread ends the process before a catch sees it. Run what may \
         panic on another thread, and list the catch with that thread."
    );
}

/// What makes the UI kit parse Markdown. It does so on the main thread, and catches the panics
/// its parser is known for, which would end the app instead.
const MARKDOWN: [&str; 5] = [
    "TextView",
    "markdown(",
    "hover_provider",
    "documentation",
    "diagnostics",
];

#[test]
fn the_app_gives_the_ui_kit_no_markdown_to_parse() {
    let found: Vec<String> = product_code(&["dbento-app"])
        .into_iter()
        .filter(|(_, text)| count(text, &MARKDOWN) > 0)
        .map(|(path, _)| path)
        .collect();
    assert!(
        found.is_empty(),
        "{found:?} may have the kit parse Markdown on the main thread, where a panic it means to \
         catch ends the app"
    );
}

#[test]
fn stopping_proxies_has_no_caller_in_the_app() {
    let code = product_code(&CRATES);
    // Under another name it would have no caller here either.
    let made = |(_, text): &(String, String)| text.contains("fn stopping_proxies<");
    assert!(code.iter().any(made), "stopping_proxies is gone");
    let callers: Vec<String> = code
        .into_iter()
        .filter(|(_, text)| text.contains("stopping_proxies("))
        .map(|(path, _)| path)
        .collect();
    assert!(callers.is_empty(), "{callers:?} calls it");
}

fn count(text: &str, names: &[&str]) -> usize {
    names.iter().map(|name| text.matches(name).count()).sum()
}
