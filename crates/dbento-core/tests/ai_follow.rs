//! The AI login's saved password follows a renamed connection only while its pin stays.
use std::path::{Path, PathBuf};

use dbento_core::{
    AiFollow, MemoryStore, Secret, SecretStore, Workspace, ai_follow, apply_ai_follow,
    secret_renames,
};

const A: &str = "[connections.a]\nengine = \"postgres\"\nhost = \"h\"\ndatabase = \"d\"\nuser = \"u\"\n[connections.a.ai]\nuser = \"dbento_ai\"\n";

fn at_w(body: &str) -> Workspace {
    let text = format!("dbento = 1\n{body}");
    Workspace::from_text(PathBuf::from("/w"), Path::new("/w/dbento.toml"), &text).unwrap()
}

#[test]
fn a_rename_under_the_same_ai_login_moves_its_password() {
    let (old, new) = (at_w(A), at_w(&A.replace("connections.a", "connections.b")));
    let f = ai_follow(&old, "a", &new, "b");
    let (from, to) = f.moved.clone().expect("a move");
    assert_eq!(from, old.ai_password_target("a").unwrap());
    assert_eq!(to, new.ai_password_target("b").unwrap());
    assert!(f.drops.is_empty());
    let store = MemoryStore::new();
    store.set(&from, &Secret::new("pw")).unwrap();
    apply_ai_follow(&store, &f).unwrap();
    assert_eq!(store.get(&to).unwrap().unwrap().expose(), "pw");
    assert!(store.get(&from).unwrap().is_none());
}

#[test]
fn a_changed_login_or_server_or_a_dropped_ai_user_drops_the_old_password() {
    let old = at_w(A);
    let was = old.ai_password_target("a").unwrap();
    for changed in [
        A.replace("user = \"dbento_ai\"", "user = \"other_ai\""),
        A.replace("host = \"h\"", "host = \"h2\""),
        A.replace("[connections.a.ai]\nuser = \"dbento_ai\"\n", ""),
    ] {
        let f = ai_follow(&old, "a", &at_w(&changed), "a");
        assert_eq!((f.moved, f.drops), (None, vec![was.clone()]), "{changed}");
    }
    assert_eq!(ai_follow(&old, "a", &old, "a"), AiFollow::default());
}

#[test]
fn an_outside_rename_reports_the_ai_slot() {
    let r = secret_renames(
        &at_w(A),
        &at_w(&A.replace("connections.a", "connections.b")),
    );
    assert_eq!(r.len(), 1);
    assert!(r[0].ai);
    // An AI password alone is a slot worth carrying: no main secret, no key, SSH or proxy.
    let only = A.replace("user = \"u\"\n", "user = \"u\"\nsecret = \"none\"\n");
    let r = secret_renames(
        &at_w(&only),
        &at_w(&only.replace("connections.a", "connections.b")),
    );
    assert_eq!(r.len(), 1, "the AI slot alone pairs the rename");
    assert!(r[0].ai && !r[0].password);
}
