//! API tokens through the real pipeline: who a `Bearer` header makes a request.

use std::path::PathBuf;
use std::sync::Arc;

use lynx::{
    Auth, Booted, Config, Connections, Engine, Method, Migrator, ModuleContext, Query, Request, Response, Result,
    StatusCode, header, token_fingerprint,
};
use module_accounts::Accounts;

const PASSWORD: &str = "correct horse battery";
const ADA: &str = "ada@example.test";

fn probe(m: &mut ModuleContext) {
    m.capability("report.read", "Read the report.");
    m.role("reader", &["report.read"], &[]);
    m.routes(|r| {
        r.get("/who", who);
        // As an API route is written: no CSRF check, so no session either.
        r.post("/api/who", who).without_csrf().auth();
        r.post("/api/report", who).without_csrf().can("report.read");
        r.post("/form", who);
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
    accounts(&booted).create(ADA, "Ada", PASSWORD).await.unwrap();
    booted
}

fn accounts(booted: &Booted) -> Arc<Accounts> {
    booted.services.get::<Accounts>().unwrap()
}

async fn token(booted: &Booted) -> String {
    accounts(booted).create_token(ADA, "tests", Some(1)).await.unwrap()
}

async fn send(booted: &Booted, method: Method, path: &str, headers: &[(header::HeaderName, &str)]) -> Response {
    let mut request = Request::new(method, path).unwrap();
    for (name, value) in headers {
        request.headers.append(name, value.parse().unwrap());
    }
    booted.http.handle(request).await
}

// What `POST /api/who` says to a request carrying this `Authorization`.
async fn ask(booted: &Booted, authorization: &str) -> (StatusCode, String) {
    let headers = [(header::AUTHORIZATION, authorization)];
    let response = send(booted, Method::POST, "/api/who", &headers).await;
    let body = String::from_utf8(response.body.to_vec()).unwrap();
    (response.status, body)
}

async fn allowed(booted: &Booted, token: &str) -> bool {
    ask(booted, &format!("Bearer {token}")).await.0 == StatusCode::OK
}

// A logged-in browser's cookies.
async fn session(booted: &Booted, email: &str) -> String {
    let page = send(booted, Method::GET, "/login", &[]).await;
    let cookies = |response: &Response| -> Vec<String> {
        let sent = response.headers.get_all(header::SET_COOKIE).into_iter();
        sent.map(|c| c.to_str().unwrap().split(';').next().unwrap().to_owned())
            .collect()
    };
    let before = cookies(&page);
    let csrf = before.iter().find_map(|c| c.strip_prefix("__Host-XSRF-TOKEN="));
    let mut request = Request::new(Method::POST, "/login").unwrap();
    let joined = before.join("; ");
    for (name, value) in [
        ("cookie", joined.as_str()),
        ("content-type", "application/x-www-form-urlencoded"),
        ("x-csrf-token", csrf.unwrap()),
    ] {
        request.headers.insert(name, value.parse().unwrap());
    }
    request.body = format!("login={email}&password={}", PASSWORD.replace(' ', "+")).into();
    let response = booted.http.handle(request).await;
    assert_eq!(response.status, StatusCode::SEE_OTHER);
    cookies(&response).join("; ")
}

#[tokio::test]
async fn a_token_identifies_its_account_and_nothing_else_does() {
    let booted = boot().await;
    let token = token(&booted).await;

    assert_eq!(
        ask(&booted, &format!("Bearer {token}")).await,
        (StatusCode::OK, "Ada".into())
    );
    // The scheme is not case sensitive.
    assert!(
        ask(&booted, &format!("bearer  {token} ")).await.0 == StatusCode::OK,
        "case and space"
    );
    // A page that asks for a login is opened too.
    let bearer = format!("Bearer {token}");
    let page = send(&booted, Method::GET, "/account", &[(header::AUTHORIZATION, &bearer)]).await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(page.headers.get(header::SET_COOKIE).is_none_or(|c| {
        // The page has a form, so a CSRF cookie; never a session.
        !c.to_str().unwrap().contains("session")
    }));

    for wrong in [
        "",
        "Bearer",
        "Bearer ",
        "Bearer nonsense",
        &format!("Basic {token}"),
        &token,
        &format!("Bearer {token}x"),
        &format!("Bearer {}", token_fingerprint(&token)),
    ] {
        assert_eq!(ask(&booted, wrong).await.0, StatusCode::UNAUTHORIZED, "{wrong:?}");
    }
    let refused = send(&booted, Method::POST, "/api/who", &[]).await;
    assert_eq!(refused.headers[header::WWW_AUTHENTICATE], "Bearer");

    // The CSRF check stays on for routes that did not give it up.
    let form = send(&booted, Method::POST, "/form", &[(header::AUTHORIZATION, &bearer)]).await;
    assert_eq!(form.status, StatusCode::FORBIDDEN);

    // Only the fingerprint is stored.
    let mut database = booted.services.get::<Connections>().unwrap().get(None).unwrap();
    let rows = Query::table("account_tokens").get(&mut database).await.unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].text("fingerprint").unwrap(), token_fingerprint(&token));
    assert!(rows[0].text("name").unwrap() == "tests");
}

