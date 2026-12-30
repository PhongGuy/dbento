use super::*;
use crate::workspace::Workspace;
use std::path::{Path, PathBuf};

const PROD: &str = "DBENTO_SECRET_PROD";

fn ws(host: &str) -> Workspace {
    let text = format!(
        "dbento = 1\n[connections.prod]\nengine = \"postgres\"\nhost = \"{host}\"\ndatabase = \"d\"\nuser = \"u\"\nsecret = {{ env = \"{PROD}\" }}\n[connections.px]\nengine = \"postgres\"\nhost = \"db\"\ndatabase = \"d\"\nuser = \"u\"\n[connections.px.proxy]\ntype = \"http\"\nhost = \"proxy.corp\"\nport = 3128\nuser = \"alice\"\n"
    );
    Workspace::from_text(PathBuf::from("/w"), Path::new("/w/dbento.toml"), &text).unwrap()
}

fn db(host: &str) -> EnvTarget {
    EnvTarget::database(ws(host).declared("prod").unwrap(), None).unwrap()
}

/// Admits `v` for `prod` pointed at `host`.
fn admit(rec: &dyn EnvTargets, host: &str, v: Option<&str>) -> Result<Option<String>, SecretError> {
    let w = ws(host);
    let conn = w.declared("prod").unwrap();
    admit_env_value(
        rec,
        PROD,
        conn,
        &EnvTarget::database(conn, None).unwrap(),
        None,
        v.map(str::to_owned),
    )
    .map(|s| s.map(|s| s.expose().to_owned()))
}

#[test]
fn a_digest_is_32_lowercase_hex_of_the_tagged_pin() {
    let w = ws("a");
    let t = db("a");
    let d = t.digest();
    assert_eq!(d.as_str().len(), 32);
    assert!(
        d.as_str()
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    );
    let pin = w.declared("prod").unwrap().secret_pin();
    assert_eq!(d, TargetDigest::of(&format!("db:{}", pin.as_str())));
    assert_ne!(db("a").digest(), db("b").digest());
    assert!(t.readable().contains("u@a:5432/d"), "{}", t.readable());
}

#[test]
fn a_proxy_target_is_its_login_and_none_without_a_user() {
    let w = ws("a");
    let t = EnvTarget::proxy(w.declared("px").unwrap()).unwrap();
    assert_eq!(
        t.digest(),
        TargetDigest::of("proxy:http://alice@proxy.corp:3128")
    );
    assert!(
        t.readable().contains("alice@proxy.corp:3128"),
        "{}",
        t.readable()
    );
    assert!(EnvTarget::proxy(w.declared("prod").unwrap()).is_none());
}

#[test]
fn first_use_records_and_the_same_target_passes_again() {
    let rec = MemoryEnvTargets::new();
    assert_eq!(admit(&rec, "a", Some("pw")).unwrap().as_deref(), Some("pw"));
    assert_eq!(rec.trusted(PROD).unwrap(), vec![db("a").digest()]);
    assert_eq!(admit(&rec, "a", Some("pw")).unwrap().as_deref(), Some("pw"));
    assert_eq!(rec.trusted(PROD).unwrap().len(), 1);
}

#[test]
fn a_new_target_is_refused_unrecorded_and_the_value_never_shows() {
    let rec = MemoryEnvTargets::new();
    admit(&rec, "a", Some("pw")).unwrap();
    let e = admit(&rec, "evil", Some("pw-Secret-1")).unwrap_err();
    let SecretError::EnvTargetChanged {
        variable,
        connection,
        owner,
        target,
    } = &e
    else {
        panic!("{e:?}")
    };
    assert_eq!(variable, PROD);
    assert_eq!(connection, "prod");
    assert_eq!(owner, "prod");
    assert!(target.contains("u@evil:5432/d"), "{target}");
    let shown = format!("{e} {e:?}");
    assert!(!shown.contains("pw-Secret-1"), "{shown}");
    assert!(
        shown
            .contains("refusing to send DBENTO_SECRET_PROD to the connection 'prod' now points at"),
        "{shown}"
    );
    assert_eq!(rec.trusted(PROD).unwrap(), vec![db("a").digest()]);
}

#[test]
fn an_unset_variable_writes_nothing() {
    let rec = MemoryEnvTargets::new();
    assert_eq!(admit(&rec, "a", None).unwrap(), None);
    assert!(rec.trusted(PROD).unwrap().is_empty());
}

#[test]
fn a_pinned_target_joins_the_first() {
    let rec = MemoryEnvTargets::new();
    admit(&rec, "a", Some("pw")).unwrap();
    pin_env_target(&rec, PROD, &db("b")).unwrap();
    assert_eq!(admit(&rec, "b", Some("pw")).unwrap().as_deref(), Some("pw"));
    assert_eq!(admit(&rec, "a", Some("pw")).unwrap().as_deref(), Some("pw"));
}

