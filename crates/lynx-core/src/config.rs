use std::fmt;
use std::path::Path;

use serde_json::{Map, Value};

use crate::{Error, Result};

/// Settings as a tree, read with dotted keys. `config/<name>.toml` becomes `<name>.*`.
#[derive(Default, Clone)]
pub struct Config {
    root: Map<String, Value>,
}

// The keys alone: any value may be a secret, and which is not knowable here.
impl fmt::Debug for Config {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fn keys(table: &Map<String, Value>, prefix: &str, found: &mut Vec<String>) {
            for (name, value) in table {
                let key = format!("{prefix}{name}");
                match value {
                    Value::Object(inner) => keys(inner, &format!("{key}."), found),
                    _ => found.push(key),
                }
            }
        }
        let mut found = Vec::new();
        keys(&self.root, "", &mut found);
        f.debug_struct("Config").field("keys", &found).finish_non_exhaustive()
    }
}

impl Config {
    pub fn load(directory: &Path) -> Result<Self> {
        let mut config = Self::default();
        let Ok(entries) = std::fs::read_dir(directory) else {
            return Ok(config);
        };
        for entry in entries {
            let path = entry.map_err(Error::internal)?.path();
            if path.extension().and_then(|e| e.to_str()) != Some("toml") {
                continue;
            }
            let Some(name) = path.file_stem().and_then(|s| s.to_str()) else {
                continue;
            };
            let text = std::fs::read_to_string(&path).map_err(Error::internal)?;
            // The parser's message can quote the offending line, which may hold a secret.
            let table: toml::Table = text
                .parse()
                .map_err(|_| Error::boot(format!("{} is not valid TOML", path.display())))?;
            let value = serde_json::to_value(table).map_err(Error::internal)?;
            config.root.insert(name.to_owned(), value);
        }
        Ok(config)
    }

    pub fn set(&mut self, key: &str, value: impl Into<Value>) {
        let mut node = &mut self.root;
        let mut parts = key.split('.').peekable();
        while let Some(part) = parts.next() {
            if parts.peek().is_none() {
                node.insert(part.to_owned(), value.into());
                return;
            }
            let child = node.entry(part).or_insert_with(|| Value::Object(Map::new()));
            if !child.is_object() {
                *child = Value::Object(Map::new());
            }
            node = child.as_object_mut().expect("just made an object");
        }
    }

    /// A module's defaults. Anything already configured wins.
    pub fn defaults(&mut self, namespace: &str, values: Map<String, Value>) {
        for (key, value) in values {
            let full = format!("{namespace}.{key}");
            if self.get(&full).is_none() {
                self.set(&full, value);
            }
        }
    }

    pub fn get(&self, key: &str) -> Option<&Value> {
        let mut parts = key.split('.');
        let mut value = self.root.get(parts.next()?)?;
        for part in parts {
            value = value.get(part)?;
        }
        Some(value)
    }

    pub fn str(&self, key: &str) -> Option<&str> {
        self.get(key)?.as_str()
    }

    pub fn bool(&self, key: &str, default: bool) -> bool {
        self.get(key).and_then(Value::as_bool).unwrap_or(default)
    }

    pub fn u64(&self, key: &str, default: u64) -> u64 {
        self.get(key).and_then(Value::as_u64).unwrap_or(default)
    }

    /// `app.base_path`: where under its host the application is served, such as
    /// `/shop`. Empty when it is served from the root. One leading `/`, no
    /// trailing one, and names of letters, digits and `. _ ~ -` only: it is
    /// printed into links and redirects, so nothing else is let in.
    pub fn base_path(&self) -> Result<String> {
        let Some(text) = self.str("app.base_path") else {
            return match self.get("app.base_path") {
                None => Ok(String::new()),
                Some(_) => Err(Error::boot("app.base_path must be a string such as \"/shop\"")),
            };
        };
        let path = text.trim().trim_end_matches('/');
        if path.is_empty() {
            return Ok(String::new());
        }
        let plain = |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'~' | b'-');
        let good = path.len() <= 200
            && path.starts_with('/')
            && path[1..]
                .split('/')
                .all(|part| !part.is_empty() && part != "." && part != ".." && part.bytes().all(plain));
        if !good {
            return Err(Error::boot(
                "app.base_path is a path such as \"/shop\": names of letters, digits and . _ ~ - between slashes",
            ));
        }
        Ok(path.to_owned())
    }

    pub fn strings(&self, key: &str) -> Vec<String> {
        self.get(key)
            .and_then(Value::as_array)
            .map(|items| items.iter().filter_map(|v| v.as_str().map(str::to_owned)).collect())
            .unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_output_names_the_keys_and_none_of_the_values() {
        let mut config = Config::default();
        config.set("security.key", "hunter2");
        config.set("security.previous_keys", serde_json::json!(["hunter3"]));
        let shown = format!("{config:?}");
        assert!(
            shown.contains("security.key") && shown.contains("security.previous_keys"),
            "{shown}"
        );
        assert!(!shown.contains("hunter"), "{shown}");
    }

    #[test]
    fn configured_values_win_over_module_defaults() {
        let mut config = Config::default();
        config.set("Notes.page_size", 5);
        let defaults = serde_json::json!({ "page_size": 25, "title": "Notes" });
        config.defaults("Notes", defaults.as_object().unwrap().clone());

        assert_eq!(config.u64("Notes.page_size", 0), 5);
        assert_eq!(config.str("Notes.title"), Some("Notes"));
    }
}
