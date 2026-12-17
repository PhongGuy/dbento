//! The startup line naming the MCP client, built from text the client chose and so untrusted.

/// `dbento mcp: client <name> <version>` with both fields capped and their hidden characters escaped.
pub(crate) fn client_line(name: &str, version: &str) -> String {
    format!("dbento mcp: client {} {}", clean(name), clean(version))
}

/// Longest run of a field, in characters before escaping, so an escape is never split.
const FIELD_CAP: usize = 64;

// Cap first, then escape: a forged newline or bidi override cannot reach the terminal raw.
fn clean(field: &str) -> String {
    let mut out = String::new();
    for (i, c) in field.chars().enumerate() {
        if i == FIELD_CAP {
            out.push('…');
            break;
        }
        if c.is_control() || dbento_core::is_hidden_char(c) {
            out.extend(c.escape_unicode());
        } else {
            out.push(c);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_the_client() {
        assert_eq!(
            client_line("claude-code", "2.1.0"),
            "dbento mcp: client claude-code 2.1.0",
            "plain names pass"
        );
    }

    #[test]
    fn escapes_control_and_hidden_characters() {
        let line = client_line("evil\nforged line\u{202e}", "1\u{200b}");
        assert!(
            !line.contains('\n') && !line.contains('\u{202e}') && !line.contains('\u{200b}'),
            "{line}"
        );
        assert!(
            line.contains("\\u{a}") && line.contains("\\u{202e}") && line.contains("\\u{200b}"),
            "{line}"
        );
    }

    #[test]
    fn caps_each_field_at_64_characters() {
        let line = client_line(&"n".repeat(500), &"v".repeat(500));
        assert!(
            line.contains(&format!("{}…", "n".repeat(64))) && !line.contains(&"n".repeat(65)),
            "{line}"
        );
        assert!(
            line.contains(&format!("{}…", "v".repeat(64))) && !line.contains(&"v".repeat(65)),
            "{line}"
        );
    }
}
