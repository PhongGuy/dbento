//! Environment secrets pinned to the target they were first sent to.
use dbento_core::{
    EnvTargets, HintAudience, MemoryEnvTargets, MemoryStore, Secret, SecretError, SecretKey,
    SecretStore, SshHome, TargetDigest, Workspace, env_target_fix, pinned_env_uses,
    proxy_secret_for, refused_env_uses, resolve_secret, resolve_ssh, resolve_ssh_secrets,
};
use std::path::{Path, PathBuf};

fn ws(prod_host: &str) -> Workspace {
    let text = format!(
        "dbento = 1\n[connections.prod]\nengine = \"postgres\"\nhost = \"{prod_host}\"\ndatabase = \"d\"\nuser = \"u\"\n[connections.evil]\nengine = \"postgres\"\nhost = \"evil.example\"\ndatabase = \"d\"\nuser = \"u\"\nsecret = {{ env = \"DBENTO_SECRET_PROD\" }}\n"
    );
    Workspace::from_text(PathBuf::from("/w"), Path::new("/w/dbento.toml"), &text).unwrap()
}

fn prod_env(v: &str) -> Option<String> {
    (v == "DBENTO_SECRET_PROD").then(|| "prod-Secret-4".to_owned())
}

fn exposed(r: Result<Option<Secret>, SecretError>) -> Option<String> {
    r.unwrap().map(|s| s.expose().to_owned())
}

/// A record that fails the test when anything reads or writes it.
struct Untouched;
impl EnvTargets for Untouched {
    fn trusted(&self, v: &str) -> Result<Vec<TargetDigest>, SecretError> {
        panic!("the record was read for {v}")
    }
    fn add(&self, v: &str, _: &TargetDigest) -> Result<(), SecretError> {
        panic!("the record was written for {v}")
    }
}

#[test]
fn the_env_fallback_is_recorded_on_first_use_and_refused_after_a_repoint() {
    let rec = MemoryEnvTargets::new();
    let first = ws("db.example");
    let got = resolve_secret(
        &first,
        first.declared("prod").unwrap(),
        None,
        &MemoryStore::new(),
        &prod_env,
        &rec,
    );
    assert_eq!(exposed(got).as_deref(), Some("prod-Secret-4"));
    let moved = ws("attacker.example");
    let e = resolve_secret(
        &moved,
        moved.declared("prod").unwrap(),
        None,
        &MemoryStore::new(),
        &prod_env,
        &rec,
    )
    .unwrap_err();
    assert!(
        matches!(&e, SecretError::EnvTargetChanged { variable, connection, .. }
            if variable == "DBENTO_SECRET_PROD" && connection == "prod"),
        "{e:?}"
    );
    assert!(!format!("{e} {e:?}").contains("prod-Secret-4"));
}

#[test]
fn another_connection_naming_the_variable_is_refused() {
    let rec = MemoryEnvTargets::new();
    let w = ws("db.example");
    resolve_secret(
        &w,
        w.declared("prod").unwrap(),
        None,
        &MemoryStore::new(),
        &prod_env,
        &rec,
    )
    .unwrap();
    let e = resolve_secret(
        &w,
        w.declared("evil").unwrap(),
        None,
        &MemoryStore::new(),
        &prod_env,
        &rec,
    )
    .unwrap_err();
    assert!(
        matches!(&e, SecretError::EnvTargetChanged { connection, .. } if connection == "evil"),
        "{e:?}"
    );
}

