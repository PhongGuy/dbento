//! The SSH password and key passphrase: pinned keychain slots, env fallbacks and resolution.
use dbento_core::{
    ConnectionConfig, EnvTarget, EnvTargets, FileEnvTargets, MemoryEnvTargets, MemoryStore,
    ResolvedSsh, Secret, SecretError, SecretKey, SecretStore, SessionOptions, SshHome, SshSecrets,
    Workspace, jump_key_passphrase_env_var, jump_password_env_var, pinned_env_uses, resolve_ssh,
    resolve_ssh_secrets, ssh_key_passphrase_env_var, ssh_password_env_var,
};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

fn ws_with(jump: &str) -> Workspace {
    let pg = |name: &str| {
        format!(
            "[connections.{name}]\nengine = \"postgres\"\nhost = \"db\"\ndatabase = \"d\"\nuser = \"u\"\n"
        )
    };
    let text = format!(
        "dbento = 1\n{}[connections.tun.ssh]\nhost = \"{jump}\"\nuser = \"ops\"\n{}{}databases = [\"app\"]\n[connections.kids.ssh]\nhost = \"jump\"\nuser = \"ops\"\n",
        pg("tun"),
        pg("plain"),
        pg("kids"),
    );
    Workspace::from_text(PathBuf::from("/w"), Path::new("/w/dbento.toml"), &text).unwrap()
}

fn ws() -> Workspace {
    ws_with("jump")
}

/// `conn`'s ssh table resolved against an empty temporary home.
fn resolved(conn: &ConnectionConfig) -> ResolvedSsh {
    let home = tempfile::tempdir().unwrap();
    resolve_ssh(conn, Path::new("/w"), &SshHome::new(home.path(), "tester")).unwrap()
}

/// A store that fails the test when anything asks it.
struct Untouchable;
impl SecretStore for Untouchable {
    fn get(&self, key: &SecretKey) -> Result<Option<Secret>, SecretError> {
        panic!("the store was asked for {}", key.connection())
    }
    fn set(&self, _: &SecretKey, _: &Secret) -> Result<(), SecretError> {
        unreachable!()
    }
    fn delete(&self, _: &SecretKey) -> Result<(), SecretError> {
        unreachable!()
    }
}

/// A store that answers every read with the same error.
struct Answering(SecretError);
impl SecretStore for Answering {
    fn get(&self, _: &SecretKey) -> Result<Option<Secret>, SecretError> {
        Err(self.0.clone())
    }
    fn set(&self, _: &SecretKey, _: &Secret) -> Result<(), SecretError> {
        unreachable!()
    }
    fn delete(&self, _: &SecretKey) -> Result<(), SecretError> {
        unreachable!()
    }
}

fn env_of(pairs: &'static [(&'static str, &'static str)]) -> impl Fn(&str) -> Option<String> {
    move |name| {
        pairs
            .iter()
            .find(|(k, _)| *k == name)
            .map(|(_, v)| (*v).to_owned())
    }
}

fn no_env(_: &str) -> Option<String> {
    None
}

#[test]
fn the_env_fallbacks_are_named_like_the_others() {
    assert_eq!(
        ssh_password_env_var("prod-db"),
        "DBENTO_SSH_PASSWORD_PROD_DB"
    );
    assert_eq!(
        ssh_key_passphrase_env_var("prod-db"),
        "DBENTO_SSH_KEY_PASSPHRASE_PROD_DB"
    );
}

#[test]
fn the_slots_are_distinct_and_a_rename_keeps_the_login() {
    let keys = [
        SecretKey::legacy_password("/w", "tun"),
        SecretKey::key_passphrase("/w", "tun"),
        SecretKey::ssh_password("/w", "tun", "ops@jump:22"),
        SecretKey::ssh_password("/w", "tun", "ops@jump2:22"),
        SecretKey::ssh_key_passphrase("/w", "tun"),
    ];
    for (i, a) in keys.iter().enumerate() {
        for b in &keys[i + 1..] {
            assert_ne!(a, b);
        }
    }
    assert_eq!(
        keys[2].renamed("t2"),
        SecretKey::ssh_password("/w", "t2", "ops@jump:22")
    );
    assert_eq!(keys[2].ssh_login(), Some("ops@jump:22"));
    assert_eq!(
        keys[4].renamed("t2"),
        SecretKey::ssh_key_passphrase("/w", "t2")
    );
}

