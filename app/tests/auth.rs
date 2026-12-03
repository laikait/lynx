//! Logging in and out, and protected routes, through the real pipeline.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use lynx::{
    Auth, Booted, Config, Connections, Engine, Method, Migrator, ModuleContext, Request, Response, Result, Sessions,
    StatusCode, header,
};
use module_accounts::Accounts;

const PASSWORD: &str = "correct horse battery";

fn probe(m: &mut ModuleContext) {
    m.routes(|r| {
        r.get("/who", who);
        r.post("/open", who).without_csrf();
        r.post("/open/closed", who).without_csrf().auth();
        r.post("/plant", |request: Request, sessions: Arc<Sessions>| async move {
            let session = sessions.open(&request.ctx).await?;
            let refused = session.set("_auth.id", "1").is_err();
            Ok(Response::text(refused.to_string()))
        });
    });
}

async fn who(request: Request, auth: Arc<Auth>) -> Result<Response> {
    Ok(Response::text(auth.identity(&request.ctx).await?.name))
}

async fn boot() -> Booted {
    let mut config = Config::default();
    config.set("database.connections.default.url", "sqlite::memory:");
    let templates = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../templates");
    let booted = app::install(Engine::new(config, templates))
        .module("Probe", probe)
        .boot()
        .unwrap();
    let database = booted.services.get::<Connections>().unwrap().get(None).unwrap();
    Migrator::new(database, &booted.migrations).migrate().await.unwrap();
    accounts(&booted)
        .create("Ada@Example.test", "Ada", PASSWORD)
        .await
        .unwrap();
    booted
}

fn accounts(booted: &Booted) -> Arc<Accounts> {
    booted.services.get::<Accounts>().unwrap()
}

// Keeps cookies between requests and sends the CSRF token back, as a page's
// form would.
#[derive(Default, Clone)]
struct Browser(BTreeMap<String, String>);

impl Browser {
    async fn send(&mut self, booted: &Booted, method: Method, path: &str, form: &str) -> Response {
        let unsafe_method = method == Method::POST;
        let mut request = Request::new(method, path).unwrap();
        if !self.0.is_empty() {
            let cookies: Vec<String> = self.0.iter().map(|(k, v)| format!("{k}={v}")).collect();
            request
                .headers
                .insert(header::COOKIE, cookies.join("; ").parse().unwrap());
        }
        if unsafe_method {
            let kind = "application/x-www-form-urlencoded";
            request.headers.insert(header::CONTENT_TYPE, kind.parse().unwrap());
            if let Some(token) = self.0.get("__Host-XSRF-TOKEN") {
                request.headers.insert("x-csrf-token", token.parse().unwrap());
            }
            request.body = form.to_owned().into();
        }
        let response = booted.http.handle(request).await;
        for cookie in response.headers.get_all(header::SET_COOKIE) {
            let cookie = cookie.to_str().unwrap();
            let (name, value) = cookie.split(';').next().unwrap().split_once('=').unwrap();
            if cookie.contains("Max-Age=0") {
                self.0.remove(name);
            } else {
                self.0.insert(name.to_owned(), value.to_owned());
            }
        }
        response
    }

    async fn get(&mut self, booted: &Booted, path: &str) -> Response {
        self.send(booted, Method::GET, path, "").await
    }

    async fn post(&mut self, booted: &Booted, path: &str, form: &str) -> Response {
        self.send(booted, Method::POST, path, form).await
    }

    // Where the login form sends the browser.
    async fn log_in(&mut self, booted: &Booted, login: &str, password: &str) -> String {
        self.get(booted, "/login").await;
        let form = format!("login={login}&password={}", password.replace(' ', "+"));
        let response = self.post(booted, "/login", &form).await;
        assert_eq!(response.status, StatusCode::SEE_OTHER, "{}", body(&response));
        response.headers[header::LOCATION].to_str().unwrap().to_owned()
    }

    async fn signed_in(&mut self, booted: &Booted) -> bool {
        self.get(booted, "/account").await.status == StatusCode::OK
    }
}

fn body(response: &Response) -> String {
    String::from_utf8(response.body.to_vec()).unwrap()
}

#[tokio::test]
async fn a_protected_route_needs_a_login_and_logging_out_ends_it() {
    let booted = boot().await;
    let mut browser = Browser::default();

    let refused = browser.get(&booted, "/account").await;
    assert_eq!(refused.status, StatusCode::UNAUTHORIZED);
    assert_eq!(refused.headers[header::WWW_AUTHENTICATE], "Bearer");

    assert_eq!(
        browser.log_in(&booted, " ADA@example.test ", PASSWORD).await,
        "/account"
    );
    let page = browser.get(&booted, "/account").await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(body(&page).contains("Signed in as Ada."), "{}", body(&page));
    assert!(body(&page).contains("href=\"/account\""), "the sidebar knows");
    assert_eq!(page.headers[header::CACHE_CONTROL], "no-store");

    let before = browser.clone();
    let out = browser.post(&booted, "/logout", "").await;
    assert_eq!(out.status, StatusCode::SEE_OTHER);
    assert!(!browser.signed_in(&booted).await);
    assert!(!before.clone().signed_in(&booted).await, "a kept cookie is dead too");
}

