//! An sshd bastion and a Postgres server on one user-defined network, for tunnel tests. The
//! sshd image is built locally from Alpine, with its host and client keys generated at build
//! time and read out of the container, so no private key is ever committed.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU16, AtomicU64, Ordering};

use testcontainers_modules::postgres::Postgres;
use testcontainers_modules::testcontainers::bollard::models::{HostConfig, PortBinding};
use testcontainers_modules::testcontainers::bollard::query_parameters::InspectContainerOptions;
use testcontainers_modules::testcontainers::core::{BuildImageOptions, ContainerPort, ExecCommand};
use testcontainers_modules::testcontainers::runners::{AsyncBuilder, AsyncRunner};
use testcontainers_modules::testcontainers::{
    ContainerAsync, ContainerRequest, GenericBuildableImage, GenericImage, Image, ImageExt,
};
use tokio::io::AsyncBufReadExt as _;

use super::{
    ATTEMPT_LABEL, NEXT_ATTEMPT, PgDb, engine, network_alias, remove_labelled, retry_start,
    server_tls, start, start_hint, tls_script, wait_ready,
};

/// Password login, forwarding allowed.
pub const SSH_USER: &str = "tunnel";
/// Password login, forwarding refused.
pub const SSH_NOFWD_USER: &str = "nofwd";
/// The password of both password users.
pub const SSH_PASSWORD: &str = "tunnel-pw";
/// Public-key login only.
pub const SSH_KEY_USER: &str = "keyed";
/// The passphrase of the `ed25519_enc` client key.
pub const SSH_KEY_PASSPHRASE: &str = "fixture-phrase";
/// Public-key login with a user certificate only (no authorized_keys).
pub const SSH_CERT_USER: &str = "certified";

/// The host certificate the bastion presents to a client that asks for one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostCert {
    Valid,
    WrongPrincipal,
    Expired,
    NotYetValid,
    UserType,
    Sha1,
}

impl HostCert {
    /// "host-valid", "host-wrong-principal", "host-expired", "host-future", "host-user", "host-sha1":
    /// the certificate's key id and its file `/etc/ssh/<key_id>.pub` in the image.
    pub fn key_id(self) -> &'static str {
        match self {
            Self::Valid => "host-valid",
            Self::WrongPrincipal => "host-wrong-principal",
            Self::Expired => "host-expired",
            Self::NotYetValid => "host-future",
            Self::UserType => "host-user",
            Self::Sha1 => "host-sha1",
        }
    }
}

const IMAGE: &str = "dbento-sshd";

/// The base both sshd Dockerfiles build `FROM`; listed in images.txt so CI pre-pulls it.
/// The Dockerfile literals cannot interpolate it, so a test keeps them in step.
pub const SSHD_BASE: &str = "docker.io/library/alpine:3.24";

const DOCKERFILE: &str = r#"FROM docker.io/library/alpine:3.24
RUN apk add --no-cache openssh-server openssh-keygen socat \
 && ssh-keygen -q -t ed25519 -N '' -C '' -f /etc/ssh/ssh_host_ed25519_key \
 && mkdir /fixture \
 && ssh-keygen -q -t ed25519 -N '' -C '' -f /fixture/ed25519 \
 && ssh-keygen -q -t ed25519 -N fixture-phrase -C '' -f /fixture/ed25519_enc \
 && ssh-keygen -q -t rsa -b 3072 -N '' -C '' -f /fixture/rsa \
 && for n in 1 2 3; do ssh-keygen -q -t ed25519 -N '' -C '' -f /fixture/stranger$n; done \
 && adduser -D tunnel && adduser -D nofwd && adduser -D keyed \
 && printf 'tunnel:tunnel-pw\nnofwd:tunnel-pw\n' | chpasswd \
 && sed -i 's/^keyed:!:/keyed:*:/' /etc/shadow \
 && mkdir -m 700 /home/keyed/.ssh \
 && cat /fixture/ed25519.pub /fixture/ed25519_enc.pub /fixture/rsa.pub > /home/keyed/.ssh/authorized_keys \
 && chmod 600 /home/keyed/.ssh/authorized_keys \
 && chown -R keyed:keyed /home/keyed/.ssh
