//! Renames found between two versions of dbento.toml, and moving a secret without overwriting.
use dbento_core::{
    Adopted, MemoryStore, RenameMatch, Secret, SecretError, SecretKey, SecretRename, SecretStore,
    Workspace, adopt_secret, apply_proxy_follow, proxy_follow, proxy_password_move, secret_renames,
};
use std::path::{Path, PathBuf};

fn ws(body: &str) -> Workspace {
    let text = format!("dbento = 1\n{body}");
    Workspace::from_text(PathBuf::from("/w"), Path::new("/w/dbento.toml"), &text)
        .unwrap_or_else(|e| panic!("{text}: {e}"))
}

/// Postgres connection `name` on `host` as `user` reading `db`, with `extra` lines.
fn pg(name: &str, host: &str, user: &str, db: &str, extra: &str) -> String {
    format!(
        "[connections.{name}]\nengine = \"postgres\"\nhost = \"{host}\"\ndatabase = \"{db}\"\nuser = \"{user}\"\n{extra}\n"
    )
}

fn renames(old: &str, new: &str) -> Vec<SecretRename> {
    secret_renames(&ws(old), &ws(new))
}

fn pairs(r: &[SecretRename]) -> Vec<(String, String, RenameMatch)> {
    r.iter()
        .map(|r| (r.from.clone(), r.to.clone(), r.matched.clone()))
        .collect()
}

fn pair(from: &str, to: &str, m: RenameMatch) -> Vec<(String, String, RenameMatch)> {
    vec![(from.into(), to.into(), m)]
}

const KEY: &str = "tls_cert = \"c.crt\"\ntls_key = \"c.key\"\n";

#[test]
fn an_exact_rename_pairs_with_nothing_changed() {
    let r = renames(
        &pg("a", "h", "u", "d", ""),
        &pg("b", "h", "u", "d", "color = \"red\"\n"),
    );
    assert_eq!(pairs(&r), pair("a", "b", RenameMatch::Exact));
    assert!(r[0].changed.is_empty());
    assert!(r[0].password && !r[0].passphrase);
    assert_eq!(
        (r[0].from_target.as_str(), r[0].to_target.as_str()),
        ("u@h:5432/d", "u@h:5432/d")
    );
}

#[test]
fn a_database_change_is_the_same_login_and_names_the_key() {
    let r = renames(&pg("a", "h", "u", "d", ""), &pg("b", "h", "u", "e", ""));
    assert_eq!(pairs(&r), pair("a", "b", RenameMatch::SameLogin));
    assert_eq!(r[0].changed, vec!["database"]);
    assert_eq!(r[0].to_target, "u@h:5432/e");
}

#[test]
fn another_host_or_user_pairs_nothing() {
    assert!(renames(&pg("a", "h", "u", "d", ""), &pg("b", "h2", "u", "d", "")).is_empty());
    assert!(renames(&pg("a", "h", "u", "d", ""), &pg("b", "h", "v", "d", "")).is_empty());
}

#[test]
fn unchanged_names_and_a_name_swap_pair_nothing() {
    let both = format!(
        "{}{}",
        pg("a", "h", "u", "d", ""),
        pg("b", "h", "u", "e", "")
    );
    assert!(renames(&both, &both).is_empty());
    let swapped = format!(
        "{}{}",
        pg("a", "h", "u", "e", ""),
        pg("b", "h", "u", "d", "")
    );
    assert!(renames(&both, &swapped).is_empty());
}

#[test]
fn two_identical_connections_renamed_at_once_pair_nothing() {
    let old = format!(
        "{}{}",
        pg("a", "h", "u", "d", ""),
        pg("b", "h", "u", "d", "")
    );
    let new = format!(
        "{}{}",
        pg("c", "h", "u", "d", ""),
        pg("e", "h", "u", "d", "")
    );
    assert!(renames(&old, &new).is_empty());
}

