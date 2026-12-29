//! SSH secrets of an import: which are needed, and storing them under the resolved login.
use super::*;
use crate::{JumpSpec, Secret, SshAuth};

fn hop(s: &str) -> JumpSpec {
    JumpSpec::parse(s).unwrap()
}

fn saved(s: ImportSshSecrets) -> ImportSecrets {
    let mut all = ImportSecrets::default();
    all.insert_ssh("id-app".to_owned(), s);
    all
}

#[test]
fn the_needed_slots_follow_auth_and_whatever_the_source_saved() {
    assert_eq!(
        ssh_secret_slots(Some(SshAuth::Password), None),
        [SshSecretSlot::Password]
    );
    assert!(ssh_secret_slots(Some(SshAuth::Agent), None).is_empty());
    let s = ImportSshSecrets {
        key_passphrase: Some(Secret::new("fake-ssh-pass")),
        jumps: vec![
            (
                hop("a@one"),
                JumpSecrets {
                    uses_password: true,
                    ..Default::default()
                },
            ),
            (
                hop("two"),
                JumpSecrets {
                    key_passphrase: Some(Secret::new("fake-ssh-hop-pass")),
                    ..Default::default()
                },
            ),
            (hop("three"), JumpSecrets::default()),
        ],
        ..Default::default()
    };
    assert_eq!(
        ssh_secret_slots(Some(SshAuth::Key), Some(&s)),
        [
            SshSecretSlot::KeyPassphrase,
            SshSecretSlot::JumpPassword(hop("a@one")),
            SshSecretSlot::JumpKeyPassphrase(hop("two"))
        ]
    );
}

#[test]
fn ssh_secrets_debug_never_shows_a_value() {
    let s = saved(ImportSshSecrets {
        password: Some(Secret::new("fake-ssh-pw")),
        jumps: vec![(
            hop("b"),
            JumpSecrets {
                password: Some(Secret::new("fake-ssh-hop-pw")),
                ..Default::default()
            },
        )],
        ..Default::default()
    });
    let text = format!("{s:?} {:?}", s.ssh("id-app").unwrap());
    assert!(
        !text.contains("fake-ssh") && text.contains("id-app"),
        "{text}"
    );
}

use crate::import::model::{
    ConnectionDraft, ImportSet, ImportedConnection, PgDraft, SecretSetting, SshDraft,
};
use crate::import::{OnConflict, plan};
use crate::{MemoryStore, SecretError, SecretKey, SecretStore, SshHome, TlsMode, Workspace};
use std::collections::BTreeMap;
use tempfile::TempDir;

// `secret = "none"`: the database needs no password, the tunnel still may.
fn tunnelled(auth: SshAuth, jump: Option<Vec<JumpSpec>>) -> ImportedConnection {
    let pg = PgDraft {
        host: "10.0.0.5".into(),
        port: None,
        database: "app".into(),
        user: "app".into(),
        secret: SecretSetting::None,
        tls: Some(TlsMode::Verify),
        tls_ca: None,
        tls_cert: None,
        tls_key: None,
        settings: BTreeMap::new(),
        ssh: None,
    };
    let ssh = SshDraft {
        host: "gate".into(),
        port: None,
        user: Some("ops".into()),
        auth: Some(auth),
        identity_file: None,
        jump,
    };
    let (draft, _) = ConnectionDraft::postgres(pg, false)
        .unwrap()
        .with_ssh(ssh)
        .unwrap();
    ImportedConnection::new("id-app".into(), "app".into(), "app".into(), draft)
}

fn home(config: &str) -> (TempDir, SshHome) {
    let dir = TempDir::new().unwrap();
    std::fs::create_dir(dir.path().join(".ssh")).unwrap();
    std::fs::write(dir.path().join(".ssh/config"), config).unwrap();
    let home = SshHome::new(dir.path(), "tester");
    (dir, home)
}

fn pw(s: &str) -> ImportSecrets {
    saved(ImportSshSecrets {
        password: Some(Secret::new(s)),
        ..Default::default()
    })
}

fn import(
    ws: &TempDir,
    c: ImportedConnection,
    secrets: &ImportSecrets,
    home: Option<&SshHome>,
    store: &dyn SecretStore,
    env: &dyn Fn(&str) -> Option<String>,
) -> StoredSshSecrets {
    let mut set = ImportSet::default();
    set.add_connection(c);
    let p = plan(ws.path(), &set, OnConflict::Skip).unwrap();
    let imported = p.imported().to_vec();
    p.apply().unwrap();
    store_ssh_secrets(ws.path(), &imported, secrets, home, store, env)
}

