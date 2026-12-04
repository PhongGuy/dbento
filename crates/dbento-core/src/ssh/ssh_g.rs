//! Turns `ssh -G` output into a [`ResolvedSsh`]. A second `-G` run with `-F none` is the
//! baseline: a key whose values match it was left at OpenSSH's default, so only keys that
//! differ count as set by the user's config.

use super::jump::parse_entries;
use super::resolve::{
    DEFAULT_CONNECT_TIMEOUT, DEFAULT_KEYS, IdentityAgent, ResolvedSsh, SshHome, SshHop, expand_key,
    identity_agent,
};
use crate::ConnectionConfig;
use crate::workspace::JumpSpec;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Why `ssh -G` output cannot become a [`ResolvedSsh`] or an [`SshHop`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Refusal {
    /// A construct dbento cannot honour: "ProxyUseFdpass", "HostKeyAlias", "KnownHostsCommand",
    /// "UserKnownHostsFile", "GlobalKnownHostsFile", "RevokedHostKeys",
    /// "CanonicalizeHostname", "ProxyCommand" (where none can run), "ProxyCommand -", "a % token",
    /// "an IdentityAgent token" or "an unsafe value in a ProxyCommand token".
    Unsupported(&'static str),
    /// The output lacks or garbles a needed key; the message names the key.
    Malformed(String),
    /// A `proxyjump` entry `JumpSpec::parse` refuses; the message names the entry.
    Jump(String),
}

/// Keys that change routing or host-key trust, which dbento would silently ignore; any
/// difference from the baseline refuses, in this order. ProxyJump and ProxyCommand are
/// followed instead.
const REFUSED: [(&str, &str); 7] = [
    ("proxyusefdpass", "ProxyUseFdpass"),
    ("hostkeyalias", "HostKeyAlias"),
    ("knownhostscommand", "KnownHostsCommand"),
    ("userknownhostsfile", "UserKnownHostsFile"),
    ("globalknownhostsfile", "GlobalKnownHostsFile"),
    ("revokedhostkeys", "RevokedHostKeys"),
    ("canonicalizehostname", "CanonicalizeHostname"),
];

type Options<'a> = HashMap<&'a str, Vec<&'a str>>;

/// `out` is `ssh -G` for the alias, `baseline` the same call with `-F none`.
pub(super) fn from_ssh_g(
    out: &str,
    baseline: &str,
    conn: &ConnectionConfig,
    ws_dir: &Path,
    home: &SshHome,
    proxies_run: bool,
) -> Result<ResolvedSsh, Refusal> {
    let ssh = conn
        .ssh()
        .ok_or_else(|| Refusal::Malformed("no ssh table".to_owned()))?;
    let (options, base) = (parse(out), parse(baseline));
    let end = Endpoint::read(&options, &base, proxies_run)?;

    // dbento.toml's key replaces the whole list, so ssh's own is then never read.
    let identity_files = match ssh.identity_file() {
        Some(written) => vec![expand_key(written, home, ws_dir)],
        None => end.identity_files(&options, &base, home)?,
    };
    Ok(ResolvedSsh {
        alias: ssh.host().to_owned(),
        host_name: end.host_name.to_owned(),
        port: end.port,
        user: end.user.to_owned(),
        identity_files,
        identity_agent: agent(&options, home)?,
        identities_only: identities_only(&options)?,
        certificate_files: end.certificate_files(&options, home)?,
        auth: ssh.auth(),
        keepalive: ssh.keepalive(),
        connect_timeout: end.connect_timeout,
        jumps: Vec::new(),
        proxy_command: end.proxy_command(ssh.host())?,
    })
}

/// One jump host from its own `-G` output, checked like the target; its keys come from that
/// output alone and `keepalive` from the connection.
pub(super) fn hop_from_ssh_g(
    out: &str,
    baseline: &str,
    alias: &str,
    keepalive: bool,
    home: &SshHome,
    proxies_run: bool,
) -> Result<SshHop, Refusal> {
    let (options, base) = (parse(out), parse(baseline));
    let end = Endpoint::read(&options, &base, proxies_run)?;
    Ok(SshHop {
        alias: alias.to_owned(),
        host_name: end.host_name.to_owned(),
        port: end.port,
        user: end.user.to_owned(),
        identity_files: end.identity_files(&options, &base, home)?,
        identity_agent: agent(&options, home)?,
        identities_only: identities_only(&options)?,
        certificate_files: end.certificate_files(&options, home)?,
        connect_timeout: end.connect_timeout,
        keepalive,
        proxy_command: end.proxy_command(alias)?,
    })
}

/// The `proxyjump` entries `out` printed; empty when the key is absent or equals the baseline.
pub(super) fn jump_entries(out: &str, baseline: &str) -> Result<Vec<JumpSpec>, Refusal> {
    let (options, base) = (parse(out), parse(baseline));
    let Some(line) = options
        .get("proxyjump")
        .filter(|_| options.get("proxyjump") != base.get("proxyjump"))
        .and_then(|values| values.first())
    else {
        return Ok(Vec::new());
    };
    let words: Vec<&str> = line.split(',').collect();
    parse_entries(&words).map_err(Refusal::Jump)
}

/// The fields every resolved host needs, read before the refuse-list diff so a broken ssh
/// (empty or truncated output) reads as broken, not as a refused construct.
struct Endpoint<'a> {
    host_name: &'a str,
    user: &'a str,
    port: u16,
    connect_timeout: Duration,
    /// The `proxycommand` line as ssh printed it, unexpanded; `None` when unset or `none`.
    proxy_command: Option<&'a str>,
}

impl<'a> Endpoint<'a> {
    fn read(
        options: &Options<'a>,
        base: &Options<'_>,
        proxies_run: bool,
    ) -> Result<Endpoint<'a>, Refusal> {
        let host_name = single(options, "hostname")?;
        if host_name.chars().any(char::is_whitespace) {
            return Err(garbled("hostname", host_name));
        }
        let user = single(options, "user")?;
        let port_text = single(options, "port")?;
        let port: u16 = port_text.parse().map_err(|_| garbled("port", port_text))?;
        let timeout = single(options, "connecttimeout")?;
        let connect_timeout = match timeout {
            "none" => DEFAULT_CONNECT_TIMEOUT,
            secs => Duration::from_secs(secs.parse().map_err(|_| garbled("connecttimeout", secs))?),
        };
        let proxy_command = options
            .get("proxycommand")
            .filter(|_| options.get("proxycommand") != base.get("proxycommand"))
            .and_then(|values| values.first().copied())
            .filter(|line| !line.is_empty() && !line.eq_ignore_ascii_case("none"));
        // Where no proxy can run, its host refuses for that alone, so the reason given is the
        // one that matters there and not some detail of a command that would never start.
        if proxy_command.is_some() && !proxies_run {
            return Err(Refusal::Unsupported("ProxyCommand"));
        }
        if let Some((_, construct)) = REFUSED
            .iter()
            .find(|(key, _)| options.get(key) != base.get(key))
        {
            return Err(Refusal::Unsupported(construct));
        }
        // `-` hands ssh's own stdio to the connection, which only an ssh child process has.
        if proxy_command == Some("-") {
            return Err(Refusal::Unsupported("ProxyCommand -"));
        }
        Ok(Endpoint {
            host_name,
            user,
            port,
            connect_timeout,
            proxy_command,
        })
    }

    /// The ProxyCommand with `%h`, `%n` (`alias`), `%p`, `%r` and `%%` substituted. The
    /// command goes to a shell, so a substituted host or user must be a plain word; any other
    /// token refuses. ssh printed the line unexpanded, so it is only substituted, never reparsed.
    fn proxy_command(&self, alias: &str) -> Result<Option<String>, Refusal> {
        let Some(line) = self.proxy_command else {
            return Ok(None);
        };
        let port = self.port.to_string();
        let mut out = String::with_capacity(line.len());
        let mut chars = line.chars();
        while let Some(c) = chars.next() {
            if c != '%' {
                out.push(c);
                continue;
            }
            match chars.next() {
                Some('%') => out.push('%'),
                Some('h') => out.push_str(shell_word(self.host_name)?),
                Some('r') => out.push_str(shell_word(self.user)?),
                Some('n') => out.push_str(alias),
                Some('p') => out.push_str(&port),
                Some(_) | None => return Err(Refusal::Unsupported("a % token")),
            }
        }
        Ok(Some(out))
    }

    /// ssh's identityfile list with its tokens expanded; an unchanged list means OpenSSH's
    /// defaults, which dbento narrows to the keys that exist.
    fn identity_files(
        &self,
        options: &Options<'_>,
        base: &Options<'_>,
        home: &SshHome,
    ) -> Result<Vec<PathBuf>, Refusal> {
        if options.get("identityfile") == base.get("identityfile") {
            return Ok(DEFAULT_KEYS
                .iter()
                .map(|name| home.dir.join(".ssh").join(name))
                .filter(|path| path.is_file())
                .collect());
        }
        self.key_paths(options, "identityfile", home)
    }

    /// Every certificatefile line, expanded like an identityfile line.
    fn certificate_files(
        &self,
        options: &Options<'_>,
        home: &SshHome,
    ) -> Result<Vec<PathBuf>, Refusal> {
        self.key_paths(options, "certificatefile", home)
    }

    fn key_paths(
        &self,
        options: &Options<'_>,
        key: &str,
        home: &SshHome,
    ) -> Result<Vec<PathBuf>, Refusal> {
        let tokens = Tokens {
            home,
            host_name: self.host_name,
            user: self.user,
            port: self.port,
        };
        options
            .get(key)
            .into_iter()
            .flatten()
            .map(|written| tokens.key_path(written))
            .collect()
    }
}

