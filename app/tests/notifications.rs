//! Notifications, part of the engine: a private inbox each account alone reads,
//! and the notice Transfers sends when an export is ready.

use std::collections::BTreeMap;
use std::path::PathBuf;

use lynx::{
    Booted, Config, Connections, Engine, Error, Executor, Identity, Method, Migrator, Notice, Notifications, Query,
    Queue, Request, RequestContext, Response, StatusCode, header,
};
use module_accounts::Accounts;
use module_transfers::Transfers;
use module_workspaces::{EDITOR, MEMBERS, Workspaces};
use serde_json::{Value, json};

const PASSWORD: &str = "correct horse battery";
const ADA: &str = "ada@example.test";
const BOB: &str = "bob@example.test";

fn config(settings: &[(&str, Value)]) -> Config {
    let mut config = Config::default();
    config.set("database.connections.default.url", "sqlite::memory:");
    config.set("storage.disks.local.driver", "memory");
    config.set("notifications.page_size", 1);
    for (key, value) in settings {
        config.set(key, value.clone());
    }
    config
}

async fn boot(settings: &[(&str, Value)]) -> Booted {
    let templates = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../templates");
    let booted = app::install(Engine::new(config(settings), templates)).boot().unwrap();
    let database = booted.services.get::<Connections>().unwrap().get(None).unwrap();
    Migrator::new(database, &booted.migrations).migrate().await.unwrap();
    let accounts = booted.services.get::<Accounts>().unwrap();
    for (email, name) in [(ADA, "Ada"), (BOB, "Bob")] {
        accounts.create(email, name, PASSWORD).await.unwrap();
    }
    booted
}

async fn boot_with_transfers(queue: &str) -> Booted {
    boot(&[
        ("Workspaces.enabled", json!(true)),
        ("Transfers.enabled", json!(true)),
        ("queue.store", json!(queue)),
    ])
    .await
}

async fn person(booted: &Booted, email: &str) -> Identity {
    let auth = booted.services.get::<lynx::Auth>().unwrap();
    auth.find(email).await.unwrap().unwrap()
}

fn status(error: Error) -> u16 {
    match error {
        Error::Http { status, .. } => status,
        other => panic!("{other}"),
    }
}

// Ada's workspace, with Bob an editor.
async fn workspace(booted: &Booted, ada: &Identity, bob: &Identity) -> String {
    let ws = booted
        .services
        .get::<Workspaces>()
        .unwrap()
        .create(ada, "Books")
        .await
        .unwrap();
    let mut db = booted.services.get::<Connections>().unwrap().get(None).unwrap();
    let row = vec![
        ("workspace_id", ws.as_str().into()),
        ("user_id", bob.id.as_str().into()),
        ("role", EDITOR.into()),
    ];
    Query::table(MEMBERS).insert(&mut db, row).await.unwrap();
    ws
}

#[tokio::test]
async fn sending_checks_the_notice_and_sends_a_keyed_one_once() {
    let booted = boot(&[]).await;
    let inbox = booted.services.get::<Notifications>().unwrap();
    let ada = person(&booted, ADA).await;

    let first = inbox
        .send(Notice::new(&ada.id, "Hello", "Once only").once("greeting"))
        .await
        .unwrap();
    let again = inbox
        .send(Notice::new(&ada.id, "Hello", "Once only").once("greeting"))
        .await
        .unwrap();
    assert_eq!((first.len(), first.clone()), (64, again));
    // The same key for somebody else is a notice of their own.
    let bob = person(&booted, BOB).await;
    let other = inbox
        .send(Notice::new(&bob.id, "Hello", "Once only").once("greeting"))
        .await
        .unwrap();
    assert_ne!(first, other);
    assert_eq!(inbox.unread_count(&ada).await.unwrap(), 1);

    for wrong in [
        Notice::new("", "Title", ""),
        Notice::new(&ada.id, "  ", ""),
        Notice::new(&ada.id, "x".repeat(201), ""),
        Notice::new(&ada.id, "Title", "").link("no.such.route", &[]),
        Notice::new(&ada.id, "Title", "").link("notifications.show", &[("id", "not-hex")]),
    ] {
        assert!(inbox.send(wrong).await.is_err());
    }
    assert_eq!(inbox.unread_count(&ada).await.unwrap(), 1);

    // Sent inside a transaction, it goes when that does.
    let mut tx = booted
        .services
        .get::<Connections>()
        .unwrap()
        .get(None)
        .unwrap()
        .begin()
        .await
        .unwrap();
    inbox
        .send_in(&mut tx, Notice::new(&ada.id, "Rolled back", ""))
        .await
        .unwrap();
    tx.rollback().await.unwrap();
    assert_eq!(inbox.unread_count(&ada).await.unwrap(), 1);

    assert_eq!(status(inbox.unread_count(&Identity::guest()).await.unwrap_err()), 401);
}

