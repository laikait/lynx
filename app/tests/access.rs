//! Capabilities and roles through the real pipeline.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use lynx::{
    AUTHORIZATION_DECISION, Auth, Authorizer, Booted, Config, Connections, Decision, Engine, Method, Migrator,
    ModuleContext, Request, Response, Result, StatusCode, header,
};
use module_accounts::Accounts;

const PASSWORD: &str = "correct horse battery";

struct Invoice {
    closed: bool,
}

fn invoices(m: &mut ModuleContext) {
    m.capability("invoice.view", "Read invoices.")
        .capability("invoice.void", "Cancel an invoice.")
        .capability("invoices.export", "Download every invoice.")
        .role("clerk", &["invoice.view"], &[])
        .role("accountant", &["invoice.*"], &["clerk"]);

    m.filters(|f| {
        f.add(AUTHORIZATION_DECISION, 10, |_, mut decision: Decision| {
            if decision.subject::<Invoice>().is_some_and(|i| i.closed) {
                decision.refuse();
            }
            Ok(decision)
        })
    });

    m.routes(|r| {
        r.get("/view", |_: Request| async { Ok(Response::text("ok")) })
            .can("invoice.view");
        r.get("/void", |_: Request| async { Ok(Response::text("ok")) })
            .can("invoice.void");
        r.get("/both", |_: Request| async { Ok(Response::text("ok")) })
            .can("invoice.view")
            .can("invoices.export");
        r.get("/one/{state}", one);
    });
}

// About one record, checked in the handler.
async fn one(request: Request, auth: Arc<Auth>, authorizer: Arc<Authorizer>) -> Result<Response> {
    let invoice = Arc::new(Invoice {
        closed: request.param("state") == Some("closed"),
    });
    let identity = auth.identity(&request.ctx).await?;
    authorizer
        .authorize_on(&request.ctx, &identity, "invoice.void", invoice)
        .await?;
    Ok(Response::text("ok"))
}

async fn boot() -> Booted {
    let mut config = Config::default();
    config.set("database.connections.default.url", "sqlite::memory:");
    let templates = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../templates");
    let booted = app::install(Engine::new(config, templates))
        .module("Invoices", invoices)
        .boot()
        .unwrap();
    let database = booted.services.get::<Connections>().unwrap().get(None).unwrap();
    Migrator::new(database, &booted.migrations).migrate().await.unwrap();
    accounts(&booted)
        .create("ada@example.test", "Ada", PASSWORD)
        .await
        .unwrap();
    booted
}

fn accounts(booted: &Booted) -> Arc<Accounts> {
    booted.services.get::<Accounts>().unwrap()
}

#[derive(Default)]
struct Browser(BTreeMap<String, String>);

impl Browser {
    async fn send(&mut self, booted: &Booted, method: Method, path: &str, form: &str) -> Response {
        let post = method == Method::POST;
        let mut request = Request::new(method, path).unwrap();
        if !self.0.is_empty() {
            let cookies: Vec<String> = self.0.iter().map(|(k, v)| format!("{k}={v}")).collect();
            request
                .headers
                .insert(header::COOKIE, cookies.join("; ").parse().unwrap());
        }
        if post {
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
            self.0.insert(name.to_owned(), value.to_owned());
        }
        response
    }

    async fn status(&mut self, booted: &Booted, path: &str) -> StatusCode {
        self.send(booted, Method::GET, path, "").await.status
    }

    async fn log_in(booted: &Booted) -> Self {
        let mut browser = Self::default();
        browser.send(booted, Method::GET, "/login", "").await;
        let form = format!("login=ada@example.test&password={}", PASSWORD.replace(' ', "+"));
        let response = browser.send(booted, Method::POST, "/login", &form).await;
        assert_eq!(response.status, StatusCode::SEE_OTHER);
        browser
    }
}

#[tokio::test]
async fn guests_get_401_and_accounts_without_the_capability_403() {
    let booted = boot().await;
    let mut guest = Browser::default();
    assert_eq!(guest.status(&booted, "/view").await, StatusCode::UNAUTHORIZED);

    let mut ada = Browser::log_in(&booted).await;
    let refused = ada.send(&booted, Method::GET, "/view", "").await;
    assert_eq!(refused.status, StatusCode::FORBIDDEN);
    assert!(String::from_utf8_lossy(&refused.body).contains("invoice.view"));
}

#[tokio::test]
async fn roles_grant_capabilities_from_the_next_request() {
    let booted = boot().await;
    let mut ada = Browser::log_in(&booted).await;

    accounts(&booted).grant("ada@example.test", "clerk").await.unwrap();
    assert_eq!(ada.status(&booted, "/view").await, StatusCode::OK);
    assert_eq!(ada.status(&booted, "/void").await, StatusCode::FORBIDDEN);

    accounts(&booted).grant("ada@example.test", "accountant").await.unwrap();
    assert_eq!(ada.status(&booted, "/void").await, StatusCode::OK);
    // `invoice.*` does not reach `invoices.export`, which this route also needs.
    assert_eq!(ada.status(&booted, "/both").await, StatusCode::FORBIDDEN);

    accounts(&booted).grant("ada@example.test", "admin").await.unwrap();
    assert_eq!(ada.status(&booted, "/both").await, StatusCode::OK);

    for role in ["admin", "accountant", "clerk"] {
        accounts(&booted).revoke("ada@example.test", role).await.unwrap();
    }
    assert_eq!(ada.status(&booted, "/view").await, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn a_filter_can_refuse_one_record_but_never_grant() {
    let booted = boot().await;
    let mut ada = Browser::log_in(&booted).await;
    // The filter lets an open invoice through, and the roles still say no.
    assert_eq!(ada.status(&booted, "/one/open").await, StatusCode::FORBIDDEN);

    accounts(&booted).grant("ada@example.test", "accountant").await.unwrap();
    assert_eq!(ada.status(&booted, "/one/open").await, StatusCode::OK);
    assert_eq!(ada.status(&booted, "/one/closed").await, StatusCode::FORBIDDEN);
    assert_eq!(
        Browser::default().status(&booted, "/one/open").await,
        StatusCode::UNAUTHORIZED
    );
}

#[tokio::test]
async fn only_declared_roles_can_be_granted_to_existing_accounts() {
    let booted = boot().await;
    let accounts = accounts(&booted);

    assert!(accounts.grant("ada@example.test", "acountant").await.is_err());
    assert!(accounts.grant("nobody@example.test", "clerk").await.is_err());
    accounts.grant("ADA@example.test", "clerk").await.unwrap();
    accounts.grant("ada@example.test", "clerk").await.unwrap();
    accounts.revoke("ada@example.test", "clerk").await.unwrap();
    assert!(accounts.revoke("ada@example.test", "clerk").await.is_err());
}

fn typo(m: &mut ModuleContext) {
    m.routes(|r| {
        r.get("/typo", |_: Request| async { Ok(Response::text("")) })
            .can("invoice.viod");
    });
}

fn again(m: &mut ModuleContext) {
    m.capability("invoice.void", "Somebody else's.");
}

#[test]
fn a_capability_nothing_declares_and_one_declared_twice_stop_the_boot() {
    for (module, expected) in [
        (typo as fn(&mut ModuleContext), "invoice.viod"),
        (again, "declared by both"),
    ] {
        let engine = app::install(Engine::new(Config::default(), "templates"))
            .module("Invoices", invoices)
            .module("Probe", module);

        let Err(error) = engine.boot() else {
            panic!("booted: {expected}");
        };

        assert!(error.to_string().contains(expected), "{error}");
    }
}
