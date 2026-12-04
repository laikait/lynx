//! `module:make`: writes a new module and adds it to the application.

use std::fs;
use std::path::Path;

use lynx_core::{Error, Result};
use lynx_http::ASSET_PREFIX;

const MANIFEST: &str = r#"[package]
name = "module-{slug}"
version.workspace = true
rust-version.workspace = true
license.workspace = true
edition.workspace = true
publish.workspace = true

[lib]
path = "src/lib.rs"

[dependencies]
lynx.workspace = true

[build-dependencies]
lynx-build.workspace = true
"#;

const BUILD: &str = "fn main() {\n    lynx_build::module();\n}\n";

const CODE: &str = r#"//! The {name} module.

use std::sync::Arc;

use lynx::{ModuleContext, Request, Response, Result, Views};

include!(concat!(env!("OUT_DIR"), "/embedded.rs"));

pub fn module(m: &mut ModuleContext) {
    m.version("1.0.0").embedded(embedded());

    m.routes(|r| {
        r.get("/{slug}", index).name("{slug}.index");
    });
}

async fn index(request: Request, views: Arc<Views>) -> Result<Response> {
    let page = views.render(&request.ctx, "@{name}/index", ()).await?;
    Ok(Response::html(page))
}
"#;

const PAGE: &str = r#"{% extends "layout" %}
{% block title %}{name}{% endblock %}
{% block content %}
<h1>{name}</h1>
{% endblock %}
"#;

/// What the application already has, which a new module must not take.
pub(crate) struct Taken {
    pub modules: Vec<String>,
    /// `(path, name)` of every route.
    pub routes: Vec<(String, Option<String>)>,
}

/// Creates `modules/<name>` under `base` and registers it in `app`. Nothing is
/// written unless all of it can be.
pub(crate) fn module(base: &Path, name: &str, taken: &Taken) -> Result<Vec<String>> {
    let slug = slug(name)?;
    let path = format!("/{slug}");
    let route = format!("{slug}.index");
    if path == ASSET_PREFIX {
        return Err(Error::internal(format!("paths below {path} are for published files")));
    }
    if name == "Engine" || taken.modules.iter().any(|m| m.eq_ignore_ascii_case(name)) {
        return Err(Error::internal(format!("there is already a module called {name}")));
    }
    // A later module's route replaces an earlier one, so this would take it over.
    if taken
        .routes
        .iter()
        .any(|(p, n)| *p == path || n.as_deref() == Some(&route))
    {
        return Err(Error::internal(format!(
            "there is already a route at {path} or called {route}"
        )));
    }

    let folder = base.join("modules").join(name);
    if folder.exists() {
        return Err(Error::internal(format!("modules/{name} already exists")));
    }
    let manifest = base.join("app/Cargo.toml");
    let library = base.join("app/src/lib.rs");
    let manifest_text = add_dependency(&read(&manifest)?, &slug, name)?;
    let library_text = add_registration(&read(&library)?, &slug, name)?;

    let fill = |template: &str| template.replace("{name}", name).replace("{slug}", &slug);
    for (file, template) in [
        ("Cargo.toml", MANIFEST),
        ("build.rs", BUILD),
        ("src/lib.rs", CODE),
        ("Templates/index.html", PAGE),
    ] {
        write(&folder.join(file), &fill(template))?;
    }
    // The workspace takes every folder under `modules`, so these come after it exists.
    write(&manifest, &manifest_text)?;
    write(&library, &library_text)?;

    Ok(vec![
        format!("created modules/{name}"),
        "added it to app/Cargo.toml and app/src/lib.rs".to_owned(),
        format!("run `cargo fmt`, build and restart, then open {path}"),
    ])
}

// `BlogPosts` becomes `blog-posts`; a run of capitals stays one word.
fn slug(name: &str) -> Result<String> {
    let letters: Vec<char> = name.chars().collect();
    let valid = name.len() <= 40
        && letters.first().is_some_and(char::is_ascii_uppercase)
        && letters.iter().all(char::is_ascii_alphanumeric);
    // Windows refuses folders with these names.
    let lower = name.to_ascii_lowercase();
    let device = matches!(lower.as_str(), "con" | "prn" | "aux" | "nul")
        || (lower.len() == 4
            && (lower.starts_with("com") || lower.starts_with("lpt"))
            && lower.ends_with(|c: char| c.is_ascii_digit()));
    if !valid || device {
        return Err(Error::internal(format!(
            "\"{name}\" cannot name a module: use letters and digits, starting with a capital, like BlogPosts"
        )));
    }

    let mut slug = String::new();
    for (i, &letter) in letters.iter().enumerate() {
        if i > 0 && letter.is_ascii_uppercase() {
            let after_word = !letters[i - 1].is_ascii_uppercase();
            let before_word = letters.get(i + 1).is_some_and(char::is_ascii_lowercase);
            if after_word || before_word {
                slug.push('-');
            }
        }
        slug.push(letter.to_ascii_lowercase());
    }
    Ok(slug)
}

