//! The `export` tool: one read-only statement's whole result streamed to a server-named file.

#[cfg_attr(not(test), expect(dead_code, reason = "the export tool uses it next"))]
mod folder;
