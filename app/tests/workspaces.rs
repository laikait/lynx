//! The Workspaces starter: membership decides everything, roles count only
//! inside their workspace, invitations need a verified address, and records
//! of one workspace never reach another.

use std::collections::BTreeMap;
use std::path::PathBuf;

use lynx::{
    Booted, Config, Connections, Engine, Error, Identity, Method, Migrator, Query, Request, RequestContext, Response,
    StatusCode, header,
};
use module_accounts::Accounts;
use module_workspaces::{EDITOR, OWNER, VIEWER, Workspaces};
use serde_json::{Value, json};

const PASSWORD: &str = "correct horse battery";
const ADA: &str = "ada@example.test";
const BOB: &str = "bob@example.test";
const CAROL: &str = "carol@example.test";

async fn boot(enabled: bool) -> Booted {
    let mut config = Config::default();
    config.set("database.connections.default.url", "sqlite::memory:");
    config.set("Workspaces.enabled", enabled);
    let templates = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../templates");
    let booted = app::install(Engine::new(config, templates)).boot().unwrap();
    let database = booted.services.get::<Connections>().unwrap().get(None).unwrap();
    Migrator::new(database, &booted.migrations).migrate().await.unwrap();
    let accounts = booted.services.get::<Accounts>().unwrap();
    for (email, name) in [(ADA, "Ada"), (BOB, "Bob"), (CAROL, "Carol")] {
        accounts.create(email, name, PASSWORD).await.unwrap();
    }
    booted
}

async fn person(booted: &Booted, email: &str) -> Identity {
    let auth = booted.services.get::<lynx::Auth>().unwrap();
    auth.find(email).await.unwrap().unwrap()
}

// As the link mailed to the address would.
async fn verify(booted: &Booted, email: &str) {
    let mut db = booted.services.get::<Connections>().unwrap().get(None).unwrap();
    Query::table("accounts")
        .filter("email", "=", email)
        .update(&mut db, vec![("verified_at", 1_i64.into())])
        .await
        .unwrap();
}

fn status(error: Error) -> u16 {
    match error {
        Error::Http { status, .. } => status,
        other => panic!("{other}"),
    }
}

#[tokio::test]
async fn a_workspace_is_reached_only_through_a_membership_and_its_own_roles() {
    let booted = boot(true).await;
    let workspaces = booted.services.get::<Workspaces>().unwrap();
    let ctx = RequestContext::default();
    let (ada, bob) = (person(&booted, ADA).await, person(&booted, BOB).await);

    let id = workspaces.create(&ada, " Books ").await.unwrap();
    let listed = workspaces.listing(&ada, 0).await.unwrap();
    assert_eq!(
        (listed[0].id.as_str(), listed[0].name.as_str(), listed[0].role.as_str()),
        (id.as_str(), "Books", OWNER)
    );
    assert!(workspaces.listing(&bob, 0).await.unwrap().is_empty());

    // Not a member: the workspace does not exist for him, whatever his own roles.
    let accounts = booted.services.get::<Accounts>().unwrap();
    accounts.grant(BOB, "admin").await.unwrap();
    accounts.grant(BOB, OWNER).await.unwrap();
    let bob = person(&booted, BOB).await;
    let refused = workspaces.within(&ctx, &bob, &id, "workspace.read").await.unwrap_err();
    assert_eq!(status(refused), 404);
    for bad in ["", "../x", &id.to_uppercase(), &format!("{id}0")] {
        assert_eq!(
            status(workspaces.within(&ctx, &ada, bad, "workspace.read").await.unwrap_err()),
            404
        );
    }
    let guest = Identity::guest();
    assert_eq!(
        status(
            workspaces
                .within(&ctx, &guest, &id, "workspace.read")
                .await
                .unwrap_err()
        ),
        404
    );

    // The owner's scope has the owner's role and no other.
    let scope = workspaces.within(&ctx, &ada, &id, "workspace.members").await.unwrap();
    assert_eq!(scope.actor().roles, [OWNER]);
    assert!(scope.actor().stored_roles.is_empty());
    assert_eq!(
        scope.path("exports/a.csv").unwrap(),
        format!("workspaces/{id}/exports/a.csv")
    );
    for bad in ["", "../a", "a/../../b", "a//b", "/a", "a\\b", "./a"] {
        assert!(scope.path(bad).is_err(), "{bad}");
    }
}

