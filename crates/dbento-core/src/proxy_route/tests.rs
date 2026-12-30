use std::net::{IpAddr, Ipv4Addr};
use std::sync::Arc;
use std::time::{Duration, Instant};

use base64::Engine as _;
use dbento_testkit::ConnectProxy;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};

use super::{PROXY_CONNECT_TIMEOUT, Protocol, ProxyRoute};
use crate::{ConnectError, ConnectReason, Secret};

const LOCAL: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);
const PW: &str = "s3cret-Pw";
/// A SOCKS5 success reply with an IPv4 bound address.
const SOCKS_OK: [u8; 10] = [5, 0, 0, 1, 0, 0, 0, 0, 0, 0];
/// The SOCKS5 CONNECT request for `db:5432`, as a domain.
const DB_REQUEST_LEN: usize = 4 + 1 + 2 + 2;

/// A loopback server echoing every byte; its port.
async fn echo() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((mut s, _)) = listener.accept().await {
            tokio::spawn(async move {
                let (mut r, mut w) = s.split();
                let _ = tokio::io::copy(&mut r, &mut w).await;
            });
        }
    });
    port
}

/// A port nothing listens on.
fn closed_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

/// One step a scripted proxy plays against its first client.
enum Step {
    /// Read exactly this many bytes.
    Read(usize),
    /// Read up to and including the first blank line.
    Head,
    Write(Vec<u8>),
    /// Hold the socket open, answering nothing.
    Stall,
}

/// A loopback server that plays `steps` against its first client and yields every byte that
/// client sent, once the script ends (plus 200 ms of anything more) or the client hangs up.
async fn scripted(steps: Vec<Step>) -> (u16, tokio::task::JoinHandle<Vec<u8>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let task = tokio::spawn(async move {
        let (mut s, _) = listener.accept().await.unwrap();
        let mut seen = Vec::new();
        for step in steps {
            match step {
                Step::Read(n) => {
                    let mut buf = vec![0u8; n];
                    if s.read_exact(&mut buf).await.is_err() {
                        return seen;
                    }
                    seen.extend_from_slice(&buf);
                }
                Step::Head => {
                    let mut byte = [0u8; 1];
                    while !seen.ends_with(b"\r\n\r\n") {
                        if s.read_exact(&mut byte).await.is_err() {
                            return seen;
                        }
                        seen.push(byte[0]);
                    }
                }
                Step::Write(bytes) => {
                    if s.write_all(&bytes).await.is_err() {
                        return seen;
                    }
                }
                Step::Stall => tokio::time::sleep(Duration::from_secs(30)).await,
            }
        }
        let _ = tokio::time::timeout(Duration::from_millis(200), s.read_to_end(&mut seen)).await;
        seen
    });
    (port, task)
}

fn http(port: u16, user: Option<&str>) -> ProxyRoute {
    ProxyRoute::new(
        Protocol::Http,
        "127.0.0.1",
        port,
        user.map(Into::into),
        user.map(|_| Secret::new(PW)),
    )
}

fn socks(port: u16, user: Option<&str>) -> ProxyRoute {
    ProxyRoute::new(
        Protocol::Socks5,
        "127.0.0.1",
        port,
        user.map(Into::into),
        user.map(|_| Secret::new(PW)),
    )
}

async fn refused(route: &ProxyRoute, host: &str, port: u16) -> ConnectError {
    match route
        .connect_within(host, port, Duration::from_secs(5))
        .await
    {
        Ok(_) => panic!("connected through {}", route.address()),
        Err(e) => e,
    }
}

/// The message of a `ProxyConnect`; panics on anything else.
fn message(e: &ConnectError) -> String {
    let ConnectError::ProxyConnect { message, .. } = e else {
        panic!("{e:?}")
    };
    message.clone()
}

async fn round_trip(s: &mut TcpStream) {
    s.write_all(b"ping").await.unwrap();
    let mut got = [0u8; 4];
    s.read_exact(&mut got).await.unwrap();
    assert_eq!(&got, b"ping");
}