RUN adduser -D certified && sed -i 's/^certified:!:/certified:*:/' /etc/shadow \
 && cd /fixture \
 && ssh-keygen -q -t ed25519 -N '' -C '' -f host_ca \
 && ssh-keygen -q -t rsa -b 3072 -N '' -C '' -f host_ca_rsa \
 && ssh-keygen -q -t ed25519 -N '' -C '' -f user_ca \
 && cp user_ca.pub /etc/ssh/user_ca.pub \
 && for n in cert_ok cert_expired cert_future cert_wrong cert_host; do ssh-keygen -q -t ed25519 -N '' -C '' -f $n; done \
 && ssh-keygen -q -t rsa -b 3072 -N '' -C '' -f cert_rsa \
 && ssh-keygen -q -s user_ca -I user-ok -n certified -V always:forever cert_ok.pub \
 && ssh-keygen -q -s user_ca -I user-expired -n certified -V 20000101000000Z:20000102000000Z cert_expired.pub \
 && ssh-keygen -q -s user_ca -I user-future -n certified -V 21000101000000Z:21000102000000Z cert_future.pub \
 && ssh-keygen -q -s user_ca -I user-wrong -n someone-else -V always:forever cert_wrong.pub \
 && ssh-keygen -q -s user_ca -I user-host -h -n certified -V always:forever cert_host.pub \
 && ssh-keygen -q -s user_ca -I user-rsa -n certified -V always:forever cert_rsa.pub \
 && cd /etc/ssh && K=ssh_host_ed25519_key \
 && ssh-keygen -q -s /fixture/host_ca -I host-valid -h -n 127.0.0.1 -V always:forever $K.pub && mv $K-cert.pub host-valid.pub \
 && ssh-keygen -q -s /fixture/host_ca -I host-wrong-principal -h -n elsewhere.example -V always:forever $K.pub && mv $K-cert.pub host-wrong-principal.pub \
 && ssh-keygen -q -s /fixture/host_ca -I host-expired -h -n 127.0.0.1 -V 20000101000000Z:20000102000000Z $K.pub && mv $K-cert.pub host-expired.pub \
 && ssh-keygen -q -s /fixture/host_ca -I host-future -h -n 127.0.0.1 -V 21000101000000Z:21000102000000Z $K.pub && mv $K-cert.pub host-future.pub \
 && ssh-keygen -q -s /fixture/host_ca -I host-user -n 127.0.0.1 -V always:forever $K.pub && mv $K-cert.pub host-user.pub \
 && ssh-keygen -q -s /fixture/host_ca_rsa -t ssh-rsa -I host-sha1 -h -n 127.0.0.1 -V always:forever $K.pub && mv $K-cert.pub host-sha1.pub
COPY sshd_config /etc/ssh/sshd_config
CMD ["/usr/sbin/sshd", "-D", "-e"]
"#;

// `adduser -D` leaves `keyed` locked, which the shadow edit above undoes so key logins work.
const SSHD_CONFIG: &str = "Port 22
HostKey /etc/ssh/ssh_host_ed25519_key
PermitRootLogin no
PasswordAuthentication yes
KbdInteractiveAuthentication no
PubkeyAuthentication yes
AllowTcpForwarding yes
AllowAgentForwarding no
X11Forwarding no
MaxAuthTries 3
TrustedUserCAKeys /etc/ssh/user_ca.pub
Match User keyed
    PasswordAuthentication no
Match User nofwd
    AllowTcpForwarding no
Match User certified
    PasswordAuthentication no
";

const CLIENT_KEYS: [&str; 6] = [
    "ed25519",
    "ed25519_enc",
    "rsa",
    "stranger1",
    "stranger2",
    "stranger3",
];

/// Client keys signed by the user CA; each also has `<name>-cert.pub`.
const CERT_KEYS: [&str; 6] = [
    "cert_ok",
    "cert_expired",
    "cert_future",
    "cert_wrong",
    "cert_host",
    "cert_rsa",
];

static NEXT_NET: AtomicU64 = AtomicU64::new(0);
/// The next bastion port a socat relay listens on, unique across this process's fixtures.
static NEXT_FORWARD: AtomicU16 = AtomicU16::new(15000);

/// An sshd container and a Postgres container on one user-defined network. Ports are
/// published on 127.0.0.1 only. Drop inside a tokio runtime.
pub struct SshNet {
    // Declared first so the bastion goes before the database it fronts.
    sshd: ContainerAsync<GenericImage>,
    pg: PgDb,
    keys: tempfile::TempDir,
    ssh_port: u16,
    host_key: String,
    fingerprint: String,
    db_host: String,
    ca_pem: String,
    network: String,
    host_ca: String,
    host_ca_rsa: String,
}