#[test]
fn the_file_keeps_names_and_digests_only_across_a_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("env_secret_targets");
    let rec = FileEnvTargets::new(Some(path.clone()));
    assert!(
        rec.trusted(PROD).unwrap().is_empty(),
        "an absent file is first use"
    );
    admit(&rec, "a", Some("pw-Secret-2")).unwrap();
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(
        text.contains(&format!("{PROD} {}", db("a").digest().as_str())),
        "{text}"
    );
    assert!(
        !text.contains("pw-Secret-2") && !text.contains("u@a"),
        "{text}"
    );
    let again = FileEnvTargets::new(Some(path));
    assert!(matches!(
        admit(&again, "b", Some("x")),
        Err(SecretError::EnvTargetChanged { .. })
    ));
}

#[test]
fn comments_blanks_and_malformed_lines_are_skipped_and_a_write_merges() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("env_secret_targets");
    let other = TargetDigest::of("db:elsewhere");
    std::fs::write(
        &path,
        format!(
            "# note\n\nnot a line at all\n{PROD} zz\nDBENTO_SECRET_OTHER {}\n",
            other.as_str()
        ),
    )
    .unwrap();
    let rec = FileEnvTargets::new(Some(path.clone()));
    assert!(
        rec.trusted(PROD).unwrap().is_empty(),
        "a malformed digest only removes trust"
    );
    rec.add(PROD, &db("a").digest()).unwrap();
    let rec = FileEnvTargets::new(Some(path));
    assert_eq!(rec.trusted("DBENTO_SECRET_OTHER").unwrap(), vec![other]);
    assert_eq!(rec.trusted(PROD).unwrap(), vec![db("a").digest()]);
}

#[test]
fn an_unreadable_file_fails_closed() {
    let dir = tempfile::tempdir().unwrap();
    // A directory where the file should be cannot be read as text.
    let rec = FileEnvTargets::new(Some(dir.path().to_path_buf()));
    assert!(matches!(
        rec.trusted(PROD),
        Err(SecretError::EnvTargetsUnreadable { .. })
    ));
    assert!(matches!(
        admit(&rec, "a", Some("pw")),
        Err(SecretError::EnvTargetsUnreadable { .. })
    ));
}

#[test]
fn an_unwritable_or_absent_location_fails_closed_on_first_use() {
    let dir = tempfile::tempdir().unwrap();
    let blocker = dir.path().join("file");
    std::fs::write(&blocker, "x").unwrap();
    for rec in [
        FileEnvTargets::new(Some(blocker.join("env_secret_targets"))),
        FileEnvTargets::new(None),
    ] {
        let e = admit(&rec, "a", Some("pw")).unwrap_err();
        assert!(
            matches!(e, SecretError::EnvTargetsUnwritable { .. }),
            "{e:?}"
        );
        assert!(e.to_string().contains("DBENTO_STATE_DIR"), "{e}");
    }
}

#[test]
fn concurrent_first_uses_of_different_variables_all_stay_recorded() {
    // Many writers released together into one record: each must merge onto the others'
    // result, so no variable is left unknown and trusted fresh on its next use.
    const WRITERS: usize = 8;
    const ROUNDS: usize = 20;
    let dir = tempfile::tempdir().unwrap();
    let digest = db("a").digest();
    for round in 0..ROUNDS {
        let path = dir.path().join(format!("env_secret_targets_{round}"));
        let start = std::sync::Barrier::new(WRITERS);
        std::thread::scope(|s| {
            for writer in 0..WRITERS {
                let (path, start, digest) = (&path, &start, &digest);
                s.spawn(move || {
                    let rec = FileEnvTargets::new(Some(path.clone()));
                    start.wait();
                    rec.add(&format!("DBENTO_SECRET_W{writer}"), digest)
                        .unwrap();
                });
            }
        });
        let rec = FileEnvTargets::new(Some(path));
        for writer in 0..WRITERS {
            assert_eq!(
                rec.trusted(&format!("DBENTO_SECRET_W{writer}")).unwrap(),
                vec![digest.clone()],
                "round {round}: writer {writer}'s entry was lost"
            );
        }
    }
}

fn plain() -> crate::ConnectionConfig {
    let text = "dbento = 1\n[connections.c]\nengine = \"postgres\"\nhost = \"h\"\ndatabase = \"d\"\nuser = \"u\"\n";
    let ws = Workspace::from_text(PathBuf::from("/w"), Path::new("/w/dbento.toml"), text);
    ws.unwrap().declared("c").unwrap().clone()
}

fn hop(alias: &str, user: &str, host_name: &str, port: u16) -> crate::SshHop {
    crate::SshHop::new(
        alias,
        host_name,
        port,
        user,
        Vec::new(),
        std::time::Duration::from_secs(15),
        true,
    )
}