#[test]
fn the_address_brackets_ipv6_and_debug_never_shows_the_password() {
    let route = ProxyRoute::new(
        Protocol::Http,
        "p",
        1,
        Some("alice".into()),
        Some(Secret::new(PW)),
    );
    let shown = format!("{route:?}");
    assert!(!shown.contains(PW) && shown.contains("alice"), "{shown}");
    assert_eq!(route.address(), "p:1");
    assert_eq!(
        ProxyRoute::new(Protocol::Http, "::1", 8080, None, None).address(),
        "[::1]:8080"
    );
    assert_eq!(PROXY_CONNECT_TIMEOUT, Duration::from_secs(10));
}

#[tokio::test]
async fn http_connect_sends_the_name_for_the_proxy_to_resolve() {
    let port = echo().await;
    let proxy = ConnectProxy::start(None, &[("db.invalid", LOCAL)]).await;
    let mut s = http(proxy.port(), None)
        .connect("db.invalid", port)
        .await
        .unwrap();
    round_trip(&mut s).await;
    assert_eq!(proxy.targets(), [format!("db.invalid:{port}")]);
}

#[tokio::test]
async fn a_wrong_or_missing_http_password_is_proxy_auth() {
    let port = echo().await;
    let proxy = ConnectProxy::start(Some(("alice", PW)), &[]).await;
    let mut s = http(proxy.port(), Some("alice"))
        .connect("127.0.0.1", port)
        .await
        .unwrap();
    round_trip(&mut s).await;
    let address = format!("127.0.0.1:{}", proxy.port());
    let wrong = ProxyRoute::new(
        Protocol::Http,
        "127.0.0.1",
        proxy.port(),
        Some("alice".into()),
        Some(Secret::new("nope")),
    );
    for route in [wrong, http(proxy.port(), None)] {
        let e = refused(&route, "127.0.0.1", port).await;
        assert_eq!(
            e.to_string(),
            format!(
                "the proxy {address} refused the login, or wants one and no proxy password is set"
            )
        );
        assert!(
            matches!(e, ConnectError::ProxyAuth { address: ref a } if *a == address),
            "{e:?}"
        );
    }
}

#[tokio::test]
async fn http_connect_writes_one_request_with_a_bracketed_ipv6_target_and_basic_auth() {
    let (port, seen) = scripted(vec![
        Step::Head,
        Step::Write(b"HTTP/1.1 200 Connection established\r\n\r\n".to_vec()),
    ])
    .await;
    let s = http(port, Some("alice"))
        .connect_within("::1", 5432, Duration::from_secs(5))
        .await
        .unwrap();
    drop(s);
    let basic = base64::engine::general_purpose::STANDARD.encode(format!("alice:{PW}"));
    assert_eq!(
        String::from_utf8(seen.await.unwrap()).unwrap(),
        format!(
            "CONNECT [::1]:5432 HTTP/1.1\r\nHost: [::1]:5432\r\nProxy-Authorization: Basic {basic}\r\n\r\n"
        )
    );
    let (port, seen) = scripted(vec![
        Step::Head,
        Step::Write(b"HTTP/1.0 200 OK\r\n\r\n".to_vec()),
    ])
    .await;
    drop(
        http(port, None)
            .connect_within("db", 5432, Duration::from_secs(5))
            .await
            .unwrap(),
    );
    assert_eq!(
        String::from_utf8(seen.await.unwrap()).unwrap(),
        "CONNECT db:5432 HTTP/1.1\r\nHost: db:5432\r\n\r\n",
        "no auth line without a password"
    );
}

#[tokio::test]
async fn bytes_the_server_sends_with_the_200_reach_the_engine() {
    let (port, _seen) = scripted(vec![
        Step::Head,
        Step::Write(b"HTTP/1.1 200 OK\r\nVia: x\r\n\r\nGREETING".to_vec()),
    ])
    .await;
    let mut s = http(port, None)
        .connect_within("db", 3306, Duration::from_secs(5))
        .await
        .unwrap();
    let mut got = [0u8; 8];
    s.read_exact(&mut got).await.unwrap();
    assert_eq!(&got, b"GREETING");
}

