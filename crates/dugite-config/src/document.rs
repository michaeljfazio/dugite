//! The configuration file as text, edited in place.
//!
//! Rewriting a parsed config would lose what the file says besides its values:
//! `serde_json` sorts an object's keys, `2.0` and `2` print alike, and the
//! indentation is the printer's. So an edit replaces the bytes of the one value
//! it changes, or adds the one member that is missing, and every other byte of
//! the file stays as it was.

use anyhow::{bail, Context, Result};
use serde_json::Value;

/// A JSON file's text, known to parse.
#[derive(Debug, Clone)]
pub struct Document {
    text: String,
}

/// Where a value sits in the text.
#[derive(Debug)]
struct Node {
    start: usize,
    end: usize,
    /// The members in file order, for an object.
    members: Option<Vec<Member>>,
}

#[derive(Debug)]
struct Member {
    key: String,
    /// From the opening quote of the key.
    start: usize,
    key_end: usize,
    value: Node,
}

impl Document {
    /// Take a file's text. Fails if it is not JSON.
    pub fn new(text: String) -> Result<Self> {
        serde_json::from_str::<Value>(&text)?;
        Ok(Self { text })
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    /// The value at `path`, if every step of it is there.
    pub fn get(&self, path: &[String]) -> Option<Value> {
        let root = self.scan();
        let node = root.find(path)?;
        serde_json::from_str(&self.text[node.start..node.end]).ok()
    }

    /// The keys of the object at `path`, in file order. A key given twice is
    /// listed once: its last value is the one JSON parsers keep.
    pub fn keys(&self, path: &[String]) -> Vec<String> {
        let root = self.scan();
        let mut keys: Vec<String> = Vec::new();
        for m in root
            .find(path)
            .and_then(|n| n.members.as_ref())
            .into_iter()
            .flatten()
        {
            if !keys.contains(&m.key) {
                keys.push(m.key.clone());
            }
        }
        keys
    }

    /// Make the value at `path` equal `value`, touching only what differs:
    /// where both are objects, members are compared one by one, and a member
    /// `value` lacks is removed. Missing objects along the path are created.
    pub fn set(&mut self, path: &[String], value: &Value) -> Result<()> {
        let Some((key, parent)) = path.split_last() else {
            bail!("a configuration file is edited one member at a time");
        };
        match self.get(path) {
            Some(current) if current == *value => Ok(()),
            Some(Value::Object(current)) if value.is_object() => {
                let wanted = value.as_object().expect("matched an object");
                for (k, v) in wanted {
                    if current.get(k) != Some(v) {
                        let mut sub = path.to_vec();
                        sub.push(k.clone());
                        self.set(&sub, v)?;
                    }
                }
                for k in current.keys().filter(|k| !wanted.contains_key(*k)) {
                    self.remove(path, k);
                }
                Ok(())
            }
            Some(_) => self.replace(path, value),
            None if parent.is_empty() || self.get(parent).is_some() => {
                self.insert(parent, key, value)
            }
            None => {
                let mut nested = serde_json::Map::new();
                nested.insert(key.clone(), value.clone());
                self.set(parent, &Value::Object(nested))
            }
        }
    }

    fn replace(&mut self, path: &[String], value: &Value) -> Result<()> {
        let root = self.scan();
        let node = root.find(path).context("the value to replace is there")?;
        let new = self.render(value, &self.indent_at(node.start));
        let range = node.start..node.end;
        self.text.replace_range(range, &new);
        Ok(())
    }

    /// Remove a member of the object at `parent`, every time it is given, with
    /// the comma and the white space that go with it.
    fn remove(&mut self, parent: &[String], key: &str) {
        loop {
            let root = self.scan();
            let Some(object) = root.find(parent) else {
                return;
            };
            let members = object.members.as_deref().unwrap_or_default();
            let Some(i) = members.iter().position(|m| m.key == key) else {
                return;
            };
            let range = match (members.get(i + 1), i.checked_sub(1)) {
                (Some(next), _) => members[i].start..next.start,
                (None, Some(previous)) => members[previous].value.end..members[i].value.end,
                (None, None) => object.start + 1..object.end - 1,
            };
            self.text.replace_range(range, "");
        }
    }

    /// Add a member to the object at `parent`: in key order if its keys are in
    /// order, else at the end.
    fn insert(&mut self, parent: &[String], key: &str, value: &Value) -> Result<()> {
        let root = self.scan();
        let object = root.find(parent).context("the parent is there")?;
        let Some(members) = object.members.as_ref() else {
            bail!(
                "'{}' is not an object, so '{key}' cannot be added to it",
                parent.join(".")
            );
        };
        let quoted = Value::String(key.to_string()).to_string();

        let Some(first) = members.first() else {
            let outer = self.indent_at(object.start);
            let unit = self.indent_unit();
            let inner = format!("{outer}{unit}");
            let new = if unit.is_empty() {
                format!("{{{quoted}: {}}}", self.render(value, ""))
            } else {
                let eol = self.eol();
                format!(
                    "{{{eol}{inner}{quoted}: {}{eol}{outer}}}",
                    self.render(value, &inner)
                )
            };
            let range = object.start..object.end;
            self.text.replace_range(range, &new);
            return Ok(());
        };

        // The new member is laid out like its neighbours: the same white space
        // before its key and between its key and its value.
        let lead = match members.get(1) {
            Some(second) => {
                let gap = &self.text[members[0].value.end..second.start];
                gap.split_once(',').map_or("", |(_, lead)| lead)
            }
            None => {
                let lead = &self.text[object.start + 1..first.start];
                if lead.is_empty() {
                    " "
                } else {
                    lead
                }
            }
        }
        .to_string();
        let colon = &self.text[first.key_end..first.value.start];
        let indent = lead.rsplit_once('\n').map_or("", |(_, indent)| indent);
        let member = format!("{quoted}{colon}{}", self.render(value, indent));

        let ordered = members.windows(2).all(|w| w[0].key < w[1].key);
        let next = members.iter().find(|m| ordered && m.key.as_str() > key);
        let (at, new) = match next {
            Some(next) => (next.start, format!("{member},{lead}")),
            None => {
                let last = members.last().expect("not empty");
                (last.value.end, format!(",{lead}{member}"))
            }
        };
        self.text.insert_str(at, &new);
        Ok(())
    }

    /// `value` as the file would write it, for a line indented by `indent`.
    fn render(&self, value: &Value, indent: &str) -> String {
        let unit = self.indent_unit();
        let nested = match value {
            Value::Object(m) => !m.is_empty(),
            Value::Array(a) => !a.is_empty(),
            _ => false,
        };
        if !nested || unit.is_empty() {
            return value.to_string();
        }
        let mut out = Vec::new();
        let formatter = serde_json::ser::PrettyFormatter::with_indent(unit.as_bytes());
        let mut ser = serde_json::Serializer::with_formatter(&mut out, formatter);
        serde::Serialize::serialize(value, &mut ser).expect("a JSON value serialises");
        String::from_utf8(out)
            .expect("JSON is UTF-8")
            .replace('\n', &format!("{}{indent}", self.eol()))
    }

    /// The line ending the file uses.
    fn eol(&self) -> &'static str {
        if self.text.contains("\r\n") {
            "\r\n"
        } else {
            "\n"
        }
    }

