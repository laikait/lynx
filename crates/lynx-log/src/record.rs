//! One thing that was logged, made safe to write down: secrets replaced, long
//! values cut, and nothing that can start a line of its own.

use serde_json::{Map, Number, Value};
use tracing::Level;

pub const REDACTED: &str = "[redacted]";
pub const MAX_STRING: usize = 2048;
pub const MAX_FIELDS: usize = 50;

// A field whose name has any of these in it is never written.
const SENSITIVE: &[&str] = &[
    "password",
    "passwd",
    "secret",
    "token",
    "api_key",
    "apikey",
    "authorization",
    "credential",
    "private_key",
    "card_number",
    "cvv",
    "cookie",
    "session_id",
    "signature",
];

pub fn rank(level: Level) -> u8 {
    match level {
        Level::ERROR => 0,
        Level::WARN => 1,
        Level::INFO => 2,
        Level::DEBUG => 3,
        Level::TRACE => 4,
    }
}

pub fn name(level: Level) -> &'static str {
    match level {
        Level::ERROR => "error",
        Level::WARN => "warn",
        Level::INFO => "info",
        Level::DEBUG => "debug",
        Level::TRACE => "trace",
    }
}

/// A level by name. The names other logging systems use are taken too:
/// `warning`, `notice`, `critical`, `alert` and `emergency`.
pub fn parse_level(text: &str) -> Option<Level> {
    Some(match text.trim().to_ascii_lowercase().as_str() {
        "error" | "critical" | "alert" | "emergency" => Level::ERROR,
        "warn" | "warning" => Level::WARN,
        "info" | "notice" => Level::INFO,
        "debug" => Level::DEBUG,
        "trace" => Level::TRACE,
        _ => return None,
    })
}

#[derive(Debug, Clone)]
pub struct Record {
    /// Seconds since 1970.
    pub unix: i64,
    pub level: Level,
    pub channel: String,
    pub message: String,
    pub fields: Vec<(String, Value)>,
}

impl Record {
    pub fn new(level: Level, channel: &str, message: &str) -> Self {
        let unix = jiff::Timestamp::now().as_second();
        Self {
            unix,
            level,
            channel: channel.to_owned(),
            message: message.to_owned(),
            fields: Vec::new(),
        }
    }

    pub fn field(mut self, name: &str, value: impl Into<Value>) -> Self {
        self.fields.push((name.to_owned(), value.into()));
        self
    }

    /// `2026-12-06T10:00:00Z`.
    pub fn time(&self) -> String {
        jiff::Timestamp::from_second(self.unix)
            .unwrap_or(jiff::Timestamp::UNIX_EPOCH)
            .strftime("%Y-%m-%dT%H:%M:%SZ")
            .to_string()
    }

    /// `2026-12-06`, the day it belongs to, by UTC.
    pub fn day(&self) -> String {
        day_of(self.unix)
    }

    /// Secrets hidden, values cut, and no more fields than a line should have.
    /// `extra` names more fields to hide, in lowercase.
    pub fn made_safe(mut self, extra: &[String]) -> Self {
        self.message = cut(&self.message);
        self.fields.truncate(MAX_FIELDS);
        for (name, value) in &mut self.fields {
            if sensitive(name, extra) {
                *value = Value::String(REDACTED.to_owned());
            } else {
                *value = tidy(std::mem::take(value), 0, extra);
            }
        }
        self
    }

    /// `2026-12-06T10:00:00Z info [app] message key="value" count=3`. The
    /// message and every text value have their line breaks and control
    /// characters written out, so that nothing logged can pass for another line.
    pub fn line(&self) -> String {
        let mut line = format!(
            "{} {} [{}] {}",
            self.time(),
            name(self.level),
            self.channel,
            plain(&self.message)
        );
        for (key, value) in &self.fields {
            line.push(' ');
            line.push_str(&plain(key));
            line.push('=');
            // JSON puts a string in quotes and writes out what must not be raw.
            line.push_str(&serde_json::to_string(value).unwrap_or_else(|_| "\"[unwritable]\"".to_owned()));
        }
        line
    }

    pub fn json(&self) -> String {
        serde_json::to_string(&Value::Object(self.object())).unwrap_or_else(|_| "{}".to_owned())
    }

    /// The fields alone, as the one JSON text the database keeps.
    pub fn context(&self) -> Option<String> {
        (!self.fields.is_empty())
            .then(|| serde_json::to_string(&Value::Object(self.fields_object())).ok())
            .flatten()
    }

    fn fields_object(&self) -> Map<String, Value> {
        self.fields.iter().cloned().collect()
    }

    fn object(&self) -> Map<String, Value> {
        let mut object = Map::new();
        object.insert("time".into(), self.time().into());
        object.insert("level".into(), name(self.level).into());
        object.insert("channel".into(), self.channel.clone().into());
        object.insert("message".into(), self.message.clone().into());
        if !self.fields.is_empty() {
            object.insert("context".into(), Value::Object(self.fields_object()));
        }
        object
    }
}

pub fn day_of(unix: i64) -> String {
    jiff::Timestamp::from_second(unix)
        .unwrap_or(jiff::Timestamp::UNIX_EPOCH)
        .strftime("%Y-%m-%d")
        .to_string()
}

/// A JSON value with the secrets in it hidden and long text cut, by the rules
/// of a log line. `extra` names more fields to hide, in lowercase.
pub fn made_safe(value: Value, extra: &[String]) -> Value {
    tidy(value, 0, extra)
}

fn sensitive(name: &str, extra: &[String]) -> bool {
    let name = name.to_ascii_lowercase();
    name == "auth" || SENSITIVE.iter().any(|word| name.contains(word)) || extra.iter().any(|word| name.contains(word))
}

fn cut(text: &str) -> String {
    match text.char_indices().nth(MAX_STRING) {
        Some((at, _)) => format!("{}...[cut]", &text[..at]),
        None => text.to_owned(),
    }
}

// Four levels deep and fifty items at most, with the same rules all the way down.
fn tidy(value: Value, depth: usize, extra: &[String]) -> Value {
    match value {
        Value::String(text) => Value::String(cut(&text)),
        Value::Number(number) => Value::Number(number),
        Value::Array(items) if depth < 4 => Value::Array(
            items
                .into_iter()
                .take(MAX_FIELDS)
                .map(|item| tidy(item, depth + 1, extra))
                .collect(),
        ),
        Value::Object(map) if depth < 4 => Value::Object(
            map.into_iter()
                .take(MAX_FIELDS)
                .map(|(key, item)| {
                    let item = if sensitive(&key, extra) {
                        Value::String(REDACTED.to_owned())
                    } else {
                        tidy(item, depth + 1, extra)
                    };
                    (key, item)
                })
                .collect(),
        ),
        Value::Array(_) | Value::Object(_) => Value::String("[too deep]".to_owned()),
        other => other,
    }
}

// Text as one line: breaks and control characters written out.
fn plain(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

pub(crate) fn number(value: f64) -> Value {
    Number::from_f64(value).map_or(Value::Null, Value::Number)
}
