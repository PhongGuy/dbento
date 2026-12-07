//! The jump chain through fake `ssh -G` programs: per-hop argv, the ProxyJump=none overlay,
//! where a ProxyCommand may sit, and hop names checked before ssh sees them.
use dbento_core::{
    ConnectionConfig, ResolvedSsh, SshHome, SshResolveError, Workspace, resolve_ssh,
};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

fn conn(ssh: &str) -> ConnectionConfig {
    let text = format!(
        "dbento = 1\n[connections.c]\nengine = \"postgres\"\nhost = \"db\"\ndatabase = \"d\"\nuser = \"u\"\n[connections.c.ssh]\n{ssh}"
    );
    Workspace::from_text(PathBuf::from("/w"), Path::new("/w/dbento.toml"), &text)
        .unwrap()
        .declared("c")
        .unwrap()
        .clone()
}

fn g(host: &str, user: &str, port: u16, extra: &str) -> String {
    format!(
        "user {user}\nhostname {host}\nport {port}\nidentityfile ~/.ssh/id_rsa\nconnecttimeout none\n{extra}"
    )
}

fn argv(args: &[&str]) -> Vec<String> {
    args.iter().map(|a| (*a).to_owned()).collect()
}

/// A fake `ssh` that logs each call and prints `real-<alias>.txt` for the last argument, or
/// `base.txt` under `-F none`. Its tempdir is also the SSH home and holds an empty `cfg`.
struct Fake {
    dir: tempfile::TempDir,
    program: PathBuf,
}

impl Fake {
    fn new(per_alias: &[(&str, String)]) -> Fake {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path().display();
        for (alias, text) in per_alias {
            std::fs::write(dir.path().join(format!("real-{alias}.txt")), text).unwrap();
        }
        std::fs::write(dir.path().join("base.txt"), g("base", "tester", 22, "")).unwrap();
        std::fs::write(dir.path().join("cfg"), "").unwrap();
        let script = format!(
            "#!/bin/sh\nfor a in \"$@\"; do printf '%s\\n' \"$a\" >> '{d}/argv.log'; done\nprintf '%s\\n' '--end--' >> '{d}/argv.log'\nprev=\nlast=\nbase=\nfor a in \"$@\"; do\n  if [ \"$prev\" = -F ] && [ \"$a\" = none ]; then base=1; fi\n  prev=$a\n  last=$a\ndone\nif [ -n \"$base\" ]; then cat '{d}/base.txt'; else cat \"{d}/real-$last.txt\"; fi\n"
        );
        let program = dir.path().join("ssh");
        std::fs::write(&program, script).unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        Fake { dir, program }
    }

    fn cfg(&self) -> String {
        self.dir.path().join("cfg").display().to_string()
    }

    fn calls(&self) -> Vec<Vec<String>> {
        let Ok(log) = std::fs::read_to_string(self.dir.path().join("argv.log")) else {
            return Vec::new();
        };
        log.split("--end--\n")
            .filter(|c| !c.is_empty())
            .map(|c| c.lines().map(str::to_owned).collect())
            .collect()
    }

