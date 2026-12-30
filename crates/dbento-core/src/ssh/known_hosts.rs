//! Dbento's known_hosts: its own trusted host keys beside the user's `~/.ssh/known_hosts`,
//! read with strict rules. Only Dbento's file is ever written; the user's is only read.
//!
//! russh's known_hosts helpers are not used: they split on single spaces, skip `@revoked`,
//! compare same-algorithm keys only and give up on the whole file at one bad line.

use super::SshHome;
use crate::ConnectionConfig;
use crate::paths::StatePaths;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use dbento_workspace::{FieldKind, shown, shown_login};
use hmac::{Hmac, KeyInit, Mac};
use russh::keys::{Algorithm, Certificate, HashAlg, PublicKey};
use sha1::Sha1;
use std::fmt;
use std::io::{ErrorKind, Write as _};
use std::path::{Path, PathBuf};

const DEFAULT_PORT: u16 = 22;

/// A server's host key and the host and port it was presented for.
#[non_exhaustive]
#[derive(Clone, PartialEq, Eq)]
pub struct HostKey {
    host: String,
    port: u16,
    // Boxed: an RSA key is large and this rides inside every `ConnectError`.
    key: Box<PublicKey>,
    /// The logins of the jump hosts it was reached through, outermost first.
    via: Vec<String>,
    /// The ProxyCommand that dials the first server of the route it was met on.
    proxy_command: Option<String>,
}

// The host stays real for known_hosts, so only what is printed is masked.
impl fmt::Debug for HostKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HostKey")
            .field("host", &shown(FieldKind::SshHost, &self.host))
            .field("port", &self.port)
            .field("key", &self.key)
            .field("via", &self.via)
            .field("proxy_command", &self.proxy_command)
            .finish()
    }
}

impl HostKey {
    /// `key` as presented for `host`:`port`.
    pub(crate) fn new(host: &str, port: u16, key: PublicKey) -> HostKey {
        HostKey {
            host: host.to_owned(),
            port,
            key: Box::new(key),
            via: Vec::new(),
            proxy_command: None,
        }
    }

    /// The host the key was presented for, as resolved.
    pub fn host(&self) -> &str {
        &self.host
    }

    /// The SSH port the key was presented on.
    pub fn port(&self) -> u16 {
        self.port
    }

    /// The key's SHA-256 fingerprint in OpenSSH's `SHA256:...` form.
    pub fn fingerprint(&self) -> String {
        self.key.fingerprint(HashAlg::Sha256).to_string()
    }

    /// The key's algorithm name, such as `ssh-ed25519`.
    pub fn algorithm(&self) -> String {
        self.key.algorithm().to_string()
    }

    /// A key for `host`:`port` from OpenSSH public key text; `None` when it does not parse.
    #[doc(hidden)]
    pub fn from_openssh(host: &str, port: u16, key: &str) -> Option<HostKey> {
        Some(HostKey {
            host: host.to_owned(),
            port,
            key: Box::new(PublicKey::from_openssh(key).ok()?),
            via: Vec::new(),
            proxy_command: None,
        })
    }

    /// The logins of the jump hosts this key was reached through, outermost first; empty
    /// when the server was dialled directly.
    pub fn via(&self) -> &[String] {
        &self.via
    }

    /// This key as reached through the jump hosts `via`, outermost first.
    #[doc(hidden)]
    #[must_use]
    pub fn with_via(self, via: Vec<String>) -> HostKey {
        HostKey { via, ..self }
    }

    /// The ProxyCommand that dials the first server of the route this key was met on.
    pub fn proxy_command(&self) -> Option<&str> {
        self.proxy_command.as_deref()
    }

    /// This key as met on a route whose first server is dialled through `command`.
    #[doc(hidden)]
    #[must_use]
    pub fn with_proxy_command(self, command: Option<String>) -> HostKey {
        HostKey {
            proxy_command: command,
            ..self
        }
    }

    /// This key with its route as `conn` may show it: a login that may hold a password is
    /// withheld, and with a flagged SSH user so is the command, which may repeat it.
    #[must_use]
    pub(crate) fn shown_for(self, conn: &ConnectionConfig) -> HostKey {
        let mut via: Vec<String> = self.via.iter().map(|login| shown_login(login)).collect();
        let in_command = conn
            .login_fields()
            .iter()
            .any(|field| matches!(field.key(), "ssh.user" | "ssh.jump"));
        let mut command = self.proxy_command;
        if in_command && command.take().is_some() {
            via.insert(0, "a ProxyCommand".to_owned());
        }
        HostKey {
            via,
            proxy_command: command,
            ..self
        }
    }
}

/// What to do about line `line` of the known_hosts `file`, where no command can name its host.
#[doc(hidden)]
pub fn known_hosts_line_fix(file: &Path, line: usize) -> String {
    format!("fix or delete line {line} of {}", file.display())
}

/// Why a presented host key is refused although known_hosts names its host.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostKeyProblem {
    /// The host is known with a different key.
    Changed,
    /// The key is listed under `@revoked`.
    Revoked,
    /// A line for the host, or a `@revoked` line, holds a key that cannot be read.
    Unreadable,
    /// The host certificate's signing CA is listed under `@revoked`.
    RevokedCa,
    /// The host certificate's validity period has ended.
    CertExpired,
    /// The host certificate's validity period has not started yet.
    CertNotYetValid,
    /// The host certificate does not list the host among its principals.
    CertWrongPrincipal,
    /// The certificate presented by the host is a user certificate.
    CertNotHost,
    /// The host certificate carries a critical option Dbento does not know.
    CertUnknownOption,
    /// No `@cert-authority` line for the host holds the CA that signed the certificate.
    CertUntrustedCa,
    /// The host certificate is signed with `ssh-rsa` (SHA-1).
    CertSha1Signature,
}

