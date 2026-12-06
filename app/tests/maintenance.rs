//! Maintenance mode through a booted application.

use std::sync::Arc;

use lynx::{Booted, Config, Engine, Maintenance, Method, ModuleContext, Request, Response, StatusCode, header};

fn probe(m: &mut ModuleContext) {
    m.routes(|r| {
        r.get("/hello", |_: Request| async { Ok(Response::text("hello")) });
    });
}

fn boot(name: &str) -> Booted {
    let mut config = Config::default();
    config.set("database.connections.default.url", "sqlite::memory:");
    let folder = std::env::temp_dir().join(format!("lynx-app-maintenance-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&folder);
    Engine::new(config, "no-such-directory")
        .runtime(folder)
        .module("Probe", probe)
        .boot()
        .unwrap()
}

fn get(path: &str) -> Request {
    let mut request = Request::new(Method::GET, path).unwrap();
    request.peer = Some("203.0.113.5".parse().unwrap());
    request
}

#[tokio::test]
async fn while_down_the_web_gets_503_and_nothing_else_runs() {
    let booted = boot("down");
    let maintenance = booted.services.get::<Maintenance>().unwrap();
    assert_eq!(booted.http.handle(get("/hello")).await.status, StatusCode::OK);

    maintenance
        .down(
            30,
            "Back soon",
            &["198.51.100.0/24".into()],
            Some("a-secret-long-enough"),
        )
        .unwrap();
    let response = booted.http.handle(get("/hello")).await;
    assert_eq!(response.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(response.headers.get(header::RETRY_AFTER).unwrap(), "30");
    // The answer still has the security headers every answer has.
    assert!(response.headers.contains_key("x-content-type-options"));
    assert_eq!(response.body.as_ref(), b"503 Back soon");
    // A page that does not exist is down too: nothing says what is there.
    assert_eq!(
        booted.http.handle(get("/nothing")).await.status,
        StatusCode::SERVICE_UNAVAILABLE
    );

    // The bypass link, then the cookie it hands out.
    let response = booted.http.handle(get("/hello?lynx_bypass=a-secret-long-enough")).await;
    assert_eq!(response.status, StatusCode::SEE_OTHER);
    assert_eq!(response.headers.get(header::LOCATION).unwrap(), "/hello");
    let cookie = response.headers.get(header::SET_COOKIE).unwrap().to_str().unwrap();
    let mut request = get("/hello");
    request
        .headers
        .insert(header::COOKIE, cookie.split(';').next().unwrap().parse().unwrap());
    assert_eq!(booted.http.handle(request).await.body.as_ref(), b"hello");

    maintenance.up().unwrap();
    assert_eq!(booted.http.handle(get("/hello")).await.status, StatusCode::OK);
}

#[tokio::test]
async fn an_allowed_address_is_served_as_usual_and_files_are_not_held_back() {
    let booted = boot("allow");
    let maintenance: Arc<Maintenance> = booted.services.get().unwrap();
    maintenance.down(60, "", &["198.51.100.0/24".into()], None).unwrap();

    let mut request = get("/hello");
    request.peer = Some("198.51.100.9".parse().unwrap());
    assert_eq!(booted.http.handle(request).await.status, StatusCode::OK);
    assert_eq!(
        booted.http.handle(get("/hello")).await.status,
        StatusCode::SERVICE_UNAVAILABLE
    );
    // Files are answered before maintenance is asked, so the 503 page keeps its
    // stylesheet; this one is not there, which is a 404 and not a 503.
    assert_eq!(
        booted.http.handle(get("/assets/core/missing.css")).await.status,
        StatusCode::NOT_FOUND
    );
}
