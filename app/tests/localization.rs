//! Translations through the real pipeline: the language a request is given, the
//! filter in templates, modules' own files, and what a cache is told.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use serde_json::{Value, json};

use lynx::{
    Booted, Config, Connections, Embedded, Engine, Method, Migrator, ModuleContext, Request, Response, StatusCode,
    Translator, Views, header,
};

fn probe(m: &mut ModuleContext) {
    m.embedded(Embedded {
        templates: vec![(
            "page",
            r#"<html lang="{{ locale }}">{{ "Probe.hello"|local(name=who) }}|{{ local("Probe.items", count=3) }}|{{ "Probe.missing"|local }}"#,
        )],
        translations: vec![
            (
                "en",
                "hello = \"Hello, :name\"\n[items]\none = \":count item\"\nother = \":count items\"\n",
            ),
            (
                "bn",
                "hello = \"নমস্কার, :name\"\n[items]\none = \":count টি\"\nother = \":count টি\"\n",
            ),
        ],
        ..Embedded::default()
    });
    m.routes(|r| {
        r.get("/page", |request: Request, views: Arc<Views>| async move {
            let who = request.query_value("who").unwrap_or_else(|| "Ada".to_owned());
            let page = views
                .render(&request.ctx, "@Probe/page", serde_json::json!({ "who": who }))
                .await?;
            Ok(Response::html(page))
        });
        r.get("/plain", |_: Request| async {
            Ok(Response::text("no translation here"))
        });
        r.post(
            "/language",
            |request: Request, translator: Arc<Translator>| async move {
                let chosen = request.input("locale").unwrap_or_default();
                let cookie = translator.remember(&chosen)?;
                Response::redirect("/page")?.with_cookie(&cookie)
            },
        );
    });
}