/// What known_hosts says about a server's host key.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostKeyStatus {
    /// A known_hosts file lists the presented key for this host.
    Trusted,
    /// No file knows this host; the key can be trusted after the user checks it.
    Unknown(HostKey),
    /// The key is refused; `file` and `line` name the line that refuses it and
    /// `fingerprint` is the presented key's.
    Changed {
        /// The host the key was presented for.
        host: String,
        /// The SSH port.
        port: u16,
        /// The presented key's SHA-256 fingerprint.
        fingerprint: String,
        /// The known_hosts file holding the refusing line.
        file: PathBuf,
        /// The refusing line's number, from 1.
        line: usize,
        /// Why the key is refused.
        problem: HostKeyProblem,
    },
}

/// Why [`trust_host_key`] failed.
#[non_exhaustive]
#[derive(Debug, thiserror::Error)]
pub enum TrustHostKeyError {
    /// Dbento's known_hosts could not be read or written.
    #[error("cannot write {}: {message}", path.display())]
    Io {
        /// Dbento's known_hosts file.
        path: PathBuf,
        /// The operating system's reason.
        message: String,
    },
}

/// Why [`forget_host_key`] failed.
#[non_exhaustive]
#[derive(Debug, thiserror::Error)]
pub enum ForgetHostKeyError {
    /// Dbento's known_hosts could not be read or rewritten.
    #[error("cannot rewrite {}: {message}", path.display())]
    Io {
        /// Dbento's known_hosts file.
        path: PathBuf,
        /// The operating system's reason.
        message: String,
    },
}

/// Appends `key` to `paths.ssh_known_hosts` unless that identity already lists it.
pub fn trust_host_key(paths: &StatePaths, key: &HostKey) -> Result<(), TrustHostKeyError> {
    let path = &paths.ssh_known_hosts;
    let io = |e: std::io::Error| TrustHostKeyError::Io {
        path: path.clone(),
        message: e.to_string(),
    };
    let text = read_or_empty(path).map_err(io)?;
    let id = Identity {
        host: &key.host,
        port: key.port,
    };
    let updated = with_trusted(&text, &id, &key.key);
    if updated == text {
        return Ok(());
    }
    replace_file(path, &updated).map_err(io)
}

/// Removes every line of Dbento's file naming `host`:`port`; returns how many.
pub fn forget_host_key(
    paths: &StatePaths,
    host: &str,
    port: u16,
) -> Result<usize, ForgetHostKeyError> {
    let path = &paths.ssh_known_hosts;
    let io = |e: std::io::Error| ForgetHostKeyError::Io {
        path: path.clone(),
        message: e.to_string(),
    };
    let text = read_or_empty(path).map_err(io)?;
    let (left, removed) = without_identity(&text, &Identity { host, port });
    if removed > 0 {
        replace_file(path, &left).map_err(io)?;
    }
    Ok(removed)
}

/// Whether `<home>/.ssh/known_hosts` has an unmarked line naming `host`:`port`; reads only.
pub fn user_known_hosts_lists(home: &SshHome, host: &str, port: u16) -> bool {
    let path = home.dir().join(".ssh").join("known_hosts");
    let Ok(text) = std::fs::read_to_string(path) else {
        return false;
    };
    let id = Identity { host, port };
    lines(&text).any(|line| line.marker.is_none() && line.names(&id))
}

/// The host and port a key is looked up under.
pub(crate) struct Identity<'a> {
    pub(crate) host: &'a str,
    pub(crate) port: u16,
}

impl Identity<'_> {
    /// The known_hosts name: the lower-cased host at port 22, else `[host]:port`.
    pub(crate) fn name(&self) -> String {
        let host = self.host.to_ascii_lowercase();
        if self.port == DEFAULT_PORT {
            host
        } else {
            format!("[{host}]:{}", self.port)
        }
    }
}

/// One known_hosts file's path and text, in lookup order.
pub(crate) struct KnownFile {
    pub(crate) path: PathBuf,
    pub(crate) text: String,
}

/// The outcome of checking a presented key against the known_hosts files.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Verdict {
    Trusted,
    Unknown,
    Refused {
        file: PathBuf,
        line: usize,
        problem: HostKeyProblem,
    },
}

/// Judges `presented` for `id`. A revoked key refuses first, then an unreadable line that
/// could concern this host, then an equal key trusts, then any other known key means changed.
pub(crate) fn check(files: &[KnownFile], id: &Identity<'_>, presented: &PublicKey) -> Verdict {
    let all = || all_lines(files);
    let refused = |file: &Path, line: &Line<'_>, problem| Verdict::Refused {
        file: file.to_path_buf(),
        line: line.number,
        problem,
    };
    let revoked = |line: &Line<'_>| line.marker == Some(Marker::Revoked);
    if let Some((file, line)) =
        all().find(|(_, l)| revoked(l) && l.key().is_some_and(|k| same_key(&k, presented)))
    {
        return refused(file, &line, HostKeyProblem::Revoked);
    }
    if let Some((file, line)) =
        all().find(|(_, l)| (revoked(l) || l.is_entry_for(id)) && l.key().is_none())
    {
        return refused(file, &line, HostKeyProblem::Unreadable);
    }
    let mut changed = None;
    for (file, line) in all().filter(|(_, l)| l.is_entry_for(id)) {
        match line.key() {
            Some(k) if same_key(&k, presented) => return Verdict::Trusted,
            Some(_) | None => {
                changed.get_or_insert_with(|| refused(file, &line, HostKeyProblem::Changed));
            }
        }
    }
    changed.unwrap_or(Verdict::Unknown)
}

/// Whether any `@cert-authority` line in `files` names `id`.
pub(crate) fn cert_authority_matches(files: &[KnownFile], id: &Identity<'_>) -> bool {
    let name = id.name();
    all_lines(files).any(|(_, l)| l.is_ca_for(&name))
}

