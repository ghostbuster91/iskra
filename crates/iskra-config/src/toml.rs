//! Zero-dependency configuration parser for `iskra`, for a subset of TOML 1.0.
//!
//! Supports tables (`[section]`, `[a.b]`), arrays of tables (`[[open.rules]]`), quoted and bare
//! keys, basic and literal strings, also over several lines (`"""` and `'''`), booleans, integers,
//! floats, multiline arrays, inline tables, and `#` comments with 1-based line diagnostics. A key
//! or table defined twice is an error. Dates, octal and binary integers, `inf` and `nan` are not
//! supported.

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

/// How a table came to be, which says what may still be added to it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Defined {
    /// `[a.b]`: its keys follow the header, and nowhere else.
    Header,
    /// `b.c = 1` makes `b`: more dotted keys of the same table may follow.
    Dotted,
    /// `b = { .. }` or `b = [ .. ]`: complete as it is.
    Value,
}

/// The tables and arrays of a document so far, by path.
#[derive(Default)]
struct Definitions(Vec<(Vec<String>, Defined)>);

impl Definitions {
    fn get(&self, path: &[String]) -> Option<Defined> {
        self.0.iter().find(|(p, _)| p == path).map(|&(_, how)| how)
    }

    fn check_not_inside_value(&self, path: &[String], line: usize) -> Result<(), ParseError> {
        for len in 1..path.len() {
            if self.get(&path[..len]) == Some(Defined::Value) {
                return Err(ParseError {
                    line,
                    message: format!(
                        "cannot add to `{}`, a complete value",
                        path[..len].join(".")
                    ),
                });
            }
        }
        Ok(())
    }

    fn header(&mut self, path: &[String], line: usize) -> Result<(), ParseError> {
        self.check_not_inside_value(path, line)?;
        match self.get(path) {
            Some(Defined::Header | Defined::Dotted) => Err(ParseError {
                line,
                message: format!("duplicate table `{}`", path.join(".")),
            }),
            // Not a table to begin with, or one that is complete: the caller says so.
            Some(Defined::Value) => Err(ParseError {
                line,
                message: format!("`{}` is already defined", path.join(".")),
            }),
            None => {
                self.0.push((path.to_vec(), Defined::Header));
                Ok(())
            }
        }
    }

    /// `[[path]]` starts a new table: what the one before it held may be defined again.
    fn array_table(&mut self, path: &[String], line: usize) -> Result<(), ParseError> {
        self.check_not_inside_value(path, line)?;
        self.0
            .retain(|(p, _)| p.len() <= path.len() || !p.starts_with(path));
        Ok(())
    }