#[tokio::test]
async fn logging_in_replaces_the_session_id_and_the_csrf_token() {
    let booted = boot().await;
    let mut browser = Browser::default();
    // A failed login is what gives an anonymous browser a session.
    browser.log_in(&booted, "ada@example.test", "wrong").await;
    let before = browser.clone();

    browser.log_in(&booted, "ada@example.test", PASSWORD).await;

    assert_ne!(browser.0["__Host-session"], before.0["__Host-session"]);
    assert_ne!(browser.0["__Host-XSRF-TOKEN"], before.0["__Host-XSRF-TOKEN"]);
    assert!(browser.signed_in(&booted).await);
    assert!(!before.clone().signed_in(&booted).await);
}

#[tokio::test]
async fn every_failed_login_gets_the_same_answer() {
    let booted = boot().await;
    accounts(&booted)
        .create("gone@example.test", "", PASSWORD)
        .await
        .unwrap();
    accounts(&booted).set_active("gone@example.test", false).await.unwrap();

    for (login, password) in [
        ("ada@example.test", "wrong"),
        ("nobody@example.test", PASSWORD),
        ("gone@example.test", PASSWORD),
        ("", ""),
    ] {
        let mut browser = Browser::default();
        assert_eq!(browser.log_in(&booted, login, password).await, "/login", "{login}");
        let page = body(&browser.get(&booted, "/login").await);
        assert!(page.contains("Those details are not right."), "{login}: {page}");
        assert!(!browser.signed_in(&booted).await, "{login}");
    }
}

#[tokio::test]
async fn suspending_or_changing_the_password_ends_sessions_at_once() {
    let booted = boot().await;
    let mut browser = Browser::default();
    browser.log_in(&booted, "ada@example.test", PASSWORD).await;

    accounts(&booted).set_active("ada@example.test", false).await.unwrap();
    assert!(!browser.signed_in(&booted).await);
    accounts(&booted).set_active("ada@example.test", true).await.unwrap();
    assert!(browser.signed_in(&booted).await);

    let new = "another long password";
    accounts(&booted).set_password("ada@example.test", new).await.unwrap();
    assert!(!browser.signed_in(&booted).await);
    assert_eq!(browser.log_in(&booted, "ada@example.test", PASSWORD).await, "/login");
    assert_eq!(browser.log_in(&booted, "ada@example.test", new).await, "/account");
}

#[tokio::test]
async fn a_route_without_the_csrf_check_takes_nobody_from_the_cookie() {
    let booted = boot().await;
    let mut browser = Browser::default();
    browser.log_in(&booted, "ada@example.test", PASSWORD).await;

    assert_eq!(body(&browser.get(&booted, "/who").await), "Ada");
    assert_eq!(body(&browser.post(&booted, "/open", "").await), "guest");
    let closed = browser.post(&booted, "/open/closed", "").await;
    assert_eq!(closed.status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn application_code_cannot_write_who_is_logged_in() {
    let booted = boot().await;
    let mut browser = Browser::default();
    browser.get(&booted, "/login").await;

    assert_eq!(body(&browser.post(&booted, "/plant", "").await), "true");
    assert!(!browser.signed_in(&booted).await);
}

#[tokio::test]
async fn accounts_need_a_fresh_login_name_and_a_long_enough_password() {
    let booted = boot().await;
    let accounts = accounts(&booted);

    assert!(accounts.create("ADA@example.test", "", PASSWORD).await.is_err());
    assert!(accounts.create("new@example.test", "", "short").await.is_err());
    assert!(accounts.create("  ", "", PASSWORD).await.is_err());
    assert!(accounts.set_password("nobody@example.test", PASSWORD).await.is_err());
}

#[tokio::test]
async fn without_a_provider_every_request_is_a_guest() {
    let mut config = Config::default();
    config.set("modules.disabled", serde_json::json!(["Accounts"]));
    let booted = app::install(Engine::new(config, "templates"))
        .module("Probe", probe)
        .boot()
        .unwrap();

    let mut browser = Browser::default();
    assert_eq!(body(&browser.get(&booted, "/who").await), "guest");
}

fn second_provider(m: &mut ModuleContext) {
    m.user_provider::<Accounts>();
}

#[test]
fn two_user_providers_stop_the_boot() {
    let engine = app::install(Engine::new(Config::default(), "templates")).module("Other", second_provider);

    let Err(error) = engine.boot() else {
        panic!("booted with two providers");
    };

    assert!(error.to_string().contains("user provider"), "{error}");
}
