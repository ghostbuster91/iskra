//! The table a `config.lua` returns, read into the config tree `config.toml` is read into.
//!
//! Lua has one table type: a table whose keys are all strings is a TOML table, one whose keys
//! are `1..n` is an array, and `{}` is either (see `Value::as_array`). A value that cannot be a
//! setting (a function, a table that contains itself, a table mixing both kinds of keys) is left
//! out with a warning naming where it is, like any other wrong setting.

use std::ffi::c_void;
use std::fmt::Write as _;

use iskra_config::value::{Table, Value};

use crate::sandbox::describe;

/// Deepest nesting of tables read; no setting is nearly this deep.
const MAX_DEPTH: usize = 32;
/// Most values read from one config tree, so a shared-table DAG cannot expand exponentially.
const MAX_VALUES: usize = 65_536;

/// Read the table a config returned.
pub(crate) fn config_tree(table: &mlua::Table, warnings: &mut Vec<String>) -> Table {
    let mut reader = Reader {
        warnings,
        path: Vec::new(),
        open: Vec::new(),
        visited: 0,
        limit_warned: false,
    };
    match reader.table(table) {
        Some(Value::Table(tree)) => tree,
        Some(_) => {
            reader.warn(
                "the returned table must name its sections (`font = { ... }`), not list them",
            );
            Table::new()
        }
        None => Table::new(),
    }
}

enum Segment {
    Key(String),
    /// A 1-based list index, as Lua counts.
    Index(usize),
}

struct Reader<'a> {
    warnings: &'a mut Vec<String>,
    /// Where the value being read is, for warnings.
    path: Vec<Segment>,
    /// The tables being read, outermost first, to catch one that contains itself.
    open: Vec<*const c_void>,
    /// Total values visited so far across the tree.
    visited: usize,
    /// Whether the total value limit has already been reported.
    limit_warned: bool,
}

impl Reader<'_> {
    fn visit(&mut self) -> bool {
        if self.visited >= MAX_VALUES {
            if !self.limit_warned {
                self.limit_warned = true;
                self.warn(format!(
                    "config expands to more than {MAX_VALUES} values; remaining entries ignored"
                ));
            }
            return false;
        }
        self.visited += 1;
        true
    }
    fn warn(&mut self, message: impl std::fmt::Display) {
        let warning = if self.path.is_empty() {
            message.to_string()
        } else {
            format!("`{}`: {message}", self.path_text())
        };
        self.warnings.push(warning);
    }

    /// `keys.direct."ctrl+b"`, `theme.palette[3]`.
    fn path_text(&self) -> String {
        let mut out = String::new();
        for segment in &self.path {
            match segment {
                Segment::Key(key) => {
                    if !out.is_empty() {
                        out.push('.');
                    }
                    let bare = !key.is_empty()
                        && key
                            .chars()
                            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
                    if bare {
                        out.push_str(key);
                    } else {
                        let _ = write!(out, "{key:?}");
                    }
                }
                Segment::Index(i) => {
                    let _ = write!(out, "[{i}]");
                }
            }
        }
        out
    }

    fn value(&mut self, value: &mlua::Value) -> Option<Value> {
        if !self.visit() {
            return None;
        }
        match value {
            mlua::Value::Boolean(b) => Some(Value::Bool(*b)),
            mlua::Value::Integer(i) => Some(Value::Integer(*i)),
            mlua::Value::Number(n) => Some(number(*n)),
            mlua::Value::String(s) => match s.to_str() {
                Ok(s) => Some(Value::String(s.to_string())),
                Err(_) => {
                    self.warn("is not valid UTF-8 text");
                    None
                }
            },
            mlua::Value::Table(t) => self.table(t),
            other => {
                self.warn(format!(
                    "a {} is not a setting (settings are strings, numbers, booleans and tables)",
                    other.type_name()
                ));
                None
            }
        }
    }

    fn table(&mut self, table: &mlua::Table) -> Option<Value> {
        let id = table.to_pointer();
        if self.open.contains(&id) {
            self.warn("contains itself");
            return None;
        }
        if self.open.len() >= MAX_DEPTH {
            self.warn(format!("nests tables more than {MAX_DEPTH} deep"));
            return None;
        }
        let entries = match table
            .pairs::<mlua::Value, mlua::Value>()
            .collect::<mlua::Result<Vec<_>>>()
        {
            Ok(entries) => entries,
            Err(e) => {
                self.warn(describe(&e));
                return None;
            }
        };
        self.open.push(id);
        let read = self.entries(&entries);
        self.open.pop();
        read
    }

    fn entries(&mut self, entries: &[(mlua::Value, mlua::Value)]) -> Option<Value> {
        if entries
            .iter()
            .all(|(k, _)| matches!(k, mlua::Value::String(_)))
        {
            // Lua's own order is arbitrary; sorted, the warnings come out the same every time.
            let mut named: Vec<(String, &mlua::Value)> = Vec::with_capacity(entries.len());
            for (key, value) in entries {
                let mlua::Value::String(key) = key else {
                    continue;
                };
                match key.to_str() {
                    Ok(key) => named.push((key.to_string(), value)),
                    Err(_) => self.warn("has a key that is not valid UTF-8 text"),
                }
            }
            named.sort_by(|(a, _), (b, _)| a.cmp(b));
            let mut out = Table::new();
            for (key, value) in named {
                if self.limit_warned {
                    break;
                }
                self.path.push(Segment::Key(key.clone()));
                if let Some(value) = self.value(value) {
                    out.insert(key, value);
                }
                self.path.pop();
            }
            return Some(Value::Table(out));
        }

        // A list: its keys are exactly 1..=n.
        let n = entries.len();
        let mut items: Vec<Option<&mlua::Value>> = vec![None; n];
        for (key, value) in entries {
            let slot = match key {
                mlua::Value::Integer(i) => usize::try_from(*i)
                    .ok()
                    .and_then(|i| i.checked_sub(1))
                    .and_then(|i| items.get_mut(i)),
                _ => None,
            };
            match slot {
                Some(slot) => *slot = Some(value),
                None => {
                    self.warn(
                        "is neither a list (`{ a, b }`) nor a table of named settings \
                         (`{ name = value }`)",
                    );
                    return None;
                }
            }
        }
        let mut out = Vec::with_capacity(n.min(MAX_VALUES));
        for (i, value) in items.into_iter().enumerate() {
            if self.limit_warned {
                break;
            }
            let Some(value) = value else {
                continue;
            };
            self.path.push(Segment::Index(i + 1));
            if let Some(value) = self.value(value) {
                out.push(value);
            }
            self.path.pop();
        }
        Some(Value::Array(out))
    }
}

/// Lua arithmetic gives floats (`2000 / 2` is `1000.0`): a whole number is read as an integer,
/// so it fits integer settings too. Float settings take integers as well.
fn number(n: f64) -> Value {
    const LIMIT: f64 = 9_223_372_036_854_775_808.0; // 2^63
    if n.is_finite() && n.fract() == 0.0 && (-LIMIT..LIMIT).contains(&n) {
        Value::Integer(n as i64)
    } else {
        Value::Float(n)
    }
}
