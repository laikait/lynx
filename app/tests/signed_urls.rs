//! A route that asks for a signed link, through the real pipeline.

use std::path::PathBuf;
use std::time::Duration;

use lynx::{
    Booted, Config, Engine, Method, ModuleContext, Request, Response, SignedUrls, StatusCode, Urls, generate_key,
};

fn probe(m: &mut ModuleContext) {
    m.routes(|r| {
        r.get("/unsubscribe/{id}", |request: Request| async move {
            let id = request.param("id").unwrap_or_default().to_owned();
            Ok(Response::text(format!("unsubscribed {id}")))
        })
        .name("unsubscribe")
        .signed();
        r.get("/open", |_: Request| async { Ok(Response::text("open")) });
    });
}

fn boot(key: bool, base: Option<&str>) -> lynx::Result<Booted> {
    let mut config = Config::default();
    config.set("database.connections.default.url", "sqlite::memory:");
    if key {
        config.set("security.key", generate_key().unwrap());
    }
    if let Some(base) = base {
        config.set("app.base_path", base);
    }
    let templates = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../templates");
    app::install(Engine::new(config, templates))
        .module("Probe", probe)
        .boot()
}

fn get(target: &str) -> Request {
    Request::new(Method::GET, target).unwrap()
}

#[tokio::test]
async fn a_signed_route_wants_the_link_it_was_given() {
    let booted = boot(true, None).unwrap();
    let signed = booted.services.get::<SignedUrls>().unwrap();
    let urls = booted.services.get::<Urls>().unwrap();

    let link = signed
        .to(&urls, "unsubscribe", &[("id", "7")], Some(Duration::from_secs(600)))
        .unwrap();
    let response = booted.http.handle(get(&link)).await;
    assert_eq!(response.status, StatusCode::OK, "{link}");
    assert_eq!(response.body, "unsubscribed 7");

    // Unsigned, changed, and an ordinary route that does not ask.
    let plain = urls.to("unsubscribe", &[("id", "7")]).unwrap();
    assert_eq!(booted.http.handle(get(&plain)).await.status, StatusCode::FORBIDDEN);
    let changed = link.replace("/7", "/8");
    assert_eq!(booted.http.handle(get(&changed)).await.status, StatusCode::FORBIDDEN);
    assert_eq!(booted.http.handle(get("/open")).await.status, StatusCode::OK);

    // Expired.
    let gone = signed.sign("/unsubscribe/7", Some(1)).unwrap();
    assert_eq!(booted.http.handle(get(&gone)).await.status, StatusCode::GONE);
}

#[tokio::test]
async fn a_signed_link_works_under_a_base_path_with_or_without_it() {
    let booted = boot(true, Some("/shop")).unwrap();
    let signed = booted.services.get::<SignedUrls>().unwrap();
    let urls = booted.services.get::<Urls>().unwrap();
    let link = signed.to(&urls, "unsubscribe", &[("id", "7")], None).unwrap();
    assert!(link.starts_with("/shop/unsubscribe/7?signature="), "{link}");
    for target in [link.clone(), link.replacen("/shop", "", 1)] {
        let response = booted.http.handle(get(&target)).await;
        assert_eq!(response.status, StatusCode::OK, "{target}");
    }
}

#[test]
fn a_signed_route_without_a_key_stops_the_boot() {
    let error = boot(false, None).err().expect("the boot should stop");
    assert!(error.to_string().contains("security.key"), "{error}");
}