/// The verdict on a presented host certificate at Unix time `now`; `None` when no
/// `@cert-authority` line names `id`. Never `Verdict::Unknown`.
pub(crate) fn check_certificate(
    files: &[KnownFile],
    id: &Identity<'_>,
    cert: &Certificate,
    now: u64,
) -> Option<Verdict> {
    let verdict = certificate_verdict(files, id, cert, now)?;
    let revoked_ca = matches!(
        verdict,
        Verdict::Refused {
            problem: HostKeyProblem::RevokedCa,
            ..
        }
    );
    if verdict == Verdict::Trusted || revoked_ca {
        return Some(verdict);
    }
    // Any other failure is judged again as its plain key, as OpenSSH does: a plain line may
    // still trust or refuse it, but a key nobody knows keeps the certificate's refusal and so
    // never reaches trust-on-first-use. A revoked CA refuses outright.
    let plain = PublicKey::new(cert.public_key().clone(), "");
    Some(match check(files, id, &plain) {
        Verdict::Unknown => verdict,
        decided @ (Verdict::Trusted | Verdict::Refused { .. }) => decided,
    })
}

/// The certificate's own verdict by the CA lines alone, first failure winning; `None` when
/// no `@cert-authority` line names `id`.
fn certificate_verdict(
    files: &[KnownFile],
    id: &Identity<'_>,
    cert: &Certificate,
    now: u64,
) -> Option<Verdict> {
    let name = id.name();
    let first_ca = all_lines(files).find(|(_, l)| l.is_ca_for(&name))?;
    let at = |(file, line): &(&Path, Line<'_>), problem| Verdict::Refused {
        file: file.to_path_buf(),
        line: line.number,
        problem,
    };
    let (subject, signer) = (cert.public_key(), cert.signature_key());
    let revoked = |l: &Line<'_>| l.marker == Some(Marker::Revoked);
    for found in all_lines(files).filter(|(_, l)| revoked(l)) {
        match found.1.key() {
            Some(k) if k.key_data() == subject => return Some(at(&found, HostKeyProblem::Revoked)),
            Some(k) if k.key_data() == signer => {
                return Some(at(&found, HostKeyProblem::RevokedCa));
            }
            Some(_) | None => {}
        }
    }
    if let Some(found) =
        all_lines(files).find(|(_, l)| (revoked(l) || l.is_ca_for(&name)) && l.key().is_none())
    {
        return Some(at(&found, HostKeyProblem::Unreadable));
    }
    let fingerprint = signer.fingerprint(HashAlg::Sha256);
    let signed_by = |l: &Line<'_>| {
        l.is_ca_for(&name)
            && l.key()
                .is_some_and(|k| k.fingerprint(HashAlg::Sha256) == fingerprint)
    };
    let Some(ca) = all_lines(files)
        .find(|(_, l)| signed_by(l))
        .filter(|_| cert.verify_signature().is_ok())
    else {
        return Some(at(&first_ca, HostKeyProblem::CertUntrustedCa));
    };
    let problem = if sha1_signed(&cert.signature().algorithm()) {
        Some(HostKeyProblem::CertSha1Signature)
    } else if now < cert.valid_after() {
        Some(HostKeyProblem::CertNotYetValid)
    } else if now >= cert.valid_before() {
        Some(HostKeyProblem::CertExpired)
    } else if cert.validate_at(now, [&fingerprint]).is_err() {
        Some(HostKeyProblem::CertUntrustedCa)
    } else if !cert.cert_type().is_host() {
        Some(HostKeyProblem::CertNotHost)
    } else if !cert
        .valid_principals()
        .iter()
        .any(|p| *p == id.host.to_ascii_lowercase())
    {
        Some(HostKeyProblem::CertWrongPrincipal)
    } else if !cert.critical_options().is_empty() {
        Some(HostKeyProblem::CertUnknownOption)
    } else {
        None
    };
    Some(problem.map_or(Verdict::Trusted, |p| at(&ca, p)))
}

/// Whether a CA signature algorithm is `ssh-rsa` (SHA-1).
fn sha1_signed(alg: &Algorithm) -> bool {
    *alg == Algorithm::Rsa { hash: None }
}

/// Whether a `@cert-authority` host field names `name` (the `Identity::name()` form): comma
/// patterns, `*`/`?` globs, ASCII case-insensitive; `|1|` hashed names exact; a matching `!`
/// pattern rules the line out; an unreadable hashed name skips the line.
fn ca_names(hosts: &str, name: &str) -> bool {
    let mut hit = false;
    for pattern in hosts.split(',') {
        let (negated, pattern) = match pattern.strip_prefix('!') {
            Some(rest) => (true, rest),
            None => (false, pattern),
        };
        let matched = match pattern.strip_prefix("|1|") {
            Some(hashed) => match hashed_names(hashed, name) {
                Some(matched) => matched,
                None => return false,
            },
            None => glob(pattern, name),
        };
        if matched && negated {
            return false;
        }
        hit |= matched;
    }
    hit
}

/// OpenSSH's host pattern match: `*` takes any run, `?` one character, ASCII case ignored.
/// Backtracks to the last `*` on a mismatch, so it runs in linear-times-pattern steps.
fn glob(pattern: &str, name: &str) -> bool {
    let (p, n): (Vec<char>, Vec<char>) = (pattern.chars().collect(), name.chars().collect());
    let (mut pi, mut ni) = (0, 0);
    let mut star: Option<(usize, usize)> = None;
    while ni < n.len() {
        match p.get(pi) {
            Some('*') => {
                star = Some((pi, ni));
                pi += 1;
            }
            Some(c) if *c == '?' || c.eq_ignore_ascii_case(&n[ni]) => {
                pi += 1;
                ni += 1;
            }
            Some(_) | None => match star {
                Some((sp, sn)) => {
                    star = Some((sp, sn + 1));
                    pi = sp + 1;
                    ni = sn + 1;
                }
                None => return false,
            },
        }
    }
    p[pi..].iter().all(|c| *c == '*')
}