// After the last line of `[dependencies]`.
fn add_dependency(text: &str, slug: &str, name: &str) -> Result<String> {
    let line = format!("module-{slug} = {{ path = \"../modules/{name}\" }}");
    let mut lines: Vec<&str> = text.lines().collect();
    let taken = |l: &&str| {
        l.split(['=', '.'])
            .next()
            .is_some_and(|key| key.trim() == format!("module-{slug}"))
    };
    if lines.iter().any(taken) {
        return Err(Error::internal(format!(
            "app/Cargo.toml already depends on module-{slug}; nothing was created"
        )));
    }
    let start = lines
        .iter()
        .position(|l| l.trim() == "[dependencies]")
        .ok_or_else(|| Error::internal("app/Cargo.toml has no [dependencies] section; nothing was created"))?;
    let end = lines[start + 1..]
        .iter()
        .position(|l| l.starts_with('['))
        .map_or(lines.len(), |i| start + 1 + i);
    let last = (start..end).rfind(|&i| !lines[i].trim().is_empty()).unwrap_or(start);
    lines.insert(last + 1, &line);
    Ok(joined(&lines, text))
}

// After the last `.module(..)` of the chain, which must not end the statement.
fn add_registration(text: &str, slug: &str, name: &str) -> Result<String> {
    let mut lines: Vec<&str> = text.lines().collect();
    let last = lines
        .iter()
        .rposition(|l| l.trim_start().starts_with(".module(") && l.trim_end().ends_with(')'))
        .ok_or_else(|| {
            Error::internal(
                "app/src/lib.rs has no line of the form `.module(\"Name\", ..)` to add after; nothing was created",
            )
        })?;
    let indent = &lines[last][..lines[last].len() - lines[last].trim_start().len()];
    let crate_name = slug.replace('-', "_");
    let line = format!("{indent}.module(\"{name}\", module_{crate_name}::module)");
    lines.insert(last + 1, &line);
    Ok(joined(&lines, text))
}

// With the line endings the file had.
fn joined(lines: &[&str], original: &str) -> String {
    let ending = if original.contains("\r\n") { "\r\n" } else { "\n" };
    lines.join(ending) + ending
}

fn read(path: &Path) -> Result<String> {
    fs::read_to_string(path).map_err(|e| {
        Error::internal(format!(
            "cannot read {} (run this in the project directory): {e}",
            path.display()
        ))
    })
}

fn write(path: &Path, text: &str) -> Result<()> {
    let written = path
        .parent()
        .map_or(Ok(()), fs::create_dir_all)
        .and_then(|()| fs::write(path, text));
    written.map_err(|e| Error::internal(format!("cannot write {}: {e}", path.display())))
}

#[cfg(test)]
mod tests {
    use super::*;

    const APP_MANIFEST: &str = "[package]\nname = \"app\"\n\n[dependencies]\nlynx.workspace = true\n\n[dev-dependencies]\ntokio.workspace = true\n";
    const APP_CODE: &str = "pub fn install(engine: Engine) -> Engine {\n    engine\n        .module(\"Shared\", module_shared::module)\n}\n";

    fn taken() -> Taken {
        Taken {
            modules: vec!["Shared".to_owned()],
            routes: vec![("/health".to_owned(), Some("health".to_owned()))],
        }
    }

    #[test]
    fn names_become_slugs_or_are_refused() {
        for (name, expected) in [
            ("Blog", "blog"),
            ("BlogPosts", "blog-posts"),
            ("HTMLPages", "html-pages"),
            ("Api2Keys", "api2-keys"),
        ] {
            assert_eq!(slug(name).unwrap(), expected);
        }
        for name in ["", "blog", "2Blog", "Blog_Posts", "../Blog", "Blög", "Nul", "Com1"] {
            assert!(slug(name).is_err(), "{name}");
        }
    }

    #[test]
    fn a_module_is_written_and_registered_once() {
        let base = std::env::temp_dir().join(format!("lynx-make-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        write(&base.join("app/Cargo.toml"), APP_MANIFEST).unwrap();
        write(&base.join("app/src/lib.rs"), APP_CODE).unwrap();

        module(&base, "BlogPosts", &taken()).unwrap();
        let manifest = read(&base.join("app/Cargo.toml")).unwrap();
        assert!(manifest.contains(
            "lynx.workspace = true\nmodule-blog-posts = { path = \"../modules/BlogPosts\" }\n\n[dev-dependencies]"
        ));
        let code = read(&base.join("app/src/lib.rs")).unwrap();
        assert!(
            code.contains("module_shared::module)\n        .module(\"BlogPosts\", module_blog_posts::module)\n}\n")
        );
        let written = read(&base.join("modules/BlogPosts/src/lib.rs")).unwrap();
        assert!(written.contains("r.get(\"/blog-posts\", index).name(\"blog-posts.index\");"));
        assert!(!written.contains("{name}") && !written.contains("{slug}"));

        // A second run, a module or a route already there: nothing changes.
        for name in ["BlogPosts", "shared", "Shared", "Health", "Engine"] {
            assert!(module(&base, name, &taken()).is_err(), "{name}");
        }
        assert_eq!(read(&base.join("app/Cargo.toml")).unwrap(), manifest);
        assert_eq!(read(&base.join("app/src/lib.rs")).unwrap(), code);
        assert!(!base.join("modules/Health").exists());
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn an_application_it_cannot_edit_is_left_alone() {
        let base = std::env::temp_dir().join(format!("lynx-make-odd-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        write(&base.join("app/Cargo.toml"), APP_MANIFEST).unwrap();
        let odd =
            "pub fn install(engine: Engine) -> Engine {\n    engine.module(\"Shared\", module_shared::module)\n}\n";
        write(&base.join("app/src/lib.rs"), odd).unwrap();

        assert!(module(&base, "Blog", &taken()).is_err());
        assert!(!base.join("modules").exists());
        assert_eq!(read(&base.join("app/Cargo.toml")).unwrap(), APP_MANIFEST);
        fs::remove_dir_all(&base).unwrap();
    }
}
