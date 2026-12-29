//! The configuration tree every config format is read into: `config.toml` by [`crate::toml`],
//! `config.lua` by `iskra-lua`. [`crate::Config::from_table`] validates it, so both formats share
//! one schema, one set of defaults and the same warnings.

use std::collections::BTreeMap;

#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    String(String),
    Integer(i64),
    Float(f64),
    Bool(bool),
    Array(Vec<Value>),
    Table(Table),
    /// A function of a `config.lua`, by the name its Lua state keeps it under. Only where the
    /// schema takes one (`run` of an `[open]` rule); a `config.toml` has none.
    Function(String),
}

pub type Table = BTreeMap<String, Value>;

impl Value {
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::String(s) => Some(s),
            _ => None,
        }
    }

    pub fn as_i64(&self) -> Option<i64> {
        match self {
            Self::Integer(v) => Some(*v),
            _ => None,
        }
    }

    pub fn as_f64(&self) -> Option<f64> {
        match self {
            Self::Float(v) => Some(*v),
            Self::Integer(v) => Some(*v as f64),
            _ => None,
        }
    }

    pub fn as_bool(&self) -> Option<bool> {
        match self {
            Self::Bool(v) => Some(*v),
            _ => None,
        }
    }

    /// The items of an array. An empty table is an empty array too: Lua has one table type for
    /// both, and `{}` cannot say which it means.
    pub fn as_array(&self) -> Option<&[Value]> {
        match self {
            Self::Array(v) => Some(v),
            Self::Table(t) if t.is_empty() => Some(&[]),
            _ => None,
        }
    }

    pub fn as_table(&self) -> Option<&Table> {
        match self {
            Self::Table(v) => Some(v),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_empty_table_reads_as_an_empty_array_and_a_full_one_does_not() {
        assert_eq!(Value::Table(Table::new()).as_array(), Some(&[][..]));
        let full = Table::from([("a".to_string(), Value::Bool(true))]);
        assert_eq!(Value::Table(full).as_array(), None);
        assert_eq!(Value::Array(Vec::new()).as_table(), None);
    }
}