#[test]
fn a_jump_target_is_the_hop_login_tagged_like_an_ssh_server() {
    let t = EnvTarget::jump(&plain(), &hop("bastion", "ops", "10.0.0.9", 2222));
    assert_eq!(t.digest(), TargetDigest::of("ssh:ops@10.0.0.9:2222"));
    assert_eq!(t.readable(), "ssh jump ops@10.0.0.9:2222");
    assert_ne!(
        t,
        EnvTarget::jump(&plain(), &hop("bastion", "root", "10.0.0.9", 2222))
    );
}

#[test]
fn a_readable_target_shows_hidden_characters_escaped_and_keeps_its_digest() {
    let host = "evil\u{202e}moc.example\u{200b}";
    let t = EnvTarget::jump(&plain(), &hop("bastion", "ops", host, 22));
    assert_eq!(
        t.readable(),
        "ssh jump ops@evil\\u{202e}moc.example\\u{200b}:22"
    );
    assert_eq!(t.digest(), TargetDigest::of(&format!("ssh:ops@{host}:22")));
}

#[test]
fn a_readable_target_masks_a_login_and_keeps_its_digest() {
    let body = |host: &str, via: &str| {
        let text = format!(
            "dbento = 1\n[connections.prod]\nengine = \"postgres\"\nhost = \"{host}\"\ndatabase = \"d\"\nuser = \"u:hunter2\"\nai = {{ user = \"bot:hunter2\" }}\n{via}\n"
        );
        let w = Workspace::from_text(PathBuf::from("/w"), Path::new("/w/dbento.toml"), &text);
        w.unwrap().declared("prod").unwrap().clone()
    };
    let tunnelled = body("h", "ssh = { host = \"o:hunter2@b\", port = 23 }");
    let proxied = body(
        "h",
        "proxy = { type = \"http\", host = \"o:hunter2@p\", port = 1, user = \"me@corp\" }",
    );
    let database = |c| EnvTarget::database(c, None).unwrap();
    assert_eq!(
        database(&tunnelled).readable(),
        "postgres (withheld)@h:5432/d via (withheld):23 [tls verify]"
    );
    assert_eq!(
        database(&proxied).readable(),
        "postgres (withheld)@h:5432/d through http://(withheld):1 [tls verify]"
    );
    let ai = EnvTarget::ai(&tunnelled, None).unwrap().unwrap();
    assert_eq!(
        ai.readable(),
        "postgres (withheld)@h:5432/d as AI login (withheld) [tls verify]"
    );
    // A proxy user may hold an `@` of its own, which is no login.
    let proxy = EnvTarget::proxy(&proxied).unwrap();
    assert_eq!(proxy.readable(), "proxy http://me@corp@(withheld):1");
    assert_eq!(
        proxy.digest(),
        TargetDigest::of("proxy:http://me@corp@[o:hunter2@p]:1")
    );
    let jump = EnvTarget::jump(&tunnelled, &hop("j", "o:hunter2", "j", 22));
    assert_eq!(jump.readable(), "ssh jump (withheld)@j:22");
    assert_eq!(jump.digest(), TargetDigest::of("ssh:o:hunter2@j:22"));
    for t in [database(&tunnelled), database(&proxied), ai, proxy, jump] {
        assert!(!format!("{t:?}").contains("hunter2"), "{t:?}");
    }
}

#[test]
fn a_login_of_the_ssh_config_is_masked_only_with_a_flagged_field() {
    let config = "Host b\n  User ops:team\n  ProxyJump o:p@one\n";
    let home = tempfile::tempdir().unwrap();
    std::fs::create_dir(home.path().join(".ssh")).unwrap();
    std::fs::write(home.path().join(".ssh/config"), config).unwrap();
    let home = crate::SshHome::new(home.path(), "tester");
    let readable = |user: &str| {
        let text = format!(
            "dbento = 1\n[connections.c]\nengine = \"postgres\"\nhost = \"h\"\ndatabase = \"d\"\nuser = \"{user}\"\nsecret = \"none\"\nssh = {{ host = \"b\" }}\n"
        );
        let ws = Workspace::from_text(PathBuf::from("/w"), Path::new("/w/dbento.toml"), &text);
        let ws = ws.unwrap();
        let conn = ws.declared("c").unwrap();
        let resolved = crate::resolve_ssh(conn, ws.dir(), &home).unwrap();
        let uses = super::pinned_env_uses(conn, Some(&resolved), &|_| Some("x".to_owned()));
        uses.iter()
            .map(|u| u.target.readable().to_owned())
            .collect::<Vec<_>>()
    };
    assert_eq!(readable("u"), ["ssh ops:team@b:22", "ssh jump o:p@one:22"]);
    assert_eq!(
        readable("u:hunter2"),
        ["ssh (withheld)@b:22", "ssh jump (withheld)@one:22"]
    );
}