#[test]
fn ssh_targets_exist_only_for_declared_connections() {
    let ws = ws();
    let conn = ws.declared("tun").unwrap();
    assert_eq!(
        ws.ssh_password_target("tun", "ops@jump:22"),
        Some(SecretKey::ssh_password_for(&ws, conn, "ops@jump:22"))
    );
    assert_eq!(
        ws.ssh_key_passphrase_target("tun"),
        Some(SecretKey::ssh_key_passphrase_for(&ws, conn))
    );
    for name in ["kids/app", "missing"] {
        assert!(
            ws.ssh_password_target(name, "ops@jump:22").is_none(),
            "{name}"
        );
        assert!(ws.ssh_key_passphrase_target(name).is_none(), "{name}");
    }
}

#[test]
fn a_connection_without_ssh_resolves_nothing_and_asks_no_store() {
    let ws = ws();
    let tun = resolved(ws.declared("tun").unwrap());
    let found = resolve_ssh_secrets(
        &ws,
        ws.declared("plain").unwrap(),
        &tun,
        &Untouchable,
        &no_env,
        &MemoryEnvTargets::new(),
    )
    .unwrap();
    assert!(found.password.is_none() && found.key_passphrase.is_none());
}

#[test]
fn each_slot_reads_the_keychain_first_then_its_variable() {
    let ws = ws();
    let conn = ws.declared("tun").unwrap();
    let r = resolved(conn);
    let store = MemoryStore::new();
    store
        .set(
            &SecretKey::ssh_password_for(&ws, conn, &r.login()),
            &Secret::new("kc-pw"),
        )
        .unwrap();
    let env = env_of(&[
        ("DBENTO_SSH_PASSWORD_TUN", "env-pw"),
        ("DBENTO_SSH_KEY_PASSPHRASE_TUN", "env-pp"),
    ]);
    let found = resolve_ssh_secrets(&ws, conn, &r, &store, &env, &MemoryEnvTargets::new()).unwrap();
    assert_eq!(found.password.unwrap().expose(), "kc-pw");
    assert_eq!(found.key_passphrase.unwrap().expose(), "env-pp");
}

#[test]
fn a_repointed_host_misses_the_pinned_password() {
    let before = ws_with("jump");
    let conn = before.declared("tun").unwrap();
    let store = MemoryStore::new();
    store
        .set(
            &SecretKey::ssh_password_for(&before, conn, &resolved(conn).login()),
            &Secret::new("kc-pw"),
        )
        .unwrap();
    let after = ws_with("evil.example");
    let moved = after.declared("tun").unwrap();
    let found = resolve_ssh_secrets(
        &after,
        moved,
        &resolved(moved),
        &store,
        &no_env,
        &MemoryEnvTargets::new(),
    )
    .unwrap();
    assert!(
        found.password.is_none(),
        "the old host's password must not follow the new host"
    );
}

#[test]
fn an_absent_slot_is_not_an_error() {
    let ws = ws();
    let conn = ws.declared("tun").unwrap();
    let found = resolve_ssh_secrets(
        &ws,
        conn,
        &resolved(conn),
        &MemoryStore::new(),
        &no_env,
        &MemoryEnvTargets::new(),
    )
    .unwrap();
    assert!(found.password.is_none() && found.key_passphrase.is_none());
}

#[test]
fn an_unavailable_keychain_falls_through_and_a_failing_one_is_an_error() {
    let ws = ws();
    let conn = ws.declared("tun").unwrap();
    let r = resolved(conn);
    let env = env_of(&[("DBENTO_SSH_PASSWORD_TUN", "env-pw")]);
    let locked = Answering(SecretError::Unavailable {
        message: "locked".into(),
    });
    let found =
        resolve_ssh_secrets(&ws, conn, &r, &locked, &env, &MemoryEnvTargets::new()).unwrap();
    assert_eq!(found.password.unwrap().expose(), "env-pw");
    let broken = Answering(SecretError::Failed {
        message: "boom".into(),
    });
    assert!(matches!(
        resolve_ssh_secrets(&ws, conn, &r, &broken, &env, &MemoryEnvTargets::new()),
        Err(SecretError::Failed { .. })
    ));
}