    /// The white space that starts the line `at` is on.
    fn indent_at(&self, at: usize) -> String {
        let line = self.text[..at].rfind('\n').map_or(0, |n| n + 1);
        self.text[line..]
            .chars()
            .take_while(|c| *c == ' ' || *c == '\t')
            .collect()
    }

    /// One level of indentation: that of the file's first member, or nothing
    /// for a file on one line. An empty file gets two spaces.
    fn indent_unit(&self) -> String {
        let root = self.scan();
        match root.members.as_ref().and_then(|m| m.first()) {
            Some(first) => self.text[root.start + 1..first.start]
                .rsplit_once('\n')
                .map_or("", |(_, indent)| indent)
                .to_string(),
            None => "  ".to_string(),
        }
    }

    fn scan(&self) -> Node {
        let mut s = Scanner {
            text: &self.text,
            at: 0,
        };
        s.value()
    }
}

impl Node {
    fn find(&self, path: &[String]) -> Option<&Node> {
        let Some((key, rest)) = path.split_first() else {
            return Some(self);
        };
        let member = self
            .members
            .as_ref()?
            .iter()
            .rev()
            .find(|m| m.key == *key)?;
        member.value.find(rest)
    }
}

/// Finds where values start and end. The text is already known to be JSON
/// ([`Document::new`], and every edit writes JSON), so nothing is checked here.
struct Scanner<'a> {
    text: &'a str,
    at: usize,
}

