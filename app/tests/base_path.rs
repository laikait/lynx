//! The application served under a base path such as `/shop`.

use std::path::PathBuf;

use lynx::{Booted, Config, Connections, Engine, Method, Migrator, Request, StatusCode, Urls, header};

fn boot(base: Option<&str>) -> lynx::Result<Booted> {
    let mut config = Config::default();
    config.set("database.connections.default.url", "sqlite::memory:");
    if let Some(base) = base {
        config.set("app.base_path", base);
    }
    let templates = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../templates");
    app::install(Engine::new(config, templates))
        .public(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../public/assets"))
        .boot()
}

fn get(path: &str) -> Request {
    let mut request = Request::new(Method::GET, path).unwrap();
    let accept = "text/html,application/xhtml+xml,*/*;q=0.8";
    request.headers.insert(header::ACCEPT, accept.parse().unwrap());
    request
}

fn text(response: &lynx::Response) -> String {
    String::from_utf8_lossy(&response.body).into_owned()
}

#[tokio::test]
async fn paths_are_routed_with_or_without_the_base_and_links_carry_it() {
    let booted = boot(Some("/shop/")).unwrap();
    let database = booted.services.get::<Connections>().unwrap().get(None).unwrap();
    Migrator::new(database, &booted.migrations).migrate().await.unwrap();

    // The same page whether the proxy took the prefix off or left it.
    for path in ["/shop/notes", "/notes", "/shop/notes/"] {
        let response = booted.http.handle(get(path)).await;
        assert_eq!(response.status, StatusCode::OK, "{path}");
    }
    // The base is a whole name: "/shopping" is not under it.
    assert_eq!(
        booted.http.handle(get("/shopping/notes")).await.status,
        StatusCode::NOT_FOUND
    );
    let page = text(&booted.http.handle(get("/shop/notes")).await);
    // Links and forms the templates make, the stylesheet, and the hand-written link.
    assert!(page.contains(r#"href="/shop/notes"#), "{page}");
    assert!(
        page.contains(r#"action="/shop/notes""#) || !page.contains(r#"action=""#),
        "{page}"
    );
    assert!(page.contains(r#"/shop/assets/"#), "{page}");
    assert!(page.contains(r#"href="/shop/login?next=%2Fshop%2Fnotes""#), "{page}");
    assert!(
        !page.contains(r#"href="/notes"#) && !page.contains(r#"href="/login"#),
        "{page}"
    );

    let urls = booted.services.get::<Urls>().unwrap();
    assert_eq!(urls.to("notes.index", &[]).unwrap(), "/shop/notes");
    assert_eq!(urls.path("/login"), "/shop/login");

    // The files are found under the base, and in the same place without it.
    let first = page.split("/shop/assets/").nth(1).unwrap();
    let name = &first[..first.find('"').unwrap()];
    for path in [format!("/shop/assets/{name}"), format!("/assets/{name}")] {
        let response = booted.http.handle(get(&path)).await;
        assert_eq!(response.status, StatusCode::OK, "{path}");
    }
}

#[tokio::test]
async fn a_page_that_needs_a_login_sends_the_browser_to_the_one_under_the_base() {
    let booted = boot(Some("/shop")).unwrap();
    let database = booted.services.get::<Connections>().unwrap().get(None).unwrap();
    Migrator::new(database, &booted.migrations).migrate().await.unwrap();
    for path in ["/shop/account?x=1", "/account?x=1"] {
        let response = booted.http.handle(get(path)).await;
        assert_eq!(response.status, StatusCode::SEE_OTHER, "{path}");
        assert_eq!(
            response.headers[header::LOCATION],
            "/shop/login?next=%2Fshop%2Faccount%3Fx%3D1",
            "{path}"
        );
    }
}

#[tokio::test]
async fn without_a_base_nothing_changes() {
    let booted = boot(None).unwrap();
    let urls = booted.services.get::<Urls>().unwrap();
    assert_eq!(urls.to("notes.index", &[]).unwrap(), "/notes");
    assert_eq!(
        booted.http.handle(get("/shop/notes")).await.status,
        StatusCode::NOT_FOUND
    );
}

#[test]
fn a_base_path_that_is_not_a_plain_path_stops_the_boot() {
    for bad in [
        "shop", "/a//b", "/a/../b", "/a b", "/a?b", r"/a\b", "/é", "/<x>", "/a/./b",
    ] {
        assert!(boot(Some(bad)).is_err(), "{bad:?}");
    }
    for good in ["", "/", "/shop", "/a/b-c_d.e~f/"] {
        assert!(boot(Some(good)).is_ok(), "{good:?}");
    }
}

#[tokio::test]
async fn the_maintenance_link_comes_back_to_the_page_under_the_base() {
    let folder = std::env::temp_dir().join(format!("lynx-app-base-path-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&folder);
    let mut config = Config::default();
    config.set("database.connections.default.url", "sqlite::memory:");
    config.set("app.base_path", "/shop");
    let booted = Engine::new(config, "no-such-directory")
        .runtime(&folder)
        .boot()
        .unwrap();
    let maintenance = booted.services.get::<lynx::Maintenance>().unwrap();
    maintenance
        .down(30, "Back soon", &[], Some("a-secret-long-enough"))
        .unwrap();

    let mut request = get("/shop/page?lynx_bypass=a-secret-long-enough");
    request.peer = Some("203.0.113.5".parse().unwrap());
    let response = booted.http.handle(request).await;
    assert_eq!(response.status, StatusCode::SEE_OTHER);
    assert_eq!(response.headers[header::LOCATION], "/shop/page");
    let _ = std::fs::remove_dir_all(&folder);
}