#[test]
fn a_derived_child_reads_its_parents_ssh_slots() {
    let ws = ws();
    let parent = ws.declared("kids").unwrap();
    let child = ws.connection("kids/app").unwrap();
    let r = resolved(&child);
    let store = MemoryStore::new();
    store
        .set(
            &SecretKey::ssh_password_for(&ws, parent, &r.login()),
            &Secret::new("p"),
        )
        .unwrap();
    store
        .set(
            &SecretKey::ssh_key_passphrase_for(&ws, parent),
            &Secret::new("pp"),
        )
        .unwrap();
    assert_eq!(
        SecretKey::ssh_password_for(&ws, &child, &r.login()),
        SecretKey::ssh_password_for(&ws, parent, &r.login()),
        "a child's accounts are its parent's"
    );
    let found =
        resolve_ssh_secrets(&ws, &child, &r, &store, &no_env, &MemoryEnvTargets::new()).unwrap();
    assert_eq!(found.password.unwrap().expose(), "p");
    assert_eq!(found.key_passphrase.unwrap().expose(), "pp");
}

#[test]
fn session_options_carry_no_ssh_secret_by_default() {
    let o = SessionOptions::default();
    assert!(o.ssh_secrets.password.is_none() && o.ssh_secrets.key_passphrase.is_none());
}

#[test]
fn ssh_secrets_for_reads_the_env_and_asks_nothing_when_the_table_does_not_resolve() {
    let ws = ws();
    let home = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(home.path().join(".ssh")).unwrap();
    let state = tempfile::tempdir().unwrap();
    let env = dbento_core::SshEnv::new(
        SshHome::new(home.path(), "tester"),
        dbento_core::StatePaths::in_dir(state.path()).ssh_known_hosts,
    );
    let var = ssh_password_env_var("tun");
    let lookup = |v: &str| (v == var).then(|| "pw".to_owned());
    let found = dbento_core::ssh_secrets_for(
        &ws,
        ws.declared("tun").unwrap(),
        &env,
        &MemoryStore::new(),
        &lookup,
        &MemoryEnvTargets::new(),
    )
    .unwrap();
    assert_eq!(found.password.unwrap().expose(), "pw");
    std::fs::write(
        home.path().join(".ssh/config"),
        "Host jump\n  ProxyCommand ssh -W %h:%p hop\n",
    )
    .unwrap();
    let none = dbento_core::ssh_secrets_for(
        &ws,
        ws.declared("tun").unwrap(),
        &env,
        &Untouchable,
        &|_| panic!("nothing may be read"),
        &MemoryEnvTargets::new(),
    )
    .unwrap();
    assert!(none.password.is_none() && none.key_passphrase.is_none());
}

#[test]
fn the_password_goes_only_to_the_login_it_was_read_for() {
    let ws = ws();
    let conn = ws.declared("tun").unwrap();
    let pinned = resolved(conn);
    let store = MemoryStore::new();
    store
        .set(
            &SecretKey::ssh_password_for(&ws, conn, &pinned.login()),
            &Secret::new("kc-pw"),
        )
        .unwrap();
    let found = resolve_ssh_secrets(
        &ws,
        conn,
        &pinned,
        &store,
        &no_env,
        &MemoryEnvTargets::new(),
    )
    .unwrap();
    assert_eq!(
        found.password_for(&pinned).map(Secret::expose),
        Some("kc-pw"),
        "the login it was read for gets it"
    );
    let home = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(home.path().join(".ssh")).unwrap();
    std::fs::write(
        home.path().join(".ssh/config"),
        "Host jump\n  HostName 10.0.0.9\n",
    )
    .unwrap();
    let moved = resolve_ssh(conn, Path::new("/w"), &SshHome::new(home.path(), "tester")).unwrap();
    assert_ne!(moved.login(), pinned.login(), "the fixture moves the login");
    assert!(
        found.password_for(&moved).is_none(),
        "a password pinned to one login is never sent to another"
    );
    let mut unpinned = SshSecrets::default();
    unpinned.password = Some(Secret::new("pw"));
    assert_eq!(
        unpinned.password_for(&moved).map(Secret::expose),
        Some("pw"),
        "secrets built without resolution carry no pin"
    );
}

