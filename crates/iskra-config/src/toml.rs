//! Zero-dependency TOML 1.0 configuration parser for `iskra`.
//!
//! Supports tables (`[section]`, `[a.b]`), arrays of tables (`[[open.rules]]`), quoted and bare
//! keys, basic and literal strings, booleans, integers, floats, multiline arrays, inline tables,
//! and `#` comments with 1-based line diagnostics.

use std::fmt;

pub use crate::value::{Table, Value};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseError {
    pub line: usize,
    pub message: String,
}

impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "line {}: {}", self.line, self.message)
    }
}

impl std::error::Error for ParseError {}

pub fn parse(input: &str) -> Result<Table, ParseError> {
    let mut parser = Parser::new(input);
    parser.parse_document()
}

const MAX_NESTING_DEPTH: usize = 128;

struct Parser<'a> {
    src: &'a str,
    bytes: &'a [u8],
    pos: usize,
    line: usize,
    depth: usize,
}

impl<'a> Parser<'a> {
    fn new(src: &'a str) -> Self {
        Self {
            src,
            bytes: src.as_bytes(),
            pos: 0,
            line: 1,
            depth: 0,
        }
    }

    fn err(&self, message: impl Into<String>) -> ParseError {
        ParseError {
            line: self.line,
            message: message.into(),
        }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn bump(&mut self) -> Option<u8> {
        let b = self.peek()?;
        self.pos += 1;
        if b == b'\n' {
            self.line += 1;
        }
        Some(b)
    }

    fn skip_inline_ws(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\t')) {
            self.pos += 1;
        }
    }

    fn skip_ws_and_comments(&mut self) {
        loop {
            while let Some(b) = self.peek() {
                if matches!(b, b' ' | b'\t' | b'\r' | b'\n') {
                    self.bump();
                } else {
                    break;
                }
            }
            if self.peek() == Some(b'#') {
                while let Some(b) = self.bump() {
                    if b == b'\n' {
                        break;
                    }
                }
            } else {
                break;
            }
        }
    }

    fn skip_rest_of_line(&mut self) -> Result<(), ParseError> {
        self.skip_inline_ws();
        match self.peek() {
            None => Ok(()),
            Some(b'#') => {
                while let Some(b) = self.bump() {
                    if b == b'\n' {
                        break;
                    }
                }
                Ok(())
            }
            Some(b'\r') => {
                self.bump();
                if self.peek() == Some(b'\n') {
                    self.bump();
                }
                Ok(())
            }
            Some(b'\n') => {
                self.bump();
                Ok(())
            }
            Some(other) => {
                Err(self.err(format!("unexpected trailing character `{}`", other as char)))
            }
        }
    }

    fn parse_document(&mut self) -> Result<Table, ParseError> {
        let mut root = Table::new();
        let mut current_path: Vec<String> = Vec::new();
        // Paths opened by `[[...]]`: only these may be appended to by another `[[...]]`.
        let mut array_tables: Vec<Vec<String>> = Vec::new();

        loop {
            self.skip_ws_and_comments();
            let Some(b) = self.peek() else {
                break;
            };

            if b == b'[' && self.bytes.get(self.pos + 1) == Some(&b'[') {
                self.bump();
                self.bump();
                let path = self.parse_key_path()?;
                self.skip_inline_ws();
                if self.bump() != Some(b']') || self.bump() != Some(b']') {
                    return Err(self.err("expected `]]` to close array of tables header"));
                }
                let stmt_line = self.line;
                self.skip_rest_of_line()?;
                push_array_table(&mut root, &path, &array_tables, stmt_line)?;
                if !array_tables.contains(&path) {
                    array_tables.push(path.clone());
                }
                current_path = path;
            } else if b == b'[' {
                self.bump();
                let path = self.parse_key_path()?;
                self.skip_inline_ws();
                if self.bump() != Some(b']') {
                    return Err(self.err("expected `]` to close table header"));
                }
                let stmt_line = self.line;
                self.skip_rest_of_line()?;
                ensure_table_path(&mut root, &path, &array_tables, stmt_line)?;
                current_path = path;
            } else {
                let key_path = self.parse_key_path()?;
                self.skip_inline_ws();
                if self.bump() != Some(b'=') {
                    return Err(self.err("expected `=` after key"));
                }
                self.skip_inline_ws();
                let val = self.parse_value()?;
                let stmt_line = self.line;
                self.skip_rest_of_line()?;

                let mut full_path = current_path.clone();
                full_path.extend(key_path);
                insert_path(&mut root, &full_path, val, &array_tables, stmt_line)?;
            }
        }

        Ok(root)
    }