#[test]
fn a_mixed_level_ambiguity_drops_both_pairs() {
    // a matches x exactly and b matches x by login only: x is claimed twice.
    let old = format!(
        "{}{}",
        pg("a", "h", "u", "d", ""),
        pg("b", "h", "u", "e", "")
    );
    assert!(renames(&old, &pg("x", "h", "u", "d", "")).is_empty());
}

#[test]
fn file_engines_and_secretless_connections_pair_nothing() {
    let lite = |n: &str| format!("[connections.{n}]\nengine = \"sqlite\"\npath = \"a.db\"\n");
    assert!(renames(&lite("a"), &lite("b")).is_empty());
    let env = "secret = { env = \"DBENTO_SECRET_PGPW\" }\n";
    assert!(renames(&pg("a", "h", "u", "d", env), &pg("b", "h", "u", "d", env)).is_empty());
    let none = "secret = \"none\"\n";
    assert!(renames(&pg("a", "h", "u", "d", none), &pg("b", "h", "u", "d", none)).is_empty());
    assert!(
        renames(&pg("a", "h", "u", "d", ""), &pg("b", "h", "u", "d", env)).is_empty(),
        "keychain to env"
    );
}

#[test]
fn a_secretless_connection_with_a_client_key_pairs_its_passphrase_only() {
    let extra = format!("secret = \"none\"\n{KEY}");
    let r = renames(
        &pg("a", "h", "u", "d", &extra),
        &pg("b", "h", "u", "d", &extra),
    );
    assert_eq!(pairs(&r), pair("a", "b", RenameMatch::Exact));
    assert!(!r[0].password && r[0].passphrase);
    let r = renames(&pg("a", "h", "u", "d", KEY), &pg("b", "h", "u", "d", KEY));
    assert!(r[0].password && r[0].passphrase);
}

#[test]
fn a_derived_child_is_never_a_candidate_and_its_parent_pairs() {
    let dbs = "databases = [\"d1\"]\n";
    let r = renames(&pg("a", "h", "u", "d", dbs), &pg("b", "h", "u", "d", dbs));
    assert_eq!(pairs(&r), pair("a", "b", RenameMatch::Exact));
}

#[test]
fn the_output_is_sorted_by_the_old_name() {
    let old = format!(
        "{}{}",
        pg("z", "h", "u1", "d", ""),
        pg("m", "h", "u2", "d", "")
    );
    let new = format!(
        "{}{}",
        pg("z2", "h", "u1", "d", ""),
        pg("m2", "h", "u2", "d", "")
    );
    let from: Vec<String> = renames(&old, &new).into_iter().map(|r| r.from).collect();
    assert_eq!(from, vec!["m", "z"]);
}

fn key(name: &str) -> SecretKey {
    SecretKey::legacy_password("/w", name)
}

fn value(store: &dyn SecretStore, k: &SecretKey) -> Option<String> {
    store.get(k).unwrap().map(|s| s.expose().to_owned())
}

#[test]
fn adopt_moves_into_an_empty_name() {
    let store = MemoryStore::new();
    store.set(&key("a"), &Secret::new("old")).unwrap();
    assert_eq!(
        adopt_secret(&store, &key("a"), &key("b")).unwrap(),
        Adopted::Moved
    );
    assert_eq!(value(&store, &key("b")).as_deref(), Some("old"));
    assert_eq!(value(&store, &key("a")), None);
}

#[test]
fn adopt_with_nothing_stored_writes_nothing() {
    let store = MemoryStore::new();
    assert_eq!(
        adopt_secret(&store, &key("a"), &key("b")).unwrap(),
        Adopted::NothingStored
    );
    assert_eq!(value(&store, &key("b")), None);
}

#[test]
fn adopt_leaves_a_taken_name_and_the_old_entry_alone() {
    let store = MemoryStore::new();
    store.set(&key("a"), &Secret::new("old")).unwrap();
    store.set(&key("b"), &Secret::new("new")).unwrap();
    assert_eq!(
        adopt_secret(&store, &key("a"), &key("b")).unwrap(),
        Adopted::TargetTaken
    );
    assert_eq!(value(&store, &key("a")).as_deref(), Some("old"));
    assert_eq!(value(&store, &key("b")).as_deref(), Some("new"));
}

