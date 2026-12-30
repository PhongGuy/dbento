//! What an approval is bound to beyond the configuration: the database file behind the path.
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use dbento_core::{
    ApprovalError, ApprovalRequest, ApprovalStore, ApprovalTarget, ConnectionConfig, TargetMatch,
    Workspace, Writes, approval_id,
};
use serde_json::json;
use sha2::{Digest, Sha256};

const SQL: &str = "DELETE FROM t";

fn hex(text: &str) -> String {
    hex::encode(Sha256::digest(text.as_bytes()))
}

/// Connection `c` of a workspace at `root` with these `lines`.
fn conn(root: &Path, lines: &str) -> ConnectionConfig {
    let text = format!("dbento = 1\n[connections.c]\n{lines}\n");
    let ws = Workspace::from_text(root.to_path_buf(), &root.join("dbento.toml"), &text).unwrap();
    ws.declared("c").unwrap().clone()
}

fn plain() -> ConnectionConfig {
    let lines = "engine = \"postgres\"\nhost = \"h\"\nuser = \"u\"\ndatabase = \"d\"";
    conn(Path::new("/w"), lines)
}

/// Each file engine's connection to `app.db` in a folder of its own, where a file is.
fn files() -> Vec<(tempfile::TempDir, ConnectionConfig)> {
    ["sqlite", "duckdb"]
        .into_iter()
        .map(|engine| {
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(dir.path().join("app.db"), "").unwrap();
            let c = conn(
                dir.path(),
                &format!("engine = \"{engine}\"\npath = \"app.db\""),
            );
            (dir, c)
        })
        .collect()
}

fn store(dir: &Path) -> ApprovalStore {
    ApprovalStore::open(&dir.join("approvals")).unwrap()
}

fn request(target: ApprovalTarget) -> ApprovalRequest {
    ApprovalRequest::new(Path::new("/w"), "c", target, SQL, Writes::Yes, vec![])
}

#[test]
fn a_plain_server_is_known_by_its_configuration_alone() {
    let c = plain();
    let t = ApprovalTarget::of(&c);
    assert!(t.is_known());
    assert_eq!(t.fingerprint(), hex(&c.session_binding()));
    assert_eq!(t.compare(&ApprovalTarget::of(&c)), TargetMatch::Same);
    let lines = "engine = \"postgres\"\nhost = \"other\"\nuser = \"u\"\ndatabase = \"d\"";
    let other = ApprovalTarget::of(&conn(Path::new("/w"), lines));
    assert_eq!(t.compare(&other), TargetMatch::Different);
}

#[test]
fn a_database_file_replaced_at_its_path_is_another_target() {
    for (dir, c) in files() {
        let (db, new) = (dir.path().join("app.db"), dir.path().join("new.db"));
        let t = ApprovalTarget::of(&c);
        assert!(t.is_known());
        assert_ne!(t.fingerprint(), hex(&c.session_binding()));
        assert_eq!(t.display(), "app.db");
        std::fs::write(&db, "saved again").unwrap();
        assert_eq!(t.compare(&ApprovalTarget::of(&c)), TargetMatch::Same);
        std::fs::write(&new, "").unwrap();
        std::fs::rename(&new, &db).unwrap();
        let now = ApprovalTarget::of(&c);
        assert_eq!(t.compare(&now), TargetMatch::Different);
        assert_ne!(request(t).id(), request(now).id());
    }
}

#[test]
fn a_file_that_is_not_there_matches_nothing_and_is_never_filed() {
    for (dir, c) in files() {
        let there = ApprovalTarget::of(&c);
        std::fs::remove_file(dir.path().join("app.db")).unwrap();
        let gone = ApprovalTarget::of(&c);
        assert!(!gone.is_known());
        assert_eq!(gone.compare(&gone), TargetMatch::Different);
        assert_eq!(there.compare(&gone), TargetMatch::Different);
        assert_eq!(gone.compare(&there), TargetMatch::Different);
        let (store, r) = (store(dir.path()), request(gone));
        let e = store.request(&r).unwrap_err();
        assert!(
            matches!(&e, ApprovalError::UnknownTarget { id } if id == r.id()),
            "{e:?}"
        );
        assert_eq!(
            e.to_string(),
            format!(
                "what request {} would reach is not known, so it cannot be filed",
                r.id()
            )
        );
        assert!(store.pending().is_empty());
    }
}