    fn parse_key_path(&mut self) -> Result<Vec<String>, ParseError> {
        let mut parts = Vec::new();
        loop {
            self.skip_inline_ws();
            parts.push(self.parse_key_segment()?);
            self.skip_inline_ws();
            if self.peek() == Some(b'.') {
                self.bump();
            } else {
                break;
            }
        }
        if parts.is_empty() {
            return Err(self.err("empty key"));
        }
        Ok(parts)
    }

    fn parse_key_segment(&mut self) -> Result<String, ParseError> {
        match self.peek() {
            Some(b'"') => self.parse_basic_string(),
            Some(b'\'') => self.parse_literal_string(),
            Some(_) => {
                let start = self.pos;
                while let Some(b) = self.peek() {
                    if b.is_ascii_alphanumeric() || b == b'_' || b == b'-' {
                        self.pos += 1;
                    } else {
                        break;
                    }
                }
                if self.pos == start {
                    return Err(self.err("expected key name"));
                }
                Ok(self.src[start..self.pos].to_string())
            }
            None => Err(self.err("unexpected end of file while parsing key")),
        }
    }

    fn parse_value(&mut self) -> Result<Value, ParseError> {
        match self.peek() {
            Some(b'"') => Ok(Value::String(self.parse_basic_string()?)),
            Some(b'\'') => Ok(Value::String(self.parse_literal_string()?)),
            Some(b'[') => self.parse_array(),
            Some(b'{') => self.parse_inline_table(),
            Some(b't') if self.starts_with_keyword("true") => {
                self.pos += 4;
                Ok(Value::Bool(true))
            }
            Some(b'f') if self.starts_with_keyword("false") => {
                self.pos += 5;
                Ok(Value::Bool(false))
            }
            Some(b) if b.is_ascii_digit() || b == b'+' || b == b'-' => self.parse_number(),
            Some(other) => {
                Err(self.err(format!("unexpected character `{}` in value", other as char)))
            }
            None => Err(self.err("unexpected end of file while parsing value")),
        }
    }

    fn starts_with_keyword(&self, kw: &str) -> bool {
        if !self.src[self.pos..].starts_with(kw) {
            return false;
        }
        let next = self.bytes.get(self.pos + kw.len()).copied();
        match next {
            None => true,
            Some(b) => !(b.is_ascii_alphanumeric() || b == b'_' || b == b'-'),
        }
    }

    fn parse_basic_string(&mut self) -> Result<String, ParseError> {
        if self.bump() != Some(b'"') {
            return Err(self.err("expected `\"`"));
        }
        let mut out = String::new();
        while let Some(b) = self.peek() {
            match b {
                b'"' => {
                    self.bump();
                    return Ok(out);
                }
                b'\n' | b'\r' => {
                    return Err(self.err("unterminated string literal"));
                }
                b'\\' => {
                    self.bump();
                    match self.bump() {
                        Some(b'"') => out.push('"'),
                        Some(b'\\') => out.push('\\'),
                        Some(b'n') => out.push('\n'),
                        Some(b'r') => out.push('\r'),
                        Some(b't') => out.push('\t'),
                        Some(b'b') => out.push('\u{0008}'),
                        Some(b'f') => out.push('\u{000C}'),
                        Some(b'u') => out.push(self.parse_unicode_escape(4)?),
                        Some(b'U') => out.push(self.parse_unicode_escape(8)?),
                        Some(other) => {
                            return Err(
                                self.err(format!("invalid escape sequence `\\{}`", other as char))
                            );
                        }
                        None => return Err(self.err("unterminated escape sequence")),
                    }
                }
                _ => {
                    let ch = self.src[self.pos..]
                        .chars()
                        .next()
                        .ok_or_else(|| self.err("invalid UTF-8 in string"))?;
                    self.pos += ch.len_utf8();
                    out.push(ch);
                }
            }
        }
        Err(self.err("unterminated string literal"))
    }