fn get(store: &MemoryStore, key: Option<SecretKey>) -> Option<String> {
    store
        .get(&key.unwrap())
        .unwrap()
        .map(|s| s.expose().to_owned())
}

#[test]
fn the_ssh_password_is_pinned_to_the_login_ssh_config_resolves() {
    let ws = TempDir::new().unwrap();
    let (_h, home) = home("Host gate\n  HostName gate.internal.example\n  Port 2022\n");
    let store = MemoryStore::new();
    let out = import(
        &ws,
        tunnelled(SshAuth::Password, None),
        &pw("fake-ssh-pw"),
        Some(&home),
        &store,
        &|_| None,
    );
    assert_eq!(
        out.outcomes().to_vec(),
        vec![(
            "app".to_owned(),
            SshSecretSlot::Password,
            SecretOutcome::Stored
        )]
    );
    let opened = Workspace::open(ws.path()).unwrap();
    assert_eq!(
        get(
            &store,
            opened.ssh_password_target("app", "ops@gate.internal.example:2022")
        )
        .as_deref(),
        Some("fake-ssh-pw")
    );
    assert_eq!(
        get(&store, opened.ssh_password_target("app", "ops@gate:22")),
        None
    );
    assert!(
        !std::fs::read_to_string(ws.path().join("dbento.toml"))
            .unwrap()
            .contains("fake-ssh")
    );
}

#[test]
fn a_match_block_fails_closed_and_stores_nothing() {
    let ws = TempDir::new().unwrap();
    let (_h, home) = home("Match host gate\n  User other\n");
    let store = MemoryStore::new();
    let secrets = saved(ImportSshSecrets {
        password: Some(Secret::new("fake-ssh-pw")),
        key_passphrase: Some(Secret::new("fake-ssh-pass")),
        ..Default::default()
    });
    let out = import(
        &ws,
        tunnelled(SshAuth::Password, None),
        &secrets,
        Some(&home),
        &store,
        &|_| None,
    );
    assert_eq!(
        out.needs_secret(),
        [
            ("app", &SshSecretSlot::Password),
            ("app", &SshSecretSlot::KeyPassphrase)
        ]
    );
    assert!(
        out.outcomes()
            .iter()
            .all(|(_, _, o)| matches!(o, SecretOutcome::Failed(_))),
        "{out:?}"
    );
    let opened = Workspace::open(ws.path()).unwrap();
    assert_eq!(get(&store, opened.ssh_key_passphrase_target("app")), None);
    assert_eq!(
        get(&store, opened.ssh_password_target("app", "ops@gate:22")),
        None
    );
}

#[test]
fn without_a_home_every_ssh_secret_fails_and_nothing_is_stored() {
    let ws = TempDir::new().unwrap();
    let store = MemoryStore::new();
    let out = import(
        &ws,
        tunnelled(SshAuth::Password, None),
        &pw("fake-ssh-pw"),
        None,
        &store,
        &|_| None,
    );
    assert!(
        matches!(
            out.outcomes(),
            [(_, SshSecretSlot::Password, SecretOutcome::Failed(_))]
        ),
        "{out:?}"
    );
    let opened = Workspace::open(ws.path()).unwrap();
    assert_eq!(
        get(&store, opened.ssh_password_target("app", "ops@gate:22")),
        None
    );
}