/// Every entry line of every file, in lookup order, with the file it came from.
fn all_lines(files: &[KnownFile]) -> impl Iterator<Item = (&Path, Line<'_>)> {
    files
        .iter()
        .flat_map(|f| lines(&f.text).map(move |line| (f.path.as_path(), line)))
}

/// The algorithms of the keys known for `id`, in file order without repeats.
pub(crate) fn known_algorithms(files: &[KnownFile], id: &Identity<'_>) -> Vec<Algorithm> {
    let mut found = Vec::new();
    for key in files
        .iter()
        .flat_map(|f| lines(&f.text))
        .filter(|l| l.is_entry_for(id))
        .filter_map(|l| l.key())
    {
        let algorithm = key.algorithm();
        if !found.contains(&algorithm) {
            found.push(algorithm);
        }
    }
    found
}

/// `text` with a line for `id` and `key` appended, unless `id` already lists that key.
pub(crate) fn with_trusted(text: &str, id: &Identity<'_>, key: &PublicKey) -> String {
    let listed = lines(text)
        .filter(|l| l.is_entry_for(id))
        .any(|l| l.key().is_some_and(|k| same_key(&k, key)));
    // The comment is dropped so the line carries only what identifies the key. Encoding a
    // key that was decoded cannot fail in practice; if it did, nothing is appended.
    let bare = PublicKey::new(key.key_data().clone(), "");
    let encoded = match bare.to_openssh() {
        Ok(encoded) if !listed => encoded,
        Ok(_) | Err(_) => return text.to_owned(),
    };
    let mut out = text.to_owned();
    if !out.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    }
    out.push_str(&format!("{} {encoded}\n", id.name()));
    out
}

/// `text` without the unmarked lines naming `id`, and how many were removed. Other lines
/// are kept as written; a `@revoked` line stays, so forgetting never lifts a revocation.
pub(crate) fn without_identity(text: &str, id: &Identity<'_>) -> (String, usize) {
    let mut out = String::with_capacity(text.len());
    let mut removed = 0;
    for raw in text.lines() {
        let gone = parse_line(0, raw).is_some_and(|l| l.marker.is_none() && l.names(id));
        if gone {
            removed += 1;
        } else {
            out.push_str(raw);
            out.push('\n');
        }
    }
    (out, removed)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Marker {
    Revoked,
    CertAuthority,
    Other,
}

/// One entry line, whitespace collapsed: its 1-based number, marker, host field and key text.
struct Line<'a> {
    number: usize,
    marker: Option<Marker>,
    hosts: &'a str,
    key: String,
}

impl Line<'_> {
    /// A plain entry whose host field names `id`; marked lines never vouch for a host.
    fn is_entry_for(&self, id: &Identity<'_>) -> bool {
        self.marker.is_none() && self.names(id)
    }

    /// Whether the host field names `id` exactly. A wildcard pattern never matches, a
    /// negation makes the whole line not match, and an unreadable hashed name skips the line.
    fn names(&self, id: &Identity<'_>) -> bool {
        let name = id.name();
        let mut hit = false;
        for pattern in self.hosts.split(',') {
            if pattern.starts_with('!') {
                return false;
            }
            if let Some(hashed) = pattern.strip_prefix("|1|") {
                match hashed_names(hashed, &name) {
                    Some(true) => hit = true,
                    Some(false) => {}
                    None => return false,
                }
            } else if !pattern.contains(['*', '?']) && pattern.eq_ignore_ascii_case(&name) {
                hit = true;
            }
        }
        hit
    }

    /// A `@cert-authority` line whose host patterns name `name`.
    fn is_ca_for(&self, name: &str) -> bool {
        self.marker == Some(Marker::CertAuthority) && ca_names(self.hosts, name)
    }

    fn key(&self) -> Option<PublicKey> {
        PublicKey::from_openssh(&self.key).ok()
    }
}

/// Whether the `salt|hash` of a `|1|` name is HMAC-SHA1 of `name`; `None` when unreadable.
fn hashed_names(hashed: &str, name: &str) -> Option<bool> {
    let (salt, hash) = hashed.split_once('|')?;
    let salt = STANDARD.decode(salt).ok()?;
    let hash = STANDARD.decode(hash).ok()?;
    let mut mac = <Hmac<Sha1> as KeyInit>::new_from_slice(&salt).ok()?;
    mac.update(name.as_bytes());
    Some(mac.verify_slice(&hash).is_ok())
}

fn same_key(a: &PublicKey, b: &PublicKey) -> bool {
    a.key_data() == b.key_data()
}

/// The entry lines of `text`, numbered from 1, without blanks and comments.
fn lines(text: &str) -> impl Iterator<Item = Line<'_>> {
    text.lines()
        .enumerate()
        .filter_map(|(i, raw)| parse_line(i + 1, raw))
}

fn parse_line(number: usize, raw: &str) -> Option<Line<'_>> {
    let mut words = raw.split_whitespace();
    let mut first = words.next().filter(|w| !w.starts_with('#'))?;
    let marker = match first.strip_prefix('@') {
        Some("revoked") => Some(Marker::Revoked),
        Some("cert-authority") => Some(Marker::CertAuthority),
        Some(_) => Some(Marker::Other),
        None => None,
    };
    if marker.is_some() {
        first = words.next()?;
    }
    Some(Line {
        number,
        marker,
        hosts: first,
        key: words.collect::<Vec<_>>().join(" "),
    })
}

/// The file's text, or empty when it does not exist yet.
fn read_or_empty(path: &Path) -> std::io::Result<String> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(text),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(String::new()),
        Err(e) => Err(e),
    }
}

