//! Template lookup, themes, module namespaces and layout slots. Cannot see HTTP.
//!
//! Lookup order, first hit wins: the theme, `templates/`, `templates/<Module>/`,
//! the module's embedded copy.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use lynx_core::{Error, Result};
use minijinja::{AutoEscape, Environment, ErrorKind, State, Value, context};
use serde::Serialize;

/// Templates registered into layout slots, in the order they print.
#[derive(Default)]
pub struct Slots {
    entries: HashMap<String, Vec<(i32, String)>>,
}

impl Slots {
    pub fn add(&mut self, slot: &str, template: &str, priority: i32) {
        let list = self.entries.entry(slot.to_owned()).or_default();
        let at = list.partition_point(|(p, _)| *p <= priority);
        list.insert(at, (priority, template.to_owned()));
    }
}

/// One compiled environment per theme, so a theme's layout is never cached for another.
pub struct Views {
    default: Environment<'static>,
    themes: HashMap<String, Environment<'static>>,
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
        let slots = Arc::new(slots);
        let build = |theme: Option<&str>| environment(&root, theme.map(str::to_owned), embedded.clone(), slots.clone());
        Ok(Self {
            default: build(None),
            themes: themes.iter().map(|t| (t.clone(), build(Some(t)))).collect(),
        })
    }

    /// `name` has no extension: `home`, `@Notes/index`.
    pub fn render(&self, name: &str, data: impl Serialize) -> Result<String> {
        render(&self.default, name, data)
    }

    pub fn render_themed(&self, theme: &str, name: &str, data: impl Serialize) -> Result<String> {
        let environment = self
            .themes
            .get(theme)
            .ok_or_else(|| Error::internal(format!("no theme \"{theme}\" is registered")))?;
        render(environment, name, data)
    }
}

fn render(environment: &Environment<'static>, name: &str, data: impl Serialize) -> Result<String> {
    let template = environment.get_template(name).map_err(Error::internal)?;
    template.render(minijinja::value::Serde(&data)).map_err(Error::internal)
}

fn environment(
    root: &std::path::Path,
    theme: Option<String>,
    embedded: Arc<HashMap<String, &'static str>>,
    slots: Arc<Slots>,
) -> Environment<'static> {
    let mut environment = Environment::new();
    environment.set_auto_escape_callback(|_| AutoEscape::Html);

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
        let candidates = theme
            .as_ref()
            .map(|theme| root.join(theme).join(format!("{relative}.html")))
            .into_iter()
            .chain([root.join(format!("{relative}.html"))]);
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

    // `{{ slot("layout.sidebar") }}`. Each partial gets only what the call passes.
    environment.add_function(
        "slot",
        move |state: &State, name: String, data: Option<Value>| -> std::result::Result<Value, minijinja::Error> {
            let mut output = String::new();
            for (_, template) in slots.entries.get(&name).map(Vec::as_slice).unwrap_or_default() {
                let template = state.env().get_template(template)?;
                let data = data.clone().unwrap_or_else(|| context! {});
                output.push_str(&template.render(data)?);
            }
            Ok(Value::from_safe_string(output))
        },
    );
    environment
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

    fn write(root: &std::path::Path, name: &str, text: &str) {
        let path = root.join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    #[test]
    fn theme_then_application_then_module_and_themes_do_not_share_a_cache() {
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

        let render = |name| views.render(name, ()).unwrap();
        let themed = |name| views.render_themed("dark", name, ()).unwrap();

        assert_eq!(render("@Notes/own"), "plain[own]");
        assert_eq!(themed("@Notes/own"), "dark[own]");
        assert_eq!(render("@Notes/own"), "plain[own]");
        assert_eq!(render("@Notes/overridden"), "site copy");
        assert_eq!(themed("@Notes/overridden"), "theme copy");
        assert!(views.render("../Cargo", ()).is_err());
        assert!(views.render_themed("unknown", "layout", ()).is_err());

        std::fs::remove_dir_all(root).unwrap();
    }
}
