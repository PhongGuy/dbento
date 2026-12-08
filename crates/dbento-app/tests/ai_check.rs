//! Check AI access: one AI session opened on demand, its result dialog, and the AI password prompt.
use crate::support::{self, click_id, label_of, launched, present, right_click, wait_real};
use dbento_app::ai_check::{AiCheck, check_ai_access};
use dbento_app::explorer::connection_id;
use dbento_app::runner::RunnerSpec;
use dbento_app::ssh::SshContext;
use dbento_core::{MemoryStore, Secret, SecretError, SecretKey, SecretStore, Workspace};
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{AppContext as _, TestAppContext};
use std::sync::Arc;

const GEN: &str = "CREATE TABLE t(id INTEGER PRIMARY KEY, email TEXT, up TEXT GENERATED ALWAYS AS (upper(email)) VIRTUAL);";
const HIDE_EMAIL: &str = "[connections.lite.ai]\nhidden = [\"t.email\"]\n";
const NOPG_AI: &str = "dbento = 1\n[connections.nopg]\nengine = \"postgres\"\nhost = \"127.0.0.1\"\nport = 9\ndatabase = \"x\"\nuser = \"x\"\n[connections.nopg.ai]\nuser = \"dbento_ai\"\nhidden = [\"public.t.email\"]\n\n[connections.lite]\nengine = \"sqlite\"\npath = \"l.db\"\n";