#[tokio::test]
async fn an_inbox_is_its_owners_alone() {
    let booted = boot(&[]).await;
    let inbox = booted.services.get::<Notifications>().unwrap();
    let ada = person(&booted, ADA).await;
    let older = inbox
        .send(Notice::new(&ada.id, "<em>Report</em>", "<em>Is ready</em>").link("notifications.index", &[]))
        .await
        .unwrap();
    let newer = inbox.send(Notice::new(&ada.id, "Second", "")).await.unwrap();
    // Make the order certain: both may have been sent in the same second.
    let mut db = booted.services.get::<Connections>().unwrap().get(None).unwrap();
    Query::table("notifications")
        .filter("id", "=", older.as_str())
        .update(&mut db, vec![("created_at", 1_000.into())])
        .await
        .unwrap();

    let mut guest = Browser::default();
    let (code, _) = guest.send(&booted, Method::GET, "/notifications", None).await;
    assert_eq!(code, StatusCode::UNAUTHORIZED);

    let mut owner = Browser::default();
    owner.log_in(&booted, ADA).await;
    let (code, page) = owner.send(&booted, Method::GET, "/notifications", None).await;
    assert_eq!(code, StatusCode::OK);
    assert_eq!(
        (page["unread_count"].clone(), page["next_offset"].clone()),
        (json!(2), json!(1))
    );
    assert_eq!(page["notifications"][0]["id"], json!(newer));
    let (_, page) = owner.send(&booted, Method::GET, "/notifications?offset=1", None).await;
    assert_eq!(page["notifications"][0]["url"], json!("/notifications"));
    assert_eq!(page["next_offset"], Value::Null);
    let (code, _) = owner
        .send(&booted, Method::GET, "/notifications?offset=minus", None)
        .await;
    assert_eq!(code, StatusCode::BAD_REQUEST);

    // Somebody else finds nothing of Ada's.
    let path = format!("/notifications/{older}");
    let mut other = Browser::default();
    other.log_in(&booted, BOB).await;
    let (_, page) = other.send(&booted, Method::GET, "/notifications", None).await;
    assert_eq!(page["notifications"], json!([]));
    let (code, _) = other.send(&booted, Method::GET, &path, None).await;
    assert_eq!(code, StatusCode::NOT_FOUND);
    let (code, _) = other.send(&booted, Method::POST, &format!("{path}/read"), None).await;
    assert_eq!(code, StatusCode::NOT_FOUND);
    let (code, _) = owner.send(&booted, Method::GET, "/notifications/not-an-id", None).await;
    assert_eq!(code, StatusCode::NOT_FOUND);

    // Marking read is a change, so it needs the CSRF token.
    let token = owner.cookies.remove("__Host-XSRF-TOKEN").unwrap();
    let response = owner.raw(&booted, Method::POST, &format!("{path}/read"), None).await;
    assert_eq!(response.status, StatusCode::FORBIDDEN);
    owner.cookies.insert("__Host-XSRF-TOKEN".to_owned(), token);

    // JSON whatever the browser asks for, and kept by no cache. Text is as sent:
    // escaping it is for whatever shows it.
    owner.accept = "text/html";
    let response = owner.raw(&booted, Method::GET, &path, None).await;
    assert_eq!(response.status, StatusCode::OK);
    assert!(
        response.headers[header::CONTENT_TYPE]
            .to_str()
            .unwrap()
            .starts_with("application/json")
    );
    assert_eq!(response.headers[header::CACHE_CONTROL], "private, no-store");
    let shown: Value = serde_json::from_slice(&response.body).unwrap();
    assert_eq!(
        (shown["title"].clone(), shown["read_at"].clone()),
        (json!("<em>Report</em>"), Value::Null)
    );
    owner.accept = "application/json";

    let (code, body) = owner.send(&booted, Method::POST, &format!("{path}/read"), None).await;
    assert_eq!((code, body), (StatusCode::OK, json!({ "read": true })));
    // Reading it again is no error.
    let (code, _) = owner.send(&booted, Method::POST, &format!("{path}/read"), None).await;
    assert_eq!(code, StatusCode::OK);
    let (_, count) = owner
        .send(&booted, Method::GET, "/notifications/unread-count", None)
        .await;
    assert_eq!(count, json!({ "unread_count": 1 }));
    let (_, updated) = owner.send(&booted, Method::POST, "/notifications/read-all", None).await;
    assert_eq!(updated, json!({ "updated": 1 }));
    let (_, count) = owner
        .send(&booted, Method::GET, "/notifications/unread-count", None)
        .await;
    assert_eq!(count, json!({ "unread_count": 0 }));

    // A route that is gone leaves the notice without a link, not without a page.
    Query::table("notifications")
        .filter("id", "=", older.as_str())
        .update(&mut db, vec![("target_route", "no.such.route".into())])
        .await
        .unwrap();
    let (_, shown) = owner.send(&booted, Method::GET, &path, None).await;
    assert_eq!(shown["url"], Value::Null);
}

