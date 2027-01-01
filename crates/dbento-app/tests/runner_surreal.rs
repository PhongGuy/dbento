//! SurrealDB through the app's runner: the session's read-only level reaches the tab, a fenced
//! result says its changes were rolled back, and the catalog lists no schema objects.
use std::sync::Arc;

use crate::support::{Relay, here, next_event, run_cmd, until_event};
use dbento_app::catalog::{CatalogData, CatalogQuery, spawn_catalog};
use dbento_app::results_pane::outcome_note;
use dbento_app::runner::{Event, RunnerSpec, StatementEnd, spawn_on};
use dbento_app::txn::WRITE_UNCONFIRMED;
use dbento_core::{Engine, Outcome, ReadOnlyEnforcement, Workspace};
use dbento_testkit::{SrDb, surreal_db};

const SR_SECRET_VAR: &str = "DBENTO_SECRET_TEST_SR";

/// A runner spec on `db` as connection `sr` for `login`, its password from the variable.
fn sr_spec(db: &SrDb, login: (&str, &str), extra: &str) -> (tempfile::TempDir, RunnerSpec) {
    sr_spec_at(db, db.port(), login, extra)
}

/// `sr_spec` dialling `port`, where a relay to `db` may listen.
pub(crate) fn sr_spec_at(
    db: &SrDb,
    port: u16,
    login: (&str, &str),
    extra: &str,
) -> (tempfile::TempDir, RunnerSpec) {
    let dir = tempfile::tempdir().unwrap();
    let extra = format!("secret = {{ env = \"{SR_SECRET_VAR}\" }}\n{extra}");
    let toml = db.connection_toml("sr", Some(login), &extra).replace(
        &format!("port = {}\n", db.port()),
        &format!("port = {port}\n"),
    );
    std::fs::write(
        dir.path().join("dbento.toml"),
        format!("dbento = 1\n{toml}"),
    )
    .unwrap();
    let password = db.password().to_owned();
    let spec = RunnerSpec {
        workspace: Arc::new(Workspace::open(dir.path()).unwrap()),
        connection: "sr".into(),
        store: Arc::new(dbento_core::MemoryStore::new()),
        env: Arc::new(move |v| (v == SR_SECRET_VAR).then(|| password.clone())),
        ssh: dbento_app::ssh::SshContext::none(),
        untrusted_file: false,
    };
    (dir, spec)
}

async fn connected(spec: RunnerSpec) -> (bool, Option<ReadOnlyEnforcement>) {
    let r = spawn_on(&here(), spec);
    let ev = r.events();
    r.send(run_cmd(1, "RETURN 1", Some(10)));
    match next_event(&ev).await {
        Event::Connected {
            read_only, level, ..
        } => (read_only, level),
        other @ (Event::ConnectFailed { .. }
        | Event::Executing { .. }
        | Event::StatementStarted { .. }
        | Event::NeedsConfirm { .. }
        | Event::Planned { .. }
        | Event::Batch { .. }
        | Event::Paused { .. }
        | Event::ParkedAtCap { .. }
        | Event::ParkExpired { .. }
        | Event::ParkReleased { .. }
        | Event::StatementDone { .. }
        | Event::RunDone { .. }
        | Event::Stopped { .. }
        | Event::SettingsChanged { .. }
        | Event::PrintedOtherwise { .. }
        | Event::PrintsSteadily { .. }
        | Event::SettingsLost { .. }
        | Event::Unasked { .. }
        | Event::Disconnected { .. }
        | Event::Target { .. }
        | Event::Settling { .. }
        | Event::Transaction { .. }
        | Event::TransactionLost { .. }
        | Event::TransactionEnded { .. }
        | Event::AfterStop { .. }
        | Event::TransactionFailed { .. }
        | Event::SettleFailed { .. }
        | Event::ExportProgress { .. }
        | Event::ExportDone { .. }
        | Event::CountProgress { .. }
        | Event::CountDone { .. }) => panic!("{other:?}"),
    }
}

/// Runs `sql` to its end and returns the first completed statement's outcome and the rows.
async fn outcome_of(spec: RunnerSpec, sql: &str) -> (Outcome, usize) {
    let r = spawn_on(&here(), spec);
    let ev = r.events();
    r.send(run_cmd(1, sql, Some(10)));
    let (seen, rows) = until_event(&ev, |e| matches!(e, Event::RunDone { .. })).await;
    let outcome = seen
        .iter()
        .find_map(|e| match e {
            Event::StatementDone {
                end: StatementEnd::Complete(o),
                ..
            } => Some(o.clone()),
            Event::Connected { .. }
            | Event::ConnectFailed { .. }
            | Event::Executing { .. }
            | Event::StatementStarted { .. }
            | Event::NeedsConfirm { .. }
            | Event::Planned { .. }
            | Event::Batch { .. }
            | Event::Paused { .. }
            | Event::ParkedAtCap { .. }
            | Event::ParkExpired { .. }
            | Event::ParkReleased { .. }
            | Event::StatementDone { .. }
            | Event::RunDone { .. }
            | Event::Stopped { .. }
            | Event::SettingsChanged { .. }
            | Event::PrintedOtherwise { .. }
            | Event::PrintsSteadily { .. }
            | Event::SettingsLost { .. }
            | Event::Unasked { .. }
            | Event::Disconnected { .. }
            | Event::Target { .. }
            | Event::Settling { .. }
            | Event::Transaction { .. }
            | Event::TransactionLost { .. }
            | Event::TransactionEnded { .. }
            | Event::AfterStop { .. }
            | Event::TransactionFailed { .. }
            | Event::SettleFailed { .. }
            | Event::ExportProgress { .. }
            | Event::ExportDone { .. }
            | Event::CountProgress { .. }
            | Event::CountDone { .. } => None,
        })
        .unwrap_or_else(|| panic!("no completed statement in {seen:?}"));
    (outcome, rows)
}