    fn parse_unicode_escape(&mut self, digits: usize) -> Result<char, ParseError> {
        if self.pos + digits > self.bytes.len() {
            return Err(self.err("incomplete unicode escape"));
        }
        let raw = &self.bytes[self.pos..self.pos + digits];
        if !raw.iter().all(u8::is_ascii_hexdigit) {
            return Err(self.err("invalid unicode escape"));
        }
        let hex = std::str::from_utf8(raw).map_err(|_| self.err("invalid unicode escape"))?;
        let code = u32::from_str_radix(hex, 16)
            .map_err(|_| self.err(format!("invalid unicode escape `{hex}`")))?;
        self.pos += digits;
        char::from_u32(code).ok_or_else(|| self.err(format!("invalid unicode scalar U+{code:04X}")))
    }

    fn parse_literal_string(&mut self) -> Result<String, ParseError> {
        if self.bump() != Some(b'\'') {
            return Err(self.err("expected `'`"));
        }
        let start = self.pos;
        while let Some(b) = self.peek() {
            match b {
                b'\'' => {
                    let s = self.src[start..self.pos].to_string();
                    self.bump();
                    return Ok(s);
                }
                b'\n' | b'\r' => return Err(self.err("unterminated literal string")),
                _ => self.pos += 1,
            }
        }
        Err(self.err("unterminated literal string"))
    }

    fn parse_number(&mut self) -> Result<Value, ParseError> {
        let start = self.pos;
        if matches!(self.peek(), Some(b'+' | b'-')) {
            self.pos += 1;
        }
        while let Some(b) = self.peek() {
            if b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'+' | b'-') {
                self.pos += 1;
            } else {
                break;
            }
        }
        let raw = &self.src[start..self.pos];
        let cleaned = raw.replace('_', "");

        if let Some(hex) = cleaned
            .strip_prefix("0x")
            .or_else(|| cleaned.strip_prefix("0X"))
        {
            if hex.starts_with(['+', '-']) {
                return Err(self.err(format!("invalid hex integer `{raw}`")));
            }
            let v = i64::from_str_radix(hex, 16)
                .map_err(|_| self.err(format!("invalid hex integer `{raw}`")))?;
            return Ok(Value::Integer(v));
        }

        if cleaned.contains('.') || cleaned.contains('e') || cleaned.contains('E') {
            let v = cleaned
                .parse::<f64>()
                .map_err(|_| self.err(format!("invalid float `{raw}`")))?;
            Ok(Value::Float(v))
        } else {
            let v = cleaned
                .parse::<i64>()
                .map_err(|_| self.err(format!("invalid integer `{raw}`")))?;
            Ok(Value::Integer(v))
        }
    }

    fn parse_array(&mut self) -> Result<Value, ParseError> {
        if self.depth >= MAX_NESTING_DEPTH {
            return Err(self.err("maximum TOML nesting depth exceeded"));
        }
        self.depth += 1;
        let res = (|| {
            self.bump(); // '['
            let mut items = Vec::new();
            loop {
                self.skip_ws_and_comments();
                if self.peek() == Some(b']') {
                    self.bump();
                    return Ok(Value::Array(items));
                }
                items.push(self.parse_value()?);
                self.skip_ws_and_comments();
                match self.peek() {
                    Some(b',') => {
                        self.bump();
                    }
                    Some(b']') => {
                        self.bump();
                        return Ok(Value::Array(items));
                    }
                    _ => return Err(self.err("expected `,` or `]` in array")),
                }
            }
        })();
        self.depth -= 1;
        res
    }

    fn parse_inline_table(&mut self) -> Result<Value, ParseError> {
        if self.depth >= MAX_NESTING_DEPTH {
            return Err(self.err("maximum TOML nesting depth exceeded"));
        }
        self.depth += 1;
        let res = (|| {
            self.bump(); // '{'
            let mut tbl = Table::new();
            loop {
                self.skip_inline_ws();
                if self.peek() == Some(b'}') {
                    self.bump();
                    return Ok(Value::Table(tbl));
                }
                let key_path = self.parse_key_path()?;
                self.skip_inline_ws();
                if self.bump() != Some(b'=') {
                    return Err(self.err("expected `=` in inline table"));
                }
                self.skip_inline_ws();
                let val = self.parse_value()?;
                insert_path(&mut tbl, &key_path, val, &[], self.line)?;
                self.skip_inline_ws();
                match self.peek() {
                    Some(b',') => {
                        self.bump();
                    }
                    Some(b'}') => {
                        self.bump();
                        return Ok(Value::Table(tbl));
                    }
                    _ => return Err(self.err("expected `,` or `}` in inline table")),
                }
            }
        })();
        self.depth -= 1;
        res
    }
}