#[test]
fn adopt_onto_itself_never_writes() {
    let store = MemoryStore::new();
    assert_eq!(
        adopt_secret(&store, &key("a"), &key("a")).unwrap(),
        Adopted::NothingStored
    );
    store.set(&key("a"), &Secret::new("old")).unwrap();
    assert_eq!(
        adopt_secret(&store, &key("a"), &key("a")).unwrap(),
        Adopted::TargetTaken
    );
    assert_eq!(value(&store, &key("a")).as_deref(), Some("old"));
}

#[test]
fn adopt_moves_a_passphrase_slot_without_touching_the_password_slot() {
    let store = MemoryStore::new();
    let (from, to) = (
        SecretKey::key_passphrase("/w", "a"),
        SecretKey::key_passphrase("/w", "b"),
    );
    store.set(&from, &Secret::new("phrase")).unwrap();
    assert_eq!(adopt_secret(&store, &from, &to).unwrap(), Adopted::Moved);
    assert_eq!(value(&store, &to).as_deref(), Some("phrase"));
    assert_eq!(value(&store, &key("b")), None);
}

struct FailingDelete(MemoryStore);
impl SecretStore for FailingDelete {
    fn get(&self, k: &SecretKey) -> Result<Option<Secret>, SecretError> {
        self.0.get(k)
    }
    fn set(&self, k: &SecretKey, s: &Secret) -> Result<(), SecretError> {
        self.0.set(k, s)
    }
    fn delete(&self, _: &SecretKey) -> Result<(), SecretError> {
        Err(SecretError::Failed {
            message: "locked".into(),
        })
    }
}

#[test]
fn a_failed_delete_reports_the_error_after_the_new_entry_is_written() {
    let store = FailingDelete(MemoryStore::new());
    store.set(&key("a"), &Secret::new("old")).unwrap();
    assert!(adopt_secret(&store, &key("a"), &key("b")).is_err());
    assert_eq!(value(&store, &key("b")).as_deref(), Some("old"));
    assert_eq!(value(&store, &key("a")).as_deref(), Some("old"));
}

/// Postgres `name` without a password, tunnelled through `jump` as `user`.
fn tunnelled(name: &str, jump: &str, user: &str) -> String {
    pg(
        name,
        "h",
        "u",
        "d",
        &format!(
            "secret = \"none\"\n[connections.{name}.ssh]\nhost = \"{jump}\"\nuser = \"{user}\"\n"
        ),
    )
}

#[test]
fn a_tunnelled_rename_carries_its_ssh_slots() {
    let r = renames(
        &tunnelled("a", "jump", "ops"),
        &tunnelled("b", "jump", "ops"),
    );
    assert_eq!(pairs(&r), pair("a", "b", RenameMatch::Exact));
    assert!(r[0].ssh && !r[0].password && !r[0].passphrase);
    let r = renames(
        &tunnelled("a", "jump", "ops"),
        &tunnelled("b", "jump", "dev"),
    );
    assert_eq!(pairs(&r), pair("a", "b", RenameMatch::SameLogin));
    assert_eq!(r[0].changed, vec!["ssh"]);
    assert!(r[0].ssh);
}

#[test]
fn another_bastion_is_another_login() {
    assert!(
        renames(
            &tunnelled("a", "jump", "ops"),
            &tunnelled("b", "jump2", "ops")
        )
        .is_empty()
    );
    // Both keychain-backed, so only the ssh table's part in same_login can keep them apart.
    let b = pg(
        "b",
        "h",
        "u",
        "d",
        "[connections.b.ssh]\nhost = \"jump\"\nuser = \"ops\"\n",
    );
    assert!(renames(&pg("a", "h", "u", "d", ""), &b).is_empty());
}