impl SshNet {
    /// The user-defined network both containers join; engine containers join it too.
    pub fn network(&self) -> &str {
        &self.network
    }
    /// sshd's port 22, as published on 127.0.0.1.
    pub fn ssh_port(&self) -> u16 {
        self.ssh_port
    }
    /// The host key as `ssh-ed25519 AAAA...`, without a comment.
    pub fn host_key(&self) -> &str {
        &self.host_key
    }
    /// The host key's `SHA256:...` fingerprint, as `ssh-keygen -l` prints it.
    pub fn fingerprint(&self) -> &str {
        &self.fingerprint
    }
    /// Postgres's name as the bastion reaches it on the shared network.
    pub fn db_host(&self) -> &str {
        &self.db_host
    }
    /// Postgres's port as the bastion reaches it.
    pub fn db_port(&self) -> u16 {
        5432
    }
    /// The same server, from the host.
    pub fn pg(&self) -> &PgDb {
        &self.pg
    }
    /// The CA that signed Postgres's certificate.
    pub fn ca_pem(&self) -> &str {
        &self.ca_pem
    }
    /// "ed25519", "ed25519_enc" ([`SSH_KEY_PASSPHRASE`]), "rsa" (authorized for
    /// [`SSH_KEY_USER`]), "stranger1".."stranger3" (not authorized), and the user-CA signed
    /// "cert_ok", "cert_expired", "cert_future", "cert_wrong", "cert_host", "cert_rsa" for
    /// [`SSH_CERT_USER`]; `<name>.pub` sits beside each.
    pub fn client_key(&self, name: &str) -> PathBuf {
        self.keys.path().join(name)
    }
    /// The user certificate `<client_key(name)>-cert.pub` of a `cert_*` key.
    pub fn client_cert(&self, name: &str) -> PathBuf {
        self.keys.path().join(format!("{name}-cert.pub"))
    }
    /// The Ed25519 host CA as `ssh-ed25519 AAAA...`; it signs every [`HostCert`] but
    /// [`HostCert::Sha1`], and every inner sshd's certificate.
    pub fn host_ca(&self) -> &str {
        &self.host_ca
    }
    /// The RSA host CA as `ssh-rsa AAAA...`, which signs [`HostCert::Sha1`] with ssh-rsa.
    pub fn host_ca_rsa(&self) -> &str {
        &self.host_ca_rsa
    }

    /// The `HostIp` of every port either container publishes.
    pub async fn published_ips(&self) -> Vec<String> {
        let mut ips = published_ips(self.sshd.id()).await;
        if let Some(id) = self.pg.container_id() {
            ips.extend(published_ips(id).await);
        }
        ips
    }

    /// How many TCP sessions on port 22 sshd holds established.
    pub async fn ssh_sessions(&self) -> usize {
        // Only sshd's own end counts: rootless podman forwards from the container's address,
        // so the client end of the same connection is listed too.
        let out = exec_stdout(
            &self.sshd,
            [
                "sh",
                "-c",
                "netstat -tn | awk '$4 ~ /:22$/ && $6 == \"ESTABLISHED\"' | wc -l",
            ],
            &[0],
        )
        .await;
        out.trim()
            .parse()
            .unwrap_or_else(|e| panic!("netstat count {out:?}: {e}"))
    }
}

/// Postgres has ssl = on with a certificate naming `db_host()`.
pub async fn ssh_net() -> SshNet {
    net(None, None).await
}

/// As [`ssh_net`], the certificate naming `name` instead.
pub async fn ssh_net_with_cert_name(name: &str) -> SshNet {
    net(Some(name), None).await
}

/// As [`ssh_net`], the bastion started with `-o HostCertificate=/etc/ssh/<cert.key_id()>.pub`.
pub async fn ssh_net_with_host_cert(cert: HostCert) -> SshNet {
    net(None, Some(cert)).await
}

