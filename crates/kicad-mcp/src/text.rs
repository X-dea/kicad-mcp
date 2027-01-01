//! Shared content rules for PCB text and schematic annotations.

use anyhow::{Result, ensure};
use schemars::Schema;
use serde_json::{Value, json};

pub(crate) const TEXT_DESCRIPTION: &str =
    "Prefer `lines` for multiline text to avoid escaping line breaks.";
pub(crate) const LINES_DESCRIPTION: &str =
    r#"One string per line, e.g. `["A", "B"]`. Joined with LF. Omit `text`."#;
pub(crate) const HAS_CONTENT: &str = r"[^\r\n]";

// A required key alone would accept null, which Serde treats as absent.
pub(crate) fn content_choices() -> Value {
    json!([
        {"required": ["text"], "properties": {"text": {"type": "string"}}},
        {"required": ["lines"], "properties": {"lines": {"type": "array"}}}
    ])
}

pub(crate) fn lines_schema(schema: &mut Schema) {
    schema.insert("contains".into(), json!({"minLength": 1}));
    // Some regex engines match $ before a trailing LF.
    schema.insert(
        "items".into(),
        json!({"type": "string", "not": {"pattern": r"[\r\n]"}}),
    );
}

pub(crate) fn resolve_content(
    text: Option<&str>,
    lines: Option<&[String]>,
    kind: &str,
) -> Result<String> {
    match (text, lines) {
        (Some(text), None) => {
            ensure!(
                !text.trim_matches(['\r', '\n']).is_empty(),
                "{kind} requires at least one non-empty line"
            );
            if text.contains('\r') {
                Ok(text.replace("\r\n", "\n").replace('\r', "\n"))
            } else {
                Ok(text.to_owned())
            }
        }
        (None, Some(lines)) => {
            ensure!(
                lines.iter().any(|line| !line.is_empty()),
                "{kind} `lines` requires at least one non-empty line"
            );
            ensure!(
                !lines.iter().any(|line| line.contains(['\r', '\n'])),
                "{kind} `lines` entries must be single lines. Split at each line break"
            );
            Ok(lines.join("\n"))
        }
        _ => anyhow::bail!("{kind} requires exactly one of `text` or `lines`"),
    }
}

#[cfg(test)]
mod tests {
    use super::resolve_content;

    #[test]
    fn text_normalizes_line_endings_and_preserves_blank_lines() {
        assert_eq!(
            resolve_content(Some("A\r\n\rB\n"), None, "test text").expect("mixed line endings"),
            "A\n\nB\n"
        );
        let lines = ["A".into(), String::new(), "B".into(), String::new()];
        assert_eq!(
            resolve_content(None, Some(&lines), "test text").expect("blank lines"),
            "A\n\nB\n"
        );
    }

    #[test]
    fn text_requires_exactly_one_source_with_content() {
        assert!(resolve_content(None, None, "test text").is_err());
        assert!(resolve_content(Some("A"), Some(&["B".into()]), "test text").is_err());
        assert!(resolve_content(Some(""), None, "test text").is_err());
        assert!(resolve_content(None, Some(&[]), "test text").is_err());
        let blank_lines = [String::new(), String::new()];
        assert!(resolve_content(None, Some(&blank_lines), "test text").is_err());
    }

    #[test]
    fn line_breaks_alone_do_not_create_text_items() {
        for breaks in ["\n", "\r", "\r\n", "\n\r\n"] {
            assert!(resolve_content(Some(breaks), None, "test text").is_err());
            let lines = [breaks.to_owned(), String::new()];
            assert!(resolve_content(None, Some(&lines), "test text").is_err());
        }
    }

    #[test]
    fn each_array_entry_represents_exactly_one_line() {
        for line in ["A\r", "A\n", "A\r\nB"] {
            let lines = [line.to_owned(), "C".into()];
            assert!(resolve_content(None, Some(&lines), "test text").is_err());
        }
    }
}
