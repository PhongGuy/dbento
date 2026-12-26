//! Targets only a session can tell: tunnels and DynamoDB, hashed under the folder's own key.
use std::path::{Path, PathBuf};
use std::sync::{Arc, Barrier};

use super::{ApprovalError, ApprovalStore, ApprovalTarget, TargetMatch, key};
use crate::ConnectionConfig;
use crate::reached::{SessionReached, SshRoute};
use crate::workspace::Workspace;

fn conn(lines: &str) -> ConnectionConfig {
    let text = format!("dbento = 1\n[connections.c]\n{lines}\n");
    let ws = Workspace::from_text(PathBuf::from("/w"), Path::new("/w/dbento.toml"), &text).unwrap();
    ws.declared("c").unwrap().clone()
}

fn tunnelled() -> ConnectionConfig {
    conn(
        "engine = \"postgres\"\nhost = \"db\"\nuser = \"u\"\ndatabase = \"d\"\n\
         [connections.c.ssh]\nhost = \"bastion\"",
    )
}

fn store() -> (tempfile::TempDir, ApprovalStore) {
    let dir = tempfile::tempdir().unwrap();
    let store = ApprovalStore::open(&dir.path().join("approvals")).unwrap();
    (dir, store)
}

fn through(hops: &[&str], server: &str, command: Option<&str>) -> SessionReached {
    SessionReached {
        route: Some(SshRoute {
            hops: hops.iter().map(|h| (*h).to_owned()).collect(),
            server: server.to_owned(),
            proxy_command: command.map(str::to_owned),
        }),
        ..SessionReached::default()
    }
}

#[test]
fn a_tunnel_needs_its_session_to_be_known() {
    let (_d, store) = store();
    let c = tunnelled();
    let unseen = ApprovalTarget::of(&c);
    assert!(!unseen.is_known());
    let route = through(&[], "ops@bastion:22", None);
    let approved = store.target_of(&c, &route).unwrap();
    assert!(approved.is_known());
    assert_eq!(approved.compare(&unseen), TargetMatch::NeedsSession);
    assert_eq!(unseen.compare(&unseen), TargetMatch::Different);
    assert_eq!(unseen.compare(&approved), TargetMatch::Different);
    let again = store.target_of(&c, &route).unwrap();
    assert_eq!(approved.compare(&again), TargetMatch::Same);
    // A session that cannot say its route leaves the target unknown.
    let silent = store.target_of(&c, &SessionReached::default()).unwrap();
    assert!(!silent.is_known());
}

#[test]
fn every_part_of_a_route_counts() {
    let (_d, store) = store();
    let c = tunnelled();
    let of = |r: SessionReached| store.target_of(&c, &r).unwrap();
    let approved = of(through(&["a@one:22"], "ops@bastion:22", None));
    for (what, other) in [
        ("the host", through(&["a@one:22"], "ops@other:22", None)),
        ("the port", through(&["a@one:22"], "ops@bastion:23", None)),
        ("the user", through(&["a@one:22"], "root@bastion:22", None)),
        ("a hop", through(&["a@two:22"], "ops@bastion:22", None)),
        ("no hop", through(&[], "ops@bastion:22", None)),
        (
            "a command",
            through(&["a@one:22"], "ops@bastion:22", Some("nc x 22")),
        ),
    ] {
        assert_eq!(
            approved.compare(&of(other)),
            TargetMatch::Different,
            "{what}"
        );
    }
    let command = |text| of(through(&[], "ops@bastion:22", Some(text)));
    assert_eq!(
        command("nc x 22").compare(&command("nc y 22")),
        TargetMatch::Different
    );
}

