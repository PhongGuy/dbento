use std::time::Duration;

use aws_smithy_runtime_api::client::http::{HttpConnectorSettings, SharedHttpClient};
use aws_smithy_runtime_api::client::orchestrator::{HttpRequest, HttpResponse};
use aws_smithy_runtime_api::client::result::ConnectorError;
use aws_smithy_runtime_api::client::runtime_components::RuntimeComponentsBuilder;
use aws_smithy_types::body::SdkBody;
use aws_smithy_types::byte_stream::ByteStream;
use dbento_testkit::named_tls;
use rustls::pki_types::CertificateDer;
use tokio::net::TcpListener;

use super::fake_server::{Dials, FakeServer, ca_roots};
use super::*;

const NAME: &str = "dynamodb.test.invalid";

/// The client under test; every test builds it here so the seam's arguments live in one place.
fn client(dials: &Dials, port: u16, roots: Vec<CertificateDer<'static>>) -> SharedHttpClient {
    tunnelled_client_with(dials.to(port), roots)
}

async fn send_with(
    http: &SharedHttpClient,
    settings: &HttpConnectorSettings,
    uri: &str,
) -> Result<HttpResponse, ConnectorError> {
    let components = RuntimeComponentsBuilder::for_tests().build().unwrap();
    let connector = http.http_connector(settings, &components);
    let mut request = HttpRequest::new(SdkBody::from("{}"));
    request.set_method("POST").unwrap();
    request.set_uri(uri).unwrap();
    connector.call(request).await
}

async fn send(http: &SharedHttpClient, uri: &str) -> Result<HttpResponse, ConnectorError> {
    send_with(http, &HttpConnectorSettings::builder().build(), uri).await
}

async fn body(response: HttpResponse) -> String {
    let bytes = ByteStream::new(response.into_body())
        .collect()
        .await
        .unwrap()
        .into_bytes();
    String::from_utf8(bytes.to_vec()).unwrap()
}

#[tokio::test]
async fn https_dials_the_name_unresolved_and_sends_its_sni_without_alpn() {
    let tls = named_tls(&[NAME]);
    let server = FakeServer::start(Some(&tls), true, None).await;
    let dials = Dials::default();
    let http = client(&dials, server.port, ca_roots(&tls));
    let response = send(&http, &format!("https://{NAME}/")).await.unwrap();
    assert_eq!(response.status().as_u16(), 200);
    assert_eq!(body(response).await, fake_server::BODY);
    // A `.invalid` name cannot resolve here, so reaching the server proves it went to the dialler.
    assert_eq!(dials.dialled(), [(NAME.to_owned(), 443)]);
    let seen = server.seen();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].sni.as_deref(), Some(NAME));
    assert_eq!(seen[0].alpn, None, "no ALPN offered, so plain HTTP/1.1");
    assert!(
        seen[0].request_line.ends_with(" HTTP/1.1"),
        "{}",
        seen[0].request_line
    );
}

#[tokio::test]
async fn a_certificate_for_another_name_is_refused() {
    let tls = named_tls(&["other.test.invalid"]);
    let server = FakeServer::start(Some(&tls), true, None).await;
    let http = client(&Dials::default(), server.port, ca_roots(&tls));
    let e = send(&http, &format!("https://{NAME}/")).await.unwrap_err();
    assert!(format!("{e:?}").contains("NotValidForName"), "{e:?}");
    assert!(server.seen().is_empty());
}

#[tokio::test]
async fn a_certificate_from_an_untrusted_ca_is_refused() {
    let server_tls = named_tls(&[NAME]);
    let other_ca = named_tls(&[NAME]);
    let server = FakeServer::start(Some(&server_tls), true, None).await;
    let http = client(&Dials::default(), server.port, ca_roots(&other_ca));
    let e = send(&http, &format!("https://{NAME}/")).await.unwrap_err();
    // Test CAs share one subject name, so webpki tries the trusted CA's key and calls it a bad
    // signature; a CA under another name is an unknown issuer. Either way no chain is trusted.
    let text = format!("{e:?}");
    assert!(
        text.contains("UnknownIssuer") || text.contains("BadSignature"),
        "{e:?}"
    );
    assert!(server.seen().is_empty());
}

#[tokio::test]
async fn plain_http_travels_over_the_dialled_stream() {
    let server = FakeServer::start(None, true, None).await;
    let dials = Dials::default();
    let http = client(&dials, server.port, Vec::new());
    let response = send(&http, "http://127.0.0.1:8000/").await.unwrap();
    assert_eq!(body(response).await, fake_server::BODY);
    assert_eq!(dials.dialled(), [("127.0.0.1".to_owned(), 8000)]);
    assert_eq!(server.seen()[0].sni, None);
}

#[tokio::test]
async fn an_ipv6_host_is_dialled_without_brackets_and_http_defaults_to_80() {
    let server = FakeServer::start(None, true, None).await;
    let dials = Dials::default();
    let http = client(&dials, server.port, Vec::new());
    body(send(&http, "http://[::1]:8000/").await.unwrap()).await;
    body(send(&http, "http://localhost/").await.unwrap()).await;
    assert_eq!(
        dials.dialled(),
        [("::1".to_owned(), 8000), ("localhost".to_owned(), 80)]
    );
}

#[tokio::test]
async fn connectors_with_the_same_settings_share_one_pool() {
    let server = FakeServer::start(None, true, None).await;
    let dials = Dials::default();
    let http = client(&dials, server.port, Vec::new());
    for _ in 0..2 {
        // Read each body, so the connection goes back to the pool before the next request.
        body(send(&http, "http://127.0.0.1:8000/").await.unwrap()).await;
    }
    assert_eq!(
        dials.dialled().len(),
        1,
        "the second request reused the channel"
    );
    assert_eq!(server.seen().len(), 2);
}

#[tokio::test]
async fn a_dial_that_never_finishes_is_a_connect_timeout() {
    let pending: DialFn = Arc::new(|_, _| Box::pin(std::future::pending()));
    let http = tunnelled_client_with(pending, Vec::new());
    let settings = HttpConnectorSettings::builder()
        .connect_timeout(Duration::from_millis(300))
        .build();
    let e = send_with(&http, &settings, "http://127.0.0.1:8000/")
        .await
        .unwrap_err();
    assert!(e.is_timeout(), "{e:?}");
}

#[tokio::test]
async fn a_server_that_never_answers_is_a_read_timeout() {
    let silent = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = silent.local_addr().unwrap().port();
    let held = tokio::spawn(async move {
        let (socket, _) = silent.accept().await.unwrap();
        tokio::time::sleep(Duration::from_secs(30)).await;
        drop(socket);
    });
    let http = client(&Dials::default(), port, Vec::new());
    let settings = HttpConnectorSettings::builder()
        .read_timeout(Duration::from_millis(300))
        .build();
    let e = send_with(&http, &settings, "http://silent.test.invalid/")
        .await
        .unwrap_err();
    assert!(e.is_timeout(), "{e:?}");
    held.abort();
}