#[test]
fn an_entry_or_variable_already_there_is_present_and_a_password_auth_without_one_is_missing() {
    let ws = TempDir::new().unwrap();
    let (_h, home) = home("");
    let store = MemoryStore::new();
    let first = import(
        &ws,
        tunnelled(SshAuth::Password, None),
        &ImportSecrets::default(),
        Some(&home),
        &store,
        &|_| None,
    );
    assert_eq!(
        first.outcomes().to_vec(),
        vec![(
            "app".to_owned(),
            SshSecretSlot::Password,
            SecretOutcome::Missing
        )]
    );
    let key = Workspace::open(ws.path())
        .unwrap()
        .ssh_password_target("app", "ops@gate:22")
        .unwrap();
    store.set(&key, &Secret::new("users-own")).unwrap();
    let again = import(
        &ws,
        tunnelled(SshAuth::Password, None),
        &pw("fake-ssh-pw"),
        Some(&home),
        &store,
        &|_| None,
    );
    assert_eq!(again.present(), [("app", &SshSecretSlot::Password)]);
    assert_eq!(store.get(&key).unwrap().unwrap().expose(), "users-own");

    let other = TempDir::new().unwrap();
    let fresh = MemoryStore::new();
    let var = crate::ssh_password_env_var("app");
    let env = move |v: &str| (v == var).then(|| "from-env".to_owned());
    let third = import(
        &other,
        tunnelled(SshAuth::Password, None),
        &pw("fake-ssh-pw"),
        Some(&home),
        &fresh,
        &env,
    );
    assert_eq!(third.present(), [("app", &SshSecretSlot::Password)]);
    assert_eq!(
        get(
            &fresh,
            Workspace::open(other.path())
                .unwrap()
                .ssh_password_target("app", "ops@gate:22")
        ),
        None
    );
}

/// Reads fail; writes land in `written` so a test can see that none happened.
struct GetFails {
    written: MemoryStore,
}
impl SecretStore for GetFails {
    fn get(&self, _: &SecretKey) -> Result<Option<Secret>, SecretError> {
        Err(SecretError::Failed {
            message: "keychain read failed in this test".into(),
        })
    }
    fn set(&self, key: &SecretKey, secret: &Secret) -> Result<(), SecretError> {
        self.written.set(key, secret)
    }
    fn delete(&self, key: &SecretKey) -> Result<(), SecretError> {
        self.written.delete(key)
    }
}

#[test]
fn a_failing_keychain_read_on_an_unchanged_connection_stores_nothing() {
    let ws = TempDir::new().unwrap();
    let (_h, home) = home("");
    import(
        &ws,
        tunnelled(SshAuth::Password, None),
        &ImportSecrets::default(),
        Some(&home),
        &MemoryStore::new(),
        &|_| None,
    );
    let store = GetFails {
        written: MemoryStore::new(),
    };
    let with_value = import(
        &ws,
        tunnelled(SshAuth::Password, None),
        &pw("fake-ssh-pw"),
        Some(&home),
        &store,
        &|_| None,
    );
    assert!(
        matches!(
            with_value.outcomes(),
            [(_, SshSecretSlot::Password, SecretOutcome::Failed(_))]
        ),
        "{with_value:?}"
    );
    let without = import(
        &ws,
        tunnelled(SshAuth::Password, None),
        &ImportSecrets::default(),
        Some(&home),
        &store,
        &|_| None,
    );
    assert_eq!(
        without.outcomes().to_vec(),
        vec![(
            "app".to_owned(),
            SshSecretSlot::Password,
            SecretOutcome::Missing
        )]
    );
    let key = Workspace::open(ws.path())
        .unwrap()
        .ssh_password_target("app", "ops@gate:22")
        .unwrap();
    assert_eq!(get(&store.written, Some(key)), None);
}

#[test]
fn a_jump_secret_follows_its_resolved_hop_even_when_ssh_config_prepends_one() {
    let ws = TempDir::new().unwrap();
    let (_h, home) = home(
        "Host bastion\n  HostName bastion.internal.example\n  ProxyJump outer\nHost outer\n  HostName outer.example\n",
    );
    let store = MemoryStore::new();
    let secrets = saved(ImportSshSecrets {
        jumps: vec![(
            hop("hopper@bastion"),
            JumpSecrets {
                password: Some(Secret::new("fake-ssh-hop-pw")),
                uses_password: true,
                ..Default::default()
            },
        )],
        ..Default::default()
    });
    let out = import(
        &ws,
        tunnelled(SshAuth::Agent, Some(vec![hop("hopper@bastion")])),
        &secrets,
        Some(&home),
        &store,
        &|_| None,
    );
    assert_eq!(
        out.stored(),
        [("app", &SshSecretSlot::JumpPassword(hop("hopper@bastion")))]
    );
    let opened = Workspace::open(ws.path()).unwrap();
    assert_eq!(
        get(
            &store,
            opened.ssh_jump_password_target("app", "hopper@bastion.internal.example:22")
        )
        .as_deref(),
        Some("fake-ssh-hop-pw")
    );
    assert_eq!(
        get(
            &store,
            opened.ssh_jump_password_target("app", "tester@outer.example:22")
        ),
        None
    );
}