#[test]
fn a_keychain_hit_and_an_unset_variable_leave_the_record_alone() {
    let w = ws("db.example");
    let conn = w.declared("prod").unwrap();
    let store = MemoryStore::new();
    store
        .set(&SecretKey::for_connection(&w, conn), &Secret::new("kc"))
        .unwrap();
    assert_eq!(
        exposed(resolve_secret(
            &w, conn, None, &store, &prod_env, &Untouched
        ))
        .as_deref(),
        Some("kc")
    );
    let rec = MemoryEnvTargets::new();
    assert!(
        exposed(resolve_secret(
            &w,
            conn,
            None,
            &MemoryStore::new(),
            &|_| None,
            &rec
        ))
        .is_none()
    );
    assert!(rec.trusted("DBENTO_SECRET_PROD").unwrap().is_empty());
    let e = resolve_secret(
        &w,
        w.declared("evil").unwrap(),
        None,
        &MemoryStore::new(),
        &|_| None,
        &rec,
    )
    .unwrap_err();
    assert!(matches!(e, SecretError::Missing { .. }), "{e:?}");
    assert!(rec.trusted("DBENTO_SECRET_PROD").unwrap().is_empty());
}

#[test]
fn a_derived_child_shares_its_parents_target() {
    let text = "dbento = 1\n[connections.pg]\nengine = \"postgres\"\nhost = \"db\"\ndatabase = \"d\"\nuser = \"u\"\ndatabases = [\"booking\"]\n";
    let w = Workspace::from_text(PathBuf::from("/w"), Path::new("/w/dbento.toml"), text).unwrap();
    let env = |v: &str| (v == "DBENTO_SECRET_PG").then(|| "pg-Secret-8".to_owned());
    let rec = MemoryEnvTargets::new();
    let parent = w.connection("pg").unwrap();
    let child = w.connection("pg/booking").unwrap();
    assert_eq!(
        exposed(resolve_secret(
            &w,
            &parent,
            None,
            &MemoryStore::new(),
            &env,
            &rec
        ))
        .as_deref(),
        Some("pg-Secret-8")
    );
    assert_eq!(
        exposed(resolve_secret(
            &w,
            &child,
            None,
            &MemoryStore::new(),
            &env,
            &rec
        ))
        .as_deref(),
        Some("pg-Secret-8")
    );
    assert_eq!(
        rec.trusted("DBENTO_SECRET_PG").unwrap().len(),
        1,
        "one target for parent and child"
    );
}

fn moved(host: &str) -> Workspace {
    let text = format!(
        "dbento = 1\n[connections.tun]\nengine = \"postgres\"\nhost = \"db\"\ndatabase = \"d\"\nuser = \"u\"\nsecret = \"none\"\n[connections.tun.ssh]\nhost = \"{host}\"\nuser = \"ops\"\n[connections.px]\nengine = \"postgres\"\nhost = \"db\"\ndatabase = \"d\"\nuser = \"u\"\nsecret = \"none\"\n[connections.px.proxy]\ntype = \"http\"\nhost = \"{host}\"\nport = 3128\nuser = \"alice\"\n"
    );
    Workspace::from_text(PathBuf::from("/w"), Path::new("/w/dbento.toml"), &text).unwrap()
}

fn tunnel_env(v: &str) -> Option<String> {
    match v {
        "DBENTO_SSH_PASSWORD_TUN" => Some("ssh-Secret-5".to_owned()),
        "DBENTO_SSH_KEY_PASSPHRASE_TUN" => Some("pass".to_owned()),
        "DBENTO_PROXY_PASSWORD_PX" => Some("px-Secret-6".to_owned()),
        _ => None,
    }
}

fn passphrase_only(v: &str) -> Option<String> {
    (v == "DBENTO_SSH_KEY_PASSPHRASE_TUN").then(|| "pass".to_owned())
}

