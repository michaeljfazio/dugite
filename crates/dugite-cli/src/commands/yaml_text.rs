//! How cardano-cli writes a text in YAML: the style that `Data.Yaml` asks for, and what libyaml's
//! emitter (`yaml_emitter_analyze_scalar`, `yaml_emitter_select_scalar_style`) makes of it.
//!
//! Some of these texts come from others, for example the URL of a pool. A control character must
//! never reach the terminal as it is.
//!
//! Keys are written by the same rules. libyaml never folds a key or makes a literal block of it, so a
//! key with a line break or of more than 80 columns would be laid out differently. The keys here are
//! field names, hashes and ids.

/// libyaml's `best_width`: a space behind this column becomes a line break.
const BEST_WIDTH: usize = 80;

#[derive(Clone, Copy, PartialEq)]
enum Style {
    Plain,
    SingleQuoted,
    DoubleQuoted,
    Literal,
}

/// Append `text` to `out`. Its further lines, if it has any, are indented by `indent`.
pub(super) fn write(text: &str, indent: usize, out: &mut String) {
    match style(text) {
        Style::Literal => write_literal(text, indent, out),
        style => write_flow(text, style, indent, out),
    }
}

/// End the line of a text. The line break at the end of a literal text has done that already.
pub(super) fn end_line(text: &str, out: &mut String) {
    if !(style(text) == Style::Literal && text.ends_with(is_break)) {
        out.push('\n');
    }
}

fn is_break(c: char) -> bool {
    matches!(c, '\n' | '\r' | '\u{85}' | '\u{2028}' | '\u{2029}')
}

/// libyaml's `IS_BLANKZ`; `None` is the end of the text.
fn is_blank(c: Option<char>) -> bool {
    c.is_none_or(|c| matches!(c, ' ' | '\t' | '\0') || is_break(c))
}

/// libyaml's `IS_PRINTABLE`, which ends at U+FFFF and leaves out the tab.
fn is_printable(c: char) -> bool {
    matches!(c, '\n' | ' '..='~' | '\u{a0}'..='\u{fffd}') && c != '\u{feff}'
}

fn style(text: &str) -> Style {
    let mut indicators = text.starts_with("---") || text.starts_with("...");
    let (mut special, mut breaks) = (false, false);
    let (mut break_space, mut space_break) = (false, false);
    let mut previous = None;
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        let before_blank = is_blank(chars.peek().copied());
        indicators |= match previous {
            None => "#,[]{}&*!|>'\"%@`".contains(c) || ("?:-".contains(c) && before_blank),
            Some(_) => (c == ':' && before_blank) || (c == '#' && is_blank(previous)),
        };
        special |= !is_printable(c);
        breaks |= is_break(c);
        break_space |= c == ' ' && previous.is_some_and(is_break);
        space_break |= is_break(c) && previous == Some(' ');
        previous = Some(c);
    }
    let blank_end = |c: char| c == ' ' || is_break(c);
    let quoted_only = special || space_break;
    if text.contains('\n') {
        // `Data.Yaml` asks for the literal style.
        return if quoted_only || text.ends_with(' ') {
            Style::DoubleQuoted
        } else {
            Style::Literal
        };
    }
    if quoted_only || break_space {
        Style::DoubleQuoted
    } else if breaks
        || indicators
        || text.starts_with(blank_end)
        || text.ends_with(blank_end)
        || is_special_string(text)
    {
        Style::SingleQuoted
    } else {
        Style::Plain
    }
}

/// `Data.Yaml`'s `isSpecialString`: a text that would read back as another type.
fn is_special_string(s: &str) -> bool {
    const SPECIAL: &[&str] = &[
        "", "y", "Y", "yes", "Yes", "YES", "n", "N", "no", "No", "NO", "true", "True", "TRUE",
        "false", "False", "FALSE", "on", "On", "ON", "off", "Off", "OFF", "null", "Null", "NULL",
        "~", "*",
    ];
    SPECIAL.contains(&s) || is_numeric(s)
}

/// `textToScientific`: `"0x" hexadecimal <|> "0o" octal <|> scientific`, followed by the end of the
/// text. The digits after the point can be missing.
fn is_numeric(s: &str) -> bool {
    let all = |s: &str, digit: fn(&char) -> bool| !s.is_empty() && s.chars().all(|c| digit(&c));
    if let Some(hex) = s.strip_prefix("0x") {
        return all(hex, char::is_ascii_hexdigit);
    }
    if let Some(octal) = s.strip_prefix("0o") {
        return all(octal, |c| ('0'..='7').contains(c));
    }
    let unsigned = |s: &str| {
        all(
            s.strip_prefix(['+', '-']).unwrap_or(s),
            char::is_ascii_digit,
        )
    };
    let (number, exponent) = match s.split_once(['e', 'E']) {
        Some((number, exponent)) => (number, Some(exponent)),
        None => (s, None),
    };
    let (whole, fraction) = number.split_once('.').unwrap_or((number, ""));
    unsigned(whole) && fraction.chars().all(|c| c.is_ascii_digit()) && exponent.is_none_or(unsigned)
}