#[test]
fn a_saved_key_passphrase_is_stored_under_the_passphrase_entry() {
    let ws = TempDir::new().unwrap();
    let (_h, home) = home("");
    let store = MemoryStore::new();
    let secrets = saved(ImportSshSecrets {
        key_passphrase: Some(Secret::new("fake-ssh-pass")),
        ..Default::default()
    });
    let out = import(
        &ws,
        tunnelled(SshAuth::Key, None),
        &secrets,
        Some(&home),
        &store,
        &|_| None,
    );
    assert_eq!(out.stored(), [("app", &SshSecretSlot::KeyPassphrase)]);
    let opened = Workspace::open(ws.path()).unwrap();
    assert_eq!(
        get(&store, opened.ssh_key_passphrase_target("app")).as_deref(),
        Some("fake-ssh-pass")
    );
    assert_eq!(
        get(&store, opened.ssh_password_target("app", "ops@gate:22")),
        None
    );
}

/// The first write fails, later ones land in `inner`.
struct FirstSetFails {
    failed: std::sync::atomic::AtomicBool,
    inner: MemoryStore,
}
impl SecretStore for FirstSetFails {
    fn get(&self, key: &SecretKey) -> Result<Option<Secret>, SecretError> {
        self.inner.get(key)
    }
    fn set(&self, key: &SecretKey, secret: &Secret) -> Result<(), SecretError> {
        if self.failed.swap(true, std::sync::atomic::Ordering::SeqCst) {
            self.inner.set(key, secret)
        } else {
            Err(SecretError::Failed {
                message: "keychain write failed in this test".into(),
            })
        }
    }
    fn delete(&self, key: &SecretKey) -> Result<(), SecretError> {
        self.inner.delete(key)
    }
}

#[test]
fn a_failing_keychain_write_fails_only_its_own_slot() {
    let ws = TempDir::new().unwrap();
    let (_h, home) = home("");
    let store = FirstSetFails {
        failed: std::sync::atomic::AtomicBool::new(false),
        inner: MemoryStore::new(),
    };
    let secrets = saved(ImportSshSecrets {
        password: Some(Secret::new("fake-ssh-pw")),
        key_passphrase: Some(Secret::new("fake-ssh-pass")),
        ..Default::default()
    });
    let out = import(
        &ws,
        tunnelled(SshAuth::Password, None),
        &secrets,
        Some(&home),
        &store,
        &|_| None,
    );
    assert_eq!(
        out.failed(),
        [(
            "app",
            &SshSecretSlot::Password,
            "the keychain failed: keychain write failed in this test"
        )]
    );
    assert_eq!(out.stored(), [("app", &SshSecretSlot::KeyPassphrase)]);
    let opened = Workspace::open(ws.path()).unwrap();
    assert_eq!(
        get(
            &store.inner,
            opened.ssh_password_target("app", "ops@gate:22")
        ),
        None
    );
    assert_eq!(
        get(&store.inner, opened.ssh_key_passphrase_target("app")).as_deref(),
        Some("fake-ssh-pass")
    );
}

#[test]
fn a_hop_matching_two_resolved_hops_fails_and_stores_nothing() {
    let ws = TempDir::new().unwrap();
    let (_h, home) = home("");
    let store = MemoryStore::new();
    let secrets = saved(ImportSshSecrets {
        jumps: vec![(
            hop("bastion"),
            JumpSecrets {
                password: Some(Secret::new("fake-ssh-hop-pw")),
                uses_password: true,
                ..Default::default()
            },
        )],
        ..Default::default()
    });
    let route = vec![hop("a@bastion:2201"), hop("b@bastion:2202")];
    let out = import(
        &ws,
        tunnelled(SshAuth::Agent, Some(route)),
        &secrets,
        Some(&home),
        &store,
        &|_| None,
    );
    assert!(
        matches!(
            out.outcomes(),
            [(_, SshSecretSlot::JumpPassword(_), SecretOutcome::Failed(_))]
        ),
        "{out:?}"
    );
    let opened = Workspace::open(ws.path()).unwrap();
    assert_eq!(
        get(
            &store,
            opened.ssh_jump_password_target("app", "a@bastion:2201")
        ),
        None
    );
    assert_eq!(
        get(
            &store,
            opened.ssh_jump_password_target("app", "b@bastion:2202")
        ),
        None
    );
}
