//! A loopback HTTP CONNECT proxy for tests: it records each target, can demand a Basic login,
//! and resolves chosen names itself, so a test can show a name was never resolved locally.

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::{Arc, Mutex};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::AbortHandle;

const AUTH_NEEDED: &[u8] = b"HTTP/1.1 407 Proxy Authentication Required\r\nProxy-Authenticate: Basic realm=\"dbento\"\r\nContent-Length: 0\r\n\r\n";
const BAD_GATEWAY: &[u8] = b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\n\r\n";
const BAD_REQUEST: &[u8] = b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\n\r\n";
const ESTABLISHED: &[u8] = b"HTTP/1.1 200 Connection established\r\n\r\n";
/// The longest request head it reads before giving up on a client.
const HEAD_CAP: usize = 16 * 1024;

/// A CONNECT proxy on 127.0.0.1 serving every client until dropped.
pub struct ConnectProxy {
    port: u16,
    targets: Arc<Mutex<Vec<String>>>,
    task: AbortHandle,
}

impl ConnectProxy {
    /// Listens on 127.0.0.1. `login`: the Basic credentials it demands, answering 407
    /// otherwise. `names`: hosts it resolves itself; any other host is dialled as given.
    pub async fn start(login: Option<(&str, &str)>, names: &[(&str, IpAddr)]) -> ConnectProxy {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind the test proxy");
        let port = listener.local_addr().expect("the proxy's address").port();
        let expected = login.map(|(u, p)| format!("Basic {}", STANDARD.encode(format!("{u}:{p}"))));
        let names: Arc<HashMap<String, IpAddr>> =
            Arc::new(names.iter().map(|(n, ip)| ((*n).to_owned(), *ip)).collect());
        let targets = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&targets);
        let task = tokio::spawn(async move {
            while let Ok((client, _)) = listener.accept().await {
                let job = serve(
                    client,
                    expected.clone(),
                    Arc::clone(&names),
                    Arc::clone(&seen),
                );
                tokio::spawn(job);
            }
        })
        .abort_handle();
        ConnectProxy {
            port,
            targets,
            task,
        }
    }

    /// The port it listens on.
    pub fn port(&self) -> u16 {
        self.port
    }

    /// Every CONNECT target as received, refused ones included, in arrival order.
    pub fn targets(&self) -> Vec<String> {
        self.targets.lock().expect("the target log").clone()
    }
}

impl Drop for ConnectProxy {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn serve(
    mut client: TcpStream,
    expected: Option<String>,
    names: Arc<HashMap<String, IpAddr>>,
    seen: Arc<Mutex<Vec<String>>>,
) {
    let Some(head) = read_head(&mut client).await else {
        return;
    };
    let mut lines = head.split("\r\n");
    let words: Vec<&str> = lines.next().unwrap_or_default().split(' ').collect();
    let ["CONNECT", target, "HTTP/1.1"] = words[..] else {
        let _ = client.write_all(BAD_REQUEST).await;
        return;
    };
    seen.lock().expect("the target log").push(target.to_owned());
    if let Some(expected) = expected {
        let given = lines.find_map(|l| l.strip_prefix("Proxy-Authorization: "));
        if given != Some(expected.as_str()) {
            let _ = client.write_all(AUTH_NEEDED).await;
            return;
        }
    }
    let parsed = target
        .rsplit_once(':')
        .and_then(|(h, p)| Some((h, p.parse::<u16>().ok()?)));
    let Some((host, port)) = parsed else {
        let _ = client.write_all(BAD_REQUEST).await;
        return;
    };
    let host = host.trim_start_matches('[').trim_end_matches(']');
    let upstream = match names.get(host) {
        Some(ip) => TcpStream::connect((*ip, port)).await,
        None => TcpStream::connect((host, port)).await,
    };
    let Ok(mut upstream) = upstream else {
        let _ = client.write_all(BAD_GATEWAY).await;
        return;
    };
    if client.write_all(ESTABLISHED).await.is_ok() {
        let _ = tokio::io::copy_bidirectional(&mut client, &mut upstream).await;
    }
}

/// The request head up to its blank line, a byte at a time so nothing after it is taken;
/// None on a hang-up or past `HEAD_CAP`.
async fn read_head(s: &mut TcpStream) -> Option<String> {
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        if head.len() >= HEAD_CAP || s.read_exact(&mut byte).await.is_err() {
            return None;
        }
        head.push(byte[0]);
    }
    String::from_utf8(head).ok()
}
