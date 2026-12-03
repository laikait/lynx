//! Sessions through the real pipeline.

use std::path::PathBuf;
use std::sync::Arc;

use lynx::{
    Booted, Config, Connections, Engine, Error, Executor, Method, Migrator, ModuleContext, Request, Response, Result,
    Sessions, header,
};

fn routes(m: &mut ModuleContext) {
    m.routes(|r| {
        // /set/{key}/{value}, /flash/..., /get/{key}
        r.get("/{action}/{key}/{value}", write);
        r.get("/get/{key}", |request: Request, sessions: Arc<Sessions>| async move {
            let session = sessions.open(&request.ctx).await?;
            let key = request.param("key").unwrap_or_default();
            Ok(Response::text(
                session.get::<String>(key).unwrap_or_else(|| "-".to_owned()),
            ))
        });
        r.get("/do/{action}", act);
        r.get("/untouched", |_: Request| async { Ok(Response::text("")) });
    });
}

async fn write(request: Request, sessions: Arc<Sessions>) -> Result<Response> {
    let session = sessions.open(&request.ctx).await?;
    let key = request.param("key").unwrap_or_default();
    let value = request.param("value").unwrap_or_default();
    match request.param("action") {
        Some("flash") => session.flash(key, value)?,
        _ => session.set(key, value)?,
    }
    Ok(Response::text(""))
}

async fn act(request: Request, sessions: Arc<Sessions>) -> Result<Response> {
    let session = sessions.open(&request.ctx).await?;
    match request.param("action") {
        Some("regenerate") => session.regenerate(),
        Some("login") => session.regenerate_for_privilege_change(),
        Some("logout") => session.invalidate(),
        Some("fail") => {
            session.set("a", "from a failed request")?;
            return Err(Error::internal("failed"));
        }
        _ => return Err(Error::not_found()),
    }
    Ok(Response::text(""))
}

async fn boot(settings: &[(&str, serde_json::Value)]) -> Booted {
    let mut config = Config::default();
    config.set("database.connections.default.url", "sqlite::memory:");
    for (key, value) in settings {
        config.set(key, value.clone());
    }
    let templates = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../templates");
    let booted = Engine::new(config, templates).module("Probe", routes).boot().unwrap();
    let database = booted.services.get::<Connections>().unwrap().get(None).unwrap();
    Migrator::new(database, &booted.migrations).migrate().await.unwrap();
    booted
}

async fn send(booted: &Booted, path: &str, id: Option<&str>) -> Response {
    let mut request = Request::new(Method::GET, path).unwrap();
    if let Some(id) = id {
        let cookie = format!("other=1; __Host-session={id}");
        request.headers.insert(header::COOKIE, cookie.parse().unwrap());
    }
    booted.http.handle(request).await
}

// The session's, whatever else the response sets.
fn set_cookie(response: &Response) -> Option<&str> {
    let cookies = response.headers.get_all(header::SET_COOKIE);
    cookies
        .iter()
        .map(|v| v.to_str().unwrap())
        .find(|c| c.starts_with("__Host-session="))
}

fn issued(response: &Response) -> String {
    let cookie = set_cookie(response).expect("a cookie");
    cookie
        .strip_prefix("__Host-session=")
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_owned()
}

async fn read(booted: &Booted, key: &str, id: &str) -> String {
    let response = send(booted, &format!("/get/{key}"), Some(id)).await;
    String::from_utf8(response.body.to_vec()).unwrap()
}

async fn sql(booted: &Booted, statement: &str) -> Vec<lynx::Row> {
    let mut database = booted.services.get::<Connections>().unwrap().get(None).unwrap();
    database.fetch(statement, Vec::new()).await.unwrap()
}

#[tokio::test]
async fn data_survives_requests_behind_a_safe_cookie_and_a_hashed_id() {
    let booted = boot(&[]).await;

    let first = send(&booted, "/set/a/one", None).await;
    let id = issued(&first);

    assert_eq!(id.len(), 64);
    let cookie = set_cookie(&first).unwrap();
    assert!(cookie.ends_with("; Path=/; Secure; HttpOnly; SameSite=Lax"), "{cookie}");
    assert_eq!(first.headers[header::CACHE_CONTROL], "no-store");
    assert_eq!(read(&booted, "a", &id).await, "one");
    let stored = sql(&booted, "SELECT id FROM sessions").await;
    assert_eq!(stored.len(), 1);
    assert_ne!(stored[0].text("id").unwrap(), id);
}