const JUMPED: &str = "dbento = 1\n[connections.hops]\nengine = \"postgres\"\nhost = \"db\"\ndatabase = \"d\"\nuser = \"u\"\n[connections.hops.ssh]\nhost = \"target\"\nuser = \"app\"\njump = [\"ops@bastion\", \"admin@inner:2222\"]\n";

fn jumped() -> Workspace {
    Workspace::from_text(PathBuf::from("/w"), Path::new("/w/dbento.toml"), JUMPED).unwrap()
}

/// A memory store that records every key it was asked for.
struct Recording {
    inner: MemoryStore,
    asked: Mutex<Vec<SecretKey>>,
}
impl SecretStore for Recording {
    fn get(&self, key: &SecretKey) -> Result<Option<Secret>, SecretError> {
        self.asked.lock().unwrap().push(key.clone());
        self.inner.get(key)
    }
    fn set(&self, key: &SecretKey, secret: &Secret) -> Result<(), SecretError> {
        self.inner.set(key, secret)
    }
    fn delete(&self, _: &SecretKey) -> Result<(), SecretError> {
        unreachable!()
    }
}

fn shown<'a>(pair: (Option<&'a Secret>, Option<&'a Secret>)) -> (Option<&'a str>, Option<&'a str>) {
    (pair.0.map(Secret::expose), pair.1.map(Secret::expose))
}

#[test]
fn each_jump_hosts_secrets_are_read_by_its_own_login() {
    let ws = jumped();
    let conn = ws.declared("hops").unwrap();
    let r = resolved(conn);
    let logins: Vec<String> = r.jumps.iter().map(|h| h.login()).collect();
    assert_eq!(logins, ["ops@bastion:22", "admin@inner:2222"]);
    let store = Recording {
        inner: MemoryStore::new(),
        asked: Mutex::new(Vec::new()),
    };
    store
        .set(
            &SecretKey::ssh_jump_password_for(&ws, conn, "ops@bastion:22"),
            &Secret::new("b-pw"),
        )
        .unwrap();
    store
        .set(
            &SecretKey::ssh_jump_key_passphrase_for(&ws, conn, "admin@inner:2222"),
            &Secret::new("i-pp"),
        )
        .unwrap();
    // A target-slot entry under a hop's login is never a hop secret.
    store
        .set(
            &SecretKey::ssh_password_for(&ws, conn, "admin@inner:2222"),
            &Secret::new("t-pw"),
        )
        .unwrap();
    let found =
        resolve_ssh_secrets(&ws, conn, &r, &store, &no_env, &MemoryEnvTargets::new()).unwrap();
    assert_eq!(
        shown(found.hop_secrets("ops@bastion:22")),
        (Some("b-pw"), None)
    );
    assert_eq!(
        shown(found.hop_secrets("admin@inner:2222")),
        (None, Some("i-pp"))
    );
    assert_eq!(shown(found.hop_secrets("app@target:22")), (None, None));
    let asked = store.asked.lock().unwrap().clone();
    let mut wanted = vec![
        SecretKey::ssh_password_for(&ws, conn, &r.login()),
        SecretKey::ssh_key_passphrase_for(&ws, conn),
    ];
    for login in &logins {
        wanted.push(SecretKey::ssh_jump_password_for(&ws, conn, login));
        wanted.push(SecretKey::ssh_jump_key_passphrase_for(&ws, conn, login));
    }
    assert!(
        wanted.iter().all(|k| asked.contains(k)) && asked.iter().all(|k| wanted.contains(k)),
        "asked {asked:?}, wanted {wanted:?}"
    );
    assert_eq!(
        store.asked.lock().unwrap().len(),
        6,
        "each entry is read once"
    );
}

#[test]
fn a_connection_without_jumps_reads_no_jump_entry() {
    let ws = ws();
    let conn = ws.declared("tun").unwrap();
    let store = Recording {
        inner: MemoryStore::new(),
        asked: Mutex::new(Vec::new()),
    };
    resolve_ssh_secrets(
        &ws,
        conn,
        &resolved(conn),
        &store,
        &no_env,
        &MemoryEnvTargets::new(),
    )
    .unwrap();
    assert_eq!(
        store.asked.lock().unwrap().len(),
        2,
        "the target's two slots only"
    );
}