#[test]
fn the_display_names_the_route_but_no_command() {
    let (_d, store) = store();
    let c = tunnelled();
    let shown = |hops: &[&str], command| {
        let r = through(hops, "ops@bastion:22", command);
        store.target_of(&c, &r).unwrap().display().to_owned()
    };
    assert_eq!(shown(&[], None), "u@db:5432/d through ops@bastion:22");
    assert_eq!(
        shown(&["a@one:22", "b@two:2222"], Some("nc --proxy-auth me:pw x")),
        "u@db:5432/d through a ProxyCommand, a@one:22, b@two:2222, ops@bastion:22"
    );
    let ai = conn(
        "engine = \"postgres\"\nhost = \"db\"\nuser = \"u\"\ndatabase = \"d\"\n\
         [connections.c.ai]\nuser = \"bot\"\n[connections.c.ssh]\nhost = \"bastion\"",
    );
    let r = through(&[], "ops@bastion:22", None);
    assert_eq!(
        store.target_of(&ai, &r).unwrap().display(),
        "u@db:5432/d through ops@bastion:22 (AI runs as bot)"
    );
}

#[test]
fn one_folder_gives_equal_targets_and_another_folder_others() {
    let (d, store) = store();
    let c = tunnelled();
    let route = through(&[], "ops@bastion:22", None);
    let first = store.target_of(&c, &route).unwrap();
    let reopened = ApprovalStore::open(&d.path().join("approvals")).unwrap();
    assert_eq!(reopened.target_of(&c, &route).unwrap(), first);
    let (_other, elsewhere) = self::store();
    let other = elsewhere.target_of(&c, &route).unwrap();
    assert_ne!(other.fingerprint(), first.fingerprint());
    assert_eq!(first.compare(&other), TargetMatch::Different);
    // Opening and pruning the store leave the key where it is.
    assert!(reopened.pending().is_empty());
    assert_eq!(reopened.target_of(&c, &route).unwrap(), first);
}

#[test]
fn racing_creators_end_with_one_key() {
    let dir = tempfile::tempdir().unwrap();
    let start = Arc::new(Barrier::new(8));
    let racers: Vec<_> = (0..8)
        .map(|_| {
            let (dir, start) = (dir.path().to_owned(), Arc::clone(&start));
            std::thread::spawn(move || {
                start.wait();
                key::keyed(&dir, "facts").unwrap()
            })
        })
        .collect();
    let mut hashes: Vec<_> = racers.into_iter().map(|t| t.join().unwrap()).collect();
    hashes.dedup();
    assert_eq!(hashes.len(), 1, "{hashes:?}");
    assert_eq!(hashes[0], key::keyed(dir.path(), "facts").unwrap());
    let left: Vec<_> = std::fs::read_dir(dir.path())
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(left, ["target.key"], "no temp file stays");
}

#[test]
fn a_key_of_the_wrong_length_is_replaced() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("target.key");
    std::fs::write(&file, "short").unwrap();
    let hash = key::keyed(dir.path(), "facts").unwrap();
    assert_eq!(std::fs::read(&file).unwrap().len(), 32);
    assert_eq!(key::keyed(dir.path(), "facts").unwrap(), hash);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&file).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }
}

/// A folder stands in for a key that cannot be read, also when the tests run as root.
#[test]
fn an_unreadable_key_is_an_error_for_a_tunnel_and_nothing_to_the_others() {
    let (d, store) = store();
    let key = d.path().join("approvals/target.key");
    std::fs::create_dir(&key).unwrap();
    let e = store
        .target_of(&tunnelled(), &through(&[], "ops@bastion:22", None))
        .unwrap_err();
    assert!(
        matches!(&e, ApprovalError::Unavailable { path, .. } if *path == key),
        "{e:?}"
    );
    assert!(key.is_dir(), "it is left alone");
    let plain = conn("engine = \"postgres\"\nhost = \"db\"\nuser = \"u\"\ndatabase = \"d\"");
    let none = SessionReached::default();
    assert!(store.target_of(&plain, &none).unwrap().is_known());
    let file = conn("engine = \"sqlite\"\npath = \"gone.db\"");
    assert!(!store.target_of(&file, &none).unwrap().is_known());
}