#[test]
fn a_connection_without_ssh_has_no_ssh_slots() {
    let r = renames(&pg("a", "h", "u", "d", ""), &pg("b", "h", "u", "d", ""));
    assert!(!r[0].ssh);
}

/// Workspaces before and after renaming `a` to `b`, with the one rename found between them.
fn tunnel_rename(old_user: &str, new_user: &str) -> (Workspace, Workspace, SecretRename) {
    let (old, new) = (
        ws(&tunnelled("a", "jump", old_user)),
        ws(&tunnelled("b", "jump", new_user)),
    );
    let r = secret_renames(&old, &new).remove(0);
    (old, new, r)
}

/// An empty temporary home, or one whose `.ssh/config` is `config`.
fn ssh_home(config: &str) -> (tempfile::TempDir, dbento_core::SshHome) {
    let dir = tempfile::tempdir().unwrap();
    if !config.is_empty() {
        std::fs::create_dir_all(dir.path().join(".ssh")).unwrap();
        std::fs::write(dir.path().join(".ssh/config"), config).unwrap();
    }
    let home = dbento_core::SshHome::new(dir.path(), "tester");
    (dir, home)
}

#[test]
fn both_ssh_slots_follow_a_rename() {
    let (old, new, r) = tunnel_rename("ops", "ops");
    let (_d, home) = ssh_home("");
    let store = MemoryStore::new();
    store
        .set(
            &SecretKey::ssh_password("/w", "a", "ops@jump:22"),
            &Secret::new("pw"),
        )
        .unwrap();
    store
        .set(
            &SecretKey::ssh_key_passphrase("/w", "a"),
            &Secret::new("pp"),
        )
        .unwrap();
    let moved = dbento_core::adopt_ssh_secrets(&store, &old, &new, &r, &home).unwrap();
    assert_eq!(
        moved.password,
        dbento_core::SshPasswordMove::Moved(Adopted::Moved)
    );
    assert_eq!(moved.key_passphrase, Adopted::Moved);
    let b_pw = store
        .get(&SecretKey::ssh_password("/w", "b", "ops@jump:22"))
        .unwrap();
    assert_eq!(b_pw.unwrap().expose(), "pw");
    assert!(
        store
            .get(&SecretKey::ssh_password("/w", "a", "ops@jump:22"))
            .unwrap()
            .is_none()
    );
    let b_pp = store
        .get(&SecretKey::ssh_key_passphrase("/w", "b"))
        .unwrap();
    assert_eq!(b_pp.unwrap().expose(), "pp");
}

#[test]
fn an_unresolvable_target_keeps_the_ssh_password_and_says_to_set_it() {
    let (old, new, r) = tunnel_rename("ops", "ops");
    let (_d, home) = ssh_home("Host jump\n  ProxyCommand ssh -W %h:%p hop\n");
    let store = MemoryStore::new();
    let old_key = SecretKey::ssh_password("/w", "a", "ops@jump:22");
    store.set(&old_key, &Secret::new("pw")).unwrap();
    store
        .set(
            &SecretKey::ssh_key_passphrase("/w", "a"),
            &Secret::new("pp"),
        )
        .unwrap();
    let moved = dbento_core::adopt_ssh_secrets(&store, &old, &new, &r, &home).unwrap();
    let dbento_core::SshPasswordMove::Kept { message } = &moved.password else {
        panic!("{:?}", moved.password);
    };
    assert!(
        message.contains("dbento secret set b --ssh-password"),
        "{message}"
    );
    assert_eq!(
        store.get(&old_key).unwrap().unwrap().expose(),
        "pw",
        "the entry stays"
    );
    assert_eq!(
        moved.key_passphrase,
        Adopted::Moved,
        "the unpinned slot still moves"
    );
}

