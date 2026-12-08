//! Template lookup, themes, module namespaces and layout slots. Cannot see HTTP.
//!
//! Lookup order, first hit wins: the theme, `templates/`, `templates/<Module>/`,
//! the module's embedded copy. A name ending `.txt` is plain text, such as the
//! text of a mail: it is that file, not an `.html` one, and nothing is escaped.

mod helpers;

pub use helpers::{Helper, HelperCall, HelperFn, HelperKind, TemplateHelpers};

use std::cell::RefCell;
use std::collections::HashMap;
use std::future::Future;
use std::hash::{BuildHasher, RandomState};
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};

use lynx_core::{Binder, Bound, Error, RequestContext, Result, Services};
use minijinja::value::Kwargs;
use minijinja::{AutoEscape, Environment, ErrorKind, Value, context};
use serde::Serialize;

/// Loads what one slot partial shows.
pub type SlotData = Binder<RequestContext, Result<serde_json::Value>>;
type Loader = Bound<RequestContext, Result<serde_json::Value>>;

// A partial may hold slots of its own, but not for ever.
const MAX_SLOT_DEPTH: usize = 8;

struct Entry {
    module: &'static str,
    template: String,
    priority: i32,
    data: Option<SlotData>,
    loader: OnceLock<Loader>,
}

/// Templates registered into layout slots, in the order they print.
#[derive(Default)]
pub struct Slots {
    entries: HashMap<String, Vec<Entry>>,
}

impl Slots {
    pub fn add(&mut self, slot: &str, module: &'static str, template: &str, priority: i32, data: Option<SlotData>) {
        let list = self.entries.entry(slot.to_owned()).or_default();
        let at = list.partition_point(|e| e.priority <= priority);
        let entry = Entry {
            module,
            template: template.to_owned(),
            priority,
            data,
            loader: OnceLock::new(),
        };
        list.insert(at, entry);
    }
}

// A place in a rendered page where a slot's partials still have to go.
struct Pending {
    marker: String,
    slot: String,
    passed: Value,
}

thread_local! {
    // Filled by `slot()` while one template renders, which never awaits.
    static PENDING: RefCell<Vec<Pending>> = const { RefCell::new(Vec::new()) };
}

/// A value every template sees, computed from the request it renders for.
pub type Provided = Box<dyn Fn(&RequestContext) -> Result<Option<String>> + Send + Sync>;

// The provided value that `csrf_field()` reads.
const CSRF_TOKEN: &str = "csrf_token";

/// Builds the path of a named route from `(parameter, value)` pairs.
pub type Linker = dyn Fn(&str, &[(&str, &str)]) -> Result<String> + Send + Sync;

/// The URL of an application or module file.
pub type AssetLinker = dyn Fn(&str) -> Result<String> + Send + Sync;

/// The URL of a file of the templates, or of the theme named.
pub type TemplateAssetLinker = dyn Fn(Option<&str>, &str) -> Result<String> + Send + Sync;

/// Something that must be waited for before a template renders, such as who the
/// request is. It may only add to the request's context.
pub type Prepare = dyn Fn(RequestContext) -> lynx_core::BoxFuture<'static, Result<()>> + Send + Sync;

/// A value every template sees, as data of any shape.
pub type ProvidedValue = Box<dyn Fn(&RequestContext) -> Option<serde_json::Value> + Send + Sync>;

/// The text of a key in a language, with `(parameter, value)` pairs filled in.
pub type Translate = dyn Fn(&str, &str, &[(&str, &str)]) -> String + Send + Sync;

/// What `icon()` and `icon_sprite()` in a template draw with.
pub trait IconSource: Send + Sync {
    /// The `<svg>` of an icon, with options such as `size` and `variant`.
    fn icon(&self, name: &str, options: serde_json::Map<String, serde_json::Value>) -> Result<String>;
    /// A sprite: each icon a name, or `{"name": .., "variant": ..}`.
    fn sprite(&self, name: &str, icons: Vec<serde_json::Value>) -> Result<String>;
}

/// The URL of the stylesheet `icon_styles()` links to.
pub type IconStylesheet = dyn Fn() -> Result<String> + Send + Sync;

