//! Published files through the real engine and pipeline.

use std::path::PathBuf;

use lynx::{
    Assets, Booted, Config, Connections, Embedded, Engine, Method, Migrator, ModuleContext, RESPONSE_INSTANCE, Request,
    Response, StatusCode, Views, header,
};

fn probe(m: &mut ModuleContext) {
    m.embedded(Embedded {
        templates: vec![(
            "page",
            r#"{{ asset("app.css") }} {{ asset("@Probe/js/probe.js") }} {{ template_asset("site.css") }}
{{ template_asset("site.css", theme="dark") }}"#,
        )],
        assets: vec![("js/probe.js", b"1".as_slice()), ("icon.svg", b"<svg/>".as_slice())],
        ..Embedded::default()
    });
    m.routes(|r| {
        r.get("/page", |request: Request, views: std::sync::Arc<Views>| async move {
            Ok(Response::html(views.render(&request.ctx, "@Probe/page", ()).await?))
        });
    });
    m.filters(|f| {
        f.add(RESPONSE_INSTANCE, 0, |_, response: Response| {
            Ok(response.with_header(header::SERVER, header::HeaderValue::from_static("filtered")))
        })
    });
}

fn folder(name: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!("lynx-app-assets-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    for (path, text) in [
        ("public/app.css", "a{}"),
        ("templates/assets/site.css", "s{}"),
        ("templates/dark/assets/site.css", "d{}"),
    ] {
        let path = root.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }
    root
}

fn boot(root: &std::path::Path) -> Booted {
    let mut config = Config::default();
    config.set("templates.themes", serde_json::json!(["dark"]));
    Engine::new(config, root.join("templates"))
        .public(root.join("public"))
        .module("Probe", probe)
        .boot()
        .unwrap()
}

async fn send(booted: &Booted, method: Method, target: &str) -> Response {
    booted.http.handle(Request::new(method, target).unwrap()).await
}

#[tokio::test]
async fn every_url_a_page_prints_is_served() {
    let root = folder("page");
    let booted = boot(&root);

    let page = send(&booted, Method::GET, "/page").await;
    let page = String::from_utf8(page.body.to_vec()).unwrap();
    let urls: Vec<&str> = page.split_whitespace().collect();

    let expected = [
        ("/assets/core/app.css?v=", "a{}"),
        ("/assets/module/Probe/js/probe.js?v=", "1"),
        ("/assets/template/site.css?v=", "s{}"),
        ("/assets/template/dark/site.css?v=", "d{}"),
    ];
    assert_eq!(urls.len(), expected.len(), "{page}");
    for (url, (start, body)) in urls.into_iter().zip(expected) {
        assert!(url.starts_with(start), "{url}");
        let response = send(&booted, Method::GET, url).await;
        assert_eq!(response.status, StatusCode::OK, "{url}");
        assert_eq!(response.body.as_ref(), body.as_bytes(), "{url}");
    }
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn files_get_security_headers_and_no_module_takes_part() {
    let root = folder("headers");
    let booted = boot(&root);

    for target in ["/assets/core/app.css", "/assets/core/missing.css"] {
        let response = send(&booted, Method::GET, target).await;
        assert!(!response.headers.contains_key(header::SERVER), "{target}");
        assert!(!response.headers.contains_key(header::SET_COOKIE), "{target}");
        assert_eq!(response.headers["x-content-type-options"], "nosniff", "{target}");
        assert!(response.headers.contains_key("referrer-policy"), "{target}");
    }
    assert!(
        send(&booted, Method::GET, "/page")
            .await
            .headers
            .contains_key(header::SERVER)
    );

    let svg = send(&booted, Method::GET, "/assets/module/Probe/icon.svg").await;
    let policy = svg.headers[header::CONTENT_SECURITY_POLICY].to_str().unwrap();
    assert!(policy.ends_with("sandbox"), "{policy}");

    let post = send(&booted, Method::POST, "/assets/core/app.css").await;
    assert_eq!(post.status, StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(post.headers[header::ALLOW], "GET, HEAD");

    let head = send(&booted, Method::HEAD, "/assets/core/app.css").await;
    assert_eq!(head.headers[header::CONTENT_LENGTH], "3");
    assert!(head.body.is_empty());

    let mut request = Request::new(Method::HEAD, "/assets/core/app.css").unwrap();
    request
        .headers
        .insert(header::IF_NONE_MATCH, head.headers[header::ETAG].clone());
    let unchanged = booted.http.handle(request).await;
    assert_eq!(unchanged.status, StatusCode::NOT_MODIFIED);
    assert!(!unchanged.headers.contains_key(header::CONTENT_LENGTH));
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn a_route_cannot_take_a_path_files_have() {
    fn greedy(m: &mut ModuleContext) {
        m.routes(|r| {
            r.get("/assets/{name}", |_: Request| async { Ok(Response::text("")) });
        });
    }
    let booted = Engine::new(Config::default(), "templates")
        .module("Greedy", greedy)
        .boot();
    let message = booted.err().expect("the boot fails").to_string();
    assert!(message.contains("/assets"), "{message}");
}

#[tokio::test]
async fn the_shipped_layout_links_a_stylesheet_that_is_there() {
    let base = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let mut config = Config::default();
    // Where a missing file fails the page.
    config.set("app.env", "development");
    // The sidebar on every page reads the database.
    config.set("database.connections.default.url", "sqlite::memory:");
    let booted = app::install(Engine::new(config, base.join("templates")))
        .boot()
        .unwrap();

    let db = booted.services.get::<Connections>().unwrap().get(None).unwrap();
    Migrator::new(db, &booted.migrations).migrate().await.unwrap();

    let response = send(&booted, Method::GET, "/assets/template/css/site.css").await;
    assert_eq!(response.status, StatusCode::OK);
    let views = booted.services.get::<Views>().unwrap();
    let page = views.render(&lynx::RequestContext::new(), "home", ()).await.unwrap();
    assert!(page.contains("href=\"/assets/template/css/site.css?v="), "{page}");

    // A module's files are compiled in, by its build script.
    let url = booted
        .services
        .get::<Assets>()
        .unwrap()
        .url("@Notes/css/notes.css")
        .unwrap();
    let response = send(&booted, Method::GET, &url).await;
    assert_eq!(response.status, StatusCode::OK, "{url}");
}
