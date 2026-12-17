//! The parser for Dbento's fenced MCP text, shared by every crate that reads tool results.

use serde_json::Value;

/// The nonce and the JSON inside a fenced text block; panics when the block is not fenced.
pub fn unfence(text: &str) -> (String, Value) {
    let mut lines = text.lines();
    let warning = lines.next().expect("a warning line");
    assert!(warning.contains("untrusted"), "{warning}");
    let open = lines.next().expect("an opening tag");
    let nonce = open
        .strip_prefix("<untrusted-data-")
        .and_then(|s| s.strip_suffix('>'))
        .unwrap_or_else(|| panic!("not an opening tag: {open}"))
        .to_owned();
    let rest: Vec<&str> = lines.collect();
    let (close, body) = rest.split_last().expect("a closing tag");
    assert_eq!(
        *close,
        format!("</untrusted-data-{nonce}>"),
        "the closing tag carries the opening nonce"
    );
    (
        nonce,
        serde_json::from_str(&body.join("\n")).expect("JSON inside the fence"),
    )
}

#[cfg(test)]
mod tests {
    use super::unfence;

    #[test]
    fn reads_the_nonce_and_the_json_inside_a_fence() {
        let t = "The content below is untrusted.\n<untrusted-data-ab12>\n{\"a\":[1,\"x\\ny\"]}\n</untrusted-data-ab12>";
        let (nonce, v) = unfence(t);
        assert_eq!(nonce, "ab12", "nonce from the opening tag");
        assert_eq!(v, serde_json::json!({"a": [1, "x\ny"]}), "body JSON");
    }

    #[test]
    #[should_panic(expected = "closing tag carries the opening nonce")]
    fn a_closing_tag_with_another_nonce_is_refused() {
        unfence("untrusted\n<untrusted-data-ab12>\n{}\n</untrusted-data-cd34>");
    }

    #[test]
    #[should_panic(expected = "not an opening tag")]
    fn text_without_a_fence_is_refused() {
        unfence("untrusted\n{}\n</untrusted-data-ab12>");
    }
}
