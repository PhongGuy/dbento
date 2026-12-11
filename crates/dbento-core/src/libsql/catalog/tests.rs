use super::schemas;
use crate::Secret;
use crate::introspect::IntrospectError;
use crate::libsql::client::Client;
use crate::libsql::fake::{conn, reply, serve};

#[tokio::test]
async fn a_server_failure_is_an_unexpected_catalog_answer_without_the_token() {
    let fake = serve(vec![reply(
        "500 Internal Server Error",
        "",
        r#"{"error":"invalid utf-8 sequence of 1 bytes from index 0"}"#,
    )])
    .await;
    let client = Client::new(&conn(&fake.url), Some(&Secret::new("tok-123")), None).unwrap();
    match schemas(&client).await {
        Err(IntrospectError::Unexpected { message }) => {
            assert!(
                message.contains("500")
                    && message.contains("utf-8")
                    && !message.contains("tok-123"),
                "{message}"
            );
        }
        other => panic!("{other:?}"),
    }
    let seen = fake.seen.await.unwrap();
    assert!(
        seen[0].contains(r#""baton":null"#) && seen[0].contains(r#""type":"close""#),
        "a throwaway stream"
    );
}