#[tokio::test]
async fn a_finished_export_notifies_whoever_asked_for_it() {
    let booted = boot_with_transfers("sync").await;
    let ctx = RequestContext::new();
    let (ada, bob) = (person(&booted, ADA).await, person(&booted, BOB).await);
    let ws = workspace(&booted, &ada, &bob).await;

    // The queue runs the job at once: the export is ready when this returns.
    let export = booted
        .services
        .get::<Transfers>()
        .unwrap()
        .start_export(&ctx, &bob, Some(&ws), "workspace-records")
        .await
        .unwrap();
    let inbox = booted.services.get::<Notifications>().unwrap();
    let page = inbox.listing(&bob, 0).await.unwrap();
    assert_eq!(page.notifications.len(), 1);
    let notice = &page.notifications[0];
    assert_eq!(notice.title, "Your export is ready");
    assert_eq!(
        notice.url.as_deref(),
        Some(format!("/transfers/{export}/download").as_str())
    );
    // The workspace's owner hears nothing of an export not theirs.
    assert_eq!(inbox.unread_count(&ada).await.unwrap(), 0);
}

#[tokio::test]
async fn an_export_whose_notice_fails_is_not_ready_and_is_tried_again() {
    let booted = boot_with_transfers("database").await;
    let ctx = RequestContext::new();
    let (ada, bob) = (person(&booted, ADA).await, person(&booted, BOB).await);
    let ws = workspace(&booted, &ada, &bob).await;
    let transfers = booted.services.get::<Transfers>().unwrap();
    let queue = booted.services.get::<Queue>().unwrap();
    let export = transfers
        .start_export(&ctx, &bob, Some(&ws), "workspace-records")
        .await
        .unwrap();

    let mut db = booted.services.get::<Connections>().unwrap().get(None).unwrap();
    db.execute("ALTER TABLE notifications RENAME TO notifications_away", Vec::new())
        .await
        .unwrap();
    assert!(queue.run_next("default").await.unwrap().is_some());
    assert_eq!(status(transfers.download(&ctx, &bob, &export).await.unwrap_err()), 404);
    let state = Query::table("transfers")
        .filter("id", "=", export.as_str())
        .value(&mut db, "state")
        .await
        .unwrap();
    assert_eq!(state, Some(lynx::Value::Text("queued".to_owned())));

    // Once the notice can be sent, the retry makes it ready, notice and all.
    db.execute("ALTER TABLE notifications_away RENAME TO notifications", Vec::new())
        .await
        .unwrap();
    Query::table("jobs")
        .filter("name", "=", "transfers.run")
        .update(&mut db, vec![("available_at", 0.into())])
        .await
        .unwrap();
    while queue.run_next("default").await.unwrap().is_some() {}
    assert!(transfers.download(&ctx, &bob, &export).await.is_ok());
    let inbox = booted.services.get::<Notifications>().unwrap();
    assert_eq!(inbox.unread_count(&bob).await.unwrap(), 1);
}

