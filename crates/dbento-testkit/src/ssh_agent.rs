//! An in-process ssh-agent on a temp socket that holds user certificates as well as keys, which
//! russh's own agent server cannot list. It speaks only the list and sign requests a client
//! needs to sign in, and answers everything else with FAILURE.
use std::path::{Path, PathBuf};
use std::sync::Arc;

use russh::keys::signature::Signer;
use russh::keys::ssh_encoding::{Decode, Decoder, Encode};
use russh::keys::ssh_key::{HashAlg, PrivateKey, Signature, private::KeypairData};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{UnixListener, UnixStream};
use tokio::task::JoinHandle;

/// One thing the agent holds: a plain key, or a key with the certificate it signs for.
pub enum AgentItem<'a> {
    Key(&'a Path),
    Cert { key: &'a Path, cert: &'a Path },
}

/// A running test agent; dropping it stops the agent and removes its socket directory.
pub struct TestAgent {
    _dir: tempfile::TempDir,
    socket: PathBuf,
    task: JoinHandle<()>,
}

impl TestAgent {
    /// The agent's socket, for `SSH_AUTH_SOCK` or `AgentClient::connect_uds`.
    pub fn socket(&self) -> &Path {
        &self.socket
    }
}

impl Drop for TestAgent {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// What one item answers to: its wire blob, its comment, the key that signs for it.
struct Held {
    blob: Vec<u8>,
    comment: String,
    key: PrivateKey,
}

/// An ssh-agent holding `items` in order on a fresh socket. Lists certificates as well as keys;
/// signs only for an exact key-blob match (a certificate blob for a certificate), as OpenSSH's.
pub async fn test_agent(items: &[AgentItem<'_>]) -> TestAgent {
    let held: Vec<Held> = items.iter().map(load).collect();
    let items = Arc::new(held);
    let dir = tempfile::tempdir().expect("test agent socket directory");
    let socket = dir.path().join("agent.sock");
    let listener = UnixListener::bind(&socket).expect("binding the test agent socket");
    let task = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            tokio::spawn(serve(stream, Arc::clone(&items)));
        }
    });
    TestAgent {
        _dir: dir,
        socket,
        task,
    }
}

/// Reads one item from disk; the fixtures carry no passphrase.
fn load(item: &AgentItem<'_>) -> Held {
    match item {
        AgentItem::Key(path) => {
            let key = russh::keys::load_secret_key(path, None).expect("loading a test agent key");
            Held {
                blob: key
                    .public_key()
                    .to_bytes()
                    .expect("encoding a test agent key"),
                comment: key.comment().to_string(),
                key,
            }
        }
        AgentItem::Cert { key, cert } => {
            let key = russh::keys::load_secret_key(key, None).expect("loading a test agent key");
            let cert = russh::keys::load_openssh_certificate(cert)
                .expect("loading a test agent certificate");
            Held {
                blob: cert.to_bytes().expect("encoding a test agent certificate"),
                comment: cert.comment().to_owned(),
                key,
            }
        }
    }
}

/// Answers one client's frames until it hangs up.
async fn serve(mut stream: UnixStream, items: Arc<Vec<Held>>) -> std::io::Result<()> {
    loop {
        let mut len = [0u8; 4];
        if stream.read_exact(&mut len).await.is_err() {
            return Ok(());
        }
        let len = u32::from_be_bytes(len) as usize;
        if len == 0 || len > 256 * 1024 {
            return Ok(());
        }
        let mut frame = vec![0u8; len];
        stream.read_exact(&mut frame).await?;
        let reply = match frame.split_first() {
            Some((11, _)) => identities(&items),
            Some((13, body)) => sign(&items, body),
            Some(_) | None => None,
        }
        .unwrap_or_else(|| vec![5]);
        stream
            .write_all(&(reply.len() as u32).to_be_bytes())
            .await?;
        stream.write_all(&reply).await?;
    }
}

/// IDENTITIES_ANSWER: count, then each item's blob and comment, in the order given.
fn identities(items: &[Held]) -> Option<Vec<u8>> {
    let mut out = vec![12];
    u32::try_from(items.len()).ok()?.encode(&mut out).ok()?;
    for h in items {
        h.blob.as_slice().encode(&mut out).ok()?;
        h.comment.encode(&mut out).ok()?;
    }
    Some(out)
}

/// SIGN_RESPONSE for the item whose blob is exactly the one asked for. RSA honours the flags as
/// OpenSSH's agent does: 0 is plain ssh-rsa (SHA-1), 2 rsa-sha2-256, 4 rsa-sha2-512.
fn sign(items: &[Held], body: &[u8]) -> Option<Vec<u8>> {
    let mut body = Decoder::new(body).ok()?;
    let blob = Vec::<u8>::decode(&mut body).ok()?;
    let data = Vec::<u8>::decode(&mut body).ok()?;
    let flags = u32::decode(&mut body).ok()?;
    let held = items.iter().find(|h| h.blob == blob)?;
    let keypair = held.key.key_data();
    let signature: Signature = if let KeypairData::Rsa(rsa) = keypair {
        let hash = match flags {
            0 => None,
            2 => Some(HashAlg::Sha256),
            4 => Some(HashAlg::Sha512),
            _ => return None,
        };
        Signer::try_sign(&(rsa, hash), &data).ok()?
    } else {
        Signer::try_sign(keypair, &data).ok()?
    };
    let mut encoded = Vec::new();
    signature.encode(&mut encoded).ok()?;
    let mut out = vec![14];
    encoded.as_slice().encode(&mut out).ok()?;
    Some(out)
}