#[test]
fn a_changed_ssh_login_keeps_the_ssh_password() {
    let (old, new, r) = tunnel_rename("ops", "dev");
    let (_d, home) = ssh_home("");
    let store = MemoryStore::new();
    let old_key = SecretKey::ssh_password("/w", "a", "ops@jump:22");
    store.set(&old_key, &Secret::new("pw")).unwrap();
    let moved = dbento_core::adopt_ssh_secrets(&store, &old, &new, &r, &home).unwrap();
    assert!(matches!(
        moved.password,
        dbento_core::SshPasswordMove::Kept { .. }
    ));
    assert!(store.get(&old_key).unwrap().is_some());
    assert!(
        store
            .get(&SecretKey::ssh_password("/w", "b", "dev@jump:22"))
            .unwrap()
            .is_none()
    );
    assert_eq!(moved.key_passphrase, Adopted::NothingStored);
}

fn proxied(name: &str, user: &str) -> String {
    pg(
        name,
        "h",
        "u",
        "d",
        &format!(
            "secret = \"none\"\n[connections.{name}.proxy]\ntype = \"http\"\nhost = \"p\"\nport = 3128\nuser = \"{user}\"\n"
        ),
    )
}

#[test]
fn a_rename_whose_only_secret_is_the_proxy_password_is_found() {
    let r = renames(&proxied("a", "alice"), &proxied("b", "alice"));
    assert_eq!(pairs(&r), pair("a", "b", RenameMatch::Exact));
    assert!(r[0].proxy && !r[0].password && !r[0].passphrase && !r[0].ssh);
}

#[test]
fn a_changed_proxy_is_listed_and_its_password_does_not_move() {
    let old = ws(&proxied("a", "alice"));
    let new = ws(&proxied("b", "bob"));
    let r = secret_renames(&old, &new);
    assert_eq!(pairs(&r), pair("a", "b", RenameMatch::SameLogin));
    assert_eq!(r[0].changed, vec!["proxy"]);
    assert_eq!(proxy_password_move(&old, "a", &new, "b"), None);
}

#[test]
fn the_proxy_password_moves_only_between_two_names_with_one_login() {
    let old = ws(&proxied("a", "alice"));
    let new = ws(&proxied("b", "alice"));
    let (from, to) = proxy_password_move(&old, "a", &new, "b").unwrap();
    assert_eq!((from.connection(), to.connection()), ("a", "b"));
    assert_eq!(from.pin(), to.pin());
    assert_eq!(proxy_password_move(&old, "a", &old, "a"), None, "same name");
    let plain = ws(&pg("b", "h", "u", "d", "secret = \"none\"\n"));
    assert_eq!(
        proxy_password_move(&old, "a", &plain, "b"),
        None,
        "no proxy on the new side"
    );
    assert!(
        renames(
            &pg("a", "h", "u", "d", "secret = \"none\"\n"),
            &pg("b", "h", "u", "d", "secret = \"none\"\n")
        )
        .is_empty()
    );
}

fn proxied_as(name: &str, user: &str, port: u16) -> String {
    proxied(name, user).replace("port = 3128", &format!("port = {port}"))
}

fn target(w: &Workspace, name: &str) -> SecretKey {
    w.proxy_password_target(name).unwrap()
}

#[test]
fn an_unchanged_proxy_only_names_its_target() {
    let w = ws(&proxied("a", "alice"));
    let f = proxy_follow(&w, "a", &w, "a");
    assert_eq!(f.moved, None);
    assert!(f.drops.is_empty());
    assert_eq!(f.to, Some(target(&w, "a")));
}

#[test]
fn a_rename_with_one_login_moves_the_entry() {
    let (old, new) = (ws(&proxied("a", "alice")), ws(&proxied("b", "alice")));
    let f = proxy_follow(&old, "a", &new, "b");
    assert_eq!(f.moved, Some((target(&old, "a"), target(&new, "b"))));
    assert!(f.drops.is_empty());
    assert_eq!(f.to, Some(target(&new, "b")));
    assert_eq!(proxy_password_move(&old, "a", &new, "b"), f.moved);
}