/// One compiled environment per theme, so a theme's layout is never cached for another.
pub struct Views {
    default: Environment<'static>,
    themes: HashMap<String, Environment<'static>>,
    slots: Slots,
    provided: Vec<(&'static str, Provided)>,
    provided_values: Vec<(&'static str, ProvidedValue)>,
    prepare: Vec<Arc<Prepare>>,
    helpers: Vec<Arc<Helper>>,
}

impl Views {
    /// `embedded` is keyed `Module/name`. Themes must be listed: they are never discovered.
    pub fn new(
        root: PathBuf,
        themes: &[String],
        embedded: HashMap<String, &'static str>,
        slots: Slots,
    ) -> Result<Self> {
        for theme in themes {
            if !is_plain(theme) {
                return Err(Error::boot(format!("\"{theme}\" is not a theme name")));
            }
        }
        let embedded = Arc::new(embedded);
        let build = |theme: Option<&str>| environment(&root, theme.map(str::to_owned), embedded.clone());
        Ok(Self {
            default: build(None),
            themes: themes.iter().map(|t| (t.clone(), build(Some(t)))).collect(),
            slots,
            provided: Vec::new(),
            provided_values: Vec::new(),
            prepare: Vec::new(),
            helpers: Vec::new(),
        })
    }

    /// Gives every template the filters and functions modules declared. Refuses a
    /// name that is not lower case, one the templates already have, and one two
    /// modules declare. Call it after the engine's own, so that they are seen.
    pub fn add_helpers(&mut self, helpers: Vec<Helper>) -> Result<()> {
        helpers::check(&self.helpers, &helpers, &self.default)?;
        for helper in helpers {
            let helper = Arc::new(helper);
            for environment in std::iter::once(&mut self.default).chain(self.themes.values_mut()) {
                helpers::add(environment, helper.clone());
            }
            self.helpers.push(helper);
        }
        Ok(())
    }

    /// The filters and functions modules declared, in order.
    pub fn helpers(&self) -> impl Iterator<Item = &Helper> {
        self.helpers.iter().map(Arc::as_ref)
    }

    /// Gives templates `url("notes.show", id=7)`.
    pub fn link_with(&mut self, linker: Arc<Linker>) {
        for environment in std::iter::once(&mut self.default).chain(self.themes.values_mut()) {
            add_url(environment, linker.clone());
        }
    }

    /// Gives templates `{{ "key"|local(name=user.name) }}`, and the same as the
    /// function `local("key", name=...)`. The language is the template variable
    /// `locale`, which is whatever [`Views::provide`] gives it; without one the
    /// translation is asked for an empty language and may answer with the key.
    pub fn translate_with(&mut self, translate: Arc<Translate>) {
        for environment in std::iter::once(&mut self.default).chain(self.themes.values_mut()) {
            add_translate(environment, translate.clone());
        }
    }

    /// Gives templates `asset("css/app.css")` and
    /// `template_asset("css/site.css", theme="dark")`.
    pub fn link_assets(&mut self, asset: Arc<AssetLinker>, template: Arc<TemplateAssetLinker>) {
        for environment in std::iter::once(&mut self.default).chain(self.themes.values_mut()) {
            add_assets(environment, asset.clone(), template.clone());
        }
    }

    /// Gives templates `icon("search", size=20)` (or the options as a map),
    /// `icon_sprite("name", ["search"])` and `icon_styles()`.
    pub fn icons_with(&mut self, source: Arc<dyn IconSource>, stylesheet: Arc<IconStylesheet>) {
        for environment in std::iter::once(&mut self.default).chain(self.themes.values_mut()) {
            add_icons(environment, source.clone(), stylesheet.clone());
        }
    }

    /// Makes `name` a variable in every template, over anything else of that name.
    pub fn provide(&mut self, name: &'static str, value: Provided) {
        self.provided.push((name, value));
    }

    /// Like [`Views::provide`] for a value that is not text, such as a table.
    pub fn provide_value(&mut self, name: &'static str, value: ProvidedValue) {
        self.provided_values.push((name, value));
    }

    /// Runs `step` before every render, waiting for it. For what a template needs
    /// that cannot be had without waiting, which it then reads from the context.
    pub fn prepare_with(&mut self, step: Arc<Prepare>) {
        self.prepare.push(step);
    }

    fn provided(&self, ctx: &RequestContext) -> Result<Value> {
        let mut values = std::collections::BTreeMap::new();
        for (name, provide) in &self.provided {
            if let Some(value) = provide(ctx)? {
                values.insert(*name, serde_json::Value::String(value));
            }
        }
        for (name, provide) in &self.provided_values {
            if let Some(value) = provide(ctx) {
                values.insert(*name, value);
            }
        }
        Ok(Value::from(minijinja::value::Serde(values)))
    }

    // Renders one template with the provided values laid over its data.
    fn render_one(
        &self,
        environment: &Environment<'static>,
        ctx: &RequestContext,
        name: &str,
        data: Value,
    ) -> Result<Rendered> {
        let provided = self.provided(ctx)?;
        render(environment, name, context! { ..provided, ..data })
    }

    /// Gives every slot's data function its services. Fails if one is missing.
    pub fn bind(&self, services: &Services) -> Result<()> {
        helpers::bind(&self.helpers, services)?;
        for (slot, entries) in &self.slots.entries {
            for entry in entries {
                if let Some(data) = &entry.data {
                    let loader = data(services)
                        .map_err(|e| Error::boot(format!("slot {slot} (module {}): {e}", entry.module)))?;
                    let _ = entry.loader.set(loader);
                }
            }
        }
        Ok(())
    }

    /// Whether there is a template of this name.
    pub fn exists(&self, name: &str) -> Result<bool> {
        match self.default.get_template(name) {
            Ok(_) => Ok(true),
            Err(error) if error.kind() == ErrorKind::TemplateNotFound => Ok(false),
            Err(error) => Err(Error::internal(error)),
        }
    }

    // What `prepare_with` was given, waited for in turn.
    async fn prepared(&self, ctx: &RequestContext) -> Result<()> {
        for step in &self.prepare {
            step(ctx.clone()).await?;
        }
        Ok(())
    }

    /// `name` has no extension: `home`, `@Notes/index`. `ctx` reaches the slots' data functions.
    pub fn render(
        &self,
        ctx: &RequestContext,
        name: &str,
        data: impl Serialize,
    ) -> impl Future<Output = Result<String>> + Send {
        // `data` is not held across an await: it is turned into a value now.
        let data = Value::from(minijinja::value::Serde(&data));
        let (ctx, name) = (ctx.clone(), name.to_owned());
        async move {
            self.prepared(&ctx).await?;
            let first = self.render_one(&self.default, &ctx, &name, data);
            self.fill(&self.default, ctx, first).await
        }
    }

    pub fn render_themed(
        &self,
        ctx: &RequestContext,
        theme: &str,
        name: &str,
        data: impl Serialize,
    ) -> impl Future<Output = Result<String>> + Send {
        let data = Value::from(minijinja::value::Serde(&data));
        let (ctx, theme, name) = (ctx.clone(), theme.to_owned(), name.to_owned());
        async move {
            self.prepared(&ctx).await?;
            let environment = self.themes.get(&theme);
            let first = match environment {
                Some(environment) => self.render_one(environment, &ctx, &name, data),
                None => Err(Error::internal(format!("no theme \"{theme}\" is registered"))),
            };
            self.fill(environment.unwrap_or(&self.default), ctx, first).await
        }
    }

    // Fills the slots a template asked for, loading only those partials' data.
    async fn fill(
        &self,
        environment: &Environment<'static>,
        ctx: RequestContext,
        first: Result<Rendered>,
    ) -> Result<String> {
        let (mut page, mut pending) = first?;
        for _ in 0..MAX_SLOT_DEPTH {
            if pending.is_empty() {
                return Ok(page);
            }
            let mut nested = Vec::new();
            for wanted in pending {
                let mut output = String::new();
                for entry in self
                    .slots
                    .entries
                    .get(&wanted.slot)
                    .map(Vec::as_slice)
                    .unwrap_or_default()
                {
                    let loaded = match entry.loader.get() {
                        Some(loader) => Value::from(minijinja::value::Serde(loader(ctx.clone()).await?)),
                        None if entry.data.is_some() => {
                            return Err(Error::internal("slot data was never bound to its services"));
                        }
                        None => context! {},
                    };
                    // What the template passed wins over what the module loaded.
                    let data = context! { ..wanted.passed.clone(), ..loaded };
                    let (part, more) = self.render_one(environment, &ctx, &entry.template, data)?;
                    output.push_str(&part);
                    nested.extend(more);
                }
                page = page.replace(&wanted.marker, &output);
            }
            pending = nested;
        }
        Err(Error::internal("slots are nested too deeply"))
    }
}

type Rendered = (String, Vec<Pending>);

fn render(environment: &Environment<'static>, name: &str, data: Value) -> Result<Rendered> {
    PENDING.with_borrow_mut(Vec::clear);
    let template = environment.get_template(name).map_err(Error::internal)?;
    let output = template.render(data).map_err(Error::internal);
    let pending = PENDING.take();
    Ok((output?, pending))
}

fn environment(
    root: &std::path::Path,
    theme: Option<String>,
    embedded: Arc<HashMap<String, &'static str>>,
) -> Environment<'static> {
    let mut environment = Environment::new();
    environment.set_auto_escape_callback(|name| match name.ends_with(".txt") {
        true => AutoEscape::None,
        false => AutoEscape::Html,
    });

    // `{% if feature("new-checkout") %}`: what the page's own `features` table says
    // for whoever the request is. A flag that is not there is off.
    environment.add_function("feature", |state: &minijinja::State, name: String| -> bool {
        state
            .lookup("features")
            .and_then(|flags| flags.get_item(&Value::from(name)).ok())
            .is_some_and(|on| on.is_true())
    });

    let root = root.to_owned();
    environment.set_loader(move |name| {
        let (module, rest) = match name.strip_prefix('@').and_then(|n| n.split_once('/')) {
            Some((module, rest)) => (Some(module), rest),
            None => (None, name),
        };
        if !is_plain(rest) || module.is_some_and(|m| !is_plain(m)) || rest.split('/').next() == Some("assets") {
            return Err(minijinja::Error::new(
                ErrorKind::InvalidOperation,
                "not a plain template name",
            ));
        }
        let relative = match module {
            Some(module) => format!("{module}/{rest}"),
            None => rest.to_owned(),
        };
        let file = match relative.ends_with(".txt") {
            true => relative.clone(),
            false => format!("{relative}.html"),
        };
        let candidates = theme
            .as_ref()
            .map(|theme| root.join(theme).join(&file))
            .into_iter()
            .chain([root.join(&file)]);
        for path in candidates {
            match std::fs::read_to_string(&path) {
                Ok(source) => return Ok(Some(source)),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => {
                    return Err(
                        minijinja::Error::new(ErrorKind::InvalidOperation, "unreadable template").with_source(e),
                    );
                }
            }
        }
        Ok(module
            .and_then(|_| embedded.get(&relative))
            .map(|source| (*source).to_owned()))
    });

    // The hidden field a form needs. Empty when CSRF protection is off.
    environment.add_function("csrf_field", |state: &minijinja::State| -> Value {
        let token = state.lookup(CSRF_TOKEN);
        let token = token.as_ref().and_then(|t| t.as_str()).filter(|t| !t.is_empty());
        Value::from_safe_string(token.map_or_else(String::new, |token| {
            let token = minijinja::HtmlEscape(token);
            format!("<input type=\"hidden\" name=\"_token\" value=\"{token}\">")
        }))
    });

    // `{{ slot("layout.sidebar") }}` leaves a marker that `Views::fill` replaces, so
    // partials can load data asynchronously. Print the result; do not filter or test it.
    let keys = RandomState::new();
    environment.add_function("slot", move |name: String, passed: Option<Value>| -> Value {
        PENDING.with_borrow_mut(|pending| {
            // Unguessable, so stored content cannot pose as a marker.
            let number = pending.len();
            let marker = format!("\0slot:{:016x}:{number}\0", keys.hash_one((number, &name)));
            pending.push(Pending {
                marker: marker.clone(),
                slot: name,
                passed: passed.unwrap_or_else(|| context! {}),
            });
            Value::from_safe_string(marker)
        })
    });
    environment
}

fn add_url(environment: &mut Environment<'static>, linker: Arc<Linker>) {
    environment.add_function(
        "url",
        move |state: &minijinja::State, name: String, passed: Kwargs| -> std::result::Result<Value, minijinja::Error> {
            let mut values = Vec::new();
            for key in passed.args() {
                let value: Value = passed.get(key)?;
                // Nothing to say: a missing parameter is then reported as one.
                if !value.is_undefined() && !value.is_none() {
                    values.push((key, value.to_string()));
                }
            }
            let values: Vec<(&str, &str)> = values.iter().map(|(k, v)| (*k, v.as_str())).collect();
            let url = linker(&name, &values)
                .map_err(|e| minijinja::Error::new(ErrorKind::InvalidOperation, e.to_string()))?;
            // Plain text is read as written: `&amp;` would break the link.
            Ok(match state.auto_escape() {
                AutoEscape::None => Value::from(url),
                _ => safe_url(url),
            })
        },
    );
}

fn template_error(error: impl std::fmt::Display) -> minijinja::Error {
    minijinja::Error::new(ErrorKind::InvalidOperation, error.to_string())
}

fn add_icons(environment: &mut Environment<'static>, source: Arc<dyn IconSource>, stylesheet: Arc<IconStylesheet>) {
    let drawing = source.clone();
    environment.add_function(
        "icon",
        move |name: String, options: Option<Value>, passed: Kwargs| -> std::result::Result<Value, minijinja::Error> {
            let mut values = serde_json::Map::new();
            if let Some(options) = options.filter(|o| !o.is_none() && !o.is_undefined()) {
                match serde_json::to_value(&options).map_err(template_error)? {
                    serde_json::Value::Object(map) => values = map,
                    _ => return Err(template_error("an icon's options are a map")),
                }
            }
            for key in passed.args() {
                let value: Value = passed.get(key)?;
                values.insert(key.to_owned(), serde_json::to_value(&value).map_err(template_error)?);
            }
            let svg = drawing.icon(&name, values).map_err(template_error)?;
            Ok(Value::from_safe_string(svg))
        },
    );
    environment.add_function(
        "icon_sprite",
        move |name: String, icons: Value| -> std::result::Result<Value, minijinja::Error> {
            let icons = match serde_json::to_value(&icons).map_err(template_error)? {
                serde_json::Value::Array(icons) => icons,
                _ => return Err(template_error("a sprite's icons are a list")),
            };
            let svg = source.sprite(&name, icons).map_err(template_error)?;
            Ok(Value::from_safe_string(svg))
        },
    );
    environment.add_function(
        "icon_styles",
        move || -> std::result::Result<Value, minijinja::Error> {
            let url = safe_url(stylesheet().map_err(template_error)?);
            Ok(Value::from_safe_string(format!(
                "<link rel=\"stylesheet\" href=\"{url}\">"
            )))
        },
    );
}

fn add_translate(environment: &mut Environment<'static>, translate: Arc<Translate>) {
    let function = {
        let translate = translate.clone();
        move |state: &minijinja::State, key: String, passed: Kwargs| local(&*translate, state, &key, &passed)
    };
    environment.add_function("local", function);
    environment.add_filter("local", move |state: &minijinja::State, key: String, passed: Kwargs| {
        local(&*translate, state, &key, &passed)
    });
}

fn local(
    translate: &Translate,
    state: &minijinja::State,
    key: &str,
    passed: &Kwargs,
) -> std::result::Result<String, minijinja::Error> {
    let mut values = Vec::new();
    for name in passed.args() {
        let value: Value = passed.get(name)?;
        if !value.is_undefined() && !value.is_none() {
            values.push((name, value.to_string()));
        }
    }
    let values: Vec<(&str, &str)> = values.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let locale = state.lookup("locale");
    // The result is text, and is escaped like any other value.
    Ok(translate(
        locale.as_ref().and_then(Value::as_str).unwrap_or_default(),
        key,
        &values,
    ))
}

fn add_assets(environment: &mut Environment<'static>, asset: Arc<AssetLinker>, template: Arc<TemplateAssetLinker>) {
    environment.add_function("asset", move |name: String| linked(asset(&name)));
    environment.add_function(
        "template_asset",
        move |path: String, passed: Kwargs| -> std::result::Result<Value, minijinja::Error> {
            let theme: Option<String> = passed.get("theme")?;
            passed.assert_all_used()?;
            linked(template(theme.as_deref(), &path))
        },
    );
}

fn linked(url: Result<String>) -> std::result::Result<Value, minijinja::Error> {
    url.map(safe_url)
        .map_err(|e| minijinja::Error::new(ErrorKind::InvalidOperation, e.to_string()))
}

// Escaped here, so that the slashes stay readable.
fn safe_url(url: String) -> Value {
    let url = url.replace('&', "&amp;").replace('"', "&quot;").replace('\'', "&#x27;");
    Value::from_safe_string(url.replace('<', "&lt;").replace('>', "&gt;"))
}

fn is_plain(name: &str) -> bool {
    !name.is_empty()
        && !name.contains(['\\', ':', '\0'])
        && name
            .split('/')
            .all(|part| !part.is_empty() && part != "." && part != "..")
}

#[cfg(test)]
mod tests {
    use super::*;
    use lynx_core::binder;