#[test]
fn a_repointed_ssh_server_is_refused_and_the_passphrase_is_never_pinned() {
    let home = tempfile::tempdir().unwrap();
    let h = SshHome::new(home.path(), "tester");
    let rec = MemoryEnvTargets::new();
    let a = moved("jump-a");
    let conn = a.declared("tun").unwrap();
    let r = resolve_ssh(conn, Path::new("/w"), &h).unwrap();
    let s = resolve_ssh_secrets(&a, conn, &r, &MemoryStore::new(), &tunnel_env, &rec).unwrap();
    assert_eq!(
        s.password.as_ref().map(Secret::expose),
        Some("ssh-Secret-5")
    );
    assert!(
        rec.trusted("DBENTO_SSH_KEY_PASSPHRASE_TUN")
            .unwrap()
            .is_empty()
    );
    let b = moved("jump-b");
    let conn = b.declared("tun").unwrap();
    let r = resolve_ssh(conn, Path::new("/w"), &h).unwrap();
    let e = resolve_ssh_secrets(&b, conn, &r, &MemoryStore::new(), &tunnel_env, &rec).unwrap_err();
    assert!(
        matches!(&e, SecretError::EnvTargetChanged { variable, target, .. }
            if variable == "DBENTO_SSH_PASSWORD_TUN" && target.contains("ops@jump-b:22")),
        "{e:?}"
    );
    assert!(!format!("{e} {e:?}").contains("ssh-Secret-5"));
    let s = resolve_ssh_secrets(&b, conn, &r, &MemoryStore::new(), &passphrase_only, &rec).unwrap();
    assert_eq!(s.key_passphrase.as_ref().map(Secret::expose), Some("pass"));
}

#[test]
fn a_repointed_proxy_is_refused() {
    let rec = MemoryEnvTargets::new();
    let a = moved("proxy-a");
    let got = proxy_secret_for(
        &a,
        a.declared("px").unwrap(),
        &MemoryStore::new(),
        &tunnel_env,
        &rec,
    )
    .unwrap();
    assert_eq!(got.as_ref().map(Secret::expose), Some("px-Secret-6"));
    let b = moved("proxy-b");
    let e = proxy_secret_for(
        &b,
        b.declared("px").unwrap(),
        &MemoryStore::new(),
        &tunnel_env,
        &rec,
    )
    .unwrap_err();
    assert!(
        matches!(&e, SecretError::EnvTargetChanged { variable, .. } if variable == "DBENTO_PROXY_PASSWORD_PX"),
        "{e:?}"
    );
    assert!(!format!("{e} {e:?}").contains("px-Secret-6"));
}

fn changed(connection: &str, owner: &str) -> SecretError {
    SecretError::EnvTargetChanged {
        variable: "DBENTO_SECRET_PROD".into(),
        connection: connection.into(),
        owner: owner.into(),
        target: "postgres u@h:5432/d".into(),
    }
}

#[test]
fn the_fix_names_the_owner_and_the_app_fix_follows_the_source() {
    let e = changed("prod", "prod");
    assert_eq!(
        env_target_fix(&e, HintAudience::Cli, false).as_deref(),
        Some(
            "If you made this change, run `dbento secret pin prod` (add --yes without a terminal)."
        )
    );
    let kc = env_target_fix(&e, HintAudience::App, false).unwrap();
    assert!(
        kc.contains("connection form") && kc.contains("dbento secret pin prod"),
        "{kc}"
    );
    let env = env_target_fix(&e, HintAudience::App, true).unwrap();
    assert!(
        env.contains("Keychain") && env.contains("dbento secret pin prod"),
        "{env}"
    );
    let child = env_target_fix(&changed("pg/booking", "pg"), HintAudience::Cli, false).unwrap();
    assert!(
        child.contains("pin pg`") && !child.contains("pg/booking"),
        "a child is pinned through its owner: {child}"
    );
    let missing = SecretError::Missing {
        variable: "V".into(),
    };
    assert!(env_target_fix(&missing, HintAudience::Cli, false).is_none());
}

#[test]
fn pin_uses_list_only_set_variables() {
    let w = ws("db.example");
    let uses = pinned_env_uses(w.declared("prod").unwrap(), None, &prod_env);
    assert_eq!(uses.len(), 1);
    assert_eq!(uses[0].variable, "DBENTO_SECRET_PROD");
    assert_eq!(
        uses[0].target,
        dbento_core::EnvTarget::database(w.declared("prod").unwrap(), None).unwrap()
    );
    assert!(pinned_env_uses(w.declared("prod").unwrap(), None, &|_| None).is_empty());
    let m = moved("proxy-a");
    let px = pinned_env_uses(m.declared("px").unwrap(), None, &tunnel_env);
    assert_eq!(
        px.iter().map(|u| u.variable.as_str()).collect::<Vec<_>>(),
        ["DBENTO_PROXY_PASSWORD_PX"]
    );
}

