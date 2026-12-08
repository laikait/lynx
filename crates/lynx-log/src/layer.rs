//! Turns what `tracing` reports into [`Record`]s for [`Logs`].

use std::fmt::Debug;

use serde_json::Value;
use tracing::field::{Field, Visit};
use tracing::span::{Attributes, Id, Record as Values};
use tracing::{Event, Level, Subscriber};
use tracing_subscriber::Layer;
use tracing_subscriber::layer::Context;
use tracing_subscriber::registry::LookupSpan;

use crate::Logs;
use crate::record::{Record, number};

// What other crates say is for when something is wrong. sqlx is left out whole:
// the database writer is itself a user of it.
const FOREIGN: &[&str] = &[
    "hyper",
    "h2",
    "rustls",
    "tokio",
    "tokio_util",
    "tokio_rustls",
    "mio",
    "want",
    "tower",
    "rustls_native_certs",
];
const SILENT: &[&str] = &["sqlx", "lynx_log"];

pub struct LogLayer(pub(crate) Logs);

#[derive(Default)]
struct Fields {
    message: Option<String>,
    fields: Vec<(String, Value)>,
}

impl Fields {
    fn put(&mut self, field: &Field, value: Value) {
        // What the log crate adds to its own events.
        if field.name().starts_with("log.") {
            return;
        }
        self.fields.push((field.name().to_owned(), value));
    }
}

impl Visit for Fields {
    fn record_debug(&mut self, field: &Field, value: &dyn Debug) {
        if field.name() == "message" {
            self.message = Some(format!("{value:?}"));
        } else {
            self.put(field, Value::String(format!("{value:?}")));
        }
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        if field.name() == "message" {
            self.message = Some(value.to_owned());
        } else {
            self.put(field, Value::String(value.to_owned()));
        }
    }

    fn record_i64(&mut self, field: &Field, value: i64) {
        self.put(field, value.into());
    }

    fn record_u64(&mut self, field: &Field, value: u64) {
        self.put(field, value.into());
    }

    fn record_bool(&mut self, field: &Field, value: bool) {
        self.put(field, value.into());
    }

    fn record_f64(&mut self, field: &Field, value: f64) {
        self.put(field, number(value));
    }

    fn record_error(&mut self, field: &Field, value: &(dyn std::error::Error + 'static)) {
        self.put(field, Value::String(value.to_string()));
    }
}

// The fields of a span, kept with it, for every event inside it. The HTTP
// pipeline's `request` span is how a request's id reaches each line.
struct SpanFields(Vec<(String, Value)>);

fn first(target: &str) -> &str {
    target.split("::").next().unwrap_or(target)
}

/// The channel an event belongs to: its `target:` if it set a plain one
/// (`tracing::info!(target: "audit", ...)`), otherwise `app`.
fn channel(target: &str) -> &str {
    let plain = !target.is_empty()
        && target.as_bytes()[0].is_ascii_lowercase()
        && target
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'-'));
    let ours = target.starts_with("lynx") || target.starts_with("module_") || target == "app";
    if plain && !ours && !FOREIGN.contains(&target) {
        target
    } else {
        "app"
    }
}

impl<S: Subscriber + for<'a> LookupSpan<'a>> Layer<S> for LogLayer {
    fn on_new_span(&self, attributes: &Attributes<'_>, id: &Id, ctx: Context<'_, S>) {
        let mut fields = Fields::default();
        attributes.record(&mut fields);
        if let Some(span) = ctx.span(id)
            && !fields.fields.is_empty()
        {
            span.extensions_mut().insert(SpanFields(fields.fields));
        }
    }

    fn on_record(&self, id: &Id, values: &Values<'_>, ctx: Context<'_, S>) {
        let Some(span) = ctx.span(id) else { return };
        let mut fields = Fields::default();
        values.record(&mut fields);
        let mut extensions = span.extensions_mut();
        match extensions.get_mut::<SpanFields>() {
            Some(SpanFields(kept)) => {
                for (name, value) in fields.fields {
                    kept.retain(|(other, _)| *other != name);
                    kept.push((name, value));
                }
            }
            None => extensions.insert(SpanFields(fields.fields)),
        }
    }

    fn on_event(&self, event: &Event<'_>, ctx: Context<'_, S>) {
        let meta = event.metadata();
        let (level, target) = (*meta.level(), meta.target());
        if SILENT.contains(&first(target)) || (FOREIGN.contains(&first(target)) && level > Level::WARN) {
            return;
        }
        if !self.0.wants(level) {
            return;
        }
        let mut fields = Fields::default();
        event.record(&mut fields);
        let mut record = Record::new(level, channel(target), &fields.message.unwrap_or_default());
        // The spans' fields come first, outermost first; one the event names
        // itself is the event's.
        let mut all = Vec::new();
        if let Some(scope) = ctx.event_scope(event) {
            for span in scope.from_root() {
                if let Some(SpanFields(kept)) = span.extensions().get::<SpanFields>() {
                    for (name, value) in kept {
                        let named = |(other, _): &(String, Value)| other == name;
                        if !fields.fields.iter().any(named) {
                            all.retain(|field| !named(field));
                            all.push((name.clone(), value.clone()));
                        }
                    }
                }
            }
        }
        all.append(&mut fields.fields);
        record.fields = all;
        self.0.record(record);
    }
}