#[tokio::test]
async fn a_token_goes_before_a_session_which_counts_only_with_the_csrf_check() {
    let booted = boot().await;
    accounts(&booted)
        .create("bob@example.test", "Bob", PASSWORD)
        .await
        .unwrap();
    let ada = format!("Bearer {}", token(&booted).await);
    let bob = session(&booted, "bob@example.test").await;
    let who = async |method: Method, path: &str, authorization: Option<&str>| {
        let mut headers = vec![(header::COOKIE, bob.as_str())];
        headers.extend(authorization.map(|a| (header::AUTHORIZATION, a)));
        let response = send(&booted, method, path, &headers).await;
        (response.status, String::from_utf8(response.body.to_vec()).unwrap())
    };

    assert_eq!(who(Method::GET, "/who", None).await.1, "Bob");
    assert_eq!(who(Method::GET, "/who", Some(&ada)).await.1, "Ada");
    // As in LPHP, a token that stands for nobody leaves the session to speak.
    assert_eq!(who(Method::GET, "/who", Some("Bearer nonsense")).await.1, "Bob");

    assert_eq!(who(Method::POST, "/api/who", Some(&ada)).await.1, "Ada");
    for nobody in [None, Some("Bearer nonsense")] {
        assert_eq!(who(Method::POST, "/api/who", nobody).await.0, StatusCode::UNAUTHORIZED);
    }
}

#[tokio::test]
async fn a_token_ends_when_it_expires_is_revoked_or_its_account_is_suspended() {
    let booted = boot().await;
    let accounts = accounts(&booted);
    let expired = accounts.create_token(ADA, "old", Some(0)).await.unwrap();
    let forever = accounts.create_token(ADA, "forever", None).await.unwrap();
    let short = token(&booted).await;
    assert!(!allowed(&booted, &expired).await);
    assert!(allowed(&booted, &forever).await && allowed(&booted, &short).await);

    // A new password ends sessions, not tokens.
    accounts.set_password(ADA, "another long password").await.unwrap();
    assert!(allowed(&booted, &short).await);

    accounts.set_active(ADA, false).await.unwrap();
    assert!(!allowed(&booted, &short).await);
    accounts.set_active(ADA, true).await.unwrap();
    assert!(allowed(&booted, &short).await);

    let listed = accounts.tokens(ADA).await.unwrap();
    let names: Vec<&str> = listed.iter().map(|t| t.name.as_str()).collect();
    assert_eq!(names, ["old", "forever", "tests"]);
    assert!(listed[1].expires_at.is_none() && listed[2].expires_at == Some(listed[2].created_at + 86400));

    // Nobody else's token can be revoked by naming it.
    accounts.create("bob@example.test", "Bob", PASSWORD).await.unwrap();
    assert!(accounts.revoke_token("bob@example.test", listed[2].id).await.is_err());
    assert!(allowed(&booted, &short).await);
    accounts.revoke_token(ADA, listed[2].id).await.unwrap();
    assert!(!allowed(&booted, &short).await && allowed(&booted, &forever).await);

    for name in ["", "  ", &"x".repeat(101)] {
        assert!(accounts.create_token(ADA, name, None).await.is_err(), "{name:?}");
    }
    assert!(accounts.create_token("no@example.test", "x", None).await.is_err());
}

#[tokio::test]
async fn a_token_may_do_what_its_account_may() {
    let booted = boot().await;
    let bearer = format!("Bearer {}", token(&booted).await);
    let report = async || {
        let headers = [(header::AUTHORIZATION, bearer.as_str())];
        send(&booted, Method::POST, "/api/report", &headers).await.status
    };
    assert_eq!(report().await, StatusCode::FORBIDDEN);
    // From the next request, as for a browser.
    accounts(&booted).grant(ADA, "reader").await.unwrap();
    assert_eq!(report().await, StatusCode::OK);
}

#[tokio::test]
async fn tokens_are_made_listed_and_revoked_on_the_command_line() {
    let booted = boot().await;
    let run = async |line: &str| {
        let args: Vec<String> = line.split(' ').map(str::to_owned).collect();
        booted.commands.dispatch(&args, booted.services.clone()).await
    };

    assert_eq!(run(&format!("accounts:token:create {ADA} deploy")).await, 0);
    assert_eq!(run(&format!("accounts:token:create {ADA} backup --days 0")).await, 0);
    assert_ne!(run(&format!("accounts:token:create {ADA} x --days soon")).await, 0);
    assert_eq!(run(&format!("accounts:token:list {ADA}")).await, 0);

    let listed = accounts(&booted).tokens(ADA).await.unwrap();
    assert_eq!(listed.len(), 2);
    assert_eq!(listed[0].expires_at, Some(listed[0].created_at + 90 * 86400));
    assert_eq!(listed[1].expires_at, None);

    assert_eq!(run(&format!("accounts:token:revoke {ADA} {}", listed[0].id)).await, 0);
    assert_ne!(run(&format!("accounts:token:revoke {ADA} {}", listed[0].id)).await, 0);
    assert_ne!(run(&format!("accounts:token:revoke {ADA} first")).await, 0);
    assert_eq!(accounts(&booted).tokens(ADA).await.unwrap().len(), 1);
}
