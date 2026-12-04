use std::fmt;
use std::sync::Arc;

use lynx_core::{Error, Result};

#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    Text(String),
    Bytes(Vec<u8>),
}

macro_rules! from {
    ($($source:ty => $variant:ident),*) => {$(
        impl From<$source> for Value {
            fn from(value: $source) -> Self {
                Value::$variant(value.into())
            }
        }
    )*};
}

from!(bool => Bool, i32 => Int, i64 => Int, u32 => Int, f64 => Float, String => Text, &str => Text, Vec<u8> => Bytes);

impl<T: Into<Value>> From<Option<T>> for Value {
    fn from(value: Option<T>) -> Self {
        value.map_or(Value::Null, Into::into)
    }
}

// A decimal of a server, such as what `sum` of an integer column gives: a whole
// number as an integer, and any other as the text it is, so that no digit is
// lost to a float.
pub(crate) fn decimal(text: String) -> Value {
    text.parse().map_or(Value::Text(text), Value::Int)
}

#[derive(Clone)]
pub struct Row {
    pub(crate) columns: Arc<[String]>,
    pub(crate) values: Vec<Value>,
}

// The columns alone: a row may hold a password hash or a token.
impl fmt::Debug for Row {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Row")
            .field("columns", &self.columns)
            .finish_non_exhaustive()
    }
}

impl Row {
    pub fn get(&self, column: &str) -> Result<&Value> {
        let at = self.columns.iter().position(|c| c == column);
        at.map(|i| &self.values[i])
            .ok_or_else(|| Error::internal(format!("the row has no column \"{column}\"")))
    }

    pub fn int(&self, column: &str) -> Result<i64> {
        match self.get(column)? {
            Value::Int(v) => Ok(*v),
            _ => Err(Error::internal(format!("column \"{column}\" is not an integer"))),
        }
    }

    pub fn text(&self, column: &str) -> Result<&str> {
        match self.get(column)? {
            Value::Text(v) => Ok(v),
            _ => Err(Error::internal(format!("column \"{column}\" is not text"))),
        }
    }
}
