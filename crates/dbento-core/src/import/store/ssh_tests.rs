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
