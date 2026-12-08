//! Encrypted cookies through the real pipeline: what the browser is given,
//! and what comes back when it returns that, something else, or nothing.

use std::path::PathBuf;
use std::sync::Arc;

use lynx::{Booted, Config, Cookie, Encrypter, Engine, Method, Request, Response, StatusCode, generate_key, header};

fn probe(m: &mut lynx::ModuleContext) {
    m.routes(|r| {
        r.get("/remember", |request: Request, encrypter: Arc<Encrypter>| async move {
            let value = request.query_value("value").unwrap_or_default();
            let cookie = Cookie::encrypted(encrypter.as_ref(), "cart", &value)?;
            Response::text("kept").with_cookie(&cookie)
        });
        r.get("/cart", |request: Request, encrypter: Arc<Encrypter>| async move {
            let name = request.query_value("name").unwrap_or_else(|| "cart".to_owned());
            let found = request.decrypted_cookie(encrypter.as_ref(), &name);
            Ok(Response::text(found.unwrap_or_else(|| "(none)".to_owned())))
        });
    });
}

fn boot(key: Option<&str>, previous: &[&str]) -> Booted {
    let mut config = Config::default();
    config.set("database.connections.default.url", "sqlite::memory:");
    if let Some(key) = key {
        config.set("security.key", key);
    }
    config.set(
        "security.previous_keys",
        previous.iter().map(|k| k.to_string()).collect::<Vec<_>>(),
    );
    let templates = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../templates");
    app::install(Engine::new(config, templates))
        .module("Probe", probe)
        .boot()
        .unwrap()
}

/// The `Set-Cookie` header for `cart`, and the value in it.
async fn remember(booted: &Booted, value: &str) -> (String, String) {
    let request = Request::new(Method::GET, &format!("/remember?value={value}")).unwrap();
    let response = booted.http.handle(request).await;
    assert_eq!(response.status, StatusCode::OK);
    let header = response
        .headers
        .get_all(header::SET_COOKIE)
        .iter()
        .map(|v| v.to_str().unwrap().to_owned())
        .find(|c| c.starts_with("cart="))
        .unwrap();
    let value = header["cart=".len()..].split(';').next().unwrap().to_owned();
    (header, value)
}

/// What `/cart` reads from the cookies sent.
async fn read(booted: &Booted, name: &str, cookies: &str) -> String {
    let mut request = Request::new(Method::GET, &format!("/cart?name={name}")).unwrap();
    request.headers.insert(header::COOKIE, cookies.parse().unwrap());
    let response = booted.http.handle(request).await;
    assert_eq!(response.status, StatusCode::OK);
    String::from_utf8_lossy(&response.body).into_owned()
}

#[tokio::test]
async fn a_value_comes_back_and_the_browser_cannot_read_it() {
    let booted = boot(Some(&generate_key().unwrap()), &[]);
    let (header, value) = remember(&booted, "items-3-4").await;

    assert!(value.starts_with("v1.") && !value.contains("items"), "{header}");
    assert!(header.contains("; Secure; HttpOnly; SameSite=Lax"), "{header}");
    assert_eq!(
        read(&booted, "cart", &format!("theme=dark; cart={value}")).await,
        "items-3-4"
    );
}

#[tokio::test]
async fn a_changed_moved_plain_or_missing_value_is_none() {
    let booted = boot(Some(&generate_key().unwrap()), &[]);
    let (_, value) = remember(&booted, "admin").await;
    let last = if value.ends_with('A') { 'B' } else { 'A' };
    let changed = format!("{}{last}", &value[..value.len() - 1]);

    assert_eq!(read(&booted, "cart", &format!("cart={changed}")).await, "(none)");
    assert_eq!(read(&booted, "role", &format!("role={value}")).await, "(none)");
    assert_eq!(read(&booted, "cart", "cart=admin").await, "(none)");
    assert_eq!(read(&booted, "cart", "cart=").await, "(none)");
    assert_eq!(read(&booted, "cart", "theme=dark").await, "(none)");
}

#[tokio::test]
async fn a_value_made_before_the_key_changed_still_reads_while_the_old_key_is_listed() {
    let (old, new) = (generate_key().unwrap(), generate_key().unwrap());
    let (_, value) = remember(&boot(Some(&old), &[]), "kept").await;

    let cookie = format!("cart={value}");
    assert_eq!(read(&boot(Some(&new), &[&old]), "cart", &cookie).await, "kept");
    assert_eq!(read(&boot(Some(&new), &[]), "cart", &cookie).await, "(none)");
}

#[tokio::test]
async fn without_a_key_nothing_is_sent() {
    let booted = boot(None, &[]);
    let request = Request::new(Method::GET, "/remember?value=x").unwrap();
    let response = booted.http.handle(request).await;

    assert_eq!(response.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert!(
        response
            .headers
            .get_all(header::SET_COOKIE)
            .iter()
            .all(|c| !c.to_str().unwrap().starts_with("cart="))
    );
}
