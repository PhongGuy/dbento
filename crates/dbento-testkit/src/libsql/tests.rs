use super::{libsql_server, private_libsql_server};

#[tokio::test]
async fn handles_share_one_loopback_container_until_the_last_one_drops() {
    let a = libsql_server().await;
    let b = libsql_server().await;
    assert_eq!(
        a.container_id(),
        b.container_id(),
        "one container per process"
    );
    assert_eq!(a.url(), b.url(), "one server");
    assert!(a.url().starts_with("http://127.0.0.1:"), "{}", a.url());
    assert_eq!(
        crate::published_ips(a.container_id()).await,
        ["127.0.0.1"],
        "published on loopback only"
    );
    let first = a.container_id().to_owned();
    drop(a);
    drop(b);
    let c = libsql_server().await;
    assert_ne!(
        c.container_id(),
        first,
        "the last drop removed the old container"
    );
}

// Takes no shared handle, which would keep alive the container the test above expects to go.
#[tokio::test]
async fn private_servers_are_never_shared() {
    let (a, b) = tokio::join!(private_libsql_server(), private_libsql_server());
    assert_ne!(a.container_id(), b.container_id());
    assert_ne!(a.url(), b.url());
}

/// The panic message a spawned future ended with.
async fn panic_of(task: impl std::future::Future<Output = ()> + Send + 'static) -> String {
    let payload = tokio::spawn(task)
        .await
        .expect_err("the future panics")
        .into_panic();
    payload
        .downcast_ref::<String>()
        .cloned()
        .or_else(|| payload.downcast_ref::<&str>().map(|s| (*s).to_owned()))
        .unwrap_or_default()
}

#[tokio::test]
async fn a_server_that_accepts_and_never_answers_times_out_on_the_read() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    // Holds the accepted socket open without a byte of reply.
    let holder = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        tokio::time::sleep(std::time::Duration::from_secs(60)).await;
        drop(socket);
    });
    let started = std::time::Instant::now();
    let request = b"POST / HTTP/1.1\r\nauthorization: Bearer SENTINEL-TOKEN\r\n\r\n".to_vec();
    let message = panic_of(async move {
        super::exchange(&addr, &request, std::time::Duration::from_millis(300)).await;
    })
    .await;
    holder.abort();
    assert!(
        started.elapsed() < std::time::Duration::from_secs(5),
        "the timeout bounds the wait"
    );
    assert!(message.contains("reading"), "names the step: {message}");
    assert!(
        !message.contains("SENTINEL") && !message.contains("POST"),
        "never quotes the request: {message}"
    );
}

const OK: &str = r#"{"type":"ok","response":{"type":"execute","result":{}}}"#;
const CLOSE: &str = r#"{"type":"ok","response":{"type":"close"}}"#;

fn reply(results: &[&str]) -> Vec<u8> {
    let body = format!(
        r#"{{"baton":null,"base_url":null,"results":[{}]}}"#,
        results.join(",")
    );
    format!(
        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{body}",
        body.len()
    )
    .into_bytes()
}

#[test]
fn a_reply_with_every_result_ok_passes() {
    super::check_reply(&["CREATE TABLE t(x)"], &reply(&[OK, CLOSE]));
}

#[test]
fn a_chunked_reply_is_reassembled_before_parsing() {
    let body = format!(r#"{{"baton":null,"base_url":null,"results":[{OK},{CLOSE}]}}"#);
    let (a, b) = body.split_at(body.find("\"type\"").unwrap() + 3);
    let raw = format!(
        "HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\n\r\n{:x}\r\n{a}\r\n{:x}\r\n{b}\r\n0\r\n\r\n",
        a.len(),
        b.len()
    );
    super::check_reply(&["CREATE TABLE t(x)"], raw.as_bytes());
}

#[test]
#[should_panic(expected = "INSERT INTO missing")]
fn a_reply_with_an_error_result_panics_naming_the_statements() {
    let error =
        r#"{"type":"error","error":{"message":"no such table: missing","code":"SQLITE_ERROR"}}"#;
    super::check_reply(&["INSERT INTO missing VALUES (1)"], &reply(&[error, CLOSE]));
}

#[test]
#[should_panic(expected = "2 results")]
fn a_reply_with_too_few_results_panics() {
    super::check_reply(&["CREATE TABLE t(x)"], &reply(&[OK]));
}
