//! The two ways to paginate, as LPHP has them. A [`Page`] has a number and a
//! total, and reads past every earlier row. A [`CursorPage`] has neither, and
//! costs the same however far in.

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use lynx_core::{Error, Invalid, Result};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::{Row, Value};

// Longer than any honest cursor; a bigger one is refused before it is decoded.
const MAX_CURSOR: usize = 4096;

/// Page `page` of `pages`, counting from 1.
#[derive(Debug, Clone, Serialize)]
pub struct Page<T> {
    pub items: Vec<T>,
    pub total: u64,
    pub page: u64,
    pub per_page: u64,
    pub pages: u64,
}

impl Page<Row> {
    pub fn read<T: DeserializeOwned>(self) -> Result<Page<T>> {
        Ok(Page {
            items: self.items.iter().map(Row::read).collect::<Result<_>>()?,
            total: self.total,
            page: self.page,
            per_page: self.per_page,
            pages: self.pages,
        })
    }
}

/// A page of a listing walked by cursor. `next` and `previous` go in a query
/// string, and are `None` where there is nowhere to go.
#[derive(Debug, Clone, Serialize)]
pub struct CursorPage<T> {
    pub items: Vec<T>,
    pub per_page: u64,
    pub next: Option<String>,
    pub previous: Option<String>,
}

impl CursorPage<Row> {
    pub fn read<T: DeserializeOwned>(self) -> Result<CursorPage<T>> {
        Ok(CursorPage {
            items: self.items.iter().map(Row::read).collect::<Result<_>>()?,
            per_page: self.per_page,
            next: self.next,
            previous: self.previous,
        })
    }
}

// A value a cursor can carry. A float travels as text, which reads back exactly.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Carried {
    I(i64),
    F(String),
    S(String),
    B(bool),
}

// A position in an ordered listing: the boundary row's value in each order
// column, and which way to walk from it. It is not signed: it can only move a
// read position within the conditions the query applies anyway.
#[derive(Serialize, Deserialize)]
struct Encoded {
    // "column:asc" for each order column, so it is only used for that order.
    o: Vec<String>,
    v: Vec<Carried>,
    b: bool,
}

pub(crate) struct Position {
    pub values: Vec<Value>,
    pub backward: bool,
}

fn signature(order: &[(String, bool)]) -> Vec<String> {
    order
        .iter()
        .map(|(column, desc)| format!("{column}:{}", if *desc { "desc" } else { "asc" }))
        .collect()
}

pub(crate) fn refused() -> Error {
    let mut problems = Invalid::default();
    problems.add("cursor", "is not valid for this list");
    Error::Invalid(problems)
}

pub(crate) fn encode(order: &[(String, bool)], row: &Row, backward: bool) -> Result<String> {
    let values = order
        .iter()
        .map(|(column, _)| {
            // The row names a column without its table.
            let name = column.rsplit('.').next().unwrap_or(column);
            match row.get(name)? {
                Value::Int(v) => Ok(Carried::I(*v)),
                Value::Float(v) => Ok(Carried::F(v.to_string())),
                Value::Text(v) => Ok(Carried::S(v.clone())),
                Value::Bool(v) => Ok(Carried::B(*v)),
                Value::Null | Value::Bytes(_) => Err(Error::internal(format!(
                    "a cursor cannot continue from the NULL or binary value of \"{column}\""
                ))),
            }
        })
        .collect::<Result<_>>()?;
    let cursor = Encoded {
        o: signature(order),
        v: values,
        b: backward,
    };
    let json = serde_json::to_vec(&cursor).map_err(Error::internal)?;
    Ok(URL_SAFE_NO_PAD.encode(json))
}

pub(crate) fn decode(cursor: &str, order: &[(String, bool)]) -> Result<Position> {
    if cursor.len() > MAX_CURSOR {
        return Err(refused());
    }
    let json = URL_SAFE_NO_PAD.decode(cursor).map_err(|_| refused())?;
    let cursor: Encoded = serde_json::from_slice(&json).map_err(|_| refused())?;
    if cursor.o != signature(order) || cursor.v.len() != order.len() {
        return Err(refused());
    }
    let values = cursor
        .v
        .into_iter()
        .map(|value| match value {
            Carried::I(v) => Ok(Value::Int(v)),
            Carried::F(v) => v.parse().map(Value::Float).map_err(|_| refused()),
            Carried::S(v) => Ok(Value::Text(v)),
            Carried::B(v) => Ok(Value::Bool(v)),
        })
        .collect::<Result<_>>()?;
    Ok(Position {
        values,
        backward: cursor.b,
    })
}