    /// `resolve_ssh`, retried a few times while a sibling test's fork still holds the fresh
    /// script open.
    fn resolve(&self, c: &ConnectionConfig) -> Result<ResolvedSsh, SshResolveError> {
        let home = SshHome::new(self.dir.path(), "tester")
            .with_openssh(self.program.clone(), Some(self.dir.path().join("cfg")));
        let mut tries = 1;
        loop {
            let r = resolve_ssh(c, Path::new("/w"), &home);
            let busy = matches!(&r, Err(SshResolveError::OpenSsh { message, .. })
                if message.starts_with("cannot start:") && message.contains("Text file busy"));
            if !busy || tries == 10 {
                return r;
            }
            tries += 1;
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
    }
}

#[test]
fn each_hop_is_resolved_with_its_entry_user_and_port_and_later_hops_without_their_proxyjump() {
    let fake = Fake::new(&[
        (
            "db",
            g(
                "10.0.0.9",
                "app",
                22,
                "proxyjump root@b1:2201,ops@b2:2202\n",
            ),
        ),
        ("b1", g("10.0.0.1", "root", 2201, "")),
        ("b2", g("10.0.0.2", "ops", 2202, "")),
    ]);
    let r = fake.resolve(&conn("host = \"db\"\n")).unwrap();
    let logins: Vec<String> = r.jumps.iter().map(|h| h.login()).collect();
    assert_eq!(
        logins,
        ["root@10.0.0.1:2201", "ops@10.0.0.2:2202"],
        "outermost first"
    );
    let (cfg, calls) = (fake.cfg(), fake.calls());
    assert_eq!(
        calls.len(),
        6,
        "a real and a baseline call per host: {calls:?}"
    );
    for want in [
        argv(&["-G", "-F", &cfg, "--", "db"]),
        argv(&["-G", "-F", &cfg, "-l", "root", "-p", "2201", "--", "b1"]),
        argv(&[
            "-G",
            "-F",
            &cfg,
            "-o",
            "ProxyJump=none",
            "-l",
            "ops",
            "-p",
            "2202",
            "--",
            "b2",
        ]),
        argv(&[
            "-G",
            "-F",
            "none",
            "-o",
            "ProxyJump=none",
            "-l",
            "ops",
            "-p",
            "2202",
            "--",
            "b2",
        ]),
    ] {
        assert!(calls.contains(&want), "{want:?} in {calls:?}");
    }
}

#[test]
fn a_dbento_toml_jump_list_resolves_the_target_with_proxyjump_none() {
    let fake = Fake::new(&[
        ("db", g("10.0.0.9", "app", 22, "")),
        ("b1", g("10.0.0.1", "tester", 22, "")),
    ]);
    let r = fake
        .resolve(&conn("host = \"db\"\njump = [\"b1\"]\n"))
        .unwrap();
    assert_eq!(r.jumps.len(), 1, "the toml hop");
    let cfg = fake.cfg();
    assert!(
        fake.calls().contains(&argv(&[
            "-G",
            "-F",
            &cfg,
            "-o",
            "ProxyJump=none",
            "--",
            "db"
        ])),
        "{:?}",
        fake.calls()
    );
}

#[test]
fn proxycommand_on_a_later_hop_refuses_naming_it() {
    let fake = Fake::new(&[
        ("db", g("10.0.0.9", "app", 22, "proxyjump b1,b2\n")),
        ("b1", g("10.0.0.1", "tester", 22, "")),
        ("b2", g("10.0.0.2", "tester", 22, "proxycommand nc %h %p\n")),
    ]);
    let r = fake.resolve(&conn("host = \"db\"\n"));
    assert!(
        matches!(&r, Err(SshResolveError::Unsupported { alias, construct, by_ssh: true, .. }) if alias == "b2" && *construct == "ProxyCommand behind a jump host"),
        "refused although ssh -J would override it: {r:?}"
    );
}

#[test]
fn a_hop_name_ssh_would_read_as_an_option_refuses_before_ssh_runs_for_it() {
    let fake = Fake::new(&[(
        "db",
        g("10.0.0.9", "app", 22, "proxyjump -oProxyCommand=x\n"),
    )]);
    let r = fake.resolve(&conn("host = \"db\"\n"));
    assert!(matches!(&r, Err(SshResolveError::Jump { .. })), "{r:?}");
    assert_eq!(
        fake.calls().len(),
        2,
        "only the target's two calls ran: {:?}",
        fake.calls()
    );
}

#[test]
fn a_proxycommand_on_the_outermost_hop_is_kept_there_alone() {
    let fake = Fake::new(&[
        ("db", g("10.0.0.9", "app", 22, "proxyjump b1,b2\n")),
        (
            "b1",
            g("10.0.0.1", "tester", 22, "proxycommand nc %h %p %n\n"),
        ),
        ("b2", g("10.0.0.2", "tester", 22, "")),
    ]);
    let r = fake.resolve(&conn("host = \"db\"\n")).unwrap();
    let commands: Vec<Option<&str>> = r.jumps.iter().map(|h| h.proxy_command.as_deref()).collect();
    assert_eq!(
        commands,
        [Some("nc 10.0.0.1 22 b1"), None],
        "only the first dialled"
    );
    assert_eq!(
        r.proxy_command, None,
        "the target is reached through the hops"
    );
}

#[test]
fn a_target_with_a_proxycommand_is_dialled_through_it_when_direct() {
    for ssh in ["host = \"db\"\n", "host = \"db\"\njump = []\n"] {
        let fake = Fake::new(&[("db", g("10.0.0.9", "app", 22, "proxycommand nc %h %p\n"))]);
        let r = fake.resolve(&conn(ssh)).unwrap();
        assert!(r.jumps.is_empty(), "{ssh}");
        assert_eq!(r.proxy_command.as_deref(), Some("nc 10.0.0.9 22"), "{ssh}");
    }
}

#[test]
fn a_target_routed_by_a_written_jump_list_refuses_its_proxycommand() {
    let fake = Fake::new(&[
        ("db", g("10.0.0.9", "app", 22, "proxycommand nc %h %p\n")),
        ("b1", g("10.0.0.1", "tester", 22, "")),
    ]);
    let r = fake.resolve(&conn("host = \"db\"\njump = [\"b1\"]\n"));
    assert!(
        matches!(&r, Err(SshResolveError::Unsupported { alias, construct, by_ssh: true, .. }) if alias == "db" && *construct == "ProxyCommand behind a jump host"),
        "{r:?}"
    );
}