fn boot(files: &[(&str, &str)], settings: &[(&str, Value)]) -> Booted {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let folder = std::env::temp_dir().join(format!(
        "lynx-app-localization-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&folder);
    std::fs::create_dir_all(&folder).unwrap();
    for (name, text) in files {
        std::fs::write(folder.join(format!("{name}.toml")), text).unwrap();
    }
    let mut config = Config::default();
    config.set("database.connections.default.url", "sqlite::memory:");
    config.set("session.cookie.secure", false);
    for (name, value) in settings {
        config.set(name, value.clone());
    }
    let templates = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../templates");
    let booted = app::install(Engine::new(config, templates).lang(&folder))
        .module("Probe", probe)
        .boot()
        .unwrap();
    let _ = std::fs::remove_dir_all(&folder);
    booted
}

fn get(path: &str, headers: &[(&str, &str)]) -> Request {
    let mut request = Request::new(Method::GET, path).unwrap();
    for (name, value) in headers {
        request.headers.insert(
            header::HeaderName::from_bytes(name.as_bytes()).unwrap(),
            value.parse().unwrap(),
        );
    }
    request
}

fn text(response: &Response) -> String {
    String::from_utf8_lossy(&response.body).into_owned()
}

#[tokio::test]
async fn a_page_is_in_the_language_the_browser_asks_for_and_says_so_to_caches() {
    let booted = boot(&[("en", "a = \"x\""), ("bn", "a = \"y\"")], &[]);

    let english = booted.http.handle(get("/page", &[])).await;
    assert_eq!(english.status, StatusCode::OK);
    assert_eq!(text(&english), r#"<html lang="en">Hello, Ada|3 items|Probe.missing"#);

    let bengali = booted
        .http
        .handle(get("/page", &[("accept-language", "bn-BD,bn;q=0.9,en;q=0.5")]))
        .await;
    assert_eq!(text(&bengali), r#"<html lang="bn">নমস্কার, Ada|3 টি|Probe.missing"#);
    let vary = bengali.headers.get(header::VARY).unwrap().to_str().unwrap();
    assert!(
        vary.contains("Accept-Language") || vary.contains("accept-language"),
        "{vary}"
    );
    assert!(vary.to_ascii_lowercase().contains("cookie"), "{vary}");

    // A page that translated nothing is not marked.
    let plain = booted.http.handle(get("/plain", &[("accept-language", "bn")])).await;
    assert!(plain.headers.get(header::VARY).is_none());

    // The cookie is the visitor's own choice, and wins.
    let chosen = booted
        .http
        .handle(get("/page", &[("accept-language", "bn"), ("cookie", "language=en")]))
        .await;
    assert!(text(&chosen).contains("Hello, Ada"), "{}", text(&chosen));
}

#[tokio::test]
async fn what_a_visitor_sent_is_escaped_like_any_other_value() {
    let booted = boot(&[("en", "a = \"x\"")], &[]);
    let page = booted.http.handle(get("/page?who=%3Cscript%3E", &[])).await;
    assert!(text(&page).contains("Hello, &lt;script&gt;"), "{}", text(&page));
    assert!(!text(&page).contains("<script>"));
}

#[tokio::test]
async fn with_one_language_nothing_is_chosen_and_nothing_varies() {
    // Only English: Probe, which ships Bengali too, is off.
    let booted = boot(&[("en", "a = \"x\"")], &[("modules.disabled", json!(["Probe"]))]);
    let database = booted.services.get::<Connections>().unwrap().get(None).unwrap();
    Migrator::new(database, &booted.migrations).migrate().await.unwrap();
    let page = booted
        .http
        .handle(get("/notes", &[("accept", "text/html"), ("accept-language", "bn")]))
        .await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(text(&page).contains("<html lang=\"en\">"), "{}", text(&page));
    assert!(text(&page).contains("No notes yet."));
    assert!(page.headers.get(header::VARY).is_none());
    assert_eq!(booted.services.get::<Translator>().unwrap().available(), ["en"]);
}

#[tokio::test]
async fn a_visitor_choosing_a_language_gets_a_cookie_for_it() {
    let booted = boot(
        &[("en", "a = \"x\""), ("bn", "a = \"y\"")],
        &[("security.csrf.enabled", json!(false))],
    );
    let mut request = Request::new(Method::POST, "/language").unwrap();
    request.headers.insert(
        header::CONTENT_TYPE,
        "application/x-www-form-urlencoded".parse().unwrap(),
    );
    request.body = "locale=bn".into();
    let response = booted.http.handle(request).await;
    assert_eq!(response.status, StatusCode::SEE_OTHER);
    let cookie = response
        .headers
        .get_all(header::SET_COOKIE)
        .iter()
        .map(|v| v.to_str().unwrap())
        .find(|c| c.starts_with("language="));
    assert!(cookie.is_some_and(|c| c.starts_with("language=bn;")), "{cookie:?}");

    let mut request = Request::new(Method::POST, "/language").unwrap();
    request.headers.insert(
        header::CONTENT_TYPE,
        "application/x-www-form-urlencoded".parse().unwrap(),
    );
    request.body = "locale=xx".into();
    assert_eq!(booted.http.handle(request).await.status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn a_module_ships_its_messages_and_the_application_may_change_them() {
    let booted = boot(&[("en", "[Notes]\ntitle_label = \"Headline\"\n")], &[]);
    let translator = booted.services.get::<Translator>().unwrap();
    assert_eq!(translator.get("en", "Notes.add", &[]), "Add note");
    assert_eq!(translator.get("en", "Notes.title_label", &[]), "Headline");
    assert_eq!(
        translator.get("en", "Notes.page_of", &[("page", "2"), ("pages", "5")]),
        "Page 2 of 5"
    );
}

#[test]
fn a_default_language_that_has_no_file_stops_the_boot() {
    let result = std::panic::catch_unwind(|| boot(&[("en", "a = \"x\"")], &[("localization.locale", json!("de"))]));
    assert!(result.is_err());
}
