//! Filters and functions a module offers to every template.
//!
//! A template can call exactly the names some module chose to offer, with the
//! arguments the template has. It cannot name a service: what a helper does is
//! written in the module that declared it, next to its routes.

use std::sync::{Arc, Mutex, OnceLock};

use lynx_core::{Error, Result, Services};
use minijinja::value::{Kwargs, Rest, ValueOrKwargs, from_args};
use minijinja::{Environment, ErrorKind, Value};

/// What a helper is called with. For a filter, the value in front of it is the
/// first of `args`: `{{ total|money("EUR", short=true) }}` gives
/// `[total, "EUR"]` and `{"short": true}`.
#[derive(Debug, Default)]
pub struct HelperCall {
    pub args: Vec<serde_json::Value>,
    pub named: serde_json::Map<String, serde_json::Value>,
}

impl HelperCall {
    /// The argument at `index`, or an error that says which is missing.
    pub fn arg(&self, index: usize) -> Result<&serde_json::Value> {
        self.args
            .get(index)
            .ok_or_else(|| Error::internal(format!("argument {} is missing", index + 1)))
    }
}

/// The body of a filter or function.
pub type HelperFn = Arc<dyn Fn(HelperCall) -> Result<serde_json::Value> + Send + Sync>;

type Make = Box<dyn FnOnce(&Services) -> Result<HelperFn> + Send>;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum HelperKind {
    Filter,
    Function,
}

impl HelperKind {
    fn word(self) -> &'static str {
        match self {
            HelperKind::Filter => "filter",
            HelperKind::Function => "function",
        }
    }
}

/// One declared filter or function.
pub struct Helper {
    kind: HelperKind,
    name: String,
    module: &'static str,
    safe: bool,
    make: Mutex<Option<Make>>,
    built: OnceLock<HelperFn>,
}

impl Helper {
    /// Its output is markup it has escaped itself, printed as it is. Only for a
    /// helper that returns text; anything else is escaped as always.
    pub fn safe(&mut self) -> &mut Self {
        self.safe = true;
        self
    }

    pub fn kind(&self) -> HelperKind {
        self.kind
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn module(&self) -> &'static str {
        self.module
    }

    pub fn is_safe(&self) -> bool {
        self.safe
    }
}

/// What one module declares in `templates(..)`.
pub struct TemplateHelpers {
    module: &'static str,
    helpers: Vec<Helper>,
}

impl TemplateHelpers {
    pub fn new(module: &'static str) -> Self {
        Self {
            module,
            helpers: Vec::new(),
        }
    }

    /// `{{ value|name(..) }}`.
    pub fn filter<F>(&mut self, name: &str, body: F) -> &mut Helper
    where
        F: Fn(HelperCall) -> Result<serde_json::Value> + Send + Sync + 'static,
    {
        self.push(HelperKind::Filter, name, None, Some(Arc::new(body)))
    }

    /// A filter whose body is made once, when services are ready, from any of them.
    pub fn filter_with<F, M>(&mut self, name: &str, make: M) -> &mut Helper
    where
        M: FnOnce(&Services) -> Result<F> + Send + 'static,
        F: Fn(HelperCall) -> Result<serde_json::Value> + Send + Sync + 'static,
    {
        let make: Make = Box::new(move |services| Ok(Arc::new(make(services)?)));
        self.push(HelperKind::Filter, name, Some(make), None)
    }

    /// `{{ name(..) }}`.
    pub fn function<F>(&mut self, name: &str, body: F) -> &mut Helper
    where
        F: Fn(HelperCall) -> Result<serde_json::Value> + Send + Sync + 'static,
    {
        self.push(HelperKind::Function, name, None, Some(Arc::new(body)))
    }

    /// A function whose body is made once, when services are ready, from any of them.
    pub fn function_with<F, M>(&mut self, name: &str, make: M) -> &mut Helper
    where
        M: FnOnce(&Services) -> Result<F> + Send + 'static,
        F: Fn(HelperCall) -> Result<serde_json::Value> + Send + Sync + 'static,
    {
        let make: Make = Box::new(move |services| Ok(Arc::new(make(services)?)));
        self.push(HelperKind::Function, name, Some(make), None)
    }

    fn push(&mut self, kind: HelperKind, name: &str, make: Option<Make>, body: Option<HelperFn>) -> &mut Helper {
        let built = OnceLock::new();
        if let Some(body) = body {
            let _ = built.set(body);
        }
        self.helpers.push(Helper {
            kind,
            name: name.to_owned(),
            module: self.module,
            safe: false,
            make: Mutex::new(make),
            built,
        });
        self.helpers.last_mut().expect("just pushed")
    }