#[tokio::test(flavor = "multi_thread")]
async fn the_session_s_read_only_level_reaches_the_tab() {
    let db = surreal_db().await;
    let (_a, viewer) = sr_spec(&db, ("rv", "root"), "");
    assert_eq!(
        connected(viewer).await,
        (true, Some(ReadOnlyEnforcement::Database)),
        "a VIEWER login is read-only without read_only"
    );
    let (_b, owner) = sr_spec(&db, ("ro", "root"), "read_only = true");
    assert_eq!(
        connected(owner).await,
        (true, Some(ReadOnlyEnforcement::BestEffort))
    );
    let (_c, writer) = sr_spec(&db, ("ro", "root"), "");
    assert_eq!(connected(writer).await, (false, None));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_fenced_result_notes_that_its_changes_were_rolled_back() {
    let db = surreal_db().await;
    db.admin("DEFINE FUNCTION fn::w() { CREATE fnt:1 SET x = 1; RETURN 1; };")
        .await;
    let (_a, viewer) = sr_spec(&db, ("dv", "database"), "");
    let (o, rows) = outcome_of(viewer, "RETURN fn::w()").await;
    assert_eq!(rows, 1);
    assert!(o.rolled_back);
    assert_eq!(
        outcome_note(Some(Engine::Surrealdb), "RETURN fn::w()", &o).as_deref(),
        Some("any changes were rolled back")
    );
    assert_eq!(db.count("fnt").await, 0, "the fence undid the write");

    let (_b, writer) = sr_spec(&db, ("ro", "root"), "");
    let (o, _) = outcome_of(writer, "CREATE w:1 SET x = 1").await;
    assert!(!o.rolled_back);
    assert_eq!(
        outcome_note(Some(Engine::Surrealdb), "CREATE w:1 SET x = 1", &o),
        None
    );
    assert_eq!(db.count("w").await, 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_engine_without_schema_objects_lists_none_instead_of_failing() {
    let db = surreal_db().await;
    let (_a, spec) = sr_spec(&db, ("ro", "root"), "");
    let r = spawn_catalog(&here(), spec);
    let rx = r.replies();
    r.load(
        1,
        CatalogQuery::SchemaObjects {
            schema: db.database().into(),
        },
    );
    let got = tokio::time::timeout(std::time::Duration::from_secs(20), rx.recv())
        .await
        .expect("a reply within 20 s")
        .expect("the runner is alive");
    match got.result {
        Ok(CatalogData::SchemaObjects(s)) => {
            assert!(s.types().is_empty() && s.routines().is_empty() && !s.truncated())
        }
        other => panic!("{other:?}"),
    }
}

/// The statement fails on its own, and the write behind it in the same unit is lost with the
/// connection: only the settle can tell, and the tab must hear both the reason and the warning.
#[tokio::test(flavor = "multi_thread")]
async fn a_write_lost_behind_a_failed_statement_is_reported_as_the_session_closes() {
    let db = surreal_db().await;
    let relay = Relay::to(db.host().to_owned(), db.port()).await;
    let (_dir, spec) = sr_spec_at(&db, relay.port(), ("ro", "root"), "");
    let r = spawn_on(&here(), spec);
    let ev = r.events();
    let sql = "LET $x = 1; THROW 'early'; SLEEP 3s; CREATE w:1";
    r.send(run_cmd(1, sql, Some(10)));
    until_event(&ev, |e| matches!(e, Event::StatementDone { .. })).await;
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    relay.cut();
    let (seen, _) = until_event(&ev, |e| matches!(e, Event::RunDone { .. })).await;
    let told: Vec<&str> = seen
        .iter()
        .filter_map(|e| {
            if let Event::SettleFailed { message, .. } = e {
                Some(message.as_str())
            } else {
                None
            }
        })
        .collect();
    let [told] = told[..] else {
        panic!("one report of the lost write: {seen:?}");
    };
    assert!(
        told.contains("the connection to the server was lost"),
        "{told}"
    );
    assert!(told.contains("may or may not have been saved"), "{told}");
    assert!(
        seen.iter()
            .any(|e| matches!(e, Event::Disconnected { reason } if reason == WRITE_UNCONFIRMED)),
        "{seen:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn statements_only_the_server_counted_are_told_whatever_the_result_does() {
    let db = surreal_db().await;
    db.admin("DEFINE TABLE bare; CREATE many:1; CREATE many:2; CREATE many:3")
        .await;
    let note = "The server found 2 more statements than Dbento counted, so it did not ask about \
                them. Check what was saved.";
    let tail = "1.. / 2; SELECT * FROM bare; RETURN 7 / 2";
    for (head, read_only, want) in [
        ("RETURN true || ", "", Some(note)),
        ("RETURN <int>'x' || ", "", Some(note)),
        ("SELECT * FROM many WHERE true || ", "", Some(note)),
        ("RETURN true || ", "read_only = true", None),
    ] {
        let (_dir, spec) = sr_spec(&db, ("root", "root"), read_only);
        let r = spawn_on(&here(), spec);
        let ev = r.events();
        r.send(run_cmd(1, &format!("{head}{tail}"), Some(1)));
        // A result cut by the row limit parks, and the tab must not wait for its end.
        let over = |e: &Event| matches!(e, Event::ParkedAtCap { .. } | Event::RunDone { .. });
        let (seen, _) = until_event(&ev, over).await;
        let told = seen.iter().find_map(|e| {
            if let Event::Unasked { note, .. } = e {
                Some(note.as_str())
            } else {
                None
            }
        });
        assert_eq!(told, want, "{head}: {seen:?}");
    }
}