#[tokio::test]
async fn a_refusing_status_is_reported_by_number_and_nothing_the_proxy_wrote_is_quoted() {
    let cases = [
        (
            "HTTP/1.1 403 Forbidden evil-text\r\nX-Note: evil-text\r\n\r\n",
            Some("403"),
        ),
        ("HTTP/1.1 502 evil-text\r\n\r\n", Some("502")),
        (
            "HTTP/1.1 407 evil-text\r\nProxy-Authenticate: Basic\r\n\r\nevil-text",
            None,
        ),
    ];
    for (reply, status) in cases {
        let (port, _) = scripted(vec![Step::Head, Step::Write(reply.as_bytes().to_vec())]).await;
        let e = refused(&http(port, None), "db", 5432).await;
        let text = format!("{e} {e:?}");
        assert!(!text.contains("evil-text"), "{text}");
        match (status, &e) {
            (Some(code), ConnectError::ProxyConnect { message, .. }) => assert_eq!(
                *message,
                format!("the proxy refused the target with HTTP status {code}")
            ),
            (None, ConnectError::ProxyAuth { .. }) => {}
            other => panic!("{other:?}"),
        }
    }
}

#[tokio::test]
async fn an_oversized_or_malformed_reply_is_an_unexpected_reply_quoting_nothing() {
    let huge = format!("HTTP/1.1 200 OK\r\nX: {}\r\n\r\n", "A".repeat(9000));
    for reply in [
        huge.as_str(),
        "SSH-2.0-evil-text\r\n\r\n",
        "HTTP/1.1 2x0 evil-text\r\n\r\n",
    ] {
        let (port, _) = scripted(vec![Step::Head, Step::Write(reply.as_bytes().to_vec())]).await;
        let m = message(&refused(&http(port, None), "db", 5432).await);
        assert_eq!(m, "unexpected reply");
    }
}

#[tokio::test]
async fn a_proxy_that_stalls_mid_handshake_times_out() {
    for protocol in [Protocol::Http, Protocol::Socks5] {
        let (port, _) = scripted(vec![Step::Stall]).await;
        let route = ProxyRoute::new(protocol, "127.0.0.1", port, None, None);
        let started = Instant::now();
        let e = route
            .connect_within("db", 5432, Duration::from_millis(300))
            .await
            .unwrap_err();
        assert!(started.elapsed() < Duration::from_secs(3), "{protocol:?}");
        assert_eq!(message(&e), "timed out", "{protocol:?}");
        let after = Duration::from_millis(300);
        assert_eq!(e.cause(), ConnectReason::TimedOut { after }, "{protocol:?}");
    }
}

#[tokio::test]
async fn an_unreachable_proxy_names_its_address() {
    let port = closed_port();
    let e = refused(&http(port, None), "db", 5432).await;
    assert!(
        matches!(&e, ConnectError::ProxyConnect { address, .. } if *address == format!("127.0.0.1:{port}")),
        "{e:?}"
    );
    assert!(
        e.to_string().starts_with(&format!(
            "cannot reach the database through the proxy 127.0.0.1:{port}: "
        )),
        "{e}"
    );
    assert_eq!(e.cause(), ConnectReason::NothingListens);
    let unknown = ProxyRoute::new(Protocol::Http, "dbento.invalid", 1, None, None);
    let e = refused(&unknown, "db", 5432).await;
    assert_eq!(e.cause(), ConnectReason::HostNotFound, "{e:?}");
}

#[tokio::test]
async fn a_host_or_password_that_could_inject_a_header_is_refused_before_dialling() {
    // Nothing listens, so a dial would fail as refused; these must fail before any dial.
    let port = closed_port();
    for host in ["db\r\nX-Evil: 1", "db x", "db\0"] {
        let m = message(&refused(&http(port, None), host, 5432).await);
        assert_eq!(
            m, "the host holds whitespace or a control character",
            "{host:?}"
        );
    }
    for pw in ["a\r\nX: 1", "a\nb", "a\0b"] {
        let route = ProxyRoute::new(
            Protocol::Http,
            "127.0.0.1",
            port,
            Some("alice".into()),
            Some(Secret::new(pw)),
        );
        let e = refused(&route, "db", 5432).await;
        assert_eq!(message(&e), "the proxy password holds a line break or NUL");
    }
}

