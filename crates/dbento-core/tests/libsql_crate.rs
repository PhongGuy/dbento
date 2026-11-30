//! What the libSQL client relies on in hyper 1.12, checked over an in-memory pipe.
#![cfg(feature = "libsql")]
use http_body_util::{BodyExt, Full};
use hyper::body::Bytes;
use hyper::{Method, Request, StatusCode};
use hyper_util::rt::TokioIo;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

// One HTTP/1.1 exchange as /v3/cursor has it: a bearer POST goes out, and a chunked NDJSON
// body comes back as data frames.
#[tokio::test]
async fn an_http1_client_posts_with_a_bearer_and_reads_a_chunked_body() {
    let (client_io, mut server_io) = tokio::io::duplex(64 * 1024);
    let server = tokio::spawn(async move {
        let mut seen = Vec::new();
        let mut buf = [0u8; 4096];
        while !seen.ends_with(b"{}") {
            let n = server_io.read(&mut buf).await.unwrap();
            assert!(n > 0, "the client closed before its body");
            seen.extend_from_slice(&buf[..n]);
        }
        server_io
            .write_all(
                b"HTTP/1.1 200 OK\r\ncontent-type: text/plain\r\ntransfer-encoding: chunked\r\n\r\n\
                  6\r\n{\"a\":1\r\n3\r\n}\n{\r\n6\r\n\"b\":2}\r\n0\r\n\r\n",
            )
            .await
            .unwrap();
        String::from_utf8(seen).unwrap()
    });
    let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(client_io))
        .await
        .unwrap();
    let driver = tokio::spawn(conn);
    let request = Request::builder()
        .method(Method::POST)
        .uri("/v3/cursor")
        .header(hyper::header::HOST, "db.example")
        .header(hyper::header::AUTHORIZATION, "Bearer x")
        .header(hyper::header::CONTENT_TYPE, "application/json")
        .body(Full::new(Bytes::from_static(b"{}")))
        .unwrap();
    let response = sender.send_request(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK, "status");
    let mut body = response.into_body();
    let mut data: Vec<u8> = Vec::new();
    while let Some(frame) = body.frame().await {
        if let Ok(chunk) = frame.unwrap().into_data() {
            data.extend_from_slice(&chunk);
        }
    }
    assert_eq!(data, b"{\"a\":1}\n{\"b\":2}", "the decoded body");
    let seen = server.await.unwrap();
    assert!(seen.starts_with("POST /v3/cursor HTTP/1.1\r\n"), "{seen}");
    assert!(
        seen.to_ascii_lowercase()
            .contains("\r\nauthorization: bearer x\r\n"),
        "{seen}"
    );
    drop(sender);
    driver.abort();
}