    /// `path = value`, below the header `table`.
    fn key(
        &mut self,
        table: &[String],
        path: &[String],
        value: &Value,
        line: usize,
    ) -> Result<(), ParseError> {
        self.check_not_inside_value(path, line)?;
        for len in table.len() + 1..path.len() {
            match self.get(&path[..len]) {
                Some(Defined::Header) => {
                    return Err(ParseError {
                        line,
                        message: format!(
                            "`{}` is already defined by its own header",
                            path[..len].join(".")
                        ),
                    });
                }
                Some(_) => {}
                None => self.0.push((path[..len].to_vec(), Defined::Dotted)),
            }
        }
        if matches!(value, Value::Table(_) | Value::Array(_)) {
            self.0.push((path.to_vec(), Defined::Value));
        }
        Ok(())
    }
}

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
        let mut defined = Definitions::default();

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
                defined.array_table(&path, stmt_line)?;
                push_array_table(&mut root, &path, &array_tables, stmt_line)?;
                array_tables.retain(|p| p.len() <= path.len() || !p.starts_with(&path));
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
                defined.header(&path, stmt_line)?;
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
                defined.key(&current_path, &full_path, &val, stmt_line)?;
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
            Some(b'"' | b'\'') if self.at_multiline_quotes() => {
                Err(self.err("a multi-line string cannot be a key"))
            }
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
            Some(quote @ (b'"' | b'\'')) if self.at_multiline_quotes() => {
                Ok(Value::String(self.parse_multiline_string(quote)?))
            }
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
                    out.push(self.parse_escape()?);
                }
                _ => out.push(self.parse_char()?),
            }
        }
        Err(self.err("unterminated string literal"))
    }

    fn parse_char(&mut self) -> Result<char, ParseError> {
        let ch = self.src[self.pos..]
            .chars()
            .next()
            .ok_or_else(|| self.err("invalid UTF-8 in string"))?;
        self.pos += ch.len_utf8();
        Ok(ch)
    }

    /// What follows a backslash in a basic string.
    fn parse_escape(&mut self) -> Result<char, ParseError> {
        match self.bump() {
            Some(b'"') => Ok('"'),
            Some(b'\\') => Ok('\\'),
            Some(b'n') => Ok('\n'),
            Some(b'r') => Ok('\r'),
            Some(b't') => Ok('\t'),
            Some(b'b') => Ok('\u{0008}'),
            Some(b'f') => Ok('\u{000C}'),
            Some(b'u') => self.parse_unicode_escape(4),
            Some(b'U') => self.parse_unicode_escape(8),
            Some(other) => Err(self.err(format!("invalid escape sequence `\\{}`", other as char))),
            None => Err(self.err("unterminated escape sequence")),
        }
    }

    fn at_multiline_quotes(&self) -> bool {
        let rest = &self.bytes[self.pos..];
        rest.starts_with(b"\"\"\"") || rest.starts_with(b"'''")
    }

    /// A string in `"""`, with escapes, or in `'''`, taken as it is. Line breaks stay in it, but
    /// for one right after the opening quotes.
    fn parse_multiline_string(&mut self, quote: u8) -> Result<String, ParseError> {
        let opened = self.err("unterminated multi-line string");
        self.pos += 3;
        self.skip_newline();
        let mut out = String::new();
        while let Some(b) = self.peek() {
            if b == quote {
                let run = self.bytes[self.pos..]
                    .iter()
                    .take_while(|&&b| b == quote)
                    .count();
                self.pos += run;
                // Up to two quotes may stand anywhere, also right before the closing three.
                let (kept, closes) = if run < 3 {
                    (run, false)
                } else {
                    (run - 3, true)
                };
                if kept > 2 {
                    return Err(self.err("too many quotes at the end of a multi-line string"));
                }
                out.extend(std::iter::repeat_n(char::from(quote), kept));
                if closes {
                    return Ok(out);
                }
            } else if b == b'\\' && quote == b'"' {
                self.bump();
                if !self.skip_line_continuation() {
                    out.push(self.parse_escape()?);
                }
            } else if b == b'\n' {
                self.bump();
                out.push('\n');
            } else {
                out.push(self.parse_char()?);
            }
        }
        Err(opened)
    }

    fn skip_newline(&mut self) -> bool {
        let rest = &self.bytes[self.pos..];
        if rest.starts_with(b"\r\n") {
            self.bump();
        } else if !rest.starts_with(b"\n") {
            return false;
        }
        self.bump();
        true
    }

    /// After a backslash that ends its line: skip to the next text, over line breaks and
    /// indentation. `false`, with nothing skipped, for any other backslash.
    fn skip_line_continuation(&mut self) -> bool {
        let start = self.pos;
        self.skip_inline_ws();
        if !self.skip_newline() {
            self.pos = start;
            return false;
        }
        while matches!(self.peek(), Some(b' ' | b'\t' | b'\r' | b'\n')) {
            self.bump();
        }
        true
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
    if cur.contains_key(last) {
        return Err(ParseError {
            line,
            message: format!("duplicate key `{}`", path.join(".")),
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
    fn a_key_or_table_defined_twice_is_an_error_on_its_line() {
        for (doc, line, message) in [
            ("a = 1\na = 2\n", 2, "duplicate key `a`"),
            (
                "[font]\nsize = 1\n\nsize = 2\n",
                4,
                "duplicate key `font.size`",
            ),
            ("a.b = 1\na.b = 2\n", 2, "duplicate key `a.b`"),
            ("t = { x = 1, x = 2 }\n", 1, "duplicate key `x`"),
            (
                "[font]\nsize = 1\n[theme]\n[font]\n",
                4,
                "duplicate table `font`",
            ),
            ("[a]\nb.c = 1\n[a.b]\n", 3, "duplicate table `a.b`"),
            ("[a.b]\nx = 1\n[a]\nb.y = 2\n", 4, "its own header"),
            ("t = { x = 1 }\n[t.y]\n", 2, "complete value"),
            ("t = { x = 1 }\nt.y = 2\n", 2, "complete value"),
            ("t = [{ x = 1 }]\n[t.y]\n", 2, "complete value"),
        ] {
            let err = parse(doc).expect_err(doc);
            assert_eq!(err.line, line, "{doc}: {err}");
            assert!(err.message.contains(message), "{doc}: {err}");
        }
        for doc in [
            // A table named only on the way to another one is still to be defined.
            "[a.b]\nx = 1\n[a]\ny = 2\n",
            "[a]\nb.x = 1\nb.y = 2\n[a.b.c]\nz = 3\n",
            // Each table of an array starts afresh, with what is below it.
            "[[r]]\nx = 1\ne.f = 1\n[r.s]\ny = 1\n[[r]]\nx = 2\ne.f = 2\n[r.s]\ny = 2\n",
            "[[r]]\n[[r.s]]\nx = 1\n[[r]]\n[[r.s]]\nx = 2\n",
        ] {
            assert!(parse(doc).is_ok(), "{doc}: {:?}", parse(doc));
        }
    }

    #[test]
    fn a_string_can_go_over_several_lines() {
        let value = |doc: &str| {
            let tbl = parse(doc).unwrap_or_else(|e| panic!("{doc}: {e}"));
            // Lines are still counted right after it.
            let after = parse(&format!("{doc}\n?")).expect_err("a stray `?`");
            assert_eq!(after.line, doc.matches('\n').count() + 2, "{doc}");
            tbl["s"].as_str().expect("a string").to_string()
        };
        for (doc, expected) in [
            ("s = \"\"\"\none\n  two\"\"\"", "one\n  two"),
            ("s = \"\"\"\r\none\"\"\"", "one"),
            ("s = \"\"\"\"\"\"", ""),
            ("s = \"\"\"a \\\n\n   b\\tc\\u0021\"\"\"", "a b\tc!"),
            ("s = \"\"\"say \"\"hi\"\"\"\"\"", "say \"\"hi\"\""),
            ("s = \"\"\"żółć\"\"\"", "żółć"),
            ("s = '''\nC:\\dir\\\nit's'''", "C:\\dir\\\nit's"),
            ("s = '''a''''", "a'"),
        ] {
            assert_eq!(value(doc), expected, "{doc}");
        }
        for (doc, line, message) in [
            (
                "x = 1\ns = \"\"\"one\ntwo\n",
                2,
                "unterminated multi-line string",
            ),
            ("s = '''one\n", 1, "unterminated multi-line string"),
            ("s = \"\"\"a\"\"\"\"\"\"", 1, "too many quotes"),
            ("s = \"\"\"\n\\q\"\"\"", 2, "invalid escape"),
            ("\"\"\"s\"\"\" = 1", 1, "cannot be a key"),
        ] {
            let err = parse(doc).expect_err(doc);
            assert_eq!(err.line, line, "{doc}: {err}");
            assert!(err.message.contains(message), "{doc}: {err}");
        }
    }

    #[test]
    fn reports_line_number_on_syntax_error() {
        let err = parse("[font]\nsize = \"unterminated\n").unwrap_err();
        assert_eq!(err.line, 2);
    }
}
