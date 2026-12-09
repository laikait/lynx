//! `auth.guest_roles`: declared roles held by everybody who is not logged in.

use std::path::PathBuf;
use std::sync::Arc;

use lynx::{
    Auth, Authorizer, Booted, Config, Engine, Method, ModuleContext, Request, Response, Result, StatusCode, header,
};
use serde_json::json;

fn invoices(m: &mut ModuleContext) {
    m.capability("invoice.view", "Read invoices.")
        .capability("invoice.void", "Cancel an invoice.")
        .role("clerk", &["invoice.view"], &[])
        .role("accountant", &["invoice.*"], &["clerk"]);
    m.routes(|r| {
        // Open to everybody; the handler asks what this visitor may do.
        r.get("/peek", peek);
        r.get("/peek-void", peek_void);
        // The route guard still wants a login before it looks at capabilities.
        r.get("/guarded", |_: Request| async { Ok(Response::text("ok")) })
            .can("invoice.view");
    });
}

async fn peek(request: Request, auth: Arc<Auth>, authorizer: Arc<Authorizer>) -> Result<Response> {
    let identity = auth.identity(&request.ctx).await?;
    authorizer.authorize(&request.ctx, &identity, "invoice.view").await?;
    Ok(Response::text(format!(
        "{} {}",
        identity.name,
        identity.roles.join(",")
    )))
}

async fn peek_void(request: Request, auth: Arc<Auth>, authorizer: Arc<Authorizer>) -> Result<Response> {
    let identity = auth.identity(&request.ctx).await?;
    authorizer.authorize(&request.ctx, &identity, "invoice.void").await?;
    Ok(Response::text("ok"))
}

fn engine(roles: Option<serde_json::Value>) -> Engine {
    let mut config = Config::default();
    config.set("database.connections.default.url", "sqlite::memory:");
    if let Some(roles) = roles {
        config.set("auth.guest_roles", roles);
    }
    let templates = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../templates");
    app::install(Engine::new(config, templates)).module("Invoices", invoices)
}

async fn get(booted: &Booted, path: &str) -> Response {
    booted.http.handle(Request::new(Method::GET, path).unwrap()).await
}

#[tokio::test]
async fn a_guest_holds_what_the_setting_gives_and_nothing_more() {
    let booted = engine(Some(json!(["clerk"]))).boot().unwrap();

    let seen = get(&booted, "/peek").await;
    assert_eq!(seen.status, StatusCode::OK);
    assert_eq!(String::from_utf8_lossy(&seen.body), "guest clerk");

    // Not what the role does not grant: still a guest, still a 401.
    assert_eq!(get(&booted, "/peek-void").await.status, StatusCode::UNAUTHORIZED);
    // A route that needs a login or a capability asks for the login first.
    assert_eq!(get(&booted, "/guarded").await.status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn without_the_setting_a_guest_holds_no_role() {
    let booted = engine(None).boot().unwrap();
    assert_eq!(get(&booted, "/peek").await.status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn a_role_nobody_declares_stops_the_boot() {
    let refused = engine(Some(json!(["clerk", "ghost"]))).boot();
    let message = refused.err().expect("boot should fail").to_string();
    assert!(
        message.contains("auth.guest_roles") && message.contains("ghost"),
        "{message}"
    );
}

#[tokio::test]
async fn a_session_cookie_that_names_nobody_still_gets_the_guest_roles() {
    let booted = engine(Some(json!(["clerk"]))).boot().unwrap();
    let mut request = Request::new(Method::GET, "/peek").unwrap();
    request
        .headers
        .insert(header::COOKIE, "lynx_session=not-a-session".parse().unwrap());
    let seen = booted.http.handle(request).await;
    assert_eq!(seen.status, StatusCode::OK);
}