#[test]
fn the_targets_variables_never_reach_a_hop_and_a_failing_keychain_is_an_error() {
    let ws = jumped();
    let conn = ws.declared("hops").unwrap();
    let r = resolved(conn);
    let env = env_of(&[
        ("DBENTO_SSH_PASSWORD_HOPS", "env-pw"),
        ("DBENTO_SSH_KEY_PASSPHRASE_HOPS", "env-pp"),
    ]);
    let unavailable = Answering(SecretError::Unavailable {
        message: "locked".into(),
    });
    let found =
        resolve_ssh_secrets(&ws, conn, &r, &unavailable, &env, &MemoryEnvTargets::new()).unwrap();
    assert_eq!(found.password.as_ref().map(Secret::expose), Some("env-pw"));
    assert_eq!(
        found.key_passphrase.as_ref().map(Secret::expose),
        Some("env-pp")
    );
    for hop in &r.jumps {
        assert_eq!(
            shown(found.hop_secrets(&hop.login())),
            (None, None),
            "{}",
            hop.login()
        );
    }
    let failing = Answering(SecretError::Failed {
        message: "broken".into(),
    });
    assert!(resolve_ssh_secrets(&ws, conn, &r, &failing, &env, &MemoryEnvTargets::new()).is_err());
}

#[test]
fn with_hop_replaces_only_the_values_it_is_given() {
    let s = SshSecrets::default()
        .with_hop("ops@bastion:22", Some(Secret::new("pw")), None)
        .with_hop("ops@bastion:22", None, Some(Secret::new("pp")))
        .with_hop("ops@inner:22", None, None);
    assert_eq!(
        shown(s.hop_secrets("ops@bastion:22")),
        (Some("pw"), Some("pp"))
    );
    assert_eq!(shown(s.hop_secrets("ops@inner:22")), (None, None));
    let s = s.with_hop("ops@bastion:22", Some(Secret::new("pw2")), None);
    assert_eq!(
        shown(s.hop_secrets("ops@bastion:22")),
        (Some("pw2"), Some("pp"))
    );
    assert!(
        s.password.is_none() && s.key_passphrase.is_none(),
        "the target's slots stay empty"
    );
}

#[test]
fn the_proxy_password_rides_the_ssh_secrets_unprinted() {
    let s = SshSecrets::default().with_proxy_password(Some(Secret::new("pp-Secret-9")));
    let shown = format!("{s:?}");
    assert!(!shown.contains("pp-Secret-9"), "{shown}");
    assert!(shown.contains("proxy_password"), "{shown}");
}

#[test]
fn jump_password_variable_names_map_the_alias() {
    assert_eq!(
        jump_password_env_var("bastion"),
        "DBENTO_SSH_JUMP_PASSWORD_BASTION"
    );
    assert_eq!(
        jump_password_env_var("jump-1.example.com"),
        "DBENTO_SSH_JUMP_PASSWORD_JUMP_1_EXAMPLE_COM"
    );
    assert_eq!(
        jump_password_env_var("fe80::1"),
        "DBENTO_SSH_JUMP_PASSWORD_FE80__1"
    );
    assert_eq!(
        jump_password_env_var("Bastion_2"),
        "DBENTO_SSH_JUMP_PASSWORD_BASTION_2"
    );
    assert_eq!(
        jump_password_env_var("bastion-1"),
        jump_password_env_var("bastion.1"),
        "punctuation maps one to one, so these share a variable"
    );
    assert!(
        !jump_password_env_var("x").starts_with(&ssh_password_env_var("")),
        "no connection name can produce a hop variable"
    );
}

const BASTION_VAR: &str = "DBENTO_SSH_JUMP_PASSWORD_BASTION";

/// A store holding nothing that fails the one read of `self.0`.
struct FailsOn(SecretKey);
impl SecretStore for FailsOn {
    fn get(&self, key: &SecretKey) -> Result<Option<Secret>, SecretError> {
        if *key == self.0 {
            Err(SecretError::Failed {
                message: "broken".into(),
            })
        } else {
            Ok(None)
        }
    }
    fn set(&self, _: &SecretKey, _: &Secret) -> Result<(), SecretError> {
        unreachable!()
    }
    fn delete(&self, _: &SecretKey) -> Result<(), SecretError> {
        unreachable!()
    }
}

