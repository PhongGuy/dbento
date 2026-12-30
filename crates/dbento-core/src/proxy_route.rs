//! The client side of a connection proxy: a SOCKS5 or HTTP CONNECT handshake over a plain TCP
//! stream, after which the stream carries the database protocol untouched. The database host
//! is sent as written, so the proxy resolves it; nothing the proxy sends is ever quoted back.

use std::io;
use std::net::{Ipv4Addr, Ipv6Addr};
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpStream;
use zeroize::Zeroizing;

use crate::session::io_cause;
use crate::{ConnectError, ConnectReason, ProxyConfig, ProxyKind, Secret};

/// How long reaching the proxy and the whole handshake may take together.
pub(crate) const PROXY_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// The longest HTTP CONNECT reply head read before the proxy is given up on.
const HTTP_HEAD_CAP: usize = 8 * 1024;

const SOCKS5: u8 = 5;
const METHOD_NONE: u8 = 0;
const METHOD_PASSWORD: u8 = 2;
const LOGIN_VERSION: u8 = 1;
const CMD_CONNECT: u8 = 1;
const ATYP_IPV4: u8 = 1;
const ATYP_DOMAIN: u8 = 3;
const ATYP_IPV6: u8 = 4;

/// The handshake a proxy speaks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Protocol {
    Socks5,
    Http,
}

/// A proxy every connection to the database goes through.
#[derive(Debug)]
pub(crate) struct ProxyRoute {
    protocol: Protocol,
    host: String,
    port: u16,
    user: Option<String>,
    password: Option<Secret>,
}

/// Why a handshake failed, before the proxy's address is attached.
enum Failure {
    /// The `ProxyConnect` message and cause.
    Connect(String, ConnectReason),
    /// The proxy refused the login or wants one we cannot give.
    Auth,
}

impl From<io::Error> for Failure {
    fn from(e: io::Error) -> Failure {
        Failure::Connect(e.to_string(), io_cause(&e))
    }
}

fn unexpected() -> Failure {
    Failure::Connect("unexpected reply".to_owned(), ConnectReason::Other)
}

impl ProxyRoute {
    /// A password is used only together with `user`.
    pub(crate) fn new(
        protocol: Protocol,
        host: impl Into<String>,
        port: u16,
        user: Option<String>,
        password: Option<Secret>,
    ) -> ProxyRoute {
        ProxyRoute {
            protocol,
            host: host.into(),
            port,
            user,
            password,
        }
    }

    /// The route a connection's `proxy` table names; `password` is used only with its `user`.
    pub(crate) fn from_config(p: &ProxyConfig, password: Option<Secret>) -> ProxyRoute {
        let protocol = match p.kind {
            ProxyKind::Socks5 => Protocol::Socks5,
            ProxyKind::HttpConnect | _ => Protocol::Http,
        };
        ProxyRoute::new(protocol, p.host.clone(), p.port, p.user.clone(), password)
    }

    /// `host:port`, an IPv6 host bracketed; what every error names.
    pub(crate) fn address(&self) -> String {
        target(&self.host, self.port)
    }

    /// `connect_within(host, port, PROXY_CONNECT_TIMEOUT)`.
    pub(crate) async fn connect(&self, host: &str, port: u16) -> Result<TcpStream, ConnectError> {
        self.connect_within(host, port, PROXY_CONNECT_TIMEOUT).await
    }

    /// The TCP connect to the proxy and the whole handshake, bounded together by `limit`.
    pub(crate) async fn connect_within(
        &self,
        host: &str,
        port: u16,
        limit: Duration,
    ) -> Result<TcpStream, ConnectError> {
        let opened = match self.check(host) {
            Ok(()) => tokio::time::timeout(limit, self.open(host, port))
                .await
                .unwrap_or_else(|_| {
                    let late = ConnectReason::TimedOut { after: limit };
                    Err(Failure::Connect("timed out".to_owned(), late))
                }),
            Err(failure) => Err(failure),
        };
        opened.map_err(|failure| match failure {
            Failure::Connect(message, cause) => ConnectError::ProxyConnect {
                address: self.address(),
                message,
                cause,
            },
            Failure::Auth => ConnectError::ProxyAuth {
                address: self.address(),
            },
        })
    }

