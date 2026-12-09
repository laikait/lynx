//! Making, seeing and ending one's own API tokens, through a browser that
//! has logged in.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use lynx::{
    Auth, Booted, Config, Connections, Engine, Method, Migrator, ModuleContext, Request, Response, Result, StatusCode,
    header,
};
use module_accounts::Accounts;

const PASSWORD: &str = "correct horse battery";
const TYPED: &str = "correct+horse+battery";
const ADA: &str = "ada@example.test";
const BOB: &str = "bob@example.test";

fn probe(m: &mut ModuleContext) {
    m.capability("report.read", "Read the report.");
    m.role("reader", &["report.read"], &[]);
    m.capability("report.write", "Change the report.");
    m.role("writer", &["report.write"], &[]);
    m.routes(|r| {
        r.post("/api/report", who).without_csrf().can("report.read");
        r.post("/api/publish", who).without_csrf().can("report.write");
        r.post("/api/who", who).without_csrf().auth();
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
    let accounts = accounts(&booted);
    accounts.create(ADA, "Ada", PASSWORD).await.unwrap();
    accounts.create(BOB, "Bob", PASSWORD).await.unwrap();
    for role in ["reader", "writer"] {
        accounts.grant(ADA, role).await.unwrap();
    }
    booted
}

fn accounts(booted: &Booted) -> Arc<Accounts> {
    booted.services.get::<Accounts>().unwrap()
}

fn body(response: &Response) -> String {
    String::from_utf8(response.body.to_vec()).unwrap()
}

#[derive(Default)]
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

    async fn logged_in(booted: &Booted, email: &str) -> Self {
        let mut browser = Self::default();
        browser.send(booted, Method::GET, "/login", "").await;
        let form = format!("login={email}&password={TYPED}");
        let response = browser.send(booted, Method::POST, "/login", &form).await;
        assert_eq!(response.status, StatusCode::SEE_OTHER);
        browser
    }

    async fn page(&mut self, booted: &Booted) -> String {
        let response = self.send(booted, Method::GET, "/account/tokens", "").await;
        assert_eq!(response.status, StatusCode::OK);
        body(&response)
    }

    // Makes a token and gives the page that shows it, or the status it flashes.
    async fn make(&mut self, booted: &Booted, form: &str) -> Result<String, String> {
        let response = self.send(booted, Method::POST, "/account/tokens", form).await;
        match response.status {
            StatusCode::OK => {
                let page = body(&response);
                assert_eq!(response.headers[header::CACHE_CONTROL], "no-store");
                let start = page.find("lynx_").expect("the token is shown");
                Ok(page[start..start + 69].to_owned())
            }
            StatusCode::SEE_OTHER => {
                assert_eq!(response.headers[header::LOCATION], "/account/tokens");
                let page = self.page(booted).await;
                let start = page.find("role=\"status\">").expect("a status") + 14;
                Err(page[start..page[start..].find('<').unwrap() + start].to_owned())
            }
            other => panic!("{other}: {}", body(&response)),
        }
    }
}

// What a route answers a request carrying this token.
async fn status_of(booted: &Booted, path: &str, token: &str) -> StatusCode {
    let mut request = Request::new(Method::POST, path).unwrap();
    request
        .headers
        .insert(header::AUTHORIZATION, format!("Bearer {token}").parse().unwrap());
    booted.http.handle(request).await.status
}

fn form(extra: &str) -> String {
    format!("name=ci&days=30&current_password={TYPED}&{extra}")
}

#[tokio::test]
async fn somebody_makes_uses_sees_and_ends_a_token_of_their_own() {
    let booted = boot().await;
    let mut ada = Browser::logged_in(&booted, ADA).await;
    let page = ada.page(&booted).await;
    assert!(page.contains("You have none.") && page.contains("report.read") && page.contains("report.write"));

    // Only what is ticked, and not more than Ada may do.
    let token = ada
        .make(&booted, &form("access=some&scope:report.read=on"))
        .await
        .unwrap();
    assert_eq!(status_of(&booted, "/api/report", &token).await, StatusCode::OK);
    assert_eq!(status_of(&booted, "/api/publish", &token).await, StatusCode::FORBIDDEN);

    // Listed, with what it may do, and never again with the token.
    let page = ada.page(&booted).await;
    assert!(
        page.contains("<strong>ci</strong>") && page.contains("<code>report.read</code>"),
        "{page}"
    );
    assert!(!page.contains(&token));
    let listed = accounts(&booted).tokens(ADA).await.unwrap();
    assert_eq!(listed[0].expires_at, Some(listed[0].created_at + 30 * 86400));

    // Everything Ada may do.
    let wide = ada.make(&booted, &form("access=all")).await.unwrap();
    assert_eq!(status_of(&booted, "/api/publish", &wide).await, StatusCode::OK);

    // Ended at once.
    let revoke = format!("/account/tokens/{}/revoke", listed[0].id);
    assert_eq!(
        ada.send(&booted, Method::POST, &revoke, "").await.status,
        StatusCode::SEE_OTHER
    );
    assert_eq!(
        status_of(&booted, "/api/report", &token).await,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(status_of(&booted, "/api/report", &wide).await, StatusCode::OK);
}

#[tokio::test]
async fn nothing_is_made_without_the_password_a_name_a_lifetime_and_something_it_may_do() {
    let booted = boot().await;
    let mut ada = Browser::logged_in(&booted, ADA).await;
    let wrong = "name=ci&days=30&current_password=nope&access=all";
    assert_eq!(
        ada.make(&booted, wrong).await.unwrap_err(),
        "The current password is not right."
    );
    let attempts = [
        ("name=&days=30", "Name the token"),
        ("name=ci&days=3650", "Choose how long"),
        ("name=ci&days=never", "Choose how long"),
        ("name=ci&days=30", "Tick what the token may do"),
    ];
    for (fields, expected) in attempts {
        let form = format!("{fields}&current_password={TYPED}&access=some");
        let status = ada.make(&booted, &form).await.unwrap_err();
        assert!(status.starts_with(expected), "{fields}: {status}");
    }
    assert!(accounts(&booted).tokens(ADA).await.unwrap().is_empty());
}

#[tokio::test]
async fn only_what_the_account_may_do_is_on_offer_and_only_that_is_taken() {
    let booted = boot().await;
    let mut bob = Browser::logged_in(&booted, BOB).await;
    assert!(!bob.page(&booted).await.contains("report.read"));
    // Ticked all the same, and a name that is no capability: nothing is made.
    for ticked in ["scope:report.read=on", "scope:report.raed=on", "scope:*=on"] {
        let form = form(&format!("access=some&{ticked}"));
        assert!(bob.make(&booted, &form).await.unwrap_err().starts_with("Tick what"));
    }
    assert!(accounts(&booted).tokens(BOB).await.unwrap().is_empty());
}

#[tokio::test]
async fn making_tokens_is_rate_limited() {
    let booted = boot().await;
    let mut ada = Browser::logged_in(&booted, ADA).await;
    for _ in 0..5 {
        ada.make(&booted, "name=&days=30").await.unwrap_err();
    }
    let response = ada.send(&booted, Method::POST, "/account/tokens", "name=").await;
    assert_eq!(response.status, StatusCode::TOO_MANY_REQUESTS);
}

#[tokio::test]
async fn an_account_holds_a_few_tokens_and_ends_only_its_own() {
    let booted = boot().await;
    let (accounts, mut ada) = (accounts(&booted), Browser::logged_in(&booted, ADA).await);
    let bobs = accounts.create_token(BOB, "bob's", None).await.unwrap();
    for n in 0..25 {
        accounts.create_token(ADA, &format!("t{n}"), None).await.unwrap();
    }
    let status = ada.make(&booted, &form("access=all")).await.unwrap_err();
    assert!(status.starts_with("An account may hold 25 tokens"), "{status}");
    assert!(ada.page(&booted).await.contains("which is the most"));

    // Bob's token is no business of Ada's.
    let bob_id = accounts.tokens(BOB).await.unwrap()[0].id;
    let revoke = format!("/account/tokens/{bob_id}/revoke");
    assert_eq!(
        ada.send(&booted, Method::POST, &revoke, "").await.status,
        StatusCode::SEE_OTHER
    );
    assert!(ada.page(&booted).await.contains("There is no such token."));
    assert_eq!(status_of(&booted, "/api/who", &bobs).await, StatusCode::OK);
}

#[tokio::test]
async fn a_limited_token_is_turned_away_from_the_pages() {
    let booted = boot().await;
    let accounts = accounts(&booted);
    let limited = accounts
        .create_scoped_token(ADA, "limited", None, &["report.read"])
        .await
        .unwrap();
    let free = accounts.create_token(ADA, "free", None).await.unwrap();
    let get = async |token: &str| {
        let mut request = Request::new(Method::GET, "/account/tokens").unwrap();
        request
            .headers
            .insert(header::AUTHORIZATION, format!("Bearer {token}").parse().unwrap());
        booted.http.handle(request).await.status
    };
    assert_eq!(get(&limited).await, StatusCode::FORBIDDEN);
    // One without a limit may look, but making another asks for the password.
    assert_eq!(get(&free).await, StatusCode::OK);
    assert_eq!(accounts.tokens(ADA).await.unwrap().len(), 2);
}
