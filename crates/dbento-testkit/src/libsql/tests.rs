use super::libsql_server;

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
