//! A route that runs once for each `Idempotency-Key`, through the real pipeline.

use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

use lynx::{
    Booted, Config, Connections, Engine, Error, Method, Migrator, ModuleContext, Query, Request, Response, StatusCode,
    generate_key,
};

// Counted apart, because tests run side by side.
static BROKEN: AtomicUsize = AtomicUsize::new(0);
static PAID: AtomicUsize = AtomicUsize::new(0);

fn probe(m: &mut ModuleContext) {
    m.routes(|r| {
        r.post("/pay", |request: Request| async move {
            let n = PAID.fetch_add(1, Ordering::SeqCst) + 1;
            Ok(
                Response::text(format!("paid {} #{n}", String::from_utf8_lossy(&request.body)))
                    .with_status(StatusCode::CREATED),
            )
        })
        .without_csrf()
        .idempotent();
        r.post("/broken", |_: Request| async move {
            BROKEN.fetch_add(1, Ordering::SeqCst);
            Err::<Response, _>(Error::internal("nope"))
        })
        .without_csrf()
        .idempotent();
        r.post("/stale", |_: Request| async move {
            Err::<Response, _>(Error::Stale("a row was changed".to_owned()))
        })
        .without_csrf();
        r.post("/plain", |_: Request| async move { Ok(Response::text("plain")) })
            .without_csrf();
    });
}

async fn boot(extra: &[(&str, &str)]) -> Booted {
    let mut config = Config::default();
    config.set("database.connections.default.url", "sqlite::memory:");
    for (key, value) in extra {
        config.set(key, *value);
    }
    let templates = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../templates");
    let booted = app::install(Engine::new(config, templates))
        .module("Probe", probe)
        .boot()
        .unwrap();
    let db = booted.services.get::<Connections>().unwrap().get(None).unwrap();
    Migrator::new(db, &booted.migrations).migrate().await.unwrap();
    booted
}

fn post(target: &str, key: Option<&str>, body: &str) -> Request {
    let mut request = Request::new(Method::POST, target).unwrap();
    request.body = body.to_owned().into();
    if let Some(key) = key {
        request.headers.insert("idempotency-key", key.parse().unwrap());
    }
    request
}

async fn send(booted: &Booted, request: Request) -> Response {
    booted.http.handle(request).await
}

fn header<'a>(response: &'a Response, name: &str) -> Option<&'a str> {
    response.headers.get(name).and_then(|v| v.to_str().ok())
}

#[tokio::test]
async fn the_same_key_runs_once_and_gets_the_first_answer_back() {
    let booted = boot(&[]).await;

    let first = send(&booted, post("/pay", Some("order-1"), "10")).await;
    assert_eq!(first.status, StatusCode::CREATED);
    assert!(header(&first, "idempotency-replayed").is_none());

    let again = send(&booted, post("/pay", Some("order-1"), "10")).await;
    assert_eq!(again.status, StatusCode::CREATED);
    assert_eq!(again.body, first.body);
    assert_eq!(header(&again, "idempotency-replayed"), Some("true"));

    // Another key is another request, and without one the route runs as always.
    let other = send(&booted, post("/pay", Some("order-2"), "10")).await;
    assert_ne!(other.body, first.body);
    let (a, b) = (
        send(&booted, post("/pay", None, "10")).await,
        send(&booted, post("/pay", None, "10")).await,
    );
    assert_ne!(a.body, b.body);
}

#[tokio::test]
async fn a_key_used_for_another_request_is_refused() {
    let booted = boot(&[]).await;
    send(&booted, post("/pay", Some("reused"), "10")).await;
    let other_body = send(&booted, post("/pay", Some("reused"), "99")).await;
    assert_eq!(other_body.status.as_u16(), 422);
    let mut elsewhere = post("/broken", Some("reused"), "10");
    elsewhere.headers.insert("idempotency-key", "reused".parse().unwrap());
    assert_eq!(send(&booted, elsewhere).await.status.as_u16(), 422);
}

