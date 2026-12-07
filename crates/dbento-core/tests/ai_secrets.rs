//! The AI login's password: its keychain slot, the DBENTO_AI_PASSWORD_<NAME> fallback and its pin.
use std::path::{Path, PathBuf};

use dbento_core::{
    EnvTarget, MemoryEnvTargets, MemoryStore, Secret, SecretError, SecretStore, Workspace,
    ai_password_env_var, ai_secret_for, pinned_env_uses,
};

fn ws(body: &str) -> Workspace {
    let text = format!("dbento = 1\n{body}");
    Workspace::from_text(PathBuf::from("/w"), Path::new("/w/dbento.toml"), &text).unwrap()
}

const PG: &str = "[connections.my-pg]\nengine = \"postgres\"\nhost = \"db\"\ndatabase = \"d\"\nuser = \"owner\"\ndatabases = [\"app\"]\n";
const AI: &str =
    "[connections.my-pg.ai]\nuser = \"dbento_ai\"\nhidden = [\"app.public.t.email\"]\n";

fn env(name: &str) -> Option<String> {
    (name == "DBENTO_AI_PASSWORD_MY_PG").then(|| "from-env".to_owned())
}

#[test]
fn the_variable_serves_until_a_keychain_entry_wins_and_a_child_reads_its_parents() {
    assert_eq!(ai_password_env_var("my-pg"), "DBENTO_AI_PASSWORD_MY_PG");
    let w = ws(&format!("{PG}{AI}"));
    let store = MemoryStore::new();
    for name in ["my-pg", "my-pg/app"] {
        let conn = w.connection(name).unwrap();
        let got = ai_secret_for(&w, &conn, &store, &env, &MemoryEnvTargets::new()).unwrap();
        assert_eq!(got.unwrap().expose(), "from-env", "{name}");
    }
    let key = w.ai_password_target("my-pg").unwrap();
    store.set(&key, &Secret::new("kept")).unwrap();
    let conn = w.connection("my-pg/app").unwrap();
    let got = ai_secret_for(&w, &conn, &store, &env, &MemoryEnvTargets::new()).unwrap();
    assert_eq!(got.unwrap().expose(), "kept");
    assert!(
        w.ai_password_target("my-pg/app").is_none(),
        "only declared names get a target"
    );
    assert_ne!(Some(key), w.secret_target("my-pg"));
}

#[test]
fn a_missing_ai_password_fails_closed_and_no_ai_user_or_secret_needs_none() {
    let targets = MemoryEnvTargets::new();
    let store = MemoryStore::new();
    let w = ws(&format!("{PG}{AI}"));
    let err = ai_secret_for(
        &w,
        w.declared("my-pg").unwrap(),
        &store,
        &|_| None,
        &targets,
    )
    .unwrap_err();
    assert!(
        matches!(&err, SecretError::Missing { variable } if variable == "DBENTO_AI_PASSWORD_MY_PG"),
        "{err}"
    );
    let lite = "[connections.l]\nengine = \"sqlite\"\npath = \"a.db\"\n[connections.l.ai]\nhidden = [\"t.c\"]\n";
    for (body, name) in [
        (PG.to_owned(), "my-pg"),
        (format!("{PG}secret = \"none\"\n{AI}"), "my-pg"),
        (lite.to_owned(), "l"),
    ] {
        let w = ws(&body);
        let got = ai_secret_for(&w, w.declared(name).unwrap(), &store, &env, &targets).unwrap();
        assert!(got.is_none(), "{body}");
    }
}

#[test]
fn the_variable_and_the_entry_are_pinned_to_the_ai_login() {
    let targets = MemoryEnvTargets::new();
    let store = MemoryStore::new();
    let first = ws(&format!("{PG}{AI}"));
    ai_secret_for(
        &first,
        first.declared("my-pg").unwrap(),
        &store,
        &env,
        &targets,
    )
    .unwrap();
    let moved = ws(&format!("{PG}{}", AI.replace("dbento_ai", "other_ai")));
    let err = ai_secret_for(
        &moved,
        moved.declared("my-pg").unwrap(),
        &store,
        &env,
        &targets,
    )
    .unwrap_err();
    assert!(matches!(err, SecretError::EnvTargetChanged { .. }), "{err}");
    assert_ne!(
        first.ai_password_target("my-pg"),
        moved.ai_password_target("my-pg")
    );
    let conn = first.declared("my-pg").unwrap();
    let target = EnvTarget::ai(conn).unwrap();
    assert_ne!(target, EnvTarget::database(conn));
    assert!(
        target.readable().contains("dbento_ai"),
        "{}",
        target.readable()
    );
}

#[test]
fn pinned_uses_list_the_ai_variable_after_the_database() {
    let w = ws(&format!(
        "{PG}secret = {{ env = \"DBENTO_SECRET_MAIN\" }}\n{AI}"
    ));
    let set = |v: &str| {
        matches!(v, "DBENTO_SECRET_MAIN" | "DBENTO_AI_PASSWORD_MY_PG").then(|| "x".to_owned())
    };
    let uses = pinned_env_uses(w.declared("my-pg").unwrap(), None, &set);
    let names: Vec<&str> = uses.iter().map(|u| u.variable.as_str()).collect();
    assert_eq!(names, ["DBENTO_SECRET_MAIN", "DBENTO_AI_PASSWORD_MY_PG"]);
}
