//! Nothing `dbento` prints holds a password that sits in a plain field, nor what an SSH server
//! asked, and no command rewrites `dbento.toml`.
use crate::common::{dbento, write_tree};
use dbento_testkit::{
    CANARY, CANARY_SECRET, CANARY_SECRET_VARS, PlantedSsh, canary_fields, canary_toml, closed_port,
    holds_canary, texts_under,
};
use tempfile::TempDir;

const QUESTION: &str = "Is planted-question your code?";

/// A workspace, and a home and state folder of its own, so no command reads the user's files.
struct Cli {
    ws: TempDir,
    home: TempDir,
    state: TempDir,
}

impl Cli {
    fn new(toml: &str) -> Cli {
        Cli {
            ws: write_tree(&[("dbento.toml", toml)]),
            home: write_tree(&[
                (".ssh/config", ""),
                (".aws/config", ""),
                (".aws/credentials", ""),
            ]),
            state: TempDir::new().unwrap(),
        }
    }

    /// What `dbento <args>` prints, the command first.
    fn says(&self, args: &[&str], stdin: &str, extra: &[(&str, &str)]) -> String {
        let out = dbento()
            .current_dir(self.ws.path())
            .env("DBENTO_TEST_SSH_HOME", self.home.path())
            .env("HOME", self.home.path())
            .env("DBENTO_STATE_DIR", self.state.path())
            .env("DBENTO_TEST_NO_KEYCHAIN", "1")
            .env("AWS_CONFIG_FILE", self.home.path().join(".aws/config"))
            .env(
                "AWS_SHARED_CREDENTIALS_FILE",
                self.home.path().join(".aws/credentials"),
            )
            .env("AWS_EC2_METADATA_DISABLED", "true")
            .envs(CANARY_SECRET_VARS.map(|v| (v, CANARY_SECRET)))
            .env_remove("SSH_AUTH_SOCK")
            .envs(extra.iter().copied())
            .args(args)
            .write_stdin(stdin)
            .output()
            .unwrap();
        format!(
            "{args:?}\n{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        )
    }

    /// What every command about every connection prints, then the state folder.
    fn everything(&self, port: u16) -> Vec<String> {
        let mut said = vec![
            self.says(&["connections"], "", &[]),
            self.says(&["connections", "--format", "json"], "", &[]),
        ];
        for field in canary_fields(port) {
            let name = field.name.as_str();
            if field.opens {
                said.push(self.says(&["query", name, field.read], "", &[]));
            }
            for slot in [
                &[][..],
                &["--ssh-password"],
                &["--ssh-key-passphrase"],
                &["--proxy-password"],
                &["--ai-password"],
                &["--ssh-password", "--jump", "1"],
                &["--ssh-password", "--jump", "nobody"],
                &["--ssh-password", "--jump", "nobody@h:1"],
            ] {
                for action in ["set", "delete"] {
                    let args = [&["secret", action, name][..], slot].concat();
                    said.push(self.says(&args, "typed\n", &[]));
                }
            }
            said.push(self.says(&["secret", "pin", name, "--yes"], "", &[]));
            if name.starts_with("ssh-") {
                said.push(self.says(&["ssh", "trust", name], "", &[]));
                said.push(self.says(&["ssh", "forget", name], "", &[]));
            }
        }
        said.extend(texts_under(self.state.path()));
        said
    }
}

/// Postgres `c` through the SSH server `ssh` as `user`, with `rest` in its ssh table.
fn tunnelled(ssh: &PlantedSsh, user: &str, rest: &str) -> String {
    format!(
        "dbento = 1\n[connections.c]\nengine = \"postgres\"\nhost = \"db\"\nuser = \"app\"\ndatabase = \"d\"\nsecret = \"none\"\nssh = {{ host = \"127.0.0.1\", port = {}, user = \"{user}\"{rest} }}\n",
        ssh.port()
    )
}

fn assert_quiet(said: &[String]) {
    let leaks: Vec<&String> = said
        .iter()
        .filter(|t| holds_canary(t) || t.contains("planted-question"))
        .collect();
    assert!(leaks.is_empty(), "{leaks:#?}");
}

#[test]
fn no_field_leaks_its_canary() {
    let port = closed_port();
    let toml = canary_toml(port);
    let c = Cli::new(&toml);
    let said = c.everything(port);
    assert!(said[0].contains("(withheld)"), "{}", said[0]);
    assert!(
        (said.iter())
            .any(|t| t.starts_with("[\"query\", \"region\"") && t.contains("could not connect")),
        "the made-up secret reached a dial: {said:#?}"
    );
    let state = c.state.path().display().to_string();
    assert!(
        said.iter().any(|t| t.starts_with(&state)),
        "the pins were read: {said:#?}"
    );
    assert_quiet(&said);
    let now = std::fs::read(c.ws.path().join("dbento.toml")).unwrap();
    assert_eq!(now, toml.as_bytes());
}

/// Following the refusal's advice is all it takes: no hint stores a password for the bad host, and
/// the environment's goes to the corrected one.
#[test]
fn a_corrected_host_connects_with_no_more_ado() {
    let port = closed_port();
    let at = |host: &str| {
        format!(
            "dbento = 1\n[connections.c]\nengine = \"postgres\"\nhost = \"{host}\"\nport = {port}\nuser = \"u\"\ndatabase = \"d\"\ntls = \"off\"\n"
        )
    };
    let c = Cli::new(&at(&format!("u:{CANARY}@127.0.0.1")));
    let query = ["query", "c", "SELECT 1"];
    let bare = c.says(&query, "", &[]);
    let refused = c.says(&query, "", &[("DBENTO_SECRET_C", "typed")]);
    for said in [&bare, &refused] {
        assert!(
            said.contains("`host` looks like it holds a login") && !said.contains("hint:"),
            "{said}"
        );
    }
    std::fs::write(c.ws.path().join("dbento.toml"), at("127.0.0.1")).unwrap();
    let said = c.says(&query, "", &[("DBENTO_SECRET_C", "typed")]);
    assert!(said.contains("cannot open the database"), "{said}");
}

/// What `secret set` stored or `secret pin` recorded now would stay bound to the bad host.
#[test]
fn a_host_that_holds_a_login_takes_no_secret() {
    let body = "engine = \"postgres\"\nuser = \"u\"\ndatabase = \"d\"\n";
    let proxy = |host: &str| {
        format!("proxy = {{ type = \"http\", host = \"{host}\", port = 1, user = \"p\" }}")
    };
    let toml = format!(
        "dbento = 1\n[connections.direct]\n{body}host = \"u:{CANARY}@h\"\n[connections.proxied]\n{body}host = \"h\"\n{}\n[connections.fine]\n{body}host = \"h\"\n",
        proxy(&format!("u:{CANARY}@p"))
    );
    let c = Cli::new(&toml);
    let env = [
        ("DBENTO_SECRET_DIRECT", "typed"),
        ("DBENTO_SECRET_PROXIED", "typed"),
        ("DBENTO_PROXY_PASSWORD_PROXIED", "typed"),
    ];
    for (name, field) in [("direct", "host"), ("proxied", "proxy.host")] {
        for args in [
            &["secret", "set", name][..],
            &["secret", "set", name, "--proxy-password"],
            &["secret", "pin", name, "--yes"],
        ] {
            let said = c.says(args, "typed\n", &env);
            assert!(
                said.contains(&format!(
                    "`{field}` looks like it holds a login. Keep only the address there; a password belongs in the keychain, never in dbento.toml."
                )),
                "{said}"
            );
        }
    }
    let recorded = texts_under(c.state.path());
    assert!(
        !recorded.iter().any(|t| t.contains("DBENTO_")),
        "{recorded:?}"
    );
    let fine = c.says(&["secret", "set", "fine"], "typed\n", &[]);
    assert!(fine.contains("the keychain is unavailable"), "{fine}");
}

// The commands run as blocking children, so the SSH servers need threads of their own.
#[tokio::test(flavor = "multi_thread")]
async fn an_ssh_servers_question_never_reaches_stderr() {
    let ssh = PlantedSsh::start(QUESTION, "right").await;
    let c = Cli::new(&tunnelled(&ssh, &format!("u:{CANARY}"), ""));
    std::fs::write(
        c.state.path().join("ssh_known_hosts"),
        ssh.known_hosts_line("127.0.0.1"),
    )
    .unwrap();
    let said = c.says(&["query", "c", "SELECT 1"], "", &[]);
    assert!(
        said.contains("keyboard-interactive"),
        "the server asked: {said}"
    );
    assert_quiet(&[said]);
}

#[tokio::test(flavor = "multi_thread")]
async fn trusting_a_key_behind_a_flagged_jump_host_names_no_login() {
    let bastion = PlantedSsh::start(QUESTION, "right").await;
    let target = PlantedSsh::start(QUESTION, "right").await;
    let hop = format!("u:{CANARY}@localhost:{}", bastion.port());
    let c = Cli::new(&tunnelled(&target, "u", &format!(", jump = [\"{hop}\"]")));
    let known = c.state.path().join("ssh_known_hosts");
    std::fs::write(&known, bastion.known_hosts_line("localhost")).unwrap();
    let variable = dbento_core::jump_password_env_var("localhost");
    let said = c.says(
        &["ssh", "trust", "c"],
        "y\n",
        &[(&variable, "right"), ("DBENTO_TEST_ASSUME_TTY", "1")],
    );
    assert!(
        said.contains(&format!("(withheld)@localhost:{}", bastion.port())),
        "the route is shown: {said}"
    );
    assert!(said.contains("trusted SHA256:"), "{said}");
    let stored = std::fs::read_to_string(known).unwrap();
    assert!(
        stored.contains(target.known_hosts_line("127.0.0.1").trim()),
        "{stored}"
    );
    assert_quiet(&[said]);
}