/// Replaces `path` with `text` through a temporary file in the same folder and a rename,
/// so a reader never sees half a file. The temporary file is created owner-only (0600).
pub(crate) fn replace_file(path: &Path, text: &str) -> std::io::Result<()> {
    let dir = path
        .parent()
        .filter(|d| !d.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    std::fs::create_dir_all(dir)?;
    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
    tmp.write_all(text.as_bytes())?;
    tmp.as_file().sync_all()?;
    tmp.persist(path).map_err(|e| e.error)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use russh::keys::{Algorithm, EcdsaCurve, PublicKey};
    use std::path::PathBuf;

    const A: &str =
        "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIEpl7XIrO05PhGnrhKwH5QLVhB9hgippRySbUyJFSjRd";
    const B: &str =
        "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAILY84+Y52dK/APwNyrey10YmkTK3XSb2Yat+Dg2fiIr5";
    const C: &str = "ecdsa-sha2-nistp256 AAAAE2VjZHNhLXNoYTItbmlzdHAyNTYAAAAIbmlzdHAyNTYAAABBBOmyhsyFCAd8Gt+y7BUI2rA3ox6iEgcB+GL43Ke1tTam6G5RvUIgWAfKTIbKA60M9w+Jd2eFubQ9LNBd4FEfDNw=";
    /// `[db.example]:2222 A` after `ssh-keygen -H`.
    const HASHED_A: &str = "|1|q/klWJPn3OzreVZ88X+6H2po3N0=|IApEin9ZoTzCTXC0cefjE7W3PxI= ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIEpl7XIrO05PhGnrhKwH5QLVhB9hgippRySbUyJFSjRd";
    const ID: Identity<'static> = Identity {
        host: "db.example",
        port: 2222,
    };
    const USER: &str = "/h/.ssh/known_hosts";
    const OWN: &str = "/s/ssh_known_hosts";

    fn key(s: &str) -> PublicKey {
        PublicKey::from_openssh(s).unwrap()
    }

    fn files(user: &str, own: &str) -> Vec<KnownFile> {
        vec![
            KnownFile {
                path: PathBuf::from(USER),
                text: user.to_owned(),
            },
            KnownFile {
                path: PathBuf::from(OWN),
                text: own.to_owned(),
            },
        ]
    }

    fn verdict(user: &str, own: &str, presented: &str) -> Verdict {
        check(&files(user, own), &ID, &key(presented))
    }

    fn refused(file: &str, line: usize, problem: HostKeyProblem) -> Verdict {
        Verdict::Refused {
            file: PathBuf::from(file),
            line,
            problem,
        }
    }

    #[test]
    fn an_identity_names_its_port_unless_it_is_22() {
        assert_eq!(ID.name(), "[db.example]:2222");
        assert_eq!(
            Identity {
                host: "DB.Example",
                port: 22
            }
            .name(),
            "db.example"
        );
        assert_eq!(
            crate::paths::StatePaths::in_dir(std::path::Path::new("/s")).ssh_known_hosts,
            PathBuf::from(OWN)
        );
    }

    #[test]
    fn no_line_for_the_identity_is_unknown() {
        assert_eq!(verdict("", "", A), Verdict::Unknown);
        let others = format!("other.example {A}\n[db.example]:22 {A}\ndb.example {A}\n");
        assert_eq!(verdict(&others, "", A), Verdict::Unknown);
    }

    #[test]
    fn an_equal_key_in_either_file_is_trusted_with_comments_and_whitespace() {
        assert_eq!(
            verdict(&format!("[db.example]:2222 {A} me@laptop\n"), "", A),
            Verdict::Trusted
        );
        let own = format!("# mine\n\n[db.example]:2222\t  {A}\n");
        assert_eq!(verdict("", &own, A), Verdict::Trusted);
        assert_eq!(
            verdict(&format!("old.example,[DB.example]:2222 {A}\n"), "", A),
            Verdict::Trusted
        );
        assert_eq!(verdict(&format!("{HASHED_A}\n"), "", A), Verdict::Trusted);
    }

    #[test]
    fn a_different_key_of_any_algorithm_is_changed_naming_file_and_line() {
        let own = format!("# header\n[db.example]:2222 {B}\n");
        assert_eq!(
            verdict("", &own, A),
            refused(OWN, 2, HostKeyProblem::Changed)
        );
        let user = format!("[db.example]:2222 {C}\n");
        assert_eq!(
            verdict(&user, "", A),
            refused(USER, 1, HostKeyProblem::Changed)
        );
        // A host listing several keys is trusted when the presented one is among them.
        let own = format!("[db.example]:2222 {A}\n");
        assert_eq!(verdict(&user, &own, A), Verdict::Trusted);
    }

    #[test]
    fn a_revoked_key_refuses_whatever_its_host_field_says() {
        let trusted = format!("[db.example]:2222 {A}\n");
        for user in [
            format!("@revoked * {A}\n"),
            format!("@revoked [db.example]:2222 {A}\n"),
            format!("@revoked other.example {A}\n"),
        ] {
            assert_eq!(
                verdict(&user, &trusted, A),
                refused(USER, 1, HostKeyProblem::Revoked),
                "{user}"
            );
        }
        assert_eq!(
            verdict(&format!("@revoked * {B}\n"), &trusted, A),
            Verdict::Trusted
        );
    }

    #[test]
    fn wildcards_negations_and_cert_authorities_never_match() {
        for line in [
            format!("*.example {B}"),
            format!("[db.example]:* {B}"),
            format!("db.examp?e {B}"),
            format!("!other.example,[db.example]:2222 {B}"),
            format!("@cert-authority [db.example]:2222 {B}"),
        ] {
            assert_eq!(
                verdict(&format!("{line}\n"), "", A),
                Verdict::Unknown,
                "{line}"
            );
        }
    }

    #[test]
    fn an_unreadable_line_refuses_only_for_its_identity() {
        let bad = "[db.example]:2222 ssh-ed25519 !!!\n";
        let trusted = format!("[db.example]:2222 {A}\n");
        assert_eq!(
            verdict("", bad, A),
            refused(OWN, 1, HostKeyProblem::Unreadable)
        );
        assert_eq!(
            verdict(&trusted, bad, A),
            refused(OWN, 1, HostKeyProblem::Unreadable)
        );
        let elsewhere = "other.example ssh-ed25519 !!!\n|1|notbase64|x ssh-ed25519 AAAA\n";
        assert_eq!(verdict(elsewhere, &trusted, A), Verdict::Trusted);
        assert_eq!(
            verdict("@revoked * ssh-ed25519 !!!\n", &trusted, A),
            refused(USER, 1, HostKeyProblem::Unreadable)
        );
    }

    #[test]
    fn known_algorithms_follow_the_files_for_the_identity_only() {
        let user = format!("[db.example]:2222 {C}\nother.example {B}\n");
        let own = format!("[db.example]:2222 {A}\n[db.example]:2222 {B}\n");
        assert_eq!(
            known_algorithms(&files(&user, &own), &ID),
            vec![
                Algorithm::Ecdsa {
                    curve: EcdsaCurve::NistP256
                },
                Algorithm::Ed25519
            ]
        );
    }

    #[test]
    fn trusting_appends_once_and_forgetting_removes_the_identity_only() {
        let text = with_trusted("# kept\nother.example ssh-ed25519 x", &ID, &key(A));
        assert_eq!(
            text,
            format!("# kept\nother.example ssh-ed25519 x\n[db.example]:2222 {A}\n")
        );
        assert_eq!(with_trusted(&text, &ID, &key(A)), text);
        let (left, removed) = without_identity(&format!("{text}{HASHED_A}\n"), &ID);
        assert_eq!(removed, 2);
        assert_eq!(left, "# kept\nother.example ssh-ed25519 x\n");
    }

    use russh::keys::ssh_key::certificate::{Builder, CertType};
    use russh::keys::ssh_key::private::Ed25519Keypair;
    use russh::keys::{Certificate, HashAlg, PrivateKey};

    const T0: u64 = 946_684_800; // 2000-01-01 00:00:00 UTC
    const T1: u64 = 946_771_200; // 2000-01-02 00:00:00 UTC
    const NOW: u64 = 946_700_000;

    /// A deterministic Ed25519 key from one seed byte.
    fn seeded(n: u8) -> PrivateKey {
        PrivateKey::from(Ed25519Keypair::from_seed(&[n; 32]))
    }

    fn openssh(k: &PrivateKey) -> String {
        k.public_key().to_openssh().unwrap()
    }

    fn ca_line(hosts: &str, ca: &PrivateKey) -> String {
        format!("@cert-authority {hosts} {}\n", openssh(ca))
    }

    /// A certificate for `subject`, valid T0..T1, signed by `ca`; no principals means none listed.
    fn cert(
        subject: &PrivateKey,
        ca: &PrivateKey,
        kind: CertType,
        principals: &[&str],
        critical: Option<(&str, &str)>,
    ) -> Certificate {
        let key = subject.public_key().key_data().clone();
        let mut b = Builder::new(vec![7; 32], key, T0, T1).unwrap();
        b.cert_type(kind).unwrap();
        b.key_id("t").unwrap();
        if principals.is_empty() {
            b.all_principals_valid().unwrap();
        }
        for p in principals {
            b.valid_principal(*p).unwrap();
        }
        if let Some((name, data)) = critical {
            b.critical_option(name, data).unwrap();
        }
        b.sign(ca).unwrap()
    }

    fn cert_verdict(user: &str, c: &Certificate, now: u64) -> Option<Verdict> {
        check_certificate(&files(user, ""), &ID, c, now)
    }

    #[test]
    fn ca_patterns_glob_negate_and_hash_like_openssh() {
        let hashed = "|1|q/klWJPn3OzreVZ88X+6H2po3N0=|IApEin9ZoTzCTXC0cefjE7W3PxI=";
        for (hosts, name, hit) in [
            ("*", "db.example", true),
            ("*.example", "db.example", true),
            ("*.EXAMPLE", "db.example", true),
            ("*.example", "[db.example]:2222", false),
            ("[db.example]:*", "[db.example]:2222", true),
            ("db.examp?e", "db.example", true),
            ("other,db.ex?mple", "db.example", true),
            ("other", "db.example", false),
            ("*,!db.example", "db.example", false),
            ("!other,*.example", "db.example", true),
            (hashed, "[db.example]:2222", true),
            (hashed, "db.example", false),
            ("|1|notbase64|x,*", "db.example", false),
        ] {
            assert_eq!(ca_names(hosts, name), hit, "{hosts} vs {name}");
        }
    }

    #[test]
    fn a_valid_certificate_from_a_matching_ca_line_is_trusted() {
        let (host, ca) = (seeded(1), seeded(9));
        let c = cert(&host, &ca, CertType::Host, &["db.example"], None);
        let lines = format!("# fleet\n{}", ca_line("*.other,[db.example]:*", &ca));
        assert_eq!(cert_verdict(&lines, &c, NOW), Some(Verdict::Trusted));
        assert!(cert_authority_matches(&files(&lines, ""), &ID));
        let elsewhere = ca_line("*.other", &ca);
        assert_eq!(cert_verdict(&elsewhere, &c, NOW), None);
        assert!(!cert_authority_matches(&files(&elsewhere, ""), &ID));
        let plain = format!("[db.example]:2222 {}\n", openssh(&ca));
        assert!(
            !cert_authority_matches(&files(&plain, ""), &ID),
            "a plain line is no CA line"
        );
    }

    #[test]
    fn each_broken_certificate_names_its_problem_and_its_ca_line() {
        let (host, ca, rogue) = (seeded(1), seeded(9), seeded(8));
        // Line 1 is another fleet's CA for the same host; line 2 signed the certificates.
        let lines = format!(
            "{}{}",
            ca_line("*", &rogue),
            ca_line("[db.example]:2222", &ca)
        );
        let good = cert(&host, &ca, CertType::Host, &["db.example"], None);
        let at = |line, problem| Some(refused(USER, line, problem));
        let cases = [
            (
                "expired",
                good.clone(),
                T1,
                at(2, HostKeyProblem::CertExpired),
            ),
            (
                "early",
                good.clone(),
                T0 - 1,
                at(2, HostKeyProblem::CertNotYetValid),
            ),
            (
                "principal",
                cert(&host, &ca, CertType::Host, &["other.example"], None),
                NOW,
                at(2, HostKeyProblem::CertWrongPrincipal),
            ),
            (
                "wildcard principal",
                cert(&host, &ca, CertType::Host, &["*.example"], None),
                NOW,
                at(2, HostKeyProblem::CertWrongPrincipal),
            ),
            (
                "no principals",
                cert(&host, &ca, CertType::Host, &[], None),
                NOW,
                at(2, HostKeyProblem::CertWrongPrincipal),
            ),
            (
                "user type",
                cert(&host, &ca, CertType::User, &["db.example"], None),
                NOW,
                at(2, HostKeyProblem::CertNotHost),
            ),
            (
                "critical option",
                cert(
                    &host,
                    &ca,
                    CertType::Host,
                    &["db.example"],
                    Some(("force-command", "x")),
                ),
                NOW,
                at(2, HostKeyProblem::CertUnknownOption),
            ),
            (
                "unlisted CA",
                cert(&host, &seeded(7), CertType::Host, &["db.example"], None),
                NOW,
                at(1, HostKeyProblem::CertUntrustedCa),
            ),
        ];
        for (what, c, now, want) in cases {
            assert_eq!(cert_verdict(&lines, &c, now), want, "{what}");
        }
    }

    #[test]
    fn revoking_the_certified_key_or_its_ca_refuses_first() {
        let (host, ca) = (seeded(1), seeded(9));
        let c = cert(&host, &ca, CertType::Host, &["db.example"], None);
        let ok = ca_line("*", &ca);
        let key_revoked = format!("{ok}@revoked * {}\n", openssh(&host));
        assert_eq!(
            cert_verdict(&key_revoked, &c, NOW),
            Some(refused(USER, 2, HostKeyProblem::Revoked))
        );
        let ca_revoked = format!("{ok}@revoked * {}\n", openssh(&ca));
        assert_eq!(
            cert_verdict(&ca_revoked, &c, NOW),
            Some(refused(USER, 2, HostKeyProblem::RevokedCa))
        );
    }

    #[test]
    fn a_failed_certificate_falls_back_to_plain_lines_and_never_to_unknown() {
        let (host, ca) = (seeded(1), seeded(9));
        let c = cert(&host, &ca, CertType::Host, &["db.example"], None);
        let ok = ca_line("*", &ca);
        let plain = format!("[db.example]:2222 {}\n", openssh(&host));
        let other = format!("[db.example]:2222 {}\n", openssh(&seeded(2)));
        assert_eq!(
            check_certificate(&files(&ok, &plain), &ID, &c, T1),
            Some(Verdict::Trusted)
        );
        assert_eq!(
            check_certificate(&files(&ok, &other), &ID, &c, T1),
            Some(refused(OWN, 1, HostKeyProblem::Changed))
        );
        assert_eq!(
            check_certificate(&files(&ok, ""), &ID, &c, T1),
            Some(refused(USER, 1, HostKeyProblem::CertExpired))
        );
    }

    #[test]
    fn an_unreadable_matching_ca_line_refuses_a_certificate_only() {
        let (host, ca) = (seeded(1), seeded(9));
        let c = cert(&host, &ca, CertType::Host, &["db.example"], None);
        let lines = format!(
            "{}@cert-authority [db.example]:2222 ssh-ed25519 !!!\n",
            ca_line("*", &ca)
        );
        assert_eq!(
            cert_verdict(&lines, &c, NOW),
            Some(refused(USER, 2, HostKeyProblem::Unreadable))
        );
        assert_eq!(
            check(&files(&lines, ""), &ID, host.public_key()),
            Verdict::Unknown
        );
        let elsewhere = format!(
            "{}@cert-authority other.example ssh-ed25519 !!!\n",
            ca_line("*", &ca)
        );
        assert_eq!(cert_verdict(&elsewhere, &c, NOW), Some(Verdict::Trusted));
    }

    #[test]
    fn only_a_plain_ssh_rsa_signature_counts_as_sha1() {
        assert!(sha1_signed(&Algorithm::Rsa { hash: None }));
        assert!(!sha1_signed(&Algorithm::Rsa {
            hash: Some(HashAlg::Sha256)
        }));
        assert!(!sha1_signed(&Algorithm::Rsa {
            hash: Some(HashAlg::Sha512)
        }));
        assert!(!sha1_signed(&Algorithm::Ed25519));
    }

    #[test]
    fn a_revoked_ca_refuses_even_when_a_plain_line_trusts_the_key() {
        let (host, ca) = (seeded(1), seeded(9));
        let c = cert(&host, &ca, CertType::Host, &["db.example"], None);
        let lines = format!("{}@revoked * {}\n", ca_line("*", &ca), openssh(&ca));
        let plain = format!("[db.example]:2222 {}\n", openssh(&host));
        assert_eq!(
            check_certificate(&files(&lines, &plain), &ID, &c, NOW),
            Some(refused(USER, 2, HostKeyProblem::RevokedCa))
        );
    }

    #[test]
    fn a_ca_listed_only_for_another_host_is_untrusted() {
        let (host, ca, rogue) = (seeded(1), seeded(9), seeded(8));
        let c = cert(&host, &ca, CertType::Host, &["db.example"], None);
        let lines = format!(
            "{}{}",
            ca_line("[db.example]:2222", &rogue),
            ca_line("other.example", &ca)
        );
        assert_eq!(
            cert_verdict(&lines, &c, NOW),
            Some(refused(USER, 1, HostKeyProblem::CertUntrustedCa))
        );
    }

    /// Made with `ssh-keygen -s ca -t ssh-rsa -h -n db.example -V 20000101000000Z:20000102000000Z`.
    const SHA1_CA: &str = "ssh-rsa AAAAB3NzaC1yc2EAAAADAQABAAABAQDEfjpma+8PXAYx0UIZzSExOjgoBsG90DNhxSj/Xi1a2ZJUOM0JgDVpqo5+QK4gcp4WiQA2C11VeB8MgfU3SCTuHowHlkAOH11ZzPubl+IOfXMs3b6wa2nRPDbAIzufjGsVJpxDQqerJxWAZwIyWMZoDnB6av9+SvNk11JW4pko0SQ6DZeUe4XCDyj4Tipv4D1U9RCEfnawOGXQr7I1TdqKcfVLpeftTAfmPZSRebfroz25RhRAUxOrDAtKKa3ANVNGeuj1hXIfBUIlobsTleh4QY0VTQNczN/KdxnWzfHP2ngZk7zKgyBU/F1itYq5LBFycQA69VuBSdQ3oEP1ck6R";
    const SHA1_CERT: &str = "ssh-ed25519-cert-v01@openssh.com AAAAIHNzaC1lZDI1NTE5LWNlcnQtdjAxQG9wZW5zc2guY29tAAAAIG2psiypacoAiYa3fe0OrPxxlBIWTjSIXdQOimsqMzdoAAAAIGlUGVSzI51JsQGYYZW+wyIrmCEkxjwnzZYMblJl1QvEAAAAAAAAAAAAAAACAAAABHNoYTEAAAAOAAAACmRiLmV4YW1wbGUAAAAAOG1DgAAAAAA4bpUAAAAAAAAAAAAAAAAAAAABFwAAAAdzc2gtcnNhAAAAAwEAAQAAAQEAxH46ZmvvD1wGMdFCGc0hMTo4KAbBvdAzYcUo/14tWtmSVDjNCYA1aaqOfkCuIHKeFokANgtdVXgfDIH1N0gk7h6MB5ZADh9dWcz7m5fiDn1zLN2+sGtp0Tw2wCM7n4xrFSacQ0KnqycVgGcCMljGaA5wemr/fkrzZNdSVuKZKNEkOg2XlHuFwg8o+E4qb+A9VPUQhH52sDhl0K+yNU3ainH1S6Xn7UwH5j2UkXm366M9uUYUQFMTqwwLSimtwDVTRnro9YVyHwVCJaG7E5XoeEGNFU0DXMzfyncZ1s3xz9p4GZO8yoMgVPxdYrWKuSwRcnEAOvVbgUnUN6BD9XJOkQAAAQ8AAAAHc3NoLXJzYQAAAQBB8co5LwzgGrJGI/HEWsvpkm4UzXi7doY46P7Z067pf07Ik8ehQFxvFdH+oAhtuo9UG8AoG1yib4If4kLqsWGeY0uuYu6UPI8OJ1UrWefa+ysTDpSYHi+ygOj2P00faErPnK4tcUSyzod2wpl5/vP/iR2vb6szwFMP/GY6euwpBBh6yF/YUtXeuOcAFf6qDvSR69N/x7mkLq+z2E+r4zDORFfgmTiRUSxr2twhfOWEAyCh2rBa8zRDhFHuRvfbkkLMqV6TYrAa9TJFmuKcMXm+O+9LJwKDQzV5cTPGhUq5mLmbd08GmyrhBgJORz9MN0mRabHygfuWGW40UP/Ku0J/ host.pub";

    #[test]
    fn an_ssh_rsa_signed_certificate_is_refused_as_sha1() {
        let c = Certificate::from_openssh(SHA1_CERT).unwrap();
        let lines = format!("@cert-authority [db.example]:2222 {SHA1_CA}\n");
        assert_eq!(
            cert_verdict(&lines, &c, NOW),
            Some(refused(USER, 1, HostKeyProblem::CertSha1Signature))
        );
    }

    #[test]
    fn a_host_key_carries_the_proxy_command_of_its_route() {
        let key = HostKey::from_openssh(
            "10.0.0.5",
            22,
            "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAILY84+Y52dK/APwNyrey10YmkTK3XSb2Yat+Dg2fiIr5",
        )
        .unwrap();
        assert_eq!(key.proxy_command(), None);
        let key = key.with_proxy_command(Some("nc 10.0.0.5 22".to_owned()));
        assert_eq!(key.proxy_command(), Some("nc 10.0.0.5 22"));
        assert!(key.via().is_empty(), "the command is not a jump host");
    }

    #[test]
    fn a_flagged_ssh_user_hides_the_command_and_no_other_field_does() {
        let shown = |user: &str, ssh_user: &str| {
            let text = format!(
                "dbento = 1\n[connections.c]\nengine = \"postgres\"\nhost = \"h\"\ndatabase = \"d\"\nuser = \"{user}\"\nssh = {{ host = \"b\", user = \"{ssh_user}\" }}\n"
            );
            let ws = crate::Workspace::from_text(
                PathBuf::from("/w"),
                Path::new("/w/dbento.toml"),
                &text,
            )
            .unwrap();
            let key = HostKey::from_openssh("b", 22, A)
                .unwrap()
                .with_via(vec!["o:hunter2@one:22".to_owned()])
                .with_proxy_command(Some("nc -u o:hunter2".to_owned()));
            key.shown_for(ws.declared("c").unwrap())
        };
        let ssh = shown("u", "o:hunter2");
        assert_eq!(ssh.via(), ["a ProxyCommand", "(withheld)@one:22"]);
        assert_eq!(ssh.proxy_command(), None);
        assert!(!format!("{ssh:?}").contains("hunter2"), "{ssh:?}");
        let database = shown("u:hunter2", "o");
        assert_eq!(database.via(), ["(withheld)@one:22"]);
        assert_eq!(database.proxy_command(), Some("nc -u o:hunter2"));
    }
}
