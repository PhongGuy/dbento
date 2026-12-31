//! Only the app writes the AI policy. The MCP server and the CLI that hosts it, which an AI can
//! reach, never name the writer.
use std::path::Path;

/// Whether any `.rs` file below `dir` names the policy's writer.
fn names_writer(dir: &Path) -> bool {
    std::fs::read_dir(dir).unwrap().any(|entry| {
        let path = entry.unwrap().path();
        if path.is_dir() {
            return names_writer(&path);
        }
        path.extension().is_some_and(|e| e == "rs")
            && std::fs::read_to_string(&path)
                .unwrap()
                .contains("edit_ai_policy")
    })
}

#[test]
fn no_code_an_ai_can_reach_writes_the_policy() {
    let crates = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let writes = |name: &str| names_writer(&crates.join(name).join("src"));
    assert!(writes("dbento-app"), "the scan finds the app's use");
    for name in ["dbento-mcp", "dbento-cli"] {
        assert!(!writes(name), "{name} names the policy's writer");
    }
}