#[tokio::test]
async fn an_invitation_needs_the_invited_address_verified_and_is_used_once() {
    let booted = boot(true).await;
    let workspaces = booted.services.get::<Workspaces>().unwrap();
    let ctx = RequestContext::default();
    let ada = person(&booted, ADA).await;
    let id = workspaces.create(&ada, "Books").await.unwrap();
    let owner = workspaces.within(&ctx, &ada, &id, "workspace.members").await.unwrap();

    for (email, role) in [("not-an-address", VIEWER), (CAROL, OWNER), (CAROL, "admin")] {
        let refused = workspaces.invite(&ctx, &owner, email, role).await.unwrap_err();
        assert_eq!(status(refused), 400, "{email} {role}");
    }
    let token = workspaces
        .invite(&ctx, &owner, " Carol@Example.test ", VIEWER)
        .await
        .unwrap();

    let carol = person(&booted, CAROL).await;
    assert_eq!(status(workspaces.accept(&carol, &token).await.unwrap_err()), 403);
    // Bob's address is verified, but the invitation is not to it.
    verify(&booted, BOB).await;
    let bob = person(&booted, BOB).await;
    assert_eq!(status(workspaces.accept(&bob, &token).await.unwrap_err()), 404);

    verify(&booted, CAROL).await;
    let carol = person(&booted, CAROL).await;
    assert_eq!(workspaces.accept(&carol, &token).await.unwrap(), id);
    assert_eq!(status(workspaces.accept(&carol, &token).await.unwrap_err()), 404);
    assert_eq!(status(workspaces.accept(&carol, "wrong").await.unwrap_err()), 404);

    // A viewer reads, and may not write or manage members.
    let viewer = workspaces.within(&ctx, &carol, &id, "workspace.read").await.unwrap();
    assert_eq!(viewer.role(), VIEWER);
    for capability in ["workspace.write", "workspace.members", "workspace.transfers"] {
        let refused = workspaces.within(&ctx, &carol, &id, capability).await.unwrap_err();
        assert_eq!(status(refused), 403, "{capability}");
    }
    assert_eq!(status(workspaces.members(&ctx, &viewer, 0).await.unwrap_err()), 403);

    let members = workspaces.members(&ctx, &owner, 0).await.unwrap();
    assert_eq!(members.len(), 2);
    workspaces.change_role(&ctx, &owner, &carol.id, EDITOR).await.unwrap();
    workspaces
        .within(&ctx, &carol, &id, "workspace.transfers")
        .await
        .unwrap();
    // The owner stays: not changed, not removed.
    assert_eq!(
        status(workspaces.change_role(&ctx, &owner, &ada.id, VIEWER).await.unwrap_err()),
        404
    );
    assert_eq!(status(workspaces.remove(&ctx, &owner, &ada.id).await.unwrap_err()), 404);
    workspaces.remove(&ctx, &owner, &carol.id).await.unwrap();
    assert_eq!(
        status(
            workspaces
                .within(&ctx, &carol, &id, "workspace.read")
                .await
                .unwrap_err()
        ),
        404
    );

    // An expired invitation is no invitation.
    let late = workspaces.invite(&ctx, &owner, CAROL, VIEWER).await.unwrap();
    let mut db = workspaces.db().unwrap();
    Query::table("workspace_invites")
        .filter_null("used_at")
        .update(&mut db, vec![("expires_at", 1_i64.into())])
        .await
        .unwrap();
    assert_eq!(status(workspaces.accept(&carol, &late).await.unwrap_err()), 404);
}