#[tokio::test]
async fn a_request_that_failed_lets_its_key_go() {
    let booted = boot(&[]).await;
    for _ in 0..2 {
        let response = send(&booted, post("/broken", Some("retry"), "")).await;
        assert_eq!(response.status.as_u16(), 500);
    }
    assert_eq!(BROKEN.load(Ordering::SeqCst), 2);
    let db = booted.services.get::<Connections>().unwrap().get(None).unwrap();
    let left = Query::table("idempotency_keys").count(&mut { db }).await.unwrap();
    assert_eq!(left, 0);
}

#[tokio::test]
async fn a_key_that_is_still_in_use_is_a_conflict_until_its_lock_lapses() {
    let booted = boot(&[("idempotency.lock_seconds", "1")]).await;
    let mut db = booted.services.get::<Connections>().unwrap().get(None).unwrap();
    // As if a request had begun and not finished.
    let ticket = {
        let keys = booted.services.get::<lynx::IdempotencyKeys>().unwrap();
        let request = post("/pay", Some("held"), "10");
        match lynx::Idempotency::begin(&*keys, &request).await.unwrap() {
            lynx::Begun::Run(Some(id)) => id,
            _ => panic!("the key should be free"),
        }
    };
    assert!(ticket > 0);
    assert_eq!(
        send(&booted, post("/pay", Some("held"), "10")).await.status.as_u16(),
        409
    );
    // Its lock lapses, and a retry takes the key over.
    Query::table("idempotency_keys")
        .filter("id", "=", ticket)
        .update(&mut db, vec![("locked_until", 1.into())])
        .await
        .unwrap();
    assert_eq!(
        send(&booted, post("/pay", Some("held"), "10")).await.status,
        StatusCode::CREATED
    );
}

#[tokio::test]
async fn a_bad_key_is_refused_and_a_route_without_the_mark_ignores_it() {
    let booted = boot(&[]).await;
    for bad in ["", &"x".repeat(300)] {
        assert_eq!(
            send(&booted, post("/pay", Some(bad), "1")).await.status.as_u16(),
            400,
            "{bad:?}"
        );
    }
    let mut twice = post("/pay", Some("a"), "1");
    twice.headers.append("idempotency-key", "b".parse().unwrap());
    assert_eq!(send(&booted, twice).await.status.as_u16(), 400);
    for _ in 0..2 {
        let response = send(&booted, post("/plain", Some("same"), "")).await;
        assert!(header(&response, "idempotency-replayed").is_none());
    }
}

#[tokio::test]
async fn with_a_key_the_kept_answer_is_encrypted_and_the_key_is_not_kept() {
    let key = generate_key().unwrap();
    let booted = boot(&[("security.key", key.as_str())]).await;
    send(&booted, post("/pay", Some("secret-key"), "4242")).await;
    let mut db = booted.services.get::<Connections>().unwrap().get(None).unwrap();
    let rows = Query::table("idempotency_keys").get(&mut db).await.unwrap();
    assert_eq!(rows.len(), 1);
    let kept = format!("{:?}", rows[0]);
    assert!(!kept.contains("4242") && !kept.contains("secret-key"), "{kept}");
    let again = send(&booted, post("/pay", Some("secret-key"), "4242")).await;
    assert_eq!(header(&again, "idempotency-replayed"), Some("true"));
}

#[tokio::test]
async fn a_key_belongs_to_whoever_made_it() {
    let booted = boot(&[]).await;
    let from = |address: &str| {
        let request = post("/pay", Some("shared-guess"), "10");
        request.ctx.set_client_ip(address.parse().unwrap());
        request
    };
    let first = send(&booted, from("203.0.113.1")).await;
    // Somebody else with the same key gets their own run, not the first one's answer.
    let other = send(&booted, from("203.0.113.2")).await;
    assert!(header(&other, "idempotency-replayed").is_none());
    assert_ne!(other.body, first.body);
    let same = send(&booted, from("203.0.113.1")).await;
    assert_eq!(same.body, first.body);
}

#[tokio::test]
async fn a_stale_row_is_a_409_that_tells_the_client_to_reload() {
    let booted = boot(&[]).await;
    let response = send(&booted, post("/stale", None, "")).await;
    assert_eq!(response.status.as_u16(), 409);
    let body = String::from_utf8_lossy(&response.body).into_owned();
    assert!(body.contains("Reload"), "{body}");
    assert!(!body.contains("a row was changed"), "{body}");
}