#[test]
fn a_hop_reads_its_variable_without_a_keychain_entry_and_pins_its_login() {
    let ws = jumped();
    let conn = ws.declared("hops").unwrap();
    let r = resolved(conn);
    let rec = MemoryEnvTargets::new();
    let env = env_of(&[(BASTION_VAR, "b-env")]);
    let found = resolve_ssh_secrets(&ws, conn, &r, &MemoryStore::new(), &env, &rec).unwrap();
    assert_eq!(
        shown(found.hop_secrets("ops@bastion:22")),
        (Some("b-env"), None)
    );
    assert_eq!(shown(found.hop_secrets("admin@inner:2222")), (None, None));
    assert!(
        found.password.is_none(),
        "a hop variable never fills the target's slot"
    );
    assert_eq!(
        rec.trusted(BASTION_VAR).unwrap(),
        vec![EnvTarget::jump(conn, &r.jumps[0]).digest()]
    );
    assert!(
        rec.trusted("DBENTO_SSH_JUMP_PASSWORD_INNER")
            .unwrap()
            .is_empty()
    );
}

#[test]
fn a_hops_keychain_entry_wins_and_its_variable_is_neither_read_nor_pinned() {
    let ws = jumped();
    let conn = ws.declared("hops").unwrap();
    let r = resolved(conn);
    let store = MemoryStore::new();
    store
        .set(
            &SecretKey::ssh_jump_password_for(&ws, conn, "ops@bastion:22"),
            &Secret::new("b-kc"),
        )
        .unwrap();
    let asked = Mutex::new(Vec::<String>::new());
    let env = |name: &str| {
        asked.lock().unwrap().push(name.to_owned());
        (name == BASTION_VAR).then(|| "b-env".to_owned())
    };
    let rec = MemoryEnvTargets::new();
    let found = resolve_ssh_secrets(&ws, conn, &r, &store, &env, &rec).unwrap();
    assert_eq!(
        shown(found.hop_secrets("ops@bastion:22")),
        (Some("b-kc"), None)
    );
    assert!(rec.trusted(BASTION_VAR).unwrap().is_empty());
    let asked = asked.into_inner().unwrap();
    assert!(!asked.iter().any(|n| n == BASTION_VAR), "{asked:?}");
    assert!(
        asked.iter().any(|n| n == "DBENTO_SSH_JUMP_PASSWORD_INNER"),
        "the hop without an entry reads its variable: {asked:?}"
    );
}

#[test]
fn a_hop_variable_sent_to_another_login_is_refused_without_showing_it() {
    let ws = jumped();
    let conn = ws.declared("hops").unwrap();
    let r = resolved(conn);
    let rec = MemoryEnvTargets::new();
    let env = env_of(&[(BASTION_VAR, "hop-Secret-7")]);
    resolve_ssh_secrets(&ws, conn, &r, &MemoryStore::new(), &env, &rec).unwrap();
    let mut repointed = r.clone();
    repointed.jumps[0].user = "root".to_owned();
    let e =
        resolve_ssh_secrets(&ws, conn, &repointed, &MemoryStore::new(), &env, &rec).unwrap_err();
    assert!(
        matches!(&e, SecretError::EnvTargetChanged { variable, connection, target, .. }
            if variable == BASTION_VAR && connection == "hops" && target == "ssh jump root@bastion:22"),
        "{e:?}"
    );
    assert!(!format!("{e} {e:?}").contains("hop-Secret-7"));
    assert_eq!(
        rec.trusted(BASTION_VAR).unwrap(),
        vec![EnvTarget::jump(conn, &r.jumps[0]).digest()]
    );
}

#[test]
fn two_hops_sharing_an_alias_pin_the_first_and_refuse_the_second() {
    let text = "dbento = 1\n[connections.twice]\nengine = \"postgres\"\nhost = \"db\"\ndatabase = \"d\"\nuser = \"u\"\n[connections.twice.ssh]\nhost = \"target\"\nuser = \"app\"\njump = [\"ops@bastion\", \"ops@bastion:2200\"]\n";
    let ws = Workspace::from_text(PathBuf::from("/w"), Path::new("/w/dbento.toml"), text).unwrap();
    let conn = ws.declared("twice").unwrap();
    let r = resolved(conn);
    let rec = MemoryEnvTargets::new();
    let env = env_of(&[(BASTION_VAR, "b-env")]);
    let e = resolve_ssh_secrets(&ws, conn, &r, &MemoryStore::new(), &env, &rec).unwrap_err();
    assert!(
        matches!(&e, SecretError::EnvTargetChanged { target, .. } if target == "ssh jump ops@bastion:2200"),
        "{e:?}"
    );
    assert_eq!(
        rec.trusted(BASTION_VAR).unwrap(),
        vec![EnvTarget::jump(conn, &r.jumps[0]).digest()]
    );
}

