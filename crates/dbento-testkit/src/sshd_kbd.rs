//! An sshd that signs in through PAM keyboard-interactive only: a password round, then for some
//! users a one-time-code round from a tiny PAM module compiled into the image. Built locally
//! from Alpine like the plain sshd fixture, with its keys read out of the container.

use std::path::PathBuf;
use std::sync::atomic::Ordering;

use testcontainers_modules::testcontainers::core::{BuildImageOptions, ContainerPort};
use testcontainers_modules::testcontainers::runners::{AsyncBuilder, AsyncRunner};
use testcontainers_modules::testcontainers::{
    ContainerAsync, GenericBuildableImage, GenericImage, ImageExt,
};

use super::sshd::{exec_stdout, fnv1a, loopback_only, own_oom_score, ssh_banner, write_private};
use super::{
    ATTEMPT_LABEL, NEXT_ATTEMPT, network_alias, remove_labelled, retry_start, start_hint,
    wait_ready,
};

/// Signs in with the PAM password alone.
pub const KBD_PW_USER: &str = "kbdpw";
/// Signs in with the PAM password, then answers "Verification code:".
pub const KBD_OTP_USER: &str = "kbdotp";
/// Needs its key first, then the password and the code (`publickey,keyboard-interactive`).
pub const KBD_KEY_USER: &str = "kbdkey";
/// The PAM password of all three users.
pub const KBD_PASSWORD: &str = "kbd-pw";
/// The one-time code the PAM module accepts.
pub const KBD_CODE: &str = "424242";

const IMAGE: &str = "dbento-sshd-kbd";

const KBD_DOCKERFILE: &str = r#"FROM docker.io/library/alpine:3.24 AS pam
RUN apk add --no-cache build-base linux-pam-dev
COPY pam_dbento_otp.c /src/pam_dbento_otp.c
RUN gcc -shared -fPIC -Wall -Werror -o /src/pam_dbento_otp.so /src/pam_dbento_otp.c -lpam

FROM docker.io/library/alpine:3.24
RUN apk add --no-cache openssh-server-pam openssh-keygen linux-pam \
 && ssh-keygen -q -t ed25519 -N '' -C '' -f /etc/ssh/ssh_host_ed25519_key \
 && mkdir /fixture && ssh-keygen -q -t ed25519 -N '' -C '' -f /fixture/ed25519 \
 && adduser -D kbdpw && adduser -D kbdotp && adduser -D kbdkey \
 && printf 'kbdpw:kbd-pw\nkbdotp:kbd-pw\nkbdkey:kbd-pw\n' | chpasswd \
 && mkdir -m 700 /home/kbdkey/.ssh && cp /fixture/ed25519.pub /home/kbdkey/.ssh/authorized_keys \
 && chmod 600 /home/kbdkey/.ssh/authorized_keys && chown -R kbdkey:kbdkey /home/kbdkey/.ssh
COPY --from=pam /src/pam_dbento_otp.so /usr/local/lib/security/pam_dbento_otp.so
COPY pam_sshd /etc/pam.d/sshd
COPY sshd_config /etc/ssh/sshd_config
CMD ["/usr/sbin/sshd.pam", "-D", "-e"]
"#;

const KBD_SSHD_CONFIG: &str = "Port 22
HostKey /etc/ssh/ssh_host_ed25519_key
PermitRootLogin no
UsePAM yes
PasswordAuthentication no
KbdInteractiveAuthentication yes
PubkeyAuthentication yes
AllowTcpForwarding yes
AllowAgentForwarding no
X11Forwarding no
MaxAuthTries 6
LoginGraceTime 20
Match User kbdkey
    AuthenticationMethods publickey,keyboard-interactive
";

// The password user stops after pam_unix; everyone else goes on to the code module.
const KBD_PAM: &str = "auth     required   pam_unix.so
auth     [success=done default=ignore] pam_succeed_if.so user = kbdpw quiet
auth     required   /usr/local/lib/security/pam_dbento_otp.so
account  required   pam_unix.so
password required   pam_deny.so
session  required   pam_permit.so
";

const KBD_MODULE_C: &str = r#"/* One echo-on question, answered by 424242. */
#include <security/pam_modules.h>
#include <security/pam_ext.h>
#include <stdlib.h>
#include <string.h>
PAM_EXTERN int pam_sm_authenticate(pam_handle_t *pamh, int flags, int argc, const char **argv) {
    char *code = NULL;
    int rc = pam_prompt(pamh, PAM_PROMPT_ECHO_ON, &code, "Verification code: ");
    if (rc != PAM_SUCCESS) return rc;
    int ok = code != NULL && strcmp(code, "424242") == 0;
    free(code);
    return ok ? PAM_SUCCESS : PAM_AUTH_ERR;
}
PAM_EXTERN int pam_sm_setcred(pam_handle_t *pamh, int flags, int argc, const char **argv) {
    return PAM_SUCCESS;
}
"#;