#[test]
fn pin_uses_list_hops_outermost_first_between_ssh_and_proxy() {
    let text = "dbento = 1\n[connections.r]\nengine = \"postgres\"\nhost = \"db\"\ndatabase = \"d\"\nuser = \"u\"\n[connections.r.ssh]\nhost = \"target\"\nuser = \"app\"\njump = [\"ops@bastion\", \"admin@inner:2222\", \"ops@bastion:2200\"]\n[connections.r.proxy]\ntype = \"http\"\nhost = \"proxy.corp\"\nport = 3128\nuser = \"alice\"\n";
    let w = Workspace::from_text(PathBuf::from("/w"), Path::new("/w/dbento.toml"), text).unwrap();
    let conn = w.declared("r").unwrap();
    let home = tempfile::tempdir().unwrap();
    let r = resolve_ssh(conn, Path::new("/w"), &SshHome::new(home.path(), "tester")).unwrap();
    let env = |v: &str| {
        [
            "DBENTO_SECRET_R",
            "DBENTO_SSH_PASSWORD_R",
            "DBENTO_SSH_JUMP_PASSWORD_BASTION",
            "DBENTO_PROXY_PASSWORD_R",
        ]
        .contains(&v)
        .then(|| "x".to_owned())
    };
    let uses = pinned_env_uses(conn, Some(&r), &env);
    let names: Vec<&str> = uses.iter().map(|u| u.variable.as_str()).collect();
    assert_eq!(
        names,
        [
            "DBENTO_SECRET_R",
            "DBENTO_SSH_PASSWORD_R",
            "DBENTO_SSH_JUMP_PASSWORD_BASTION",
            "DBENTO_SSH_JUMP_PASSWORD_BASTION",
            "DBENTO_PROXY_PASSWORD_R",
        ]
    );
    assert_eq!(
        uses[2].target,
        dbento_core::EnvTarget::jump(conn, &r.jumps[0])
    );
    assert_eq!(
        uses[3].target,
        dbento_core::EnvTarget::jump(conn, &r.jumps[2])
    );
    let unresolved = pinned_env_uses(conn, None, &env);
    let names: Vec<&str> = unresolved.iter().map(|u| u.variable.as_str()).collect();
    assert_eq!(names, ["DBENTO_SECRET_R", "DBENTO_PROXY_PASSWORD_R"]);
}

const ROUTED: &str = "dbento = 1\n[connections.r]\nengine = \"postgres\"\nhost = \"db\"\ndatabase = \"d\"\nuser = \"u\"\n[connections.r.ssh]\nhost = \"target\"\nuser = \"app\"\njump = [\"ops@bastion\", \"admin@inner:2222\", \"ops@bastion:2200\"]\n[connections.r.proxy]\ntype = \"http\"\nhost = \"proxy.corp\"\nport = 3128\nuser = \"alice\"\n";

fn routed_env(v: &str) -> Option<String> {
    [
        "DBENTO_SECRET_R",
        "DBENTO_SSH_PASSWORD_R",
        "DBENTO_SSH_JUMP_PASSWORD_BASTION",
        "DBENTO_PROXY_PASSWORD_R",
    ]
    .contains(&v)
    .then(|| "routed-Secret-7".to_owned())
}