    pub fn into_helpers(self) -> Vec<Helper> {
        self.helpers
    }
}

// Names the engine gives templates, which no module may take, even where the
// environment that checks them was built without them (`local` comes with a
// translator, `url` with the routes).
const RESERVED: &[&str] = &[
    "local",
    "url",
    "asset",
    "template_asset",
    "icon",
    "icon_sprite",
    "icon_styles",
    "csrf_field",
    "slot",
    "feature",
];

/// Refuses a new helper whose name is malformed, reserved, already in
/// `environment` (which holds the earlier ones), or declared twice.
pub(crate) fn check(earlier: &[Arc<Helper>], new: &[Helper], environment: &Environment<'static>) -> Result<()> {
    for (at, helper) in new.iter().enumerate() {
        let (word, name, module) = (helper.kind.word(), &helper.name, helper.module);
        let mut chars = name.chars();
        let plain = chars.next().is_some_and(|c| c.is_ascii_lowercase() || c == '_')
            && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_');
        if !plain {
            return Err(Error::boot(format!(
                "template {word} \"{name}\" (module {module}): a name is lower case letters, digits and underscores"
            )));
        }
        let before = earlier.iter().map(Arc::as_ref).chain(&new[..at]);
        if let Some(first) = before.into_iter().find(|h| h.kind == helper.kind && h.name == *name) {
            return Err(Error::boot(format!(
                "template {word} \"{name}\" is declared by both {} and {module}",
                first.module
            )));
        }
        if RESERVED.contains(&name.as_str()) || exists(environment, helper.kind, name) {
            return Err(Error::boot(format!(
                "template {word} \"{name}\" (module {module}): the templates already have one of that name"
            )));
        }
    }
    Ok(())
}

fn exists(environment: &Environment<'static>, kind: HelperKind, name: &str) -> bool {
    match kind {
        HelperKind::Function => environment.globals().any(|(global, _)| global == name),
        // There is no list of filters to read: ask for this one and see whether it is unknown.
        HelperKind::Filter => match environment.render_str(&format!("{{{{ 1|{name} }}}}"), ()) {
            Ok(_) => true,
            Err(error) => error.kind() != ErrorKind::UnknownFilter,
        },
    }
}

/// Makes the bodies that need services. Each is made once.
pub(crate) fn bind(helpers: &[Arc<Helper>], services: &Services) -> Result<()> {
    for helper in helpers {
        let make = helper
            .make
            .lock()
            .map_err(|_| Error::internal("a template helper was poisoned"))?
            .take();
        if let Some(make) = make {
            let body = make(services).map_err(|e| {
                Error::boot(format!(
                    "template {} \"{}\" (module {}): {e}",
                    helper.kind.word(),
                    helper.name,
                    helper.module
                ))
            })?;
            let _ = helper.built.set(body);
        }
    }
    Ok(())
}

pub(crate) fn add(environment: &mut Environment<'static>, helper: Arc<Helper>) {
    let (name, kind) = (helper.name.clone(), helper.kind);
    let call = move |args: Rest<ValueOrKwargs>| -> std::result::Result<Value, minijinja::Error> {
        let values = args.into_values();
        let (positional, named) = from_args::<(&[Value], Kwargs)>(&values)?;
        let mut call = HelperCall::default();
        for value in positional {
            call.args.push(serde_json::to_value(value).map_err(fail)?);
        }
        for key in named.args() {
            let value: Value = named.get(key)?;
            call.named
                .insert(key.to_owned(), serde_json::to_value(&value).map_err(fail)?);
        }
        let body = helper.built.get().ok_or_else(|| {
            fail(format!(
                "{} \"{}\" was never bound to its services",
                helper.kind.word(),
                helper.name
            ))
        })?;
        let output = body(call).map_err(|e| fail(format!("{} \"{}\": {e}", helper.kind.word(), helper.name)))?;
        Ok(match output {
            serde_json::Value::String(text) if helper.safe => Value::from_safe_string(text),
            other => Value::from(minijinja::value::Serde(other)),
        })
    };
    match kind {
        HelperKind::Filter => environment.add_filter(name, call),
        HelperKind::Function => environment.add_function(name, call),
    }
}

fn fail(error: impl std::fmt::Display) -> minijinja::Error {
    minijinja::Error::new(ErrorKind::InvalidOperation, error.to_string())
}

#[cfg(test)]
mod tests {
    use crate::{Slots, Views};
    use lynx_core::{RequestContext, ServiceBuilder};
    use serde_json::json;
    use std::collections::HashMap;
    use std::path::PathBuf;

    use super::*;