impl Scanner<'_> {
    fn peek(&self) -> u8 {
        self.text.as_bytes()[self.at]
    }

    fn space(&mut self) {
        while self
            .text
            .as_bytes()
            .get(self.at)
            .is_some_and(u8::is_ascii_whitespace)
        {
            self.at += 1;
        }
    }

    fn string(&mut self) {
        self.at += 1;
        while self.peek() != b'"' {
            self.at += if self.peek() == b'\\' { 2 } else { 1 };
        }
        self.at += 1;
    }

    fn value(&mut self) -> Node {
        self.space();
        let start = self.at;
        let mut members = None;
        match self.peek() {
            b'"' => self.string(),
            open @ (b'{' | b'[') => {
                let mut found = Vec::new();
                self.at += 1;
                self.space();
                while !matches!(self.peek(), b'}' | b']') {
                    if open == b'{' {
                        found.push(self.member());
                    } else {
                        self.value();
                    }
                    self.space();
                    if self.peek() == b',' {
                        self.at += 1;
                        self.space();
                    }
                }
                self.at += 1;
                members = (open == b'{').then_some(found);
            }
            _ => {
                while self
                    .text
                    .as_bytes()
                    .get(self.at)
                    .is_some_and(|b| !b.is_ascii_whitespace() && !matches!(b, b',' | b'}' | b']'))
                {
                    self.at += 1;
                }
            }
        }
        Node {
            start,
            end: self.at,
            members,
        }
    }

    fn member(&mut self) -> Member {
        let start = self.at;
        self.string();
        let key_end = self.at;
        self.space();
        self.at += 1; // the colon
        Member {
            key: serde_json::from_str(&self.text[start..key_end]).unwrap_or_default(),
            start,
            key_end,
            value: self.value(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn edit(text: &str, path: &[&str], value: Value) -> String {
        let mut doc = Document::new(text.to_string()).unwrap();
        let path: Vec<String> = path.iter().map(|s| s.to_string()).collect();
        doc.set(&path, &value).unwrap();
        assert_eq!(doc.get(&path), Some(value));
        doc.text().to_string()
    }

    const FILE: &str = r#"{
  "b": 2.0,
  "z": { "x": [1, {"q": "}\"]"}], "y" : 1e3 },
  "a": {}
}"#;

    #[test]
    fn a_replaced_value_is_the_only_change() {
        assert_eq!(edit(FILE, &["b"], json!(3)), FILE.replace("2.0", "3"));
        assert_eq!(edit(FILE, &["z", "y"], json!(5)), FILE.replace("1e3", "5"));
        assert_eq!(edit(FILE, &["b"], json!(2.0)), FILE);
        assert_eq!(
            edit(FILE, &["b"], json!("é\n")),
            FILE.replace("2.0", "\"é\\n\"")
        );
        // Only the member that differs.
        assert_eq!(
            edit(FILE, &["z"], json!({ "x": [1, { "q": "}\"]" }], "y": 7 })),
            FILE.replace("1e3", "7")
        );
    }

    #[test]
    fn a_member_the_new_value_lacks_is_removed() {
        assert_eq!(
            edit(FILE, &["z"], json!({ "y": 1e3 })),
            FILE.replace("\"x\": [1, {\"q\": \"}\\\"]\"}], ", "")
        );
        assert_eq!(
            edit(FILE, &["z"], json!({ "x": [1, { "q": "}\"]" }] })),
            FILE.replace(", \"y\" : 1e3", "")
        );
        assert_eq!(
            edit(FILE, &["z"], json!({})),
            FILE.replace("{ \"x\": [1, {\"q\": \"}\\\"]\"}], \"y\" : 1e3 }", "{}")
        );
        // Every time it is given, or an earlier value would come back.
        assert_eq!(
            edit(
                r#"{"o": {"k": 1, "l": 2, "k": 3}}"#,
                &["o"],
                json!({ "l": 2 })
            ),
            r#"{"o": {"l": 2}}"#
        );
    }

    #[test]
    fn added_lines_end_as_the_files_do() {
        let file = "{\r\n  \"a\": {},\r\n  \"b\": 1\r\n}\r\n";
        let text = edit(file, &["c"], json!({ "k": [1] }));
        let text = {
            let mut doc = Document::new(text).unwrap();
            doc.set(&["a".to_string()], &json!({ "x": 1 })).unwrap();
            doc.text().to_string()
        };
        assert_eq!(text.matches('\n').count(), 12 - 1, "{text:?}");
        assert_eq!(text.matches("\r\n").count(), 11, "{text:?}");
    }

    #[test]
    fn a_new_member_is_laid_out_like_its_neighbours() {
        // Unordered keys: at the end.
        assert_eq!(
            edit(FILE, &["c"], json!({ "k": [1] })),
            FILE.replace(
                "\"a\": {}",
                "\"a\": {},\n  \"c\": {\n    \"k\": [\n      1\n    ]\n  }"
            )
        );
        // Ordered keys: in order. `"y" : 1e3` is the second, so its style is the first's.
        assert_eq!(
            edit(FILE, &["z", "w"], json!(1)),
            FILE.replace("{ \"x\"", "{ \"w\": 1, \"x\"")
        );
        assert_eq!(
            edit(FILE, &["z", "zz"], json!(1)),
            FILE.replace("1e3", "1e3, \"zz\": 1")
        );
        // An empty object, and one that is not there yet.
        assert_eq!(
            edit(FILE, &["a", "k"], json!(1)),
            FILE.replace("\"a\": {}", "\"a\": {\n    \"k\": 1\n  }")
        );
        assert_eq!(
            edit(FILE, &["n", "k"], json!(1)),
            FILE.replace("\"a\": {}", "\"a\": {},\n  \"n\": {\n    \"k\": 1\n  }")
        );
        assert_eq!(edit("{}", &["k"], json!(1)), "{\n  \"k\": 1\n}");
        assert_eq!(
            edit(r#"{"k": 1}"#, &["l"], json!([2])),
            r#"{"k": 1, "l": [2]}"#
        );
        assert_eq!(
            edit("{\n\t\"k\": 1\n}\n", &["j"], json!(2)),
            "{\n\t\"j\": 2,\n\t\"k\": 1\n}\n"
        );
    }

    #[test]
    fn the_last_of_a_repeated_key_is_the_one_edited() {
        assert_eq!(
            edit(r#"{"k": 1, "k": 2}"#, &["k"], json!(3)),
            r#"{"k": 1, "k": 3}"#
        );
        let doc = Document::new(r#"{"k": 1, "k": 2}"#.to_string()).unwrap();
        assert_eq!(doc.keys(&[]), ["k"]);
    }

    #[test]
    fn a_member_of_something_that_is_not_an_object_is_refused() {
        let mut doc = Document::new(FILE.to_string()).unwrap();
        let path = ["b".to_string(), "k".to_string()];
        assert!(doc.set(&path, &json!(1)).is_err());
        assert_eq!(doc.text(), FILE);
        assert!(Document::new("{invalid".to_string()).is_err());
    }
}