#[test]
fn a_filed_file_target_reads_back_and_an_edited_part_drops_it() {
    for (dir, c) in files() {
        let store = store(dir.path());
        let r = request(ApprovalTarget::of(&c));
        store.request(&r).unwrap();
        assert_eq!(store.pending()[0].target(), r.target());
        let file = store.dir().join("inbox").join(format!("{}.json", r.id()));
        let text = std::fs::read_to_string(&file).unwrap();
        for (field, value) in [
            ("config", json!("0".repeat(64))),
            ("reached", json!("0".repeat(64))),
            ("config", json!(null)),
            ("reached", json!(null)),
        ] {
            let mut v: serde_json::Value = serde_json::from_str(&text).unwrap();
            assert!(v[field].is_string(), "{field} is not in {text}");
            v[field] = value;
            std::fs::write(&file, v.to_string()).unwrap();
            assert!(store.pending().is_empty(), "{v}");
        }
    }
}

/// A request as an older version stored it: a target hashed from the configuration alone.
fn older(store: &ApprovalStore, c: &ConnectionConfig) -> ApprovalRequest {
    let at = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
    let target = hex(&c.session_binding());
    let id = hex(
        &json!({"v": 2, "workspace": "/w", "connection": "c", "sql": SQL, "target": target})
            .to_string(),
    );
    let body = format!(
        r#"{{"v":2,"id":"{id}","at_ms":{},"workspace":"/w","connection":"c","sql":"{SQL}","writes":"yes","unguarded":[],"target":"{target}","target_display":"shown"}}"#,
        at.as_millis()
    );
    let file = store.dir().join("inbox").join(format!("{id}.json"));
    std::fs::write(file, body).unwrap();
    store.pending().pop().expect("the older file loads")
}

#[test]
fn an_older_request_stays_valid_for_a_plain_server_only() {
    let dir = tempfile::tempdir().unwrap();
    let store = store(dir.path());
    let c = plain();
    let old = older(&store, &c);
    let now = ApprovalTarget::of(&c);
    assert_eq!(old.target().compare(&now), TargetMatch::Same);
    assert_eq!(old.id(), approval_id(Path::new("/w"), "c", SQL, &now));
    for (dir, c) in files() {
        let old = older(&self::store(dir.path()), &c);
        let now = ApprovalTarget::of(&c);
        assert_eq!(old.target().compare(&now), TargetMatch::Different);
        assert_ne!(old.id(), approval_id(Path::new("/w"), "c", SQL, &now));
    }
}

/// Connection `c` on Postgres, reading `database` as `user`.
fn reading(database: &str, user: &str) -> ConnectionConfig {
    let lines = format!(
        "engine = \"postgres\"\nhost = \"h\"\nuser = \"{user}\"\ndatabase = \"{database}\""
    );
    conn(Path::new("/w"), &lines)
}

#[test]
fn an_approval_names_the_connection_and_the_withheld_field() {
    let t = ApprovalTarget::of(&reading("app:hunter2@h", "u"));
    assert_eq!(
        t.display(),
        "u@h:5432/(withheld) (withheld: `database` of `c` in dbento.toml)"
    );
    let both = ApprovalTarget::of(&conn(
        Path::new("/w"),
        "engine = \"postgres\"\nhost = \"u:hunter2@h\"\nuser = \"u\"\ndatabase = \"d\"\nfolder = \"u:hunter2@h\"\nai = { user = \"bot:hunter2\" }",
    ));
    // The folder is no part of the target, so it is not named.
    assert_eq!(
        both.display(),
        "u@(withheld):5432/d (AI runs as (withheld)) (withheld: `host`, `ai.user` of `c` in dbento.toml)"
    );
    assert!(!format!("{t:?} {both:?}").contains("hunter2"));
    assert_eq!(ApprovalTarget::of(&plain()).display(), "u@h:5432/d");
}

#[test]
fn two_flagged_databases_have_different_fingerprints() {
    let one = ApprovalTarget::of(&reading("app:hunter2@h", "u"));
    let other = ApprovalTarget::of(&reading("app:hunter3@h", "u"));
    assert_eq!(one.display(), other.display());
    assert_ne!(one.fingerprint(), other.fingerprint());
    assert_eq!(one.compare(&other), TargetMatch::Different);
}