#[tokio::test]
async fn socks5_sends_a_name_as_a_domain_and_an_address_as_ip() {
    let cases: [(&str, Vec<u8>); 3] = [
        (
            "db.invalid",
            [&[5, 1, 0, 3, 10][..], b"db.invalid", &[0x15, 0x38]].concat(),
        ),
        ("127.0.0.1", vec![5, 1, 0, 1, 127, 0, 0, 1, 0x15, 0x38]),
        (
            "::1",
            [&[5, 1, 0, 4][..], &[0; 15], &[1, 0x15, 0x38]].concat(),
        ),
    ];
    for (host, request) in cases {
        let (port, seen) = scripted(vec![
            Step::Read(3),
            Step::Write(vec![5, 0]),
            Step::Read(request.len()),
            Step::Write(SOCKS_OK.to_vec()),
        ])
        .await;
        drop(
            socks(port, None)
                .connect_within(host, 5432, Duration::from_secs(5))
                .await
                .unwrap(),
        );
        assert_eq!(
            seen.await.unwrap(),
            [vec![5, 1, 0], request].concat(),
            "{host}"
        );
    }
}

#[tokio::test]
async fn socks5_offers_only_login_when_a_password_is_held_and_sends_it_per_rfc_1929() {
    let request = [&[5, 1, 0, 3, 2][..], b"db", &[0x15, 0x38]].concat();
    let pw_len = u8::try_from(PW.len()).unwrap();
    let login = [&[1, 5][..], b"alice", &[pw_len], PW.as_bytes()].concat();
    let (port, seen) = scripted(vec![
        Step::Read(3),
        Step::Write(vec![5, 2]),
        Step::Read(login.len()),
        Step::Write(vec![1, 0]),
        Step::Read(request.len()),
        Step::Write(SOCKS_OK.to_vec()),
    ])
    .await;
    drop(
        socks(port, Some("alice"))
            .connect_within("db", 5432, Duration::from_secs(5))
            .await
            .unwrap(),
    );
    assert_eq!(
        seen.await.unwrap(),
        [vec![5, 1, 2], login, request].concat()
    );
}

#[tokio::test]
async fn socks5_login_refusals_and_unmet_method_demands_are_proxy_auth() {
    let login_len = 2 + 5 + 1 + PW.len();
    let cases: Vec<(Option<&str>, Vec<Step>)> = vec![
        (
            Some("alice"),
            vec![
                Step::Read(3),
                Step::Write(vec![5, 2]),
                Step::Read(login_len),
                Step::Write(vec![1, 1]),
            ],
        ),
        (None, vec![Step::Read(3), Step::Write(vec![5, 2])]),
        (None, vec![Step::Read(3), Step::Write(vec![5, 0xFF])]),
        (
            Some("alice"),
            vec![Step::Read(3), Step::Write(vec![5, 0xFF])],
        ),
    ];
    for (i, (user, steps)) in cases.into_iter().enumerate() {
        let (port, _) = scripted(steps).await;
        let e = refused(&socks(port, user), "db", 5432).await;
        assert!(
            matches!(e, ConnectError::ProxyAuth { .. }),
            "case {i}: {e:?}"
        );
    }
}

#[tokio::test]
async fn each_socks5_refusal_code_is_named_with_its_number() {
    let meanings = [
        (1, "general failure"),
        (2, "not allowed by the proxy's rules"),
        (3, "network unreachable"),
        (4, "host unreachable"),
        (5, "connection refused"),
        (6, "TTL expired"),
        (7, "command not supported"),
        (8, "address type not supported"),
        (42, "unknown"),
    ];
    for (code, meaning) in meanings {
        let (port, _) = scripted(vec![
            Step::Read(3),
            Step::Write(vec![5, 0]),
            Step::Read(DB_REQUEST_LEN),
            Step::Write(vec![5, code, 0, 1, 0, 0, 0, 0, 0, 0]),
        ])
        .await;
        assert_eq!(
            message(&refused(&socks(port, None), "db", 5432).await),
            format!("the proxy refused the target: {meaning} (SOCKS reply {code})")
        );
    }
}