/// The identityagent line as printed; ssh has already expanded its `%` tokens, so none are
/// expanded here.
fn agent(options: &Options<'_>, home: &SshHome) -> Result<IdentityAgent, Refusal> {
    match options
        .get("identityagent")
        .and_then(|values| values.first())
    {
        Some(value) => identity_agent(value, home).map_err(Refusal::Unsupported),
        None => Ok(IdentityAgent::Default),
    }
}

/// identitiesonly as printed; a client too old to print it never had it on.
fn identities_only(options: &Options<'_>) -> Result<bool, Refusal> {
    match options
        .get("identitiesonly")
        .and_then(|values| values.first())
    {
        None | Some(&"no") => Ok(false),
        Some(&"yes") => Ok(true),
        Some(other) => Err(garbled("identitiesonly", other)),
    }
}

/// Each line's first space-separated word as the key, the rest of the line unsplit as one
/// value; a repeated key keeps every value in order.
fn parse(text: &str) -> Options<'_> {
    let mut options = Options::new();
    for line in text.lines().filter(|line| !line.is_empty()) {
        let (key, value) = line.split_once(' ').unwrap_or((line, ""));
        options.entry(key).or_default().push(value);
    }
    options
}

/// The first value of `key`, refusing when it is absent or empty.
fn single<'a>(options: &Options<'a>, key: &str) -> Result<&'a str, Refusal> {
    options
        .get(key)
        .and_then(|values| values.first().copied())
        .filter(|value| !value.is_empty())
        .ok_or_else(|| Refusal::Malformed(format!("ssh -G printed no {key}")))
}