/// A PAM sshd on a network, published on 127.0.0.1. Drop inside a tokio runtime.
pub struct KbdSshd {
    container: ContainerAsync<GenericImage>,
    alias: String,
    ssh_port: u16,
    host_key: String,
    fingerprint: String,
    keys: tempfile::TempDir,
}

impl KbdSshd {
    /// Its DNS name on the network; it listens on 22.
    pub fn alias(&self) -> &str {
        &self.alias
    }
    /// Port 22 as published on 127.0.0.1.
    pub fn ssh_port(&self) -> u16 {
        self.ssh_port
    }
    /// The host key as `ssh-ed25519 AAAA...`, without a comment.
    pub fn host_key(&self) -> &str {
        &self.host_key
    }
    /// The host key's `SHA256:...` fingerprint.
    pub fn fingerprint(&self) -> &str {
        &self.fingerprint
    }
    /// The private key file `name` (only "ed25519", authorized for [`KBD_KEY_USER`]).
    pub fn client_key(&self, name: &str) -> PathBuf {
        self.keys.path().join(name)
    }
    /// What PID 1 runs, proving the PAM build of sshd is the one listening.
    pub async fn pid1_exe(&self) -> String {
        exec_stdout(&self.container, ["readlink", "/proc/1/exe"], &[0])
            .await
            .trim()
            .to_owned()
    }
}

/// Starts the PAM sshd on `network` under a fresh alias and waits for its banner.
pub async fn kbd_sshd_on(network: &str) -> KbdSshd {
    let alias = network_alias("kbd");
    let container = start_kbd_sshd(network, &alias).await;
    let ssh_port = container
        .get_host_port_ipv4(22)
        .await
        .expect("no mapped sshd port");
    wait_ready(&container, "kbd sshd", || async move {
        ssh_banner(ssh_port).await
    })
    .await;

    let keys = tempfile::tempdir().expect("client key directory");
    for file in ["ed25519", "ed25519.pub"] {
        let text = exec_stdout(&container, ["cat", &format!("/fixture/{file}")], &[0]).await;
        write_private(&keys.path().join(file), &text);
    }
    let host_key = exec_stdout(
        &container,
        ["cat", "/etc/ssh/ssh_host_ed25519_key.pub"],
        &[0],
    )
    .await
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
    KbdSshd {
        container,
        alias,
        ssh_port,
        host_key,
        fingerprint,
        keys,
    }
}

/// Builds the image once per content and starts it named `alias`, publishing 22 on loopback,
/// labelled so a failed or orphaned start is removed.
async fn start_kbd_sshd(network: &str, alias: &str) -> ContainerAsync<GenericImage> {
    let tag = format!(
        "{:016x}",
        fnv1a(&[KBD_DOCKERFILE, KBD_SSHD_CONFIG, KBD_PAM, KBD_MODULE_C])
    );
    let image = GenericBuildableImage::new(IMAGE, &tag)
        .with_dockerfile_string(KBD_DOCKERFILE)
        .with_data(KBD_SSHD_CONFIG, "./sshd_config")
        .with_data(KBD_PAM, "./pam_sshd")
        .with_data(KBD_MODULE_C, "./pam_dbento_otp.c")
        .build_image_with(BuildImageOptions::new().with_skip_if_exists(true))
        .await
        .unwrap_or_else(|e| panic!("cannot build the PAM sshd test image: {e}"));
    retry_start(|_| {
        let attempt = format!(
            "{}-{}",
            std::process::id(),
            NEXT_ATTEMPT.fetch_add(1, Ordering::Relaxed)
        );
        let request = image
            .clone()
            .with_exposed_port(ContainerPort::Tcp(22))
            .with_network(network)
            .with_container_name(alias)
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

#[cfg(test)]
mod tests {
    #[test]
    fn the_kbd_dockerfile_builds_both_stages_from_the_listed_base() {
        let froms: Vec<&str> = super::KBD_DOCKERFILE
            .lines()
            .filter(|l| l.starts_with("FROM "))
            .collect();
        assert_eq!(
            froms,
            [
                format!("FROM {} AS pam", crate::SSHD_BASE),
                format!("FROM {}", crate::SSHD_BASE)
            ],
            "kbd sshd Dockerfile base drifted"
        );
    }
}