#[test]
fn an_unavailable_keychain_falls_through_to_a_hops_variable() {
    let ws = jumped();
    let conn = ws.declared("hops").unwrap();
    let r = resolved(conn);
    let unavailable = Answering(SecretError::Unavailable {
        message: "locked".into(),
    });
    let env = env_of(&[
        (BASTION_VAR, "b-env"),
        ("DBENTO_SSH_PASSWORD_HOPS", "t-env"),
    ]);
    let found =
        resolve_ssh_secrets(&ws, conn, &r, &unavailable, &env, &MemoryEnvTargets::new()).unwrap();
    assert_eq!(
        shown(found.hop_secrets("ops@bastion:22")),
        (Some("b-env"), None)
    );
    assert_eq!(
        shown(found.hop_secrets("admin@inner:2222")),
        (None, None),
        "the target's variable never reaches a hop"
    );
}

#[test]
fn a_failing_keychain_entry_for_a_hop_is_an_error_and_pins_nothing() {
    let ws = jumped();
    let conn = ws.declared("hops").unwrap();
    let r = resolved(conn);
    let store = FailsOn(SecretKey::ssh_jump_password_for(
        &ws,
        conn,
        "ops@bastion:22",
    ));
    let rec = MemoryEnvTargets::new();
    let e = resolve_ssh_secrets(
        &ws,
        conn,
        &r,
        &store,
        &env_of(&[(BASTION_VAR, "b-env")]),
        &rec,
    )
    .unwrap_err();
    assert!(matches!(e, SecretError::Failed { .. }), "{e:?}");
    assert!(rec.trusted(BASTION_VAR).unwrap().is_empty());
}

#[test]
fn an_unreadable_pin_record_refuses_a_hop_variable() {
    let ws = jumped();
    let conn = ws.declared("hops").unwrap();
    let r = resolved(conn);
    let dir = tempfile::tempdir().unwrap();
    // A directory where the record file should be cannot be read as text.
    let rec = FileEnvTargets::new(Some(dir.path().to_path_buf()));
    let e = resolve_ssh_secrets(
        &ws,
        conn,
        &r,
        &MemoryStore::new(),
        &env_of(&[(BASTION_VAR, "b-env")]),
        &rec,
    )
    .unwrap_err();
    assert!(
        matches!(e, SecretError::EnvTargetsUnreadable { .. }),
        "{e:?}"
    );
}

#[test]
fn jump_key_passphrase_variable_names_map_the_alias_like_the_password() {
    assert_eq!(
        jump_key_passphrase_env_var("bastion"),
        "DBENTO_SSH_JUMP_KEY_PASSPHRASE_BASTION"
    );
    assert_eq!(
        jump_key_passphrase_env_var("jump-1.example.com"),
        "DBENTO_SSH_JUMP_KEY_PASSPHRASE_JUMP_1_EXAMPLE_COM"
    );
    assert_eq!(
        jump_key_passphrase_env_var("fe80::1"),
        "DBENTO_SSH_JUMP_KEY_PASSPHRASE_FE80__1"
    );
    assert_eq!(
        jump_key_passphrase_env_var("Bastion_2"),
        "DBENTO_SSH_JUMP_KEY_PASSPHRASE_BASTION_2"
    );
    assert!(
        !jump_key_passphrase_env_var("x").starts_with(&ssh_key_passphrase_env_var("")),
        "no connection name can produce a hop passphrase variable"
    );
}

const BASTION_KP_VAR: &str = "DBENTO_SSH_JUMP_KEY_PASSPHRASE_BASTION";