/// `value` when every POSIX shell reads it as one inert word that is not an option.
fn shell_word(value: &str) -> Result<&str, Refusal> {
    let inert = |c: char| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | ':' | '@');
    if value.is_empty() || value.starts_with('-') || !value.chars().all(inert) {
        return Err(Refusal::Unsupported(
            "an unsafe value in a ProxyCommand token",
        ));
    }
    Ok(value)
}

fn garbled(key: &str, value: &str) -> Refusal {
    Refusal::Malformed(format!("ssh -G printed an unreadable {key} `{value}`"))
}

/// The values the `%` tokens of an identityfile line expand to.
struct Tokens<'a> {
    home: &'a SshHome,
    host_name: &'a str,
    user: &'a str,
    port: u16,
}

impl Tokens<'_> {
    /// An identityfile line as a path: `~` and `~/` against the home, the known `%` tokens
    /// expanded, and a relative result joined to the home (ssh -G's working directory).
    /// `~user` and `${VAR}` stay literal.
    fn key_path(&self, written: &str) -> Result<PathBuf, Refusal> {
        let home = &self.home.dir;
        if written == "~" {
            return Ok(home.clone());
        }
        let path = match written.strip_prefix("~/") {
            Some(rest) => home.join(self.expand(rest)?),
            None => PathBuf::from(self.expand(written)?),
        };
        Ok(if path.is_relative() {
            home.join(path)
        } else {
            path
        })
    }

    fn expand(&self, text: &str) -> Result<String, Refusal> {
        let mut out = String::with_capacity(text.len());
        let mut chars = text.chars();
        while let Some(c) = chars.next() {
            if c != '%' {
                out.push(c);
                continue;
            }
            match chars.next() {
                Some('%') => out.push('%'),
                Some('d') => out.push_str(&self.home.dir.to_string_lossy()),
                Some('u') => out.push_str(&self.home.user),
                Some('h') => out.push_str(self.host_name),
                Some('r') => out.push_str(self.user),
                Some('p') => out.push_str(&self.port.to_string()),
                Some(_) | None => return Err(Refusal::Unsupported("a % token")),
            }
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::{Refusal, from_ssh_g, hop_from_ssh_g, jump_entries};
    use crate::{ConnectionConfig, IdentityAgent, SshAuth, SshHome, Workspace};
    use std::path::{Path, PathBuf};
    use std::time::Duration;

    const BASE: &str = "user tester\nhostname jump\nport 22\ncanonicalizehostname false\nidentityfile ~/.ssh/id_rsa\nidentityfile ~/.ssh/id_ed25519\nglobalknownhostsfile /etc/ssh/ssh_known_hosts /etc/ssh/ssh_known_hosts2\nuserknownhostsfile /home/t/.ssh/known_hosts /home/t/.ssh/known_hosts2\nrevokedhostkeys none\nconnecttimeout none\n";

    fn conn(extra: &str) -> ConnectionConfig {
        let text = format!(
            "dbento = 1\n[connections.c]\nengine = \"postgres\"\nhost = \"db\"\ndatabase = \"d\"\nuser = \"u\"\n[connections.c.ssh]\nhost = \"jump\"\n{extra}"
        );
        Workspace::from_text(PathBuf::from("/w"), Path::new("/w/dbento.toml"), &text)
            .unwrap()
            .declared("c")
            .unwrap()
            .clone()
    }

    /// `base` with every `key` line replaced by one line per value; no values removes the key.
    fn set(base: &str, key: &str, values: &[&str]) -> String {
        let mut out: String = base
            .lines()
            .filter(|l| l.split(' ').next() != Some(key))
            .map(|l| format!("{l}\n"))
            .collect();
        for v in values {
            out.push_str(&format!("{key} {v}\n"));
        }
        out
    }

    fn home(keys: &[&str]) -> (tempfile::TempDir, SshHome) {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".ssh")).unwrap();
        for k in keys {
            std::fs::write(dir.path().join(".ssh").join(k), "").unwrap();
        }
        let home = SshHome::new(dir.path(), "tester");
        (dir, home)
    }

    fn moved() -> String {
        set(
            &set(&set(BASE, "hostname", &["10.0.0.5"]), "port", &["2200"]),
            "user",
            &["ops"],
        )
    }

    #[test]
    fn fields_come_from_ssh_g_and_an_unchanged_identity_list_means_the_default_keys() {
        let (d, home) = home(&["id_rsa", "id_ed25519", "unrelated"]);
        let r = from_ssh_g(&moved(), BASE, &conn(""), Path::new("/w"), &home, true).unwrap();
        assert_eq!(r.alias, "jump", "the alias as written");
        assert_eq!(
            r.login(),
            "ops@10.0.0.5:2200",
            "hostname, port and user from ssh -G"
        );
        let ssh = d.path().join(".ssh");
        assert_eq!(
            r.identity_files,
            vec![ssh.join("id_ed25519"), ssh.join("id_rsa")],
            "present default keys in Dbento's order"
        );
        assert_eq!(
            r.connect_timeout,
            Duration::from_secs(15),
            "connecttimeout none is 15 s"
        );
        assert_eq!(
            (r.auth, r.keepalive),
            (None, true),
            "auth and keepalive from dbento.toml"
        );
    }

    #[test]
    fn connect_timeout_and_the_dbento_toml_overlay_apply() {
        let (_d, home) = home(&[]);
        let out = set(
            &set(BASE, "connecttimeout", &["7"]),
            "identityfile",
            &["~/.ssh/%C"],
        );
        let c = conn("auth = \"key\"\nidentity_file = \"keys/id\"\nkeepalive = false\n");
        let r = from_ssh_g(&out, BASE, &c, Path::new("/w"), &home, true).unwrap();
        assert_eq!(
            r.connect_timeout,
            Duration::from_secs(7),
            "ConnectTimeout in seconds"
        );
        assert_eq!(
            r.identity_files,
            vec![Path::new("/w").join("keys/id")],
            "dbento.toml replaces the list, so its %C is never read"
        );
        assert_eq!(
            (r.auth, r.keepalive),
            (Some(SshAuth::Key), false),
            "auth and keepalive as written"
        );
    }

    #[test]
    fn a_trust_or_routing_key_that_differs_from_the_baseline_refuses() {
        let (_d, home) = home(&[]);
        for (key, value, construct) in [
            ("proxyusefdpass", "yes", "ProxyUseFdpass"),
            ("hostkeyalias", "other", "HostKeyAlias"),
            ("knownhostscommand", "/usr/bin/kh %H", "KnownHostsCommand"),
            ("userknownhostsfile", "/dev/null", "UserKnownHostsFile"),
            ("globalknownhostsfile", "/dev/null", "GlobalKnownHostsFile"),
            ("revokedhostkeys", "/etc/ssh/revoked", "RevokedHostKeys"),
            ("canonicalizehostname", "yes", "CanonicalizeHostname"),
        ] {
            let out = set(BASE, key, &[value]);
            let got =
                from_ssh_g(&out, BASE, &conn(""), Path::new("/w"), &home, true).map(|r| r.login());
            assert_eq!(got, Err(Refusal::Unsupported(construct)), "{key}");
        }
    }

    #[test]
    fn a_proxycommand_is_taken_with_its_tokens_expanded() {
        let (_d, home) = home(&[]);
        let out = format!(
            "{}proxycommand aws ssm start-session --target %h --port %p --user %r --alias %n 100%%\n",
            moved()
        );
        let r = from_ssh_g(&out, BASE, &conn(""), Path::new("/w"), &home, true).unwrap();
        assert_eq!(
            r.proxy_command.as_deref(),
            Some(
                "aws ssm start-session --target 10.0.0.5 --port 2200 --user ops --alias jump 100%"
            )
        );
    }

    #[test]
    fn no_proxycommand_line_or_none_means_no_command() {
        let (_d, home) = home(&[]);
        let r = from_ssh_g(BASE, BASE, &conn(""), Path::new("/w"), &home, true).unwrap();
        assert_eq!(r.proxy_command, None, "absent");
        let out = format!("{BASE}proxycommand none\n");
        let r = from_ssh_g(&out, BASE, &conn(""), Path::new("/w"), &home, true).unwrap();
        assert_eq!(r.proxy_command, None, "none switches it off");
    }

    #[test]
    fn proxycommand_dash_which_hands_over_ssh_own_stdio_refuses() {
        let (_d, home) = home(&[]);
        let out = format!("{BASE}proxycommand -\n");
        let got =
            from_ssh_g(&out, BASE, &conn(""), Path::new("/w"), &home, true).map(|r| r.login());
        assert_eq!(got, Err(Refusal::Unsupported("ProxyCommand -")), "target");
        let got = hop_from_ssh_g(&out, BASE, "bastion", true, &home, true).map(|h| h.login());
        assert_eq!(got, Err(Refusal::Unsupported("ProxyCommand -")), "hop");
    }

    #[test]
    fn a_hop_takes_its_own_proxycommand_with_its_alias_as_percent_n() {
        let (_d, home) = home(&[]);
        let out = format!("{}proxycommand nc %h %p %n\n", moved());
        let hop = hop_from_ssh_g(&out, BASE, "bastion", true, &home, true).unwrap();
        assert_eq!(
            hop.proxy_command.as_deref(),
            Some("nc 10.0.0.5 2200 bastion")
        );
        let plain = hop_from_ssh_g(&moved(), BASE, "bastion", true, &home, true).unwrap();
        assert_eq!(plain.proxy_command, None);
    }

    #[test]
    fn a_percent_token_outside_the_proxycommand_set_refuses() {
        let (_d, home) = home(&[]);
        for token in ["%C", "%u", "%d", "%L", "%i", "%k", "%"] {
            let out = format!("{BASE}proxycommand nc {token}\n");
            let got =
                from_ssh_g(&out, BASE, &conn(""), Path::new("/w"), &home, true).map(|r| r.login());
            assert_eq!(got, Err(Refusal::Unsupported("a % token")), "{token}");
        }
    }

    #[test]
    fn an_unsafe_substituted_value_refuses_before_anything_runs() {
        let (_d, home) = home(&[]);
        let unsafe_value = Err(Refusal::Unsupported(
            "an unsafe value in a ProxyCommand token",
        ));
        for user in ["a;b", "a'b", "a\"b", "$x", "-oops", "a`id`", "a|b", "a&b"] {
            let out = format!("{}proxycommand nc -l %r %h\n", set(BASE, "user", &[user]));
            let got =
                from_ssh_g(&out, BASE, &conn(""), Path::new("/w"), &home, true).map(|r| r.login());
            assert_eq!(got, unsafe_value, "user {user}");
        }
        for host in ["a;b", "$(id)", "-x", "a'b"] {
            let out = format!("{}proxycommand nc %h\n", set(BASE, "hostname", &[host]));
            let got =
                from_ssh_g(&out, BASE, &conn(""), Path::new("/w"), &home, true).map(|r| r.login());
            assert_eq!(got, unsafe_value, "host {host}");
        }
        // A value whose token is not in the command is never substituted, so never checked.
        let out = format!("{}proxycommand nc %h %p\n", set(BASE, "user", &["a;b"]));
        assert!(from_ssh_g(&out, BASE, &conn(""), Path::new("/w"), &home, true).is_ok());
        // IPv6, underscores and an at sign are inert in every POSIX shell.
        let out = format!(
            "{}proxycommand nc %h %r\n",
            set(
                &set(BASE, "hostname", &["fe80::1"]),
                "user",
                &["ops_1.x-2@corp"]
            )
        );
        let r = from_ssh_g(&out, BASE, &conn(""), Path::new("/w"), &home, true).unwrap();
        assert_eq!(
            r.proxy_command.as_deref(),
            Some("nc fe80::1 ops_1.x-2@corp")
        );
    }

    #[test]
    fn a_proxyjump_line_is_read_as_jump_entries() {
        let out = format!("{BASE}proxyjump ops@inner:2222,ssh://u@b2:23,[fe80::1]:24\n");
        let got = jump_entries(&out, BASE).unwrap();
        let shown: Vec<String> = got.iter().map(ToString::to_string).collect();
        assert_eq!(
            shown,
            ["ops@inner:2222", "u@b2:23", "[fe80::1]:24"],
            "in order, canonical"
        );
        assert!(
            jump_entries(BASE, BASE).unwrap().is_empty(),
            "absent means direct"
        );
        let bad = jump_entries(&format!("{BASE}proxyjump ::1\n"), BASE);
        assert!(
            matches!(bad, Err(Refusal::Jump(_))),
            "bare IPv6 refuses as a jump entry: {bad:?}"
        );
    }

    #[test]
    fn other_keys_may_differ_from_the_baseline() {
        let (_d, home) = home(&[]);
        let out =
            format!("{BASE}stricthostkeychecking no\nidentitiesonly yes\nsomefutureoption 1\n");
        let r = from_ssh_g(&out, BASE, &conn(""), Path::new("/w"), &home, true);
        assert!(r.is_ok(), "keys outside the refuse list are ignored: {r:?}");
    }

    #[test]
    fn a_changed_identity_list_is_taken_with_its_tokens_expanded() {
        let (d, home) = home(&["id_ed25519"]);
        let out = set(
            &moved(),
            "identityfile",
            &[
                "~/.ssh/jump_key",
                "%d/.ssh/%u_%r_%h_%p",
                "~/.ssh/100%%",
                "~",
                "${HOME}/k",
            ],
        );
        let r = from_ssh_g(&out, BASE, &conn(""), Path::new("/w"), &home, true).unwrap();
        let h = d.path();
        assert_eq!(
            r.identity_files,
            vec![
                h.join(".ssh/jump_key"),
                h.join(".ssh/tester_ops_10.0.0.5_2200"),
                h.join(".ssh/100%"),
                h.to_path_buf(),
                h.join("${HOME}/k")
            ],
            "~, %d, %u, %r, %h, %p and %% expand; ${{VAR}} stays literal; relative joins the home"
        );
    }

    #[test]
    fn an_unknown_percent_token_refuses() {
        let (_d, home) = home(&[]);
        for token in ["%C", "%i", "%L", "%n", "%k", "%"] {
            let file = format!("~/.ssh/key{token}");
            let out = set(BASE, "identityfile", &[file.as_str()]);
            let got =
                from_ssh_g(&out, BASE, &conn(""), Path::new("/w"), &home, true).map(|r| r.login());
            assert_eq!(got, Err(Refusal::Unsupported("a % token")), "{token}");
        }
    }

    #[test]
    fn output_missing_or_garbling_a_needed_key_is_malformed() {
        let (_d, home) = home(&[]);
        for (out, key) in [
            (String::new(), "hostname"),
            (set(BASE, "hostname", &[]), "hostname"),
            (set(BASE, "user", &[]), "user"),
            (set(BASE, "port", &[]), "port"),
            (set(BASE, "port", &["abc"]), "port"),
            (set(BASE, "connecttimeout", &["soon"]), "connecttimeout"),
        ] {
            match from_ssh_g(&out, BASE, &conn(""), Path::new("/w"), &home, true) {
                Err(Refusal::Malformed(m)) => assert!(m.contains(key), "{key}: {m}"),
                other => panic!("{key}: {other:?}"),
            }
        }
    }

    #[test]
    fn without_proxies_a_proxycommand_refuses_before_every_other_refusal_of_its_host() {
        let (_d, home) = home(&[]);
        let proxy = Err(Refusal::Unsupported("ProxyCommand"));
        let cases = [
            ("a % token", format!("{BASE}proxycommand nc %x\n")),
            (
                "an unsafe %h",
                format!("{}proxycommand nc %h\n", set(BASE, "hostname", &["a;b"])),
            ),
            ("ProxyCommand -", format!("{BASE}proxycommand -\n")),
            (
                "an identityfile % token",
                format!(
                    "{}proxycommand nc %h\n",
                    set(BASE, "identityfile", &["~/.ssh/key%C"])
                ),
            ),
            (
                "a refused trust key",
                format!(
                    "{}proxycommand nc %h\n",
                    set(BASE, "hostkeyalias", &["other"])
                ),
            ),
            ("a plain command", format!("{BASE}proxycommand nc %h %p\n")),
        ];
        for (what, out) in &cases {
            let got =
                from_ssh_g(out, BASE, &conn(""), Path::new("/w"), &home, false).map(|r| r.login());
            assert_eq!(got, proxy, "target, {what}");
            let got = hop_from_ssh_g(out, BASE, "bastion", true, &home, false).map(|h| h.login());
            assert_eq!(got, proxy, "hop, {what}");
        }
    }

    #[test]
    fn without_proxies_a_garbled_needed_key_still_reads_as_malformed_first() {
        let (_d, home) = home(&[]);
        let out = format!("{}proxycommand nc %h\n", set(BASE, "port", &["abc"]));
        match from_ssh_g(&out, BASE, &conn(""), Path::new("/w"), &home, false) {
            Err(Refusal::Malformed(m)) => assert!(m.contains("port"), "{m}"),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn without_proxies_a_host_with_no_proxycommand_resolves_as_before() {
        let (_d, home) = home(&[]);
        for out in [BASE.to_owned(), format!("{BASE}proxycommand none\n")] {
            let r = from_ssh_g(&out, BASE, &conn(""), Path::new("/w"), &home, false).unwrap();
            assert_eq!(r.proxy_command, None, "{out}");
        }
        let out = set(BASE, "identityfile", &["~/.ssh/key%C"]);
        let got =
            from_ssh_g(&out, BASE, &conn(""), Path::new("/w"), &home, false).map(|r| r.login());
        assert_eq!(
            got,
            Err(Refusal::Unsupported("a % token")),
            "a token alone still refuses as a token"
        );
    }

    #[test]
    fn identityagent_forms_read_as_ssh_would() {
        let (d, home) = home(&[]);
        let h = d.path();
        let read = |value: &str| {
            let out = format!("{BASE}identityagent {value}\n");
            from_ssh_g(&out, BASE, &conn(""), Path::new("/w"), &home, true)
                .map(|r| r.identity_agent)
        };
        let sock = |p: &str| -> Result<IdentityAgent, Refusal> {
            Ok(IdentityAgent::Socket(PathBuf::from(p)))
        };
        assert_eq!(read("/run/user/1/a.sock"), sock("/run/user/1/a.sock"));
        assert_eq!(
            read("~/agent/a.sock"),
            Ok(IdentityAgent::Socket(h.join("agent/a.sock"))),
            "a raw ~/ is the SSH home"
        );
        assert_eq!(
            read("/run/a-%h.sock"),
            sock("/run/a-%h.sock"),
            "ssh printed %%h as %h; taken verbatim"
        );
        assert_eq!(
            read("rel/a.sock"),
            Ok(IdentityAgent::Socket(h.join("rel/a.sock"))),
            "relative to ssh -G's working directory"
        );
        assert_eq!(
            read(r"\\.\pipe\pageant.me"),
            sock(r"\\.\pipe\pageant.me"),
            "a pipe is never joined to the home"
        );
        assert_eq!(
            read("${XDG_RUNTIME_DIR}/a.sock"),
            Err(Refusal::Unsupported("an IdentityAgent token"))
        );
        assert_eq!(
            read("$bad-name"),
            Err(Refusal::Unsupported("an IdentityAgent token"))
        );
        assert_eq!(
            (read("none"), read("NONE")),
            (Ok(IdentityAgent::Off), Ok(IdentityAgent::Off))
        );
        assert_eq!(read("SSH_AUTH_SOCK"), Ok(IdentityAgent::Default));
        assert_eq!(read("$SSH_AUTH_SOCK"), Ok(IdentityAgent::Default));
        assert_eq!(read("$MYSOCK"), Ok(IdentityAgent::Var("MYSOCK".to_owned())));
        let absent = from_ssh_g(BASE, BASE, &conn(""), Path::new("/w"), &home, true).unwrap();
        assert_eq!(absent.identity_agent, IdentityAgent::Default);
    }

    #[test]
    fn identitiesonly_is_yes_or_no_and_absent_means_no() {
        let (_d, home) = home(&[]);
        let read = |out: String| {
            from_ssh_g(&out, BASE, &conn(""), Path::new("/w"), &home, true)
                .map(|r| r.identities_only)
        };
        assert_eq!(read(format!("{BASE}identitiesonly yes\n")), Ok(true));
        assert_eq!(read(format!("{BASE}identitiesonly no\n")), Ok(false));
        assert_eq!(
            read(BASE.to_owned()),
            Ok(false),
            "a client that predates the key"
        );
        match read(format!("{BASE}identitiesonly maybe\n")) {
            Err(Refusal::Malformed(m)) => assert!(m.contains("identitiesonly"), "{m}"),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn every_certificatefile_line_is_taken_with_its_tokens_expanded() {
        let (d, home) = home(&[]);
        let h = d.path();
        let out = set(
            &moved(),
            "certificatefile",
            &[
                "~/.ssh/c-%h-cert.pub",
                "/x/two-cert.pub",
                "${HOME}/c.pub",
                "rel-cert.pub",
            ],
        );
        let r = from_ssh_g(&out, BASE, &conn(""), Path::new("/w"), &home, true).unwrap();
        assert_eq!(
            r.certificate_files,
            vec![
                h.join(".ssh/c-10.0.0.5-cert.pub"),
                PathBuf::from("/x/two-cert.pub"),
                h.join("${HOME}/c.pub"),
                h.join("rel-cert.pub"),
            ]
        );
        let none = from_ssh_g(BASE, BASE, &conn(""), Path::new("/w"), &home, true).unwrap();
        assert!(none.certificate_files.is_empty());
        let bad = set(BASE, "certificatefile", &["~/c%C"]);
        let got =
            from_ssh_g(&bad, BASE, &conn(""), Path::new("/w"), &home, true).map(|r| r.login());
        assert_eq!(got, Err(Refusal::Unsupported("a % token")));
    }

    #[test]
    fn a_hop_reads_its_own_identity_keys() {
        let (_d, home) = home(&[]);
        let out = format!(
            "{}identityagent none\nidentitiesonly yes\ncertificatefile /c/hop-cert.pub\n",
            moved()
        );
        let hop = hop_from_ssh_g(&out, BASE, "bastion", true, &home, true).unwrap();
        assert_eq!(hop.identity_agent, IdentityAgent::Off);
        assert!(hop.identities_only);
        assert_eq!(
            hop.certificate_files,
            vec![PathBuf::from("/c/hop-cert.pub")]
        );
    }
}