#[tokio::test]
async fn records_belong_to_one_workspace_and_keep_a_history() {
    let booted = boot(true).await;
    let workspaces = booted.services.get::<Workspaces>().unwrap();
    let ctx = RequestContext::default();
    let ada = person(&booted, ADA).await;
    let books = workspaces.create(&ada, "Books").await.unwrap();
    let films = workspaces.create(&ada, "Films").await.unwrap();
    let books = workspaces.within(&ctx, &ada, &books, "workspace.write").await.unwrap();
    let films = workspaces.within(&ctx, &ada, &films, "workspace.write").await.unwrap();

    for (scope, value, created) in [(&books, "one", true), (&books, "two", false), (&films, "other", true)] {
        let mut tx = workspaces.db().unwrap().begin().await.unwrap();
        let saved = workspaces
            .save_record(&mut tx, &ctx, scope, "intro", value)
            .await
            .unwrap();
        tx.commit().await.unwrap();
        assert_eq!(saved, created);
    }
    assert_eq!(
        workspaces.record(&ctx, &books, "intro").await.unwrap().as_deref(),
        Some("two")
    );
    assert_eq!(
        workspaces.record(&ctx, &films, "intro").await.unwrap().as_deref(),
        Some("other")
    );
    assert_ne!(books.audit_id("intro"), films.audit_id("intro"));

    let history = workspaces.history(&ctx, &books, "intro").await.unwrap();
    assert_eq!(history.len(), 2);
    assert_eq!(history[0].before()["value"], "one");
    assert_eq!(history[0].after()["value"], "two");
    assert_eq!(history[0].actor, ada.id);

    // Queued work loads the account again: a suspended one is refused.
    workspaces
        .for_job(&ctx, &ada.id, books.id(), "workspace.write")
        .await
        .unwrap();
    let accounts = booted.services.get::<Accounts>().unwrap();
    accounts.set_active(ADA, false).await.unwrap();
    let refused = workspaces
        .for_job(&ctx, &ada.id, books.id(), "workspace.write")
        .await
        .unwrap_err();
    assert_eq!(status(refused), 404);
}

// Keeps cookies and sends the CSRF token back, as a page's script would.
#[derive(Default)]
struct Browser(BTreeMap<String, String>);

impl Browser {
    async fn send(&mut self, booted: &Booted, method: Method, path: &str, body: Option<Value>) -> (StatusCode, Value) {
        let response = self.raw(booted, method, path, body).await;
        let value = serde_json::from_slice(&response.body).unwrap_or(Value::Null);
        (response.status, value)
    }

    async fn raw(&mut self, booted: &Booted, method: Method, path: &str, body: Option<Value>) -> Response {
        let mut request = Request::new(method, path).unwrap();
        if !self.0.is_empty() {
            let cookies: Vec<String> = self.0.iter().map(|(k, v)| format!("{k}={v}")).collect();
            request
                .headers
                .insert(header::COOKIE, cookies.join("; ").parse().unwrap());
        }
        if let Some(token) = self.0.get("__Host-XSRF-TOKEN") {
            request.headers.insert("x-csrf-token", token.parse().unwrap());
        }
        if let Some(body) = body {
            let (kind, text) = match body {
                Value::String(form) => ("application/x-www-form-urlencoded", form),
                json => ("application/json", json.to_string()),
            };
            request.headers.insert(header::CONTENT_TYPE, kind.parse().unwrap());
            request.body = text.into();
        }
        let response = booted.http.handle(request).await;
        for cookie in response.headers.get_all(header::SET_COOKIE) {
            let cookie = cookie.to_str().unwrap();
            let (name, value) = cookie.split(';').next().unwrap().split_once('=').unwrap();
            self.0.insert(name.to_owned(), value.to_owned());
        }
        response
    }

    async fn log_in(&mut self, booted: &Booted, email: &str) {
        self.raw(booted, Method::GET, "/login", None).await;
        let form = format!("login={email}&password={}", PASSWORD.replace(' ', "+"));
        let response = self
            .raw(booted, Method::POST, "/login", Some(Value::String(form)))
            .await;
        assert_eq!(response.status, StatusCode::SEE_OTHER);
    }
}