    /// The user and password, only when both are held.
    fn login(&self) -> Option<(&str, &str)> {
        Some((self.user.as_deref()?, self.password.as_ref()?.expose()))
    }

    /// Refuses, before anything is dialled, a host or password that could break out of its
    /// field, and anything SOCKS5 cannot send: a length over its one-byte limit or an empty password.
    fn check(&self, host: &str) -> Result<(), Failure> {
        let refuse = |m: &str| Err(Failure::Connect(m.to_owned(), ConnectReason::Other));
        if host.chars().any(|c| c.is_whitespace() || c.is_control()) {
            return refuse("the host holds whitespace or a control character");
        }
        let login = self.login();
        if login.is_some_and(|(_, pw)| pw.contains(['\r', '\n', '\0'])) {
            return refuse("the proxy password holds a line break or NUL");
        }
        if self.protocol == Protocol::Socks5 {
            if ip_of(host).is_none() && host.len() > 255 {
                return refuse("the host is longer than 255 bytes");
            }
            if login.is_some_and(|(_, pw)| pw.is_empty()) {
                return refuse("the proxy password is empty; SOCKS5 needs 1 to 255 bytes");
            }
            if login.is_some_and(|(user, pw)| user.len() > 255 || pw.len() > 255) {
                return refuse("the proxy login is longer than 255 bytes");
            }
        }
        Ok(())
    }

    async fn open(&self, host: &str, port: u16) -> Result<TcpStream, Failure> {
        let mut s = TcpStream::connect((self.host.as_str(), self.port)).await?;
        match self.protocol {
            Protocol::Http => self.http(&mut s, host, port).await?,
            Protocol::Socks5 => self.socks5(&mut s, host, port).await?,
        }
        Ok(s)
    }

    /// One CONNECT request, then the reply head read a byte at a time so whatever the server
    /// sends right after it stays in the socket for the engine.
    async fn http(&self, s: &mut TcpStream, host: &str, port: u16) -> Result<(), Failure> {
        let t = target(host, port);
        let mut request = Zeroizing::new(format!("CONNECT {t} HTTP/1.1\r\nHost: {t}\r\n"));
        if let Some((user, pw)) = self.login() {
            let basic = Zeroizing::new(STANDARD.encode(Zeroizing::new(format!("{user}:{pw}"))));
            request.push_str(&format!(
                "Proxy-Authorization: Basic {}\r\n",
                basic.as_str()
            ));
        }
        request.push_str("\r\n");
        s.write_all(request.as_bytes()).await?;

        let mut head = Vec::new();
        let mut byte = [0u8; 1];
        while !head.ends_with(b"\r\n\r\n") {
            if head.len() >= HTTP_HEAD_CAP {
                return Err(unexpected());
            }
            s.read_exact(&mut byte).await?;
            head.push(byte[0]);
        }
        match status(&head).ok_or_else(unexpected)? {
            200..=299 => Ok(()),
            407 => Err(Failure::Auth),
            code => Err(Failure::Connect(
                format!("the proxy refused the target with HTTP status {code}"),
                ConnectReason::Other,
            )),
        }
    }