/// The table a header path segment leads into: a table itself, or the last table of an array of
/// tables (`[[open.rules]]` followed by `name = ...` sets the newest rule's `name`).
fn table_of(entry: &mut Value) -> Option<&mut Table> {
    match entry {
        Value::Table(t) => Some(t),
        Value::Array(items) => match items.last_mut() {
            Some(Value::Table(t)) => Some(t),
            _ => None,
        },
        _ => None,
    }
}

fn ensure_table_path(
    root: &mut Table,
    path: &[String],
    array_tables: &[Vec<String>],
    line: usize,
) -> Result<(), ParseError> {
    if array_tables.iter().any(|p| p == path) {
        return Err(ParseError {
            line,
            message: format!(
                "cannot reopen array of tables `{}` as a table",
                path.join(".")
            ),
        });
    }
    let mut cur = root;
    for seg in path {
        let entry = cur
            .entry(seg.clone())
            .or_insert_with(|| Value::Table(Table::new()));
        cur = table_of(entry).ok_or_else(|| ParseError {
            line,
            message: format!("`{seg}` is already defined as a non-table value"),
        })?;
    }
    Ok(())
}

/// `[[path]]`: append a new table to the array of tables at `path`, creating it when missing.
fn push_array_table(
    root: &mut Table,
    path: &[String],
    array_tables: &[Vec<String>],
    line: usize,
) -> Result<(), ParseError> {
    let (last, parents) = path.split_last().ok_or_else(|| ParseError {
        line,
        message: "empty key path".to_string(),
    })?;
    let mut cur = root;
    for seg in parents {
        let entry = cur
            .entry(seg.clone())
            .or_insert_with(|| Value::Table(Table::new()));
        cur = table_of(entry).ok_or_else(|| ParseError {
            line,
            message: format!("`{seg}` is already defined as a non-table value"),
        })?;
    }
    match cur.get_mut(last) {
        None => {
            cur.insert(last.clone(), Value::Array(vec![Value::Table(Table::new())]));
            Ok(())
        }
        Some(Value::Array(items)) if array_tables.iter().any(|p| p == path) => {
            items.push(Value::Table(Table::new()));
            Ok(())
        }
        Some(_) => Err(ParseError {
            line,
            message: format!("`{last}` is already defined and is not an array of tables"),
        }),
    }
}