    fn views(pages: &[(&str, &'static str)]) -> Views {
        let embedded = pages
            .iter()
            .map(|(name, text)| (format!("M/{name}"), *text))
            .collect::<HashMap<_, _>>();
        Views::new(PathBuf::from("no-such-directory"), &[], embedded, Slots::default()).unwrap()
    }

    struct Currency(&'static str);

    #[tokio::test]
    async fn filters_and_functions_get_their_arguments_and_are_escaped_unless_safe() {
        let mut views = views(&[(
            "page",
            "{{ 12|money(\"EUR\", short=true) }}|{{ greet(\"<b>\") }}|{{ bold(\"x\") }}|{{ 3|price }}|{{ pair()[1] }}",
        )]);
        let mut helpers = TemplateHelpers::new("Billing");
        helpers.filter("money", |call| {
            let short = call.named.get("short") == Some(&json!(true));
            Ok(json!(format!(
                "{} {}{}",
                call.arg(0)?,
                call.arg(1)?.as_str().unwrap_or("?"),
                if short { "!" } else { "" }
            )))
        });
        helpers.function("greet", |call| {
            Ok(json!(format!("hi {}", call.arg(0)?.as_str().unwrap_or(""))))
        });
        helpers
            .function("bold", |call| {
                Ok(json!(format!("<b>{}</b>", call.arg(0)?.as_str().unwrap_or(""))))
            })
            .safe();
        helpers.filter_with("price", |services: &Services| {
            let currency = services.get::<Currency>()?;
            Ok(move |call: HelperCall| Ok(json!(format!("{}{}", currency.0, call.arg(0)?))))
        });
        helpers.function("pair", |_| Ok(json!([1, 2])));
        views.add_helpers(helpers.into_helpers()).unwrap();
        let mut services = ServiceBuilder::default();
        services.instance(Currency("$"));
        views.bind(&services.build().unwrap()).unwrap();

        let page = views.render(&RequestContext::new(), "@M/page", ()).await.unwrap();

        assert_eq!(page, "12 EUR!|hi &lt;b&gt;|<b>x</b>|$3|2");
        assert_eq!(
            views.helpers().map(Helper::name).collect::<Vec<_>>(),
            ["money", "greet", "bold", "price", "pair"]
        );
    }

    #[tokio::test]
    async fn an_unbound_helper_and_a_failing_one_fail_the_page() {
        let mut views = views(&[("unbound", "{{ 1|later }}"), ("failing", "{{ broken() }}")]);
        let mut helpers = TemplateHelpers::new("M");
        helpers.filter_with("later", |_: &Services| Ok(|_: HelperCall| Ok(json!(1))));
        helpers.function("broken", |_| Err(Error::internal("no rate today")));
        views.add_helpers(helpers.into_helpers()).unwrap();
        let ctx = RequestContext::new();

        let unbound = views.render(&ctx, "@M/unbound", ()).await.unwrap_err().to_string();
        let failing = views.render(&ctx, "@M/failing", ()).await.unwrap_err().to_string();

        assert!(unbound.contains("never bound"), "{unbound}");
        assert!(failing.contains("no rate today"), "{failing}");
    }

    #[test]
    fn names_that_are_malformed_taken_or_declared_twice_are_refused() {
        let refused = |declare: &dyn Fn(&mut TemplateHelpers)| {
            let mut views = views(&[]);
            let mut helpers = TemplateHelpers::new("Billing");
            declare(&mut helpers);
            views.add_helpers(helpers.into_helpers()).unwrap_err().to_string()
        };
        let body = |_: HelperCall| Ok(json!(null));

        assert!(
            refused(&|h| {
                h.filter("Money", body);
            })
            .contains("lower case")
        );
        assert!(
            refused(&|h| {
                h.filter("money-short", body);
            })
            .contains("lower case")
        );
        assert!(
            refused(&|h| {
                h.filter("upper", body);
            })
            .contains("already have")
        );
        assert!(
            refused(&|h| {
                h.function("range", body);
            })
            .contains("already have")
        );
        assert!(
            refused(&|h| {
                h.function("slot", body);
            })
            .contains("already have")
        );
        assert!(
            refused(&|h| {
                h.filter("local", body);
            })
            .contains("already have")
        );

        let mut views = views(&[]);
        let mut first = TemplateHelpers::new("Billing");
        first.filter("money", body);
        first.function("money", body);
        views.add_helpers(first.into_helpers()).unwrap();
        let mut second = TemplateHelpers::new("Payments");
        second.filter("money", body);
        let error = views.add_helpers(second.into_helpers()).unwrap_err().to_string();
        assert!(error.contains("declared by both Billing and Payments"), "{error}");
    }
}