    /// RFC 1928 with the RFC 1929 login offered only when a password is held, then a CONNECT
    /// whose reply is read to exactly its end.
    async fn socks5(&self, s: &mut TcpStream, host: &str, port: u16) -> Result<(), Failure> {
        let login = self.login();
        let offered = if login.is_some() {
            METHOD_PASSWORD
        } else {
            METHOD_NONE
        };
        s.write_all(&[SOCKS5, 1, offered]).await?;
        let mut choice = [0u8; 2];
        s.read_exact(&mut choice).await?;
        if choice[0] != SOCKS5 {
            return Err(unexpected());
        }
        // NO_ACCEPTABLE_METHOD (0xFF) is never offered, so it lands here too.
        if choice[1] != offered {
            return Err(Failure::Auth);
        }
        if let Some((user, pw)) = login {
            // Lengths were checked to fit a byte before dialling.
            let mut msg = Zeroizing::new(vec![LOGIN_VERSION]);
            for field in [user, pw] {
                msg.push(u8::try_from(field.len()).map_err(|_| unexpected())?);
                msg.extend_from_slice(field.as_bytes());
            }
            s.write_all(&msg).await?;
            let mut status = [0u8; 2];
            s.read_exact(&mut status).await?;
            // Some servers answer the login with the SOCKS version instead of RFC 1929's.
            if ![LOGIN_VERSION, SOCKS5].contains(&status[0]) {
                return Err(unexpected());
            }
            if status[1] != 0 {
                return Err(Failure::Auth);
            }
        }

        let mut request = vec![SOCKS5, CMD_CONNECT, 0];
        match ip_of(host) {
            Some(Ip::V4(ip)) => {
                request.push(ATYP_IPV4);
                request.extend_from_slice(&ip.octets());
            }
            Some(Ip::V6(ip)) => {
                request.push(ATYP_IPV6);
                request.extend_from_slice(&ip.octets());
            }
            None => {
                request.push(ATYP_DOMAIN);
                request.push(u8::try_from(host.len()).map_err(|_| unexpected())?);
                request.extend_from_slice(host.as_bytes());
            }
        }
        request.extend_from_slice(&port.to_be_bytes());
        s.write_all(&request).await?;

        let mut reply = [0u8; 4];
        s.read_exact(&mut reply).await?;
        let [version, rep, _reserved, atyp] = reply;
        if version != SOCKS5 {
            return Err(unexpected());
        }
        if rep != 0 {
            return Err(Failure::Connect(
                format!(
                    "the proxy refused the target: {} (SOCKS reply {rep})",
                    socks_meaning(rep)
                ),
                ConnectReason::Other,
            ));
        }
        // The bound address is read whole and dropped, so the next byte is the database's.
        let bound = match atyp {
            ATYP_IPV4 => 4,
            ATYP_IPV6 => 16,
            ATYP_DOMAIN => usize::from(s.read_u8().await?),
            _ => return Err(unexpected()),
        };
        let mut rest = vec![0u8; bound + 2];
        s.read_exact(&mut rest).await?;
        Ok(())
    }
}

/// `host:port`, an IPv6 host bracketed.
fn target(host: &str, port: u16) -> String {
    if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    }
}

enum Ip {
    V4(Ipv4Addr),
    V6(Ipv6Addr),
}

/// The host as an IP literal, an IPv6 one with or without brackets.
fn ip_of(host: &str) -> Option<Ip> {
    if let Ok(ip) = host.parse::<Ipv4Addr>() {
        return Some(Ip::V4(ip));
    }
    let bare = host
        .strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .unwrap_or(host);
    bare.parse::<Ipv6Addr>().ok().map(Ip::V6)
}

/// The status code of an `HTTP/1.x <3 digits>[ reason]` status line; None for anything else.
fn status(head: &[u8]) -> Option<u16> {
    let line = head.split(|&b| b == b'\r').next()?;
    let rest = line.strip_prefix(b"HTTP/1.")?;
    let [minor, b' ', a, b, c, tail @ ..] = rest else {
        return None;
    };
    let digits = [*a, *b, *c];
    if !minor.is_ascii_digit()
        || !digits.iter().all(u8::is_ascii_digit)
        || !(tail.is_empty() || tail.starts_with(b" "))
    {
        return None;
    }
    Some(digits.iter().fold(0, |n, d| n * 10 + u16::from(d - b'0')))
}

/// What a SOCKS5 reply code means, per RFC 1928.
fn socks_meaning(rep: u8) -> &'static str {
    match rep {
        1 => "general failure",
        2 => "not allowed by the proxy's rules",
        3 => "network unreachable",
        4 => "host unreachable",
        5 => "connection refused",
        6 => "TTL expired",
        7 => "command not supported",
        8 => "address type not supported",
        _ => "unknown",
    }
}

#[cfg(test)]
mod tests;