#[test]
fn a_changed_login_drops_the_old_entry() {
    let old = ws(&proxied("a", "alice"));
    for new in [
        ws(&proxied("a", "bob")),
        ws(&proxied_as("a", "alice", 3129)),
        ws(&proxied("b", "bob")),
    ] {
        let name = new.connections()[0].name().to_owned();
        let f = proxy_follow(&old, "a", &new, &name);
        assert_eq!(f.moved, None, "{name}");
        assert_eq!(f.drops, vec![target(&old, "a")], "{name}");
        assert_eq!(f.to, Some(target(&new, &name)), "{name}");
        assert!(!f.drops.contains(&target(&new, &name)));
    }
}

#[test]
fn a_removed_proxy_or_user_drops_the_old_entry() {
    let old = ws(&proxied("a", "alice"));
    let plain = ws(&pg("a", "h", "u", "d", "secret = \"none\"\n"));
    let no_user = ws(&proxied("a", "alice").replace("user = \"alice\"\n", ""));
    for new in [plain, no_user] {
        let f = proxy_follow(&old, "a", &new, "a");
        assert_eq!(f.moved, None);
        assert_eq!(f.drops, vec![target(&old, "a")]);
        assert_eq!(f.to, None);
    }
}

#[test]
fn a_new_proxy_or_connection_only_names_its_target() {
    let new = ws(&proxied("a", "alice"));
    let plain = ws(&pg("a", "h", "u", "d", "secret = \"none\"\n"));
    let empty = ws("");
    for old in [plain, empty] {
        let f = proxy_follow(&old, "a", &new, "a");
        assert_eq!(
            (f.moved, f.drops, f.to),
            (None, vec![], Some(target(&new, "a")))
        );
    }
}

#[test]
fn applying_a_follow_matches_every_row_of_the_keychain_table() {
    let store = MemoryStore::new();
    let a = ws(&proxied("a", "alice"));
    let ka = target(&a, "a");
    store.set(&ka, &Secret::new("old")).unwrap();
    // Unchanged: nothing moves; a typed password overwrites.
    apply_proxy_follow(&store, &proxy_follow(&a, "a", &a, "a"), None).unwrap();
    assert_eq!(value(&store, &ka).as_deref(), Some("old"));
    apply_proxy_follow(
        &store,
        &proxy_follow(&a, "a", &a, "a"),
        Some(&Secret::new("new")),
    )
    .unwrap();
    assert_eq!(value(&store, &ka).as_deref(), Some("new"));
    // Renamed, same login: the entry moves.
    let b = ws(&proxied("b", "alice"));
    let kb = target(&b, "b");
    apply_proxy_follow(&store, &proxy_follow(&a, "a", &b, "b"), None).unwrap();
    assert_eq!(
        (value(&store, &ka), value(&store, &kb).as_deref()),
        (None, Some("new"))
    );
    // Login changed: the old entry goes and the typed one lands at the new key.
    let bob = ws(&proxied("b", "bob"));
    let kbob = target(&bob, "b");
    apply_proxy_follow(
        &store,
        &proxy_follow(&b, "b", &bob, "b"),
        Some(&Secret::new("bobs")),
    )
    .unwrap();
    assert_eq!(
        (value(&store, &kb), value(&store, &kbob).as_deref()),
        (None, Some("bobs"))
    );
    // Proxy removed: the entry goes, and a typed password has nowhere to land.
    let plain = ws(&pg("b", "h", "u", "d", "secret = \"none\"\n"));
    apply_proxy_follow(
        &store,
        &proxy_follow(&bob, "b", &plain, "b"),
        Some(&Secret::new("x")),
    )
    .unwrap();
    assert_eq!(value(&store, &kbob), None);
}