async fn net(cert_name: Option<&str>, host_cert: Option<HostCert>) -> SshNet {
    let pid = std::process::id();
    let n = NEXT_NET.fetch_add(1, Ordering::Relaxed);
    let network = format!("dbento-ssh-{pid}-{n}");
    let alias = format!("dbento-pg-{pid}-{n}");
    let tls = server_tls(&[cert_name.unwrap_or(&alias)]);
    let script = tls_script(&tls);
    // The fixed name is the bastion's DNS name for Postgres; `start` frees it before a retry.
    let pg = start(
        || {
            Postgres::default()
                .with_network(network.clone())
                .with_container_name(alias.clone())
                .with_copy_to(
                    "/docker-entrypoint-initdb.d/tls.sh",
                    script.as_bytes().to_vec(),
                )
                .with_host_config_modifier(|h| loopback_only(h, &["5432/tcp"]))
        },
        "127.0.0.1",
    )
    .await;
    let cmd = host_cert.map(|cert| {
        let file = format!("HostCertificate=/etc/ssh/{}.pub", cert.key_id());
        ["/usr/sbin/sshd", "-D", "-e", "-o", file.as_str()].map(str::to_owned)
    });
    let sshd = start_sshd(&network, cmd).await;
    let ssh_port = sshd
        .get_host_port_ipv4(22)
        .await
        .expect("no mapped sshd port");
    wait_ready(&sshd, "sshd", || async move { ssh_banner(ssh_port).await }).await;

    let keys = tempfile::tempdir().expect("client key directory");
    let plain = CLIENT_KEYS
        .into_iter()
        .flat_map(|name| [name.to_owned(), format!("{name}.pub")]);
    let certified = CERT_KEYS.into_iter().flat_map(|name| {
        [
            name.to_owned(),
            format!("{name}.pub"),
            format!("{name}-cert.pub"),
        ]
    });
    for file in plain.chain(certified) {
        let text = exec_stdout(&sshd, ["cat", &format!("/fixture/{file}")], &[0]).await;
        write_private(&keys.path().join(&file), &text);
    }
    let host_ca = public_line(&sshd, "/fixture/host_ca.pub").await;
    let host_ca_rsa = public_line(&sshd, "/fixture/host_ca_rsa.pub").await;
    let host_key = public_line(&sshd, "/etc/ssh/ssh_host_ed25519_key.pub").await;
    let listed = exec_stdout(
        &sshd,
        ["ssh-keygen", "-lf", "/etc/ssh/ssh_host_ed25519_key.pub"],
        &[0],
    )
    .await;
    let fingerprint = listed
        .split_whitespace()
        .nth(1)
        .unwrap_or_else(|| panic!("ssh-keygen -l printed {listed:?}"))
        .to_owned();
    SshNet {
        sshd,
        pg,
        keys,
        ssh_port,
        host_key,
        fingerprint,
        db_host: alias,
        ca_pem: tls.ca_pem,
        network,
        host_ca,
        host_ca_rsa,
    }
}

/// A public key file in `container` as `<algorithm> AAAA...`, without its comment.
async fn public_line(container: &ContainerAsync<GenericImage>, path: &str) -> String {
    exec_stdout(container, ["cat", path], &[0])
        .await
        .split_whitespace()
        .take(2)
        .collect::<Vec<_>>()
        .join(" ")
}

/// Publishes only `ports` ("6379/tcp") and only on 127.0.0.1, each on a host port the engine
/// picks. It replaces the publish-everything default testcontainers sets on a networked request.
pub(crate) fn loopback_only(host: &mut HostConfig, ports: &[&str]) {
    host.publish_all_ports = Some(false);
    host.port_bindings = Some(
        ports
            .iter()
            .map(|port| {
                let binding = PortBinding {
                    host_ip: Some("127.0.0.1".to_owned()),
                    host_port: None,
                };
                ((*port).to_owned(), Some(vec![binding]))
            })
            .collect(),
    );
}

/// The `HostIp` of every port container `id` publishes.
pub async fn published_ips(id: &str) -> Vec<String> {
    let docker = engine().expect("reaching the container engine");
    let inspected = docker
        .inspect_container(id, None::<InspectContainerOptions>)
        .await
        .expect("inspecting a fixture container");
    let ports = inspected
        .network_settings
        .and_then(|n| n.ports)
        .unwrap_or_default();
    ports
        .into_values()
        .flatten()
        .flatten()
        .map(|binding| binding.host_ip.unwrap_or_default())
        .collect()
}