#[tokio::test]
async fn the_routes_answer_json_for_a_member_and_nothing_for_anyone_else() {
    let booted = boot(true).await;
    let (mut ada, mut bob) = (Browser::default(), Browser::default());
    ada.log_in(&booted, ADA).await;
    bob.log_in(&booted, BOB).await;

    let (status, created) = ada
        .send(&booted, Method::POST, "/workspaces", Some(json!({ "name": "Books" })))
        .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let id = created["id"].as_str().unwrap().to_owned();
    let response = ada.raw(&booted, Method::GET, "/workspaces", None).await;
    assert_eq!(response.headers[header::CACHE_CONTROL], "no-store");
    let (_, listed) = ada.send(&booted, Method::GET, "/workspaces", None).await;
    assert_eq!(listed["workspaces"][0]["name"], "Books");

    let (status, _) = ada.send(&booted, Method::GET, "/workspaces/current", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let switch = format!("/workspaces/{id}/switch");
    assert_eq!(
        ada.send(&booted, Method::POST, &switch, Some(json!({}))).await.0,
        StatusCode::OK
    );
    let (_, current) = ada.send(&booted, Method::GET, "/workspaces/current", None).await;
    assert_eq!(
        (current["id"].as_str(), current["role"].as_str()),
        (Some(id.as_str()), Some(OWNER))
    );

    let record = format!("/workspaces/{id}/records/intro");
    let (status, _) = ada
        .send(&booted, Method::PUT, &record, Some(json!({ "value": "hello" })))
        .await;
    assert_eq!(status, StatusCode::CREATED);
    let (_, read) = ada.send(&booted, Method::GET, &record, None).await;
    assert_eq!(read["value"], "hello");
    let (_, audit) = ada.send(&booted, Method::GET, &format!("{record}/audit"), None).await;
    assert_eq!(audit["audit"][0]["after"]["value"], "hello");
    let bad = format!("/workspaces/{id}/records/Not%20A%20Slug");
    assert_eq!(
        ada.send(&booted, Method::GET, &bad, None).await.0,
        StatusCode::NOT_FOUND
    );

    // Bob is not a member: every route says there is no such workspace.
    for (method, path, body) in [
        (Method::GET, format!("/workspaces/{id}"), None),
        (Method::GET, record.clone(), None),
        (Method::PUT, record.clone(), Some(json!({ "value": "mine" }))),
        (Method::GET, format!("/workspaces/{id}/members"), None),
        (Method::POST, switch.clone(), Some(json!({}))),
    ] {
        let (status, _) = bob.send(&booted, method.clone(), &path, body).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{method} {path}");
    }
    let (status, invited) = ada
        .send(
            &booted,
            Method::POST,
            &format!("/workspaces/{id}/invitations"),
            Some(json!({ "email": BOB, "role": "workspace.owner" })),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "an owner cannot be invited: {invited}");
    let (status, invited) = ada
        .send(
            &booted,
            Method::POST,
            &format!("/workspaces/{id}/invitations"),
            Some(json!({ "email": BOB, "role": "workspace.viewer" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED);
    assert!(invited["token"].as_str().is_some_and(|t| t.len() > 32));
    assert_eq!(
        Browser::default()
            .send(&booted, Method::GET, "/workspaces", None)
            .await
            .0,
        StatusCode::UNAUTHORIZED
    );
}

#[tokio::test]
async fn an_opt_in_module_that_is_off_has_no_routes() {
    let booted = boot(false).await;
    let mut ada = Browser::default();
    ada.log_in(&booted, ADA).await;
    assert_eq!(
        ada.send(&booted, Method::GET, "/workspaces", None).await.0,
        StatusCode::NOT_FOUND
    );
    assert!(booted.services.get::<Workspaces>().is_err());
}
