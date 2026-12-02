use lynx_core::{Error, Result};

/// SQL differences between databases. Only SQLite has an adapter so far.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dialect {
    Sqlite,
}

impl Dialect {
    /// Validates and quotes a name such as `column` or `table.column`.
    pub(crate) fn name(self, name: &str) -> Result<String> {
        let mut quoted = Vec::new();
        for part in name.split('.') {
            let mut chars = part.chars();
            let valid = chars.next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
                && chars.all(|c| c.is_ascii_alphanumeric() || c == '_');
            if !valid {
                return Err(Error::internal(format!("\"{name}\" is not a valid SQL name")));
            }
            quoted.push(format!("\"{part}\""));
        }
        Ok(quoted.join("."))
    }
}

pub(crate) fn operator(operator: &str) -> Result<&'static str> {
    ["=", "!=", "<>", "<", "<=", ">", ">=", "like", "not like"]
        .into_iter()
        .find(|known| known.eq_ignore_ascii_case(operator))
        .ok_or_else(|| Error::internal(format!("\"{operator}\" is not an allowed operator")))
}