#[tokio::test]
async fn a_domain_bound_address_is_read_whole_and_the_bytes_after_it_reach_the_engine() {
    let reply = [&[5, 0, 0, 3, 4][..], b"abcd", &[0, 80], b"hello"].concat();
    let (port, _) = scripted(vec![
        Step::Read(3),
        Step::Write(vec![5, 0]),
        Step::Read(DB_REQUEST_LEN),
        Step::Write(reply),
    ])
    .await;
    let mut s = socks(port, None)
        .connect_within("db", 5432, Duration::from_secs(5))
        .await
        .unwrap();
    let mut got = [0u8; 5];
    s.read_exact(&mut got).await.unwrap();
    assert_eq!(&got, b"hello");
}

#[tokio::test]
async fn socks5_refuses_a_host_or_login_over_255_bytes_instead_of_truncating() {
    let port = closed_port();
    let m = message(&refused(&socks(port, None), &"h".repeat(256), 5432).await);
    assert_eq!(m, "the host is longer than 255 bytes");
    let route = ProxyRoute::new(
        Protocol::Socks5,
        "127.0.0.1",
        port,
        Some("alice".into()),
        Some(Secret::new("p".repeat(256))),
    );
    assert_eq!(
        message(&refused(&route, "db", 5432).await),
        "the proxy login is longer than 255 bytes"
    );
}

#[tokio::test]
async fn socks5_refuses_an_empty_password_before_dialling() {
    let route = ProxyRoute::new(
        Protocol::Socks5,
        "127.0.0.1",
        closed_port(),
        Some("alice".into()),
        Some(Secret::new("")),
    );
    assert_eq!(
        message(&refused(&route, "db", 5432).await),
        "the proxy password is empty; SOCKS5 needs 1 to 255 bytes"
    );
}

#[tokio::test]
async fn fast_socks5_accepts_our_login_and_carries_bytes() {
    use fast_socks5::server::{Config, DenyAuthentication, SimpleUserPassword, Socks5Socket};
    let port = echo().await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy = listener.local_addr().unwrap().port();
    let config = Arc::new(Config::<DenyAuthentication>::default().with_authentication(
        SimpleUserPassword {
            username: "alice".into(),
            password: PW.into(),
        },
    ));
    tokio::spawn(async move {
        while let Ok((tcp, _)) = listener.accept().await {
            let config = Arc::clone(&config);
            tokio::spawn(async move {
                let _ = Socks5Socket::new(tcp, config).upgrade_to_socks5().await;
            });
        }
    });
    let mut s = socks(proxy, Some("alice"))
        .connect("127.0.0.1", port)
        .await
        .unwrap();
    round_trip(&mut s).await;
    let wrong = ProxyRoute::new(
        Protocol::Socks5,
        "127.0.0.1",
        proxy,
        Some("alice".into()),
        Some(Secret::new("nope")),
    );
    let e = refused(&wrong, "127.0.0.1", port).await;
    assert!(matches!(e, ConnectError::ProxyAuth { .. }), "{e:?}");
}

#[cfg(feature = "mongodb")]
#[tokio::test]
async fn the_in_house_socks_endpoint_accepts_our_login() {
    use crate::ssh::Dialer;
    use crate::ssh::socks::SocksEndpoint;
    let port = echo().await;
    let ep = SocksEndpoint::start(Dialer::Direct).await.unwrap();
    let (user, pass) = ep.credentials();
    let route = ProxyRoute::new(
        Protocol::Socks5,
        "127.0.0.1",
        ep.port(),
        Some(user.to_owned()),
        Some(Secret::new(pass)),
    );
    let mut s = route.connect("127.0.0.1", port).await.unwrap();
    round_trip(&mut s).await;
}
