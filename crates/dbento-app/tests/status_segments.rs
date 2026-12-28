use dbento_app::results::ResultStore;
use dbento_app::results_pane::displayed;
use dbento_app::runner::StatementEnd;
use dbento_app::status_bar::statement_text;
use dbento_app::tab_model::{CountState, StatementResult};
use dbento_core::{ColumnInfo, ExecuteError};
use std::sync::Arc;

fn result(sql: &str) -> StatementResult {
    StatementResult {
        stmt: 0,
        sql: sql.into(),
        engine: None,
        epoch: 0,
        store: ResultStore::new(Arc::from(Vec::<ColumnInfo>::new())),
        elapsed: None,
        source: None,
        plan: None,
        writes: None,
        session_gen: 0,
        count: CountState::Idle,
        after: Default::default(),
        closed: false,
    }
}
#[test]
fn the_statement_segment_is_its_first_line() {
    assert_eq!(
        statement_text(&result("SELECT *\n  FROM Artist")),
        "SELECT *"
    );
    assert_eq!(
        statement_text(&result("\n   SELECT 1  \nFROM t")),
        "SELECT 1"
    );
}
#[test]
fn a_statement_that_failed_to_prepare_shows_its_error() {
    let mut r = result("");
    assert_eq!(statement_text(&r), "");
    r.store
        .finish(StatementEnd::Failed(ExecuteError::Cancelled));
    assert_eq!(statement_text(&r), "the statement was cancelled");
}
#[test]
fn the_bar_follows_the_pick_then_the_failure_then_the_shown_result() {
    let ok = || result("SELECT 1");
    let mut bad = result("SELECT nope FROM t");
    bad.store
        .finish(StatementEnd::Failed(ExecuteError::Cancelled));
    let failed = [ok(), bad];
    assert_eq!(
        displayed(&failed, Some(0)),
        Some(0),
        "a pick wins over a failure"
    );
    assert_eq!(displayed(&failed, None), Some(1), "else the failure");
    assert_eq!(
        displayed(&failed, Some(5)),
        Some(1),
        "a pick past the run is ignored"
    );
    assert_eq!(
        displayed(&[ok(), ok()], None),
        None,
        "no columns, nothing shown"
    );
    assert_eq!(displayed(&[], None), None);
}