    fn write(root: &std::path::Path, name: &str, text: &str) {
        let path = root.join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    #[tokio::test]
    async fn slots_load_their_own_data_nest_and_keep_priority() {
        let embedded = HashMap::from([
            (
                "M/page".to_owned(),
                "<{{ slot(\"side\", {\"from\": \"page\"}) }}|{{ slot(\"none\") }}>",
            ),
            ("M/first".to_owned(), "{{ loaded }}{{ slot(\"inner\") }},"),
            ("M/second".to_owned(), "{{ from }}"),
            ("M/inner".to_owned(), "!"),
        ]);
        let mut slots = Slots::default();
        slots.add("side", "M", "@M/second", 20, None);
        let data: SlotData = binder(|_: RequestContext| async { Ok(serde_json::json!({ "loaded": "<x>" })) });
        slots.add("side", "M", "@M/first", 10, Some(data));
        slots.add("inner", "M", "@M/inner", 10, None);
        let views = Views::new(PathBuf::from("no-such-directory"), &[], embedded, slots).unwrap();
        views.bind(&Services::default()).unwrap();

        let page = views.render(&RequestContext::new(), "@M/page", ()).await.unwrap();

        assert_eq!(page, "<&lt;x&gt;!,page|>");
    }

    #[tokio::test]
    async fn theme_then_application_then_module_and_themes_do_not_share_a_cache() {
        let root = std::env::temp_dir().join(format!("lynx-templates-{}", std::process::id()));
        write(&root, "layout.html", "plain[{% block c %}{% endblock %}]");
        write(&root, "dark/layout.html", "dark[{% block c %}{% endblock %}]");
        write(&root, "Notes/overridden.html", "site copy");
        write(&root, "dark/Notes/overridden.html", "theme copy");
        let embedded = HashMap::from([
            ("Notes/overridden".to_owned(), "module copy"),
            (
                "Notes/own".to_owned(),
                "{% extends \"layout\" %}{% block c %}own{% endblock %}",
            ),
        ]);
        let views = Views::new(root.clone(), &["dark".to_owned()], embedded, Slots::default()).unwrap();

        let ctx = RequestContext::new();
        let render = async |name| views.render(&ctx, name, ()).await.unwrap();
        let themed = async |name| views.render_themed(&ctx, "dark", name, ()).await.unwrap();

        assert_eq!(render("@Notes/own").await, "plain[own]");
        assert_eq!(themed("@Notes/own").await, "dark[own]");
        assert_eq!(render("@Notes/own").await, "plain[own]");
        assert_eq!(render("@Notes/overridden").await, "site copy");
        assert_eq!(themed("@Notes/overridden").await, "theme copy");
        assert!(views.render(&ctx, "../Cargo", ()).await.is_err());
        assert!(views.render_themed(&ctx, "unknown", "layout", ()).await.is_err());

        std::fs::remove_dir_all(root).unwrap();
    }
}
