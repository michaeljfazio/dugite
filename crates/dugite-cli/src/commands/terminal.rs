//! Texts from the chain, a peer or a file, made safe for the terminal: an escape sequence in one of
//! them could move the cursor, recolour or overwrite what the operator reads.

use std::borrow::Cow;

/// `text` with its control characters written as `\u{1b}`; line breaks and tabs stay.
pub(crate) fn printable(text: &str) -> Cow<'_, str> {
    escape(
        text,
        |c| c.is_control() && c != '\n' && c != '\t',
        |c| c.escape_unicode().to_string(),
    )
}

/// [`printable`] for a text that is one line of the output: its line breaks and tabs are escaped too,
/// so that it cannot look like the lines around it.
pub(super) fn printable_line(text: &str) -> Cow<'_, str> {
    escape(text, char::is_control, |c| c.escape_unicode().to_string())
}

/// `json`, a JSON document, with U+007F to U+009F written as `\u009b`. JSON lets them stand in a
/// string as they are, and terminals take U+009B for the start of an escape sequence. cardano-cli
/// 11.7.0.0 prints them as they are. The document means the same. Only for output: what is hashed or
/// signed keeps its bytes.
pub(super) fn printable_json(json: &str) -> Cow<'_, str> {
    escape(json, |c| matches!(c, '\u{7f}'..='\u{9f}'), json_escape)
}

/// `\u00xx`
pub(super) fn json_escape(c: char) -> String {
    format!("\\u{:04x}", u32::from(c))
}

fn escape(text: &str, unsafe_: fn(char) -> bool, write: fn(char) -> String) -> Cow<'_, str> {
    if !text.contains(unsafe_) {
        return text.into();
    }
    let mut out = String::with_capacity(text.len() + 8);
    for c in text.chars() {
        if unsafe_(c) {
            out.push_str(&write(c));
        } else {
            out.push(c);
        }
    }
    out.into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn control_characters_are_escaped_and_nothing_else() {
        let text = "a\u{1b}[31m\u{7}\u{9b}2J\rb\n\tcaf\u{e9} \\ \"";
        let safe = "a\\u{1b}[31m\\u{7}\\u{9b}2J\\u{d}b\n\tcaf\u{e9} \\ \"";
        assert_eq!(printable(text), safe);
        let line = "a\\u{1b}[31m\\u{7}\\u{9b}2J\\u{d}b\\u{a}\\u{9}caf\u{e9} \\ \"";
        assert_eq!(printable_line(text), line);
    }

    #[test]
    fn a_json_document_keeps_its_meaning() {
        let value = serde_json::json!({"a\u{9b}": "\u{1b}[0m \u{7f}\u{85}\u{a0}"});
        let json = serde_json::to_string_pretty(&value).unwrap();
        let safe = printable_json(&json);
        assert!(
            !safe.chars().any(|c| c.is_control() && c != '\n'),
            "{safe:?}"
        );
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&safe).unwrap(),
            value
        );
    }
}