fn spec_on(dir: &std::path::Path, conn: &str, store: Arc<dyn SecretStore>) -> RunnerSpec {
    RunnerSpec {
        workspace: Arc::new(Workspace::open(dir).unwrap()),
        connection: conn.into(),
        store,
        env: Arc::new(|_| None),
        ssh: SshContext::none(),
        untrusted_file: false,
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_generated_column_fails_the_sqlite_check_and_hiding_it_too_passes() {
    let fx = support::fixture(GEN, HIDE_EMAIL);
    let check = check_ai_access(&support::spec(&fx, "lite")).await;
    let AiCheck::Refused { message, remedy } = check else {
        panic!("not refused: {check:?}")
    };
    assert!(message.contains("generated column t.up"), "{message}");
    assert_eq!(remedy.as_deref(), Some("add `t.up` to `ai.hidden`"));
    support::rewrite(
        &fx,
        "[connections.lite.ai]\nhidden = [\"t.email\", \"t.up\"]\n",
        "",
    );
    let spec = spec_on(fx.dir.path(), "lite", Arc::new(MemoryStore::new()));
    assert_eq!(check_ai_access(&spec).await, AiCheck::Passed { hidden: 2 });
}

#[tokio::test(flavor = "multi_thread")]
async fn a_missing_ai_password_names_its_variable_and_the_main_secret_is_not_needed() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("dbento.toml"), NOPG_AI).unwrap();
    let spec = spec_on(dir.path(), "nopg", Arc::new(MemoryStore::new()));
    assert_eq!(
        check_ai_access(&spec).await,
        AiCheck::NoAiPassword {
            variable: "DBENTO_AI_PASSWORD_NOPG".into()
        }
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn the_postgres_check_fails_an_over_granted_login_and_passes_once_fixed() {
    let db = dbento_testkit::pg_db().await;
    let login = db.role("ai", "LOGIN").await;
    let admin = db.admin().await;
    admin.batch_execute(&format!(
        "CREATE TABLE t(id int, email text); GRANT USAGE ON SCHEMA public TO \"{login}\"; GRANT SELECT ON t TO \"{login}\";"
    )).await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("dbento.toml"), format!(
        "dbento = 1\n{}[connections.pg.ai]\nuser = \"{login}\"\nhidden = [\"public.t.email\"]\n",
        db.connection_toml("pg", "")
    )).unwrap();
    let store: Arc<dyn SecretStore> = Arc::new(MemoryStore::new());
    let spec = spec_on(dir.path(), "pg", Arc::clone(&store));
    store
        .set(
            &spec.workspace.ai_password_target("pg").unwrap(),
            &Secret::new(db.password()),
        )
        .unwrap();
    let AiCheck::Refused { message, remedy } = check_ai_access(&spec).await else {
        panic!("not refused")
    };
    assert!(message.contains("public.t.email"), "{message}");
    assert!(remedy.is_some_and(|r| r.contains("REVOKE SELECT ON")));
    admin
        .batch_execute(&format!(
            "REVOKE SELECT ON t FROM \"{login}\"; GRANT SELECT (id) ON t TO \"{login}\";"
        ))
        .await
        .unwrap();
    assert_eq!(check_ai_access(&spec).await, AiCheck::Passed { hidden: 1 });
}

#[gpui_kit::test]
fn the_refused_dialog_copies_the_fix(cx: &mut TestAppContext) {
    let o = launched(cx, GEN, HIDE_EMAIL);
    let shell = o.shell.clone();
    cx.update_window(o.win, |_, w, cx| {
        shell.update(cx, |s, cx| s.check_ai_access("lite", w, cx))
    })
    .unwrap();
    wait_real(cx, "the result", |cx| present(cx, o.win, "ai-check-copy"));
    let detail = label_of(cx, o.win, "confirm-detail").unwrap();
    assert!(
        detail.ends_with("\n\nFix: add `t.up` to `ai.hidden`"),
        "{detail}"
    );
    assert_eq!(
        detail.matches("add `t.up` to `ai.hidden`").count(),
        1,
        "the fix shows once: {detail}"
    );
    assert!(
        !present(cx, o.win, "confirm-sql"),
        "a prose remedy is not shown as SQL"
    );
    click_id(cx, o.win, "ai-check-copy");
    assert_eq!(
        cx.read_from_clipboard().and_then(|c| c.text()).as_deref(),
        Some("add `t.up` to `ai.hidden`")
    );
}

#[gpui_kit::test]
fn only_a_connection_with_an_ai_table_offers_the_check_and_a_missing_password_is_asked(
    cx: &mut TestAppContext,
) {
    let store: Arc<dyn SecretStore> = Arc::new(MemoryStore::new());
    let s = support::started_with(cx, NOPG_AI, Arc::clone(&store));
    right_click(cx, &s, connection_id("lite"));
    assert!(!present(cx, s.win, "menu-check-ai"));
    cx.update_window(s.win, |_, w, cx| w.press("escape", cx))
        .unwrap();
    right_click(cx, &s, connection_id("nopg"));
    click_id(cx, s.win, "menu-check-ai");
    wait_real(cx, "the missing password", |cx| {
        present(cx, s.win, "ai-check-password")
    });
    assert!(
        label_of(cx, s.win, "confirm-detail")
            .unwrap()
            .contains("DBENTO_AI_PASSWORD_NOPG")
    );
    click_id(cx, s.win, "ai-check-password");
    wait_real(cx, "the prompt", |cx| {
        present(cx, s.win, "ai-password-field")
    });
    cx.update_window(s.win, |_, w, cx| w.input("ai-pw", cx))
        .unwrap();
    click_id(cx, s.win, "ai-password-ok");
    let key = Workspace::open(s.dir.path())
        .unwrap()
        .ai_password_target("nopg")
        .unwrap();
    wait_real(cx, "the stored password", |_| {
        store.get(&key).unwrap().is_some()
    });
    assert_eq!(store.get(&key).unwrap().unwrap().expose(), "ai-pw");
    wait_real(cx, "the rerun's failure", |cx| {
        present(cx, s.win, "ai-check-retry")
    });
}

/// A keychain that cannot store anything.
struct NoSet;
impl SecretStore for NoSet {
    fn get(&self, _: &SecretKey) -> Result<Option<Secret>, SecretError> {
        Ok(None)
    }
    fn set(&self, _: &SecretKey, _: &Secret) -> Result<(), SecretError> {
        Err(SecretError::Unavailable {
            message: "locked".into(),
        })
    }
    fn delete(&self, _: &SecretKey) -> Result<(), SecretError> {
        Ok(())
    }
}

#[gpui_kit::test]
fn a_password_the_keychain_refuses_is_reported_and_not_rerun(cx: &mut TestAppContext) {
    let s = support::started_with(cx, NOPG_AI, Arc::new(NoSet));
    let shell = s.shell.clone();
    cx.update_window(s.win, |_, w, cx| {
        shell.update(cx, |sh, cx| sh.check_ai_access("nopg", w, cx))
    })
    .unwrap();
    wait_real(cx, "the missing password", |cx| {
        present(cx, s.win, "ai-check-password")
    });
    click_id(cx, s.win, "ai-check-password");
    wait_real(cx, "the prompt", |cx| {
        present(cx, s.win, "ai-password-field")
    });
    cx.update_window(s.win, |_, w, cx| w.input("ai-pw", cx))
        .unwrap();
    click_id(cx, s.win, "ai-password-ok");
    wait_real(cx, "the error", |cx| present(cx, s.win, "save-error-ok"));
    assert!(
        label_of(cx, s.win, "confirm-detail")
            .unwrap()
            .contains("locked")
    );
    assert!(
        !present(cx, s.win, "ai-check-retry"),
        "no check ran after the failed store"
    );
}

#[gpui_kit::test]
fn an_empty_ai_password_is_not_stored_and_not_rerun(cx: &mut TestAppContext) {
    let store: Arc<dyn SecretStore> = Arc::new(MemoryStore::new());
    let s = support::started_with(cx, NOPG_AI, Arc::clone(&store));
    let shell = s.shell.clone();
    cx.update_window(s.win, |_, w, cx| {
        shell.update(cx, |sh, cx| sh.check_ai_access("nopg", w, cx))
    })
    .unwrap();
    wait_real(cx, "the missing password", |cx| {
        present(cx, s.win, "ai-check-password")
    });
    click_id(cx, s.win, "ai-check-password");
    wait_real(cx, "the prompt", |cx| {
        present(cx, s.win, "ai-password-field")
    });
    click_id(cx, s.win, "ai-password-ok");
    assert!(
        !present(cx, s.win, "ai-password-field"),
        "OK closes the prompt"
    );
    let key = Workspace::open(s.dir.path())
        .unwrap()
        .ai_password_target("nopg")
        .unwrap();
    assert!(
        store.get(&key).unwrap().is_none(),
        "an empty password is not stored"
    );
    assert!(
        !present(cx, s.win, "ai-check-retry"),
        "no check ran after an empty password"
    );
}