#[test]
fn a_rename_with_a_typed_password_stores_it_and_deletes_the_old_entry() {
    let store = MemoryStore::new();
    let (a, b) = (ws(&proxied("a", "alice")), ws(&proxied("b", "alice")));
    store.set(&target(&a, "a"), &Secret::new("old")).unwrap();
    let f = proxy_follow(&a, "a", &b, "b");
    apply_proxy_follow(&store, &f, Some(&Secret::new("typed"))).unwrap();
    assert_eq!(value(&store, &target(&b, "b")).as_deref(), Some("typed"));
    assert_eq!(value(&store, &target(&a, "a")), None);
}

struct FailingSet(MemoryStore);
impl SecretStore for FailingSet {
    fn get(&self, k: &SecretKey) -> Result<Option<Secret>, SecretError> {
        self.0.get(k)
    }
    fn set(&self, _: &SecretKey, _: &Secret) -> Result<(), SecretError> {
        Err(SecretError::Failed {
            message: "locked".into(),
        })
    }
    fn delete(&self, k: &SecretKey) -> Result<(), SecretError> {
        self.0.delete(k)
    }
}

#[test]
fn a_failed_write_keeps_the_old_entry() {
    let (a, bob) = (ws(&proxied("a", "alice")), ws(&proxied("a", "bob")));
    let failing = FailingSet(MemoryStore::new());
    failing
        .0
        .set(&target(&a, "a"), &Secret::new("old"))
        .unwrap();
    let f = proxy_follow(&a, "a", &bob, "a");
    assert!(apply_proxy_follow(&failing, &f, Some(&Secret::new("new"))).is_err());
    assert_eq!(value(&failing, &target(&a, "a")).as_deref(), Some("old"));
    // A failed delete comes after the new entry is written.
    let deleting = FailingDelete(MemoryStore::new());
    deleting.set(&target(&a, "a"), &Secret::new("old")).unwrap();
    assert!(apply_proxy_follow(&deleting, &f, Some(&Secret::new("new"))).is_err());
    assert_eq!(value(&deleting, &target(&bob, "a")).as_deref(), Some("new"));
}

#[test]
fn a_rename_note_masks_both_logins() {
    let (old, new, r) = tunnel_rename("ops:hunter2", "dev:hunter3");
    let (_d, home) = ssh_home("");
    let store = MemoryStore::new();
    let moved = dbento_core::adopt_ssh_secrets(&store, &old, &new, &r, &home).unwrap();
    let dbento_core::SshPasswordMove::Kept { message } = &moved.password else {
        panic!("{:?}", moved.password);
    };
    assert!(
        message.contains("it logged in as (withheld)@jump:22, `b` as (withheld)@jump:22"),
        "{message}"
    );
    assert!(
        !message.contains("hunter2") && !message.contains("hunter3"),
        "{message}"
    );
    let flagged = renames(
        &pg("a", "h", "u:hunter2", "d", ""),
        &pg("b", "h", "u:hunter2", "d", ""),
    );
    assert_eq!(flagged[0].from_target, "(withheld)@h:5432/d");
    assert_eq!(flagged[0].to_target, "(withheld)@h:5432/d");
}

#[test]
fn a_rename_note_keeps_a_login_that_only_the_ssh_config_has() {
    let pair = |name: &str, user: &str| {
        let ssh = format!("secret = \"none\"\nssh = {{ host = \"jump\"{user} }}\n");
        ws(&pg(name, "h", "u", "d", &ssh))
    };
    let (old, new) = (pair("a", ""), pair("b", ", user = \"dev\""));
    let r = secret_renames(&old, &new).remove(0);
    let (_d, home) = ssh_home("Host jump\n  User ops:team\n");
    let moved = dbento_core::adopt_ssh_secrets(&MemoryStore::new(), &old, &new, &r, &home).unwrap();
    let dbento_core::SshPasswordMove::Kept { message } = &moved.password else {
        panic!("{:?}", moved.password);
    };
    assert!(
        message.contains("it logged in as ops:team@jump:22, `b` as dev@jump:22"),
        "{message}"
    );
}