#[tokio::test]
async fn transfers_can_leave_notifications_alone() {
    let booted = boot(&[
        ("Workspaces.enabled", json!(true)),
        ("Transfers.enabled", json!(true)),
        ("Transfers.notify", json!(false)),
    ])
    .await;
    let bob = person(&booted, BOB).await;
    let ws = booted
        .services
        .get::<Workspaces>()
        .unwrap()
        .create(&bob, "Mine")
        .await
        .unwrap();
    booted
        .services
        .get::<Transfers>()
        .unwrap()
        .start_export(&RequestContext::new(), &bob, Some(&ws), "workspace-records")
        .await
        .unwrap();
    let inbox = booted.services.get::<Notifications>().unwrap();
    assert_eq!(inbox.unread_count(&bob).await.unwrap(), 0);
}

#[tokio::test]
async fn the_inbox_can_move_or_go() {
    let booted = boot(&[("notifications.path", json!("/me/inbox"))]).await;
    let mut browser = Browser::default();
    browser.log_in(&booted, ADA).await;
    let (code, _) = browser.send(&booted, Method::GET, "/me/inbox/unread-count", None).await;
    assert_eq!(code, StatusCode::OK);
    let (code, _) = browser.send(&booted, Method::GET, "/notifications", None).await;
    assert_eq!(code, StatusCode::NOT_FOUND);

    // Without routes, the service still sends.
    let booted = boot(&[("notifications.path", json!(""))]).await;
    let ada = person(&booted, ADA).await;
    let inbox = booted.services.get::<Notifications>().unwrap();
    inbox.send(Notice::new(&ada.id, "Still sent", "")).await.unwrap();
    assert_eq!(inbox.unread_count(&ada).await.unwrap(), 1);
    let mut browser = Browser::default();
    browser.log_in(&booted, ADA).await;
    let (code, _) = browser.send(&booted, Method::GET, "/notifications", None).await;
    assert_eq!(code, StatusCode::NOT_FOUND);

    for wrong in ["notifications", "/notifications/", "/inbox/{id}"] {
        let templates = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../templates");
        let refused = app::install(Engine::new(config(&[("notifications.path", json!(wrong))]), templates)).boot();
        assert!(refused.is_err(), "{wrong}");
    }
}

struct Browser {
    cookies: BTreeMap<String, String>,
    accept: &'static str,
}

impl Default for Browser {
    fn default() -> Self {
        Self {
            cookies: BTreeMap::new(),
            accept: "application/json",
        }
    }
}

impl Browser {
    async fn send(&mut self, booted: &Booted, method: Method, path: &str, body: Option<Value>) -> (StatusCode, Value) {
        let body = body.map(|json| ("application/json", json.to_string().into_bytes()));
        let response = self.raw(booted, method, path, body).await;
        let value = serde_json::from_slice(&response.body).unwrap_or(Value::Null);
        (response.status, value)
    }

    async fn raw(&mut self, booted: &Booted, method: Method, path: &str, body: Option<(&str, Vec<u8>)>) -> Response {
        let mut request = Request::new(method, path).unwrap();
        request.headers.insert(header::ACCEPT, self.accept.parse().unwrap());
        if !self.cookies.is_empty() {
            let cookies: Vec<String> = self.cookies.iter().map(|(k, v)| format!("{k}={v}")).collect();
            request
                .headers
                .insert(header::COOKIE, cookies.join("; ").parse().unwrap());
        }
        if let Some(token) = self.cookies.get("__Host-XSRF-TOKEN") {
            request.headers.insert("x-csrf-token", token.parse().unwrap());
        }
        if let Some((kind, bytes)) = body {
            request.headers.insert(header::CONTENT_TYPE, kind.parse().unwrap());
            request.body = bytes.into();
        }
        let response = booted.http.handle(request).await;
        for cookie in response.headers.get_all(header::SET_COOKIE) {
            let cookie = cookie.to_str().unwrap();
            let (name, value) = cookie.split(';').next().unwrap().split_once('=').unwrap();
            self.cookies.insert(name.to_owned(), value.to_owned());
        }
        response
    }

    async fn log_in(&mut self, booted: &Booted, email: &str) {
        self.raw(booted, Method::GET, "/login", None).await;
        let form = format!("login={email}&password={}", PASSWORD.replace(' ', "+"));
        let body = Some(("application/x-www-form-urlencoded", form.into_bytes()));
        let response = self.raw(booted, Method::POST, "/login", body).await;
        assert_eq!(response.status, StatusCode::SEE_OTHER);
    }
}