#[tokio::test]
async fn nothing_is_stored_or_sent_unless_something_is_written() {
    let booted = boot(&[]).await;
    let planted = "a".repeat(64);

    for path in ["/untouched", "/get/a"] {
        assert!(set_cookie(&send(&booted, path, None).await).is_none(), "{path}");
    }
    assert!(sql(&booted, "SELECT id FROM sessions").await.is_empty());

    // An id the store has never seen is replaced, not adopted.
    assert_ne!(issued(&send(&booted, "/set/a/one", Some(&planted)).await), planted);
    assert_eq!(read(&booted, "a", &planted).await, "-");
}

#[tokio::test]
async fn flash_lasts_for_one_more_request() {
    let booted = boot(&[]).await;
    let id = issued(&send(&booted, "/flash/status/saved", None).await);

    assert_eq!(read(&booted, "status", &id).await, "saved");
    assert_eq!(read(&booted, "status", &id).await, "-");
}

#[tokio::test]
async fn parallel_writes_of_different_keys_both_survive() {
    let booted = boot(&[]).await;
    let id = issued(&send(&booted, "/set/a/one", None).await);

    tokio::join!(
        send(&booted, "/set/b/two", Some(&id)),
        send(&booted, "/set/c/three", Some(&id))
    );

    assert_eq!(read(&booted, "b", &id).await, "two");
    assert_eq!(read(&booted, "c", &id).await, "three");
}

#[tokio::test]
async fn regenerating_leaves_a_trail_only_for_the_grace_period() {
    let booted = boot(&[]).await;
    let old = issued(&send(&booted, "/set/a/one", None).await);

    let new = issued(&send(&booted, "/do/regenerate", Some(&old)).await);

    assert_ne!(new, old);
    assert_eq!(read(&booted, "a", &new).await, "one");
    // A request already in flight follows, and is told the new id.
    assert_eq!(issued(&send(&booted, "/get/a", Some(&old)).await), new);
    sql(
        &booted,
        "UPDATE sessions SET touched_at = touched_at - 31 WHERE successor IS NOT NULL",
    )
    .await;
    assert_eq!(read(&booted, "a", &old).await, "-");
    assert_eq!(read(&booted, "a", &new).await, "one");
}

#[tokio::test]
async fn login_and_logout_end_the_old_id_at_once() {
    let booted = boot(&[]).await;
    let anonymous = issued(&send(&booted, "/set/a/one", None).await);

    let signed_in = issued(&send(&booted, "/do/login", Some(&anonymous)).await);

    assert_eq!(read(&booted, "a", &anonymous).await, "-");
    assert_eq!(read(&booted, "a", &signed_in).await, "one");

    let out = send(&booted, "/do/logout", Some(&signed_in)).await;

    assert!(set_cookie(&out).unwrap().contains("Max-Age=0"));
    assert_eq!(read(&booted, "a", &signed_in).await, "-");
    assert!(sql(&booted, "SELECT id FROM sessions").await.is_empty());
}

#[tokio::test]
async fn a_server_error_saves_nothing() {
    let booted = boot(&[]).await;
    let id = issued(&send(&booted, "/set/a/one", None).await);

    assert_eq!(send(&booted, "/do/fail", Some(&id)).await.status, 500);

    assert_eq!(read(&booted, "a", &id).await, "one");
}

#[tokio::test]
async fn idle_and_absolute_limits_end_sessions_and_the_sweep_removes_them() {
    let booted = boot(&[("session.absolute", 10_000.into())]).await;
    let idle = issued(&send(&booted, "/set/a/one", None).await);
    sql(&booted, "UPDATE sessions SET touched_at = touched_at - 7200").await;
    assert_eq!(read(&booted, "a", &idle).await, "-");

    let old = issued(&send(&booted, "/set/a/two", None).await);
    sql(&booted, "UPDATE sessions SET created_at = created_at - 10000").await;
    assert_eq!(read(&booted, "a", &old).await, "-");

    let sessions = booted.services.get::<Sessions>().unwrap();
    assert_eq!(sessions.sweep().await.unwrap(), 2);
}

#[test]
fn an_unsafe_cookie_setting_stops_the_boot() {
    let mut config = Config::default();
    config.set("session.cookie.same_site", "None");
    config.set("session.cookie.secure", false);

    assert!(Engine::new(config, "templates").boot().is_err());
}