fn insert_path(
    root: &mut Table,
    path: &[String],
    val: Value,
    array_tables: &[Vec<String>],
    line: usize,
) -> Result<(), ParseError> {
    if array_tables.iter().any(|p| p == path) {
        return Err(ParseError {
            line,
            message: format!("cannot redefine array of tables `{}`", path.join(".")),
        });
    }
    let (last, parents) = path.split_last().ok_or_else(|| ParseError {
        line,
        message: "empty key path".to_string(),
    })?;
    let mut cur = root;
    for seg in parents {
        let entry = cur
            .entry(seg.clone())
            .or_insert_with(|| Value::Table(Table::new()));
        cur = table_of(entry).ok_or_else(|| ParseError {
            line,
            message: format!("cannot set key under non-table `{seg}`"),
        })?;
    }
    if let Some(existing) = cur.get(last)
        && (matches!(existing, Value::Table(_)) || matches!(val, Value::Table(_)))
    {
        return Err(ParseError {
            line,
            message: format!("cannot redefine `{last}` between table and value"),
        });
    }
    cur.insert(last.clone(), val);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_tables_quoted_keys_arrays_and_comments() {
        let doc = r##"
# Top comment
[font]
family = "JetBrains Mono Nerd Font"
size = 13.5
line_height = 1.2

[theme]
name = 'tokyo-night'
palette = [
  "#090618", # black
  "#c34043",
]

[keys.direct]
"ctrl+equal" = "font_increase"
"ctrl+shift+r" = "reload_config"
"##;
        let tbl = parse(doc).unwrap();
        let font = tbl["font"].as_table().unwrap();
        assert_eq!(font["family"].as_str(), Some("JetBrains Mono Nerd Font"));
        assert_eq!(font["size"].as_f64(), Some(13.5));

        let theme = tbl["theme"].as_table().unwrap();
        assert_eq!(theme["name"].as_str(), Some("tokyo-night"));
        assert_eq!(theme["palette"].as_array().unwrap().len(), 2);

        let direct = tbl["keys"].as_table().unwrap()["direct"]
            .as_table()
            .unwrap();
        assert_eq!(direct["ctrl+equal"].as_str(), Some("font_increase"));
        assert_eq!(direct["ctrl+shift+r"].as_str(), Some("reload_config"));
    }

    #[test]
    fn arrays_of_tables_collect_one_table_per_header() {
        let doc = r#"
[open]
default_uri = { use = "desktop" }

[[open.rules]]
name = "csv"
ext = ["csv", "tsv"]

[[open.rules]]
name = "images"
env.FOO = "bar"

[editor]
in = "popup"
"#;
        let tbl = parse(doc).unwrap();
        let open = tbl["open"].as_table().unwrap();
        assert!(open["default_uri"].as_table().is_some());
        let rules = open["rules"].as_array().unwrap();
        assert_eq!(rules.len(), 2);
        let first = rules[0].as_table().unwrap();
        assert_eq!(first["name"].as_str(), Some("csv"));
        assert_eq!(first["ext"].as_array().unwrap().len(), 2);
        let second = rules[1].as_table().unwrap();
        assert_eq!(second["name"].as_str(), Some("images"));
        assert_eq!(
            second["env"].as_table().unwrap()["FOO"].as_str(),
            Some("bar")
        );
        assert_eq!(
            tbl["editor"].as_table().unwrap()["in"].as_str(),
            Some("popup")
        );
    }

    #[test]
    fn an_array_of_tables_header_cannot_extend_a_plain_value() {
        let err = parse("[open]\nrules = [1, 2]\n[[open.rules]]\nname = \"x\"\n").unwrap_err();
        assert_eq!(err.line, 3);
        assert!(parse("[[a]]\nx = 1\n[[a]\n").is_err());
        assert!(parse("a = 1\n[[a]]\n").is_err());
        // Cannot reopen an array of tables as a plain table or overwrite it with a value.
        assert!(parse("[[open.rules]]\nname = \"a\"\n[open.rules]\nname = \"b\"\n").is_err());
        assert!(parse("[[open.rules]]\nname = \"a\"\n[open]\nrules = []\n").is_err());
        // Sub-tables under an array-of-tables entry still attach to the latest element.
        let nested =
            parse("[[open.rules]]\nname = \"a\"\n[open.rules.rpc]\nmethod = \"open\"\n").unwrap();
        let rules = nested["open"].as_table().unwrap()["rules"]
            .as_array()
            .unwrap();
        assert_eq!(
            rules[0].as_table().unwrap()["rpc"].as_table().unwrap()["method"].as_str(),
            Some("open")
        );
    }

    #[test]
    fn reports_line_number_on_syntax_error() {
        let err = parse("[font]\nsize = \"unterminated\n").unwrap_err();
        assert_eq!(err.line, 2);
    }
}