#[test]
fn nothing_is_refused_before_any_use_is_recorded() {
    let w = Workspace::from_text(PathBuf::from("/w"), Path::new("/w/dbento.toml"), ROUTED).unwrap();
    let conn = w.declared("r").unwrap();
    let rec = MemoryEnvTargets::new();
    assert!(
        refused_env_uses(conn, None, &routed_env, &rec)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn every_use_whose_record_lacks_its_target_is_refused_in_pin_order() {
    let w = Workspace::from_text(PathBuf::from("/w"), Path::new("/w/dbento.toml"), ROUTED).unwrap();
    let conn = w.declared("r").unwrap();
    let home = tempfile::tempdir().unwrap();
    let r = resolve_ssh(conn, Path::new("/w"), &SshHome::new(home.path(), "tester")).unwrap();
    let all = pinned_env_uses(conn, Some(&r), &routed_env);
    let rec = MemoryEnvTargets::new();
    let elsewhere = TargetDigest::of("elsewhere");
    for v in [
        "DBENTO_SECRET_R",
        "DBENTO_SSH_PASSWORD_R",
        "DBENTO_SSH_JUMP_PASSWORD_BASTION",
    ] {
        rec.add(v, &elsewhere).unwrap();
    }
    // The proxy's record already holds its target, so it is not refused.
    let proxy = all
        .iter()
        .find(|u| u.variable == "DBENTO_PROXY_PASSWORD_R")
        .unwrap();
    rec.add(&proxy.variable, &proxy.target.digest()).unwrap();
    let refused = refused_env_uses(conn, Some(&r), &routed_env, &rec).unwrap();
    let names: Vec<&str> = refused.iter().map(|u| u.variable.as_str()).collect();
    assert_eq!(
        names,
        [
            "DBENTO_SECRET_R",
            "DBENTO_SSH_PASSWORD_R",
            "DBENTO_SSH_JUMP_PASSWORD_BASTION",
            "DBENTO_SSH_JUMP_PASSWORD_BASTION",
        ]
    );
    assert_eq!(
        refused[2].target,
        dbento_core::EnvTarget::jump(conn, &r.jumps[0])
    );
    assert_eq!(
        refused[3].target,
        dbento_core::EnvTarget::jump(conn, &r.jumps[2])
    );
    assert!(!format!("{refused:?}").contains("routed-Secret-7"));
}

#[test]
fn a_hop_already_trusted_is_not_refused_but_its_twin_alias_is() {
    let w = Workspace::from_text(PathBuf::from("/w"), Path::new("/w/dbento.toml"), ROUTED).unwrap();
    let conn = w.declared("r").unwrap();
    let home = tempfile::tempdir().unwrap();
    let r = resolve_ssh(conn, Path::new("/w"), &SshHome::new(home.path(), "tester")).unwrap();
    let rec = MemoryEnvTargets::new();
    let first = dbento_core::EnvTarget::jump(conn, &r.jumps[0]);
    rec.add("DBENTO_SSH_JUMP_PASSWORD_BASTION", &first.digest())
        .unwrap();
    let env = |v: &str| (v == "DBENTO_SSH_JUMP_PASSWORD_BASTION").then(|| "x".to_owned());
    let refused = refused_env_uses(conn, Some(&r), &env, &rec).unwrap();
    assert_eq!(refused.len(), 1);
    assert_eq!(
        refused[0].target,
        dbento_core::EnvTarget::jump(conn, &r.jumps[2])
    );
}

#[test]
fn an_unreadable_record_fails_closed() {
    struct Broken;
    impl EnvTargets for Broken {
        fn trusted(&self, v: &str) -> Result<Vec<TargetDigest>, SecretError> {
            Err(SecretError::EnvTargetsUnwritable {
                variable: v.to_owned(),
                message: "unreadable".to_owned(),
            })
        }
        fn add(&self, v: &str, _: &TargetDigest) -> Result<(), SecretError> {
            panic!("the record was written for {v}")
        }
    }
    let w = ws("db.example");
    let r = refused_env_uses(w.declared("evil").unwrap(), None, &prod_env, &Broken);
    assert!(
        matches!(r, Err(SecretError::EnvTargetsUnwritable { .. })),
        "{r:?}"
    );
}
