//! The result envelope: every result and tool error is one fenced text block and nothing else.
use crate::common::{TestServer, text, unfence};
use serde_json::json;

// A cell holding a bidi override, a zero-width space and a Unicode tag character reaches the
// client only as escapes, and parses back to the exact original string.
#[tokio::test]
async fn hidden_characters_leave_only_as_escapes() {
    let cell = "a\u{202e}b\u{200b}c\u{e0041}d";
    let server = TestServer::sqlite(
        &format!("CREATE TABLE t(v TEXT); INSERT INTO t VALUES ('{cell}');"),
        "",
    )
    .await;
    let result = server
        .call(
            "query",
            json!({"connection": "lite", "sql": "SELECT v FROM t"}),
        )
        .await;
    let wire = serde_json::to_string(&result).expect("serializes");
    for raw in ['\u{202e}', '\u{200b}', '\u{e0041}'] {
        assert!(!wire.contains(raw), "{raw:?} reached the wire raw: {wire}");
    }
    assert!(result.structured_content.is_none(), "no structured copy");
    let (_, body) = unfence(&text(&result));
    assert_eq!(body["rows"][0][0], cell, "the value round-trips: {body}");
}

// A tool error is fenced the same way and carries no structured copy.
#[tokio::test]
async fn a_tool_error_is_one_fenced_text_block() {
    let server = TestServer::sqlite("CREATE TABLE t(a INTEGER);", "").await;
    let result = server
        .call_raw("query", json!({"connection": "nope", "sql": "SELECT 1"}))
        .await
        .expect("a result");
    assert_eq!(result.is_error, Some(true), "an error result");
    assert!(
        result.structured_content.is_none(),
        "no structured copy: {result:?}"
    );
    assert_eq!(result.content.len(), 1, "exactly one content block");
    let (_, body) = unfence(&text(&result));
    assert!(body["error"]["code"].is_string(), "{body}");
}
