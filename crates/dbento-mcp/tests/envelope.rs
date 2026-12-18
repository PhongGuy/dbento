//! The result envelope: every result and tool error is one fenced text block and nothing else.
use crate::common::{TestServer, text, unfence};
use serde_json::{Value, json};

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

// No tool may declare an output schema: a declared schema obliges structured results, which
// clients show the model in place of the fenced text.
#[tokio::test]
async fn no_tool_declares_an_output_schema() {
    let server = TestServer::sqlite("CREATE TABLE t(a INTEGER);", "").await;
    let tools = server.tools().await;
    assert_eq!(
        tools.len(),
        13,
        "thirteen tools: {:?}",
        tools.iter().map(|t| &t.name).collect::<Vec<_>>()
    );
    for tool in &tools {
        assert!(
            tool.output_schema.is_none(),
            "{} declares an output schema",
            tool.name
        );
    }
}

// Every tool answers with exactly one fenced text block and no structured copy, whether it
// succeeds or refuses. The table must name every listed tool, so a new tool fails until added.
#[tokio::test]
async fn every_tool_answers_with_one_fenced_text_block() {
    let server = TestServer::sqlite("CREATE TABLE t(a INTEGER);", "").await;
    let lite = json!({"connection": "lite"});
    let calls: Vec<(&str, Value)> = vec![
        ("list_connections", json!({})),
        ("list_databases", lite.clone()),
        ("list_schemas", lite.clone()),
        (
            "list_tables",
            json!({"connection": "lite", "schema": "main"}),
        ),
        (
            "describe_table",
            json!({"connection": "lite", "schema": "main", "table": "t"}),
        ),
        (
            "query",
            json!({"connection": "lite", "sql": "SELECT a FROM t"}),
        ),
        (
            "explain",
            json!({"connection": "lite", "sql": "SELECT a FROM t"}),
        ),
        ("list_saved_queries", json!({})),
        (
            "read_saved_query",
            json!({"path": "queries/lite/missing.sql"}),
        ),
        (
            "execute",
            json!({"connection": "lite", "sql": "INSERT INTO t VALUES (1)"}),
        ),
        ("get_limits", json!({})),
        ("set_limits", json!({"max_rows": 5})),
        (
            "export",
            json!({"connection": "lite", "sql": "SELECT a FROM t"}),
        ),
    ];
    let mut listed: Vec<String> = server
        .tools()
        .await
        .iter()
        .map(|t| t.name.to_string())
        .collect();
    let mut named: Vec<String> = calls.iter().map(|(n, _)| (*n).to_owned()).collect();
    listed.sort();
    named.sort();
    assert_eq!(named, listed, "the table covers exactly the listed tools");
    for (tool, args) in calls {
        let result = server
            .call_raw(tool, args)
            .await
            .unwrap_or_else(|e| panic!("{tool}: {e}"));
        assert!(
            result.structured_content.is_none(),
            "{tool}: structured copy: {result:?}"
        );
        assert_eq!(result.content.len(), 1, "{tool}: exactly one content block");
        let block = result.content[0]
            .as_text()
            .unwrap_or_else(|| panic!("{tool}: not text"))
            .text
            .clone();
        assert!(
            !block.starts_with("failed to deserialize"),
            "{tool}: rmcp argument error: {block}"
        );
        let _ = unfence(&block);
    }
}

// The instructions tell the client what every result looks like before it sees one.
#[tokio::test]
async fn instructions_describe_the_result_shape() {
    let server = TestServer::sqlite("CREATE TABLE t(a INTEGER);", "").await;
    let instructions = server.instructions().unwrap_or_default();
    assert!(
        instructions.contains(
            "Each tool result is one text block: a notice line, then the result as JSON between \
             `<untrusted-data-…>` tags carrying a per-call nonce."
        ),
        "{instructions}"
    );
}