/// `yaml_emitter_write_literal_scalar`.
fn write_literal(text: &str, indent: usize, out: &mut String) {
    out.push('|');
    if text.starts_with(|c| c == ' ' || is_break(c)) {
        out.push('2');
    }
    let mut from_the_end = text.chars().rev();
    if !from_the_end.next().is_some_and(is_break) {
        out.push('-');
    } else if from_the_end.next().is_none_or(is_break) {
        out.push('+');
    }
    out.push('\n');
    let mut line_begins = true;
    for c in text.chars() {
        if line_begins && !is_break(c) {
            out.push_str(&" ".repeat(indent));
        }
        out.push(c);
        line_begins = is_break(c);
    }
}

/// `yaml_emitter_write_plain_scalar`, `_single_quoted_scalar` and `_double_quoted_scalar`.
fn write_flow(text: &str, style: Style, indent: usize, out: &mut String) {
    let quote = match style {
        Style::SingleQuoted => "'",
        Style::DoubleQuoted => "\"",
        Style::Plain | Style::Literal => "",
    };
    let double = style == Style::DoubleQuoted;
    out.push_str(quote);
    let mut column = out.chars().rev().take_while(|c| !is_break(*c)).count();
    let mut previous = None;
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        let next = chars.peek().copied();
        let start = out.len();
        if double && (!is_printable(c) || is_break(c) || c == '"' || c == '\\') {
            write_escape(c, out);
        } else if c == ' ' {
            let inside = previous.is_some() && next.is_some();
            let fold = column > BEST_WIDTH
                && previous != Some(' ')
                && inside
                && (double || next != Some(' '));
            if fold {
                out.push('\n');
                out.push_str(&" ".repeat(indent));
                column = indent;
                if double && next == Some(' ') {
                    out.push('\\');
                    column += 1;
                }
                previous = Some(c);
                continue;
            }
            out.push(c);
        } else if is_break(c) {
            // Only U+2028 and U+2029 in single quotes. They end the line themselves.
            out.push(c);
            column = 0;
            previous = Some(c);
            continue;
        } else {
            if !double && previous.is_some_and(is_break) {
                out.push_str(&" ".repeat(indent));
            }
            if style == Style::SingleQuoted && c == '\'' {
                out.push('\'');
            }
            out.push(c);
        }
        column += out[start..].chars().count();
        previous = Some(c);
    }
    if !double && previous.is_some_and(is_break) {
        out.push_str(&" ".repeat(indent));
    }
    out.push_str(quote);
}

fn write_escape(c: char, out: &mut String) {
    out.push('\\');
    match c {
        '\0' => out.push('0'),
        '\u{07}' => out.push('a'),
        '\u{08}' => out.push('b'),
        '\t' => out.push('t'),
        '\n' => out.push('n'),
        '\u{0b}' => out.push('v'),
        '\u{0c}' => out.push('f'),
        '\r' => out.push('r'),
        '\u{1b}' => out.push('e'),
        '"' | '\\' => out.push(c),
        '\u{85}' => out.push('N'),
        '\u{2028}' => out.push('L'),
        '\u{2029}' => out.push('P'),
        c => out.push_str(&match u32::from(c) {
            code @ ..=0xff => format!("x{code:02X}"),
            code @ ..=0xffff => format!("u{code:04X}"),
            code => format!("U{code:08X}"),
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `tests/fixtures/yaml_texts.json`: what cardano-cli 11.7.0.0 printed for each text as the URL
    /// of a pool (`query pool-state --output-yaml`), from behind the key to the end of the value.
    #[test]
    fn texts_are_written_as_cardano_cli_writes_them() {
        let recorded = include_str!("../../tests/fixtures/yaml_texts.json");
        let recorded: serde_json::Value = serde_json::from_str(recorded).unwrap();
        let texts = recorded["texts"].as_array().unwrap();
        assert!(texts.len() > 300, "{}", texts.len());
        for case in texts {
            let (text, yaml) = (case[0].as_str().unwrap(), case[1].as_str().unwrap());
            let mut out = "      url: ".to_string();
            write(text, 8, &mut out);
            end_line(text, &mut out);
            assert_eq!(out.strip_prefix("      url:"), Some(yaml), "{text:?}");
        }
    }

    #[test]
    fn no_control_character_is_written_as_it_is() {
        for c in (0..0xa0)
            .filter_map(char::from_u32)
            .filter(|c| c.is_control())
        {
            let mut out = String::new();
            write(&format!("a{c}b"), 2, &mut out);
            let written = out.chars().any(|c| c.is_control() && c != '\n');
            assert!(!written, "{c:?}: {out:?}");
        }
    }
}