/// Builds the image once per content (its tag hashes the build inputs) and starts it on
/// `network`, labelled like the Postgres containers so a failed or orphaned start is removed.
/// `cmd` replaces the image's CMD when given.
async fn start_sshd(network: &str, cmd: Option<[String; 5]>) -> ContainerAsync<GenericImage> {
    let tag = format!("{:016x}", fnv1a(&[DOCKERFILE, SSHD_CONFIG]));
    let image = GenericBuildableImage::new(IMAGE, &tag)
        .with_dockerfile_string(DOCKERFILE)
        .with_data(SSHD_CONFIG, "./sshd_config")
        .build_image_with(BuildImageOptions::new().with_skip_if_exists(true))
        .await
        .unwrap_or_else(|e| panic!("cannot build the sshd test image: {e}"));
    retry_start(|_| {
        let attempt = format!(
            "{}-{}",
            std::process::id(),
            NEXT_ATTEMPT.fetch_add(1, Ordering::Relaxed)
        );
        let exposed = image.clone().with_exposed_port(ContainerPort::Tcp(22));
        let request = match &cmd {
            Some(cmd) => exposed.with_cmd(cmd.clone()),
            None => ContainerRequest::from(exposed),
        };
        let request = request
            .with_network(network)
            .with_label("dbento.role", "test")
            .with_label("dbento.pid", std::process::id().to_string())
            .with_label(ATTEMPT_LABEL, attempt.clone())
            .with_host_config_modifier(|h| {
                loopback_only(h, &["22/tcp"]);
                own_oom_score(h);
            });
        async move {
            match request.start().await {
                Ok(container) => Ok(container),
                Err(e) => {
                    remove_labelled(&format!("{ATTEMPT_LABEL}={attempt}")).await;
                    Err(e.to_string())
                }
            }
        }
    })
    .await
    .unwrap_or_else(|e| panic!("{}", start_hint(&e)))
}

/// Ready once sshd itself sends its banner: rootlessport accepts a connection before sshd
/// listens, then closes it.
pub(crate) async fn ssh_banner(port: u16) -> Result<(), String> {
    let stream = tokio::net::TcpStream::connect(("127.0.0.1", port))
        .await
        .map_err(|e| e.to_string())?;
    let mut line = String::new();
    tokio::io::BufReader::new(stream)
        .read_line(&mut line)
        .await
        .map_err(|e| e.to_string())?;
    if line.starts_with("SSH-2.0-") {
        Ok(())
    } else {
        Err(format!("no SSH banner yet: {line:?}"))
    }
}

/// Runs `cmd` in `container` and returns its stdout, panicking with its stderr when it exits
/// with a code `ok` does not list.
pub(crate) async fn exec_stdout<I: Image, const N: usize>(
    container: &ContainerAsync<I>,
    cmd: [&str; N],
    ok: &[i64],
) -> String {
    let mut result = container
        .exec(ExecCommand::new(cmd))
        .await
        .unwrap_or_else(|e| panic!("exec {cmd:?}: {e}"));
    let out = result
        .stdout_to_vec()
        .await
        .unwrap_or_else(|e| panic!("stdout of {cmd:?}: {e}"));
    let code = result.exit_code().await.ok().flatten();
    if !code.is_some_and(|c| ok.contains(&c)) {
        let err = result.stderr_to_vec().await.unwrap_or_default();
        panic!(
            "exec {cmd:?} exited {code:?}: {}",
            String::from_utf8_lossy(&err)
        );
    }
    String::from_utf8(out).unwrap_or_else(|e| panic!("stdout of {cmd:?} is not UTF-8: {e}"))
}

/// Pins the container's OOM score to this process's own. Rootless podman otherwise records a
/// lower value it cannot apply to an exec, which crun then refuses.
pub(crate) fn own_oom_score(host: &mut HostConfig) {
    if let Some(adj) = std::fs::read_to_string("/proc/self/oom_score_adj")
        .ok()
        .and_then(|s| s.trim().parse().ok())
    {
        host.oom_score_adj = Some(adj);
    }
}

/// Writes a key file readable by its owner only, as ssh clients demand of a private key.
pub(crate) fn write_private(path: &std::path::Path, text: &str) {
    std::fs::write(path, text).unwrap_or_else(|e| panic!("writing {}: {e}", path.display()));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
            .unwrap_or_else(|e| panic!("chmod {}: {e}", path.display()));
    }
}