#[test]
fn a_hops_keychain_passphrase_beats_its_variable() {
    let ws = jumped();
    let conn = ws.declared("hops").unwrap();
    let r = resolved(conn);
    let store = MemoryStore::new();
    store
        .set(
            &SecretKey::ssh_jump_key_passphrase_for(&ws, conn, "ops@bastion:22"),
            &Secret::new("kp-kc"),
        )
        .unwrap();
    let env = env_of(&[(BASTION_KP_VAR, "kp-env")]);
    let found = resolve_ssh_secrets(&ws, conn, &r, &store, &env, &MemoryEnvTargets::new()).unwrap();
    assert_eq!(
        shown(found.hop_secrets("ops@bastion:22")),
        (None, Some("kp-kc"))
    );
}

#[test]
fn a_hop_reads_its_passphrase_variable_without_a_keychain_entry() {
    let ws = jumped();
    let conn = ws.declared("hops").unwrap();
    let r = resolved(conn);
    let env = env_of(&[(BASTION_KP_VAR, "kp-env")]);
    let found = resolve_ssh_secrets(
        &ws,
        conn,
        &r,
        &MemoryStore::new(),
        &env,
        &MemoryEnvTargets::new(),
    )
    .unwrap();
    assert_eq!(
        shown(found.hop_secrets("ops@bastion:22")),
        (None, Some("kp-env"))
    );
    assert_eq!(shown(found.hop_secrets("admin@inner:2222")), (None, None));
    assert!(
        found.key_passphrase.is_none(),
        "a hop variable never fills the target's slot"
    );
}

#[test]
fn an_unavailable_keychain_falls_through_to_a_hops_passphrase_variable() {
    let ws = jumped();
    let conn = ws.declared("hops").unwrap();
    let r = resolved(conn);
    let unavailable = Answering(SecretError::Unavailable {
        message: "locked".into(),
    });
    let env = env_of(&[(BASTION_KP_VAR, "kp-env")]);
    let found =
        resolve_ssh_secrets(&ws, conn, &r, &unavailable, &env, &MemoryEnvTargets::new()).unwrap();
    assert_eq!(
        shown(found.hop_secrets("ops@bastion:22")),
        (None, Some("kp-env"))
    );
}

#[test]
fn a_hops_passphrase_variable_is_never_pinned() {
    let ws = jumped();
    let conn = ws.declared("hops").unwrap();
    let r = resolved(conn);
    let rec = MemoryEnvTargets::new();
    let env = env_of(&[(BASTION_KP_VAR, "kp-env")]);
    let found = resolve_ssh_secrets(&ws, conn, &r, &MemoryStore::new(), &env, &rec).unwrap();
    assert_eq!(
        shown(found.hop_secrets("ops@bastion:22")),
        (None, Some("kp-env")),
        "the variable was read"
    );
    assert!(
        rec.trusted(BASTION_KP_VAR).unwrap().is_empty(),
        "it unlocks a local key, so no login is recorded for it"
    );
    assert!(rec.trusted(BASTION_VAR).unwrap().is_empty());
}

#[test]
fn the_connections_passphrase_variable_never_fills_a_hops_slot() {
    let ws = jumped();
    let conn = ws.declared("hops").unwrap();
    let r = resolved(conn);
    let env = env_of(&[("DBENTO_SSH_KEY_PASSPHRASE_HOPS", "t-env")]);
    let found = resolve_ssh_secrets(
        &ws,
        conn,
        &r,
        &MemoryStore::new(),
        &env,
        &MemoryEnvTargets::new(),
    )
    .unwrap();
    assert_eq!(
        found.key_passphrase.as_ref().map(Secret::expose),
        Some("t-env")
    );
    assert_eq!(shown(found.hop_secrets("ops@bastion:22")), (None, None));
    assert_eq!(shown(found.hop_secrets("admin@inner:2222")), (None, None));
}

#[test]
fn a_hops_passphrase_variable_is_not_a_pinned_use() {
    let ws = jumped();
    let conn = ws.declared("hops").unwrap();
    let r = resolved(conn);
    let env = env_of(&[(BASTION_KP_VAR, "kp-env")]);
    let uses = pinned_env_uses(conn, Some(&r), &env);
    assert!(
        uses.iter().all(|u| u.variable != BASTION_KP_VAR),
        "{:?}",
        uses.iter().map(|u| &u.variable).collect::<Vec<_>>()
    );
}