/// 64-bit FNV-1a over `parts` in order, a stable content tag across runs and toolchains.
pub(crate) fn fnv1a(parts: &[&str]) -> u64 {
    parts
        .iter()
        .flat_map(|p| p.bytes())
        .fold(0xcbf2_9ce4_8422_2325, |hash, byte| {
            (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
        })
}

/// Regenerates the host key before sshd starts, so each inner sshd differs from the image's
/// baked key and from its siblings, and has the host CA certify it for its alias; `exec`
/// keeps sshd as PID 1.
const INNER_CMD: [&str; 3] = [
    "sh",
    "-c",
    "rm -f /etc/ssh/ssh_host_* && ssh-keygen -q -t ed25519 -N '' -C '' -f /etc/ssh/ssh_host_ed25519_key \
     && ssh-keygen -q -s /fixture/host_ca -I inner -h -n \"$DBENTO_ALIAS,127.0.0.1\" -V always:forever /etc/ssh/ssh_host_ed25519_key.pub \
     && exec /usr/sbin/sshd -D -e -o HostCertificate=/etc/ssh/ssh_host_ed25519_key-cert.pub",
];

/// An sshd from the same image on an existing network, reachable only through the bastion,
/// with a host key generated at start and certified by [`SshNet::host_ca`] for its alias and
/// 127.0.0.1. Drop inside a tokio runtime.
pub struct InnerSshd {
    container: ContainerAsync<GenericImage>,
    alias: String,
    host_key: String,
    fingerprint: String,
}

impl InnerSshd {
    /// Its DNS name on the network; it listens on 22.
    pub fn alias(&self) -> &str {
        &self.alias
    }
    /// The container id, for [`published_ips`].
    pub fn id(&self) -> &str {
        self.container.id()
    }
    /// The host key as `ssh-ed25519 AAAA...`, without a comment.
    pub fn host_key(&self) -> &str {
        &self.host_key
    }
    /// The host key's `SHA256:...` fingerprint.
    pub fn fingerprint(&self) -> &str {
        &self.fingerprint
    }
    /// How many TCP sessions on port 22 this sshd holds established.
    pub async fn ssh_sessions(&self) -> usize {
        let out = exec_stdout(
            &self.container,
            [
                "sh",
                "-c",
                "netstat -tn | awk '$4 ~ /:22$/ && $6 == \"ESTABLISHED\"' | wc -l",
            ],
            &[0],
        )
        .await;
        out.trim()
            .parse()
            .unwrap_or_else(|e| panic!("netstat count {out:?}: {e}"))
    }
}

/// Starts an unpublished sshd on `network` under a fresh alias. The image's users, passwords
/// and client keys ([`SshNet::client_key`]) work on it as on the bastion.
pub async fn sshd_on(network: &str) -> InnerSshd {
    let alias = network_alias("sshd");
    let container = start_inner_sshd(network, &alias).await;
    // Readiness first: the host key is only final once the start command's ssh-keygen ran.
    wait_ready(&container, "inner sshd", || async {
        let out = exec_stdout(
            &container,
            [
                "sh",
                "-c",
                "netstat -tln | grep -q ':22 ' && echo up || true",
            ],
            &[0],
        )
        .await;
        if out.trim() == "up" {
            Ok(())
        } else {
            Err("sshd is not listening on 22 yet".to_owned())
        }
    })
    .await;
    let host_pub = exec_stdout(
        &container,
        ["cat", "/etc/ssh/ssh_host_ed25519_key.pub"],
        &[0],
    )
    .await;
    let host_key = host_pub
        .split_whitespace()
        .take(2)
        .collect::<Vec<_>>()
        .join(" ");
    let listed = exec_stdout(
        &container,
        ["ssh-keygen", "-lf", "/etc/ssh/ssh_host_ed25519_key.pub"],
        &[0],
    )
    .await;
    let fingerprint = listed
        .split_whitespace()
        .nth(1)
        .unwrap_or_else(|| panic!("ssh-keygen -l printed {listed:?}"))
        .to_owned();
    InnerSshd {
        container,
        alias,
        host_key,
        fingerprint,
    }
}

impl SshNet {
    /// Kills every sshd process but PID 1 (the listener), closing each SSH connection.
    pub async fn kill_ssh_sessions(&self) {
        // Walks /proc rather than trusting pgrep, whose match on Alpine's busybox varies.
        exec_stdout(
            &self.sshd,
            [
                "sh",
                "-c",
                "for d in /proc/[0-9]*; do p=${d#/proc/}; [ \"$p\" = 1 ] && continue; \
                 case \"$(cat $d/comm 2>/dev/null)\" in sshd*) kill -9 \"$p\";; esac; done; true",
            ],
            &[0],
        )
        .await;
    }
    /// Freezes the bastion container (measurement only).
    pub async fn pause_sshd(&self) {
        self.sshd
            .pause()
            .await
            .unwrap_or_else(|e| panic!("pausing the sshd container: {e}"));
    }
    /// Thaws a bastion [`SshNet::pause_sshd`] froze.
    pub async fn unpause_sshd(&self) {
        self.sshd
            .unpause()
            .await
            .unwrap_or_else(|e| panic!("unpausing the sshd container: {e}"));
    }
}

/// As `start_sshd`, but named `alias`, publishing no port, and with a fresh host key.
async fn start_inner_sshd(network: &str, alias: &str) -> ContainerAsync<GenericImage> {
    let tag = format!("{:016x}", fnv1a(&[DOCKERFILE, SSHD_CONFIG]));
    let image = GenericBuildableImage::new(IMAGE, &tag)
        .with_dockerfile_string(DOCKERFILE)
        .with_data(SSHD_CONFIG, "./sshd_config")
        .build_image_with(BuildImageOptions::new().with_skip_if_exists(true))
        .await
        .unwrap_or_else(|e| panic!("cannot build the sshd test image: {e}"));
    retry_start(|_| {
        let attempt = format!(
            "{}-{}",
            std::process::id(),
            NEXT_ATTEMPT.fetch_add(1, Ordering::Relaxed)
        );
        let request = image
            .clone()
            .with_cmd(INNER_CMD)
            .with_env_var("DBENTO_ALIAS", alias)
            .with_network(network)
            .with_container_name(alias)
            .with_label("dbento.role", "test")
            .with_label("dbento.pid", std::process::id().to_string())
            .with_label(ATTEMPT_LABEL, attempt.clone())
            .with_host_config_modifier(|h| {
                h.publish_all_ports = Some(false);
                own_oom_score(h);
            });
        async move {
            match request.start().await {
                Ok(container) => Ok(container),
                Err(e) => {
                    remove_labelled(&format!("{ATTEMPT_LABEL}={attempt}")).await;
                    Err(e.to_string())
                }
            }
        }
    })
    .await
    .unwrap_or_else(|e| panic!("{}", start_hint(&e)))
}

impl SshNet {
    /// Starts socat on the bastion, listening on its own 127.0.0.1 at a fresh port and relaying
    /// each connection to `host:port`; returns that port once a later exec sees it listening.
    pub async fn forward(&self, host: &str, port: u16) -> u16 {
        forward_in(&self.sshd, host, port).await
    }
}

impl InnerSshd {
    /// As [`SshNet::forward`], on this sshd.
    pub async fn forward(&self, host: &str, port: u16) -> u16 {
        forward_in(&self.container, host, port).await
    }
}

/// Backgrounds a socat relay in `container` and waits until a separate exec sees it listening,
/// which also proves it outlived the exec that started it. The redirect lets that exec's stdout
/// close, so it returns.
async fn forward_in(container: &ContainerAsync<GenericImage>, host: &str, port: u16) -> u16 {
    let listen = NEXT_FORWARD.fetch_add(1, Ordering::Relaxed);
    let relay = format!(
        "nohup socat TCP-LISTEN:{listen},bind=127.0.0.1,fork,reuseaddr TCP:{host}:{port} \
         >/dev/null 2>&1 &"
    );
    exec_stdout(container, ["sh", "-c", relay.as_str()], &[0]).await;
    let check = format!("netstat -tln | grep -q '127.0.0.1:{listen} ' && echo up || true");
    wait_ready(container, "socat relay", || async {
        let out = exec_stdout(container, ["sh", "-c", check.as_str()], &[0]).await;
        if out.trim() == "up" {
            Ok(())
        } else {
            Err(format!("socat is not listening on {listen} yet"))
        }
    })
    .await;
    listen
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_dockerfile_builds_from_the_listed_base() {
        let froms: Vec<&str> = super::DOCKERFILE
            .lines()
            .filter(|l| l.starts_with("FROM "))
            .collect();
        assert_eq!(
            froms,
            [format!("FROM {}", super::SSHD_BASE)],
            "sshd Dockerfile base drifted"
        );
    }
}
