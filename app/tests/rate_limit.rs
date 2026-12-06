//! Login throttling, route limits and client addresses through the real pipeline.

use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use lynx::{
    AUTH_THROTTLED, Account, Auth, Booted, Config, Connections, Engine, Error, Limit, Method, Migrator, ModuleContext,
    RateLimiter, Request, RequestContext, Response, Result, StatusCode, header,
};
use module_accounts::Accounts;

const PASSWORD: &str = "correct horse battery";
const HERE: &str = "203.0.113.9";
const THERE: &str = "198.51.100.7";

static THROTTLED: Mutex<Vec<String>> = Mutex::new(Vec::new());

fn probe(m: &mut ModuleContext) {
    m.routes(|r| {
        r.get("/from", |request: Request| async move {
            let address = request.ctx.client_ip().map(|a| a.to_string());
            Ok(Response::text(address.unwrap_or_default()))
        });
        r.post("/try", guess).without_csrf();
        r.get("/limited", |_: Request| async { Ok(Response::text("ok")) })
            .rate_limit("2/1m");
        r.get("/other", |_: Request| async { Ok(Response::text("ok")) })
            .rate_limit("2/1m");
        r.post("/guarded", |_: Request| async { Ok(Response::text("ok")) })
            .rate_limit("1/1m");
    });
}

async fn guess(request: Request, auth: Arc<Auth>) -> Result<Response> {
    let login = request.input("login").unwrap_or_default();
    let password = request.input("password").unwrap_or_default();
    let right = auth.verify(&request.ctx, &login, &password).await?.is_some();
    Ok(Response::text(right.to_string()))
}

fn record(m: &mut ModuleContext) {
    m.hooks(|h| {
        h.on(AUTH_THROTTLED, 10, |_, name: &String| {
            THROTTLED.lock().unwrap().push(name.clone());
            Ok(())
        })
    });
}

async fn boot_with(config: Config) -> Booted {
    let mut config = config;
    config.set("database.connections.default.url", "sqlite::memory:");
    let templates = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../templates");
    let booted = app::install(Engine::new(config, templates))
        .module("Probe", probe)
        .module("Record", record)
        .boot()
        .unwrap();
    let database = booted.services.get::<Connections>().unwrap().get(None).unwrap();
    Migrator::new(database, &booted.migrations).migrate().await.unwrap();
    let accounts = booted.services.get::<Accounts>().unwrap();
    for login in ["ada@example.test", "bob@example.test"] {
        accounts.create(login, "", PASSWORD).await.unwrap();
    }
    booted
}

async fn boot() -> Booted {
    boot_with(Config::default()).await
}

// One password check from one address.
async fn verify(booted: &Booted, from: &str, login: &str, password: &str) -> Result<Option<Account>> {
    let ctx = RequestContext::new();
    if !from.is_empty() {
        ctx.set_client_ip(from.parse::<IpAddr>().unwrap());
    }
    let auth = booted.services.get::<Auth>().unwrap();
    auth.verify(&ctx, login, password).await
}

async fn fails(booted: &Booted, from: &str, login: &str) -> bool {
    matches!(verify(booted, from, login, "wrong").await, Ok(None))
}

async fn refused(booted: &Booted, from: &str, login: &str) -> bool {
    matches!(
        verify(booted, from, login, PASSWORD).await,
        Err(Error::Throttled {
            retry_after: 1..,
            limit: None
        })
    )
}

async fn succeeds(booted: &Booted, from: &str, login: &str) -> bool {
    matches!(verify(booted, from, login, PASSWORD).await, Ok(Some(_)))
}

#[tokio::test]
async fn five_failures_lock_one_account_for_one_address() {
    let booted = boot().await;
    for _ in 0..5 {
        assert!(fails(&booted, HERE, "ada@example.test").await);
    }

    assert!(
        refused(&booted, HERE, "ada@example.test").await,
        "even the right password"
    );
    assert!(refused(&booted, HERE, " ADA@example.test ").await);
    assert!(succeeds(&booted, THERE, "ada@example.test").await);
    assert!(succeeds(&booted, HERE, "bob@example.test").await);
}

#[tokio::test]
async fn the_right_password_forgives_and_successes_are_not_counted() {
    let booted = boot().await;
    for _ in 0..3 {
        for _ in 0..4 {
            assert!(fails(&booted, HERE, "ada@example.test").await);
        }
        assert!(succeeds(&booted, HERE, "ada@example.test").await);
    }
    for _ in 0..40 {
        assert!(succeeds(&booted, HERE, "bob@example.test").await);
    }
}

#[tokio::test]
async fn one_address_cannot_work_through_a_list_of_accounts() {
    let booted = boot().await;
    for n in 0..30 {
        assert!(fails(&booted, HERE, &format!("user{n}@example.test")).await, "{n}");
    }

    assert!(refused(&booted, HERE, "ada@example.test").await);
    assert!(succeeds(&booted, THERE, "ada@example.test").await);
}

#[tokio::test]
async fn many_addresses_cannot_keep_guessing_one_account() {
    let mut config = Config::default();
    config.set("auth.throttle.per_login", "3/1h");
    let booted = boot_with(config).await;
    for n in 0..3 {
        assert!(fails(&booted, &format!("192.0.2.{n}"), "bob@example.test").await);
    }

    assert!(refused(&booted, THERE, "bob@example.test").await);
    assert!(refused(&booted, "", "bob@example.test").await, "without an address too");
    assert!(THROTTLED.lock().unwrap().iter().any(|name| name == "per_login"));
}

#[tokio::test]
async fn guesses_sent_all_at_once_are_limited_too() {
    let booted = Arc::new(boot().await);
    let guesses: Vec<_> = (0..20)
        .map(|_| {
            let booted = booted.clone();
            tokio::spawn(async move { fails(&booted, HERE, "ada@example.test").await })
        })
        .collect();
    let mut checked = 0;
    for guess in guesses {
        checked += usize::from(guess.await.unwrap());
    }

    assert_eq!(checked, 5);
}

#[tokio::test]
async fn a_flood_of_other_keys_does_not_reset_a_login() {
    let booted = boot().await;
    for _ in 0..5 {
        assert!(fails(&booted, HERE, "ada@example.test").await);
    }

    // More keys than a limiter holds, each used up and outliving the login's.
    let limiter = booted.services.get::<RateLimiter>().unwrap();
    let limit = Limit::parse("1/1d").unwrap();
    for n in 0..110_000 {
        limiter.attempt(&format!("flood:{n}"), limit).await.unwrap();
    }

    assert!(refused(&booted, HERE, "ada@example.test").await);
}

#[tokio::test]
async fn the_throttle_can_be_turned_off_and_a_typo_stops_the_boot() {
    let mut config = Config::default();
    config.set("auth.throttle.enabled", false);
    let booted = boot_with(config).await;
    for _ in 0..8 {
        assert!(fails(&booted, HERE, "ada@example.test").await);
    }

    let mut config = Config::default();
    config.set("auth.throttle.per_ip", "30 per hour");
    let Err(error) = app::install(Engine::new(config, "templates")).boot() else {
        panic!("booted with an unreadable limit");
    };
    assert!(error.to_string().contains("auth.throttle.per_ip"), "{error}");
}

async fn send(booted: &Booted, method: Method, path: &str, peer: &str, forwarded: &str, form: &str) -> Response {
    let mut request = Request::new(method, path).unwrap();
    request.peer = Some(peer.parse().unwrap());
    if !forwarded.is_empty() {
        request.headers.insert("x-forwarded-for", forwarded.parse().unwrap());
    }
    if !form.is_empty() {
        let kind = "application/x-www-form-urlencoded";
        request.headers.insert(header::CONTENT_TYPE, kind.parse().unwrap());
        request.body = form.to_owned().into();
    }
    booted.http.handle(request).await
}

async fn get(booted: &Booted, path: &str, peer: &str) -> Response {
    send(booted, Method::GET, path, peer, "", "").await
}

#[tokio::test]
async fn a_route_limit_answers_429_per_route_and_client() {
    let booted = boot().await;
    for _ in 0..2 {
        assert_eq!(get(&booted, "/limited", HERE).await.status, StatusCode::OK);
    }

    let refused = get(&booted, "/limited", HERE).await;
    assert_eq!(refused.status, StatusCode::TOO_MANY_REQUESTS);
    let wait: u64 = refused.headers[header::RETRY_AFTER].to_str().unwrap().parse().unwrap();
    assert!((1..=60).contains(&wait), "{wait}");
    assert_eq!(refused.headers["ratelimit-limit"], "2");
    assert_eq!(refused.headers["ratelimit-remaining"], "0");
    assert_eq!(get(&booted, "/other", HERE).await.status, StatusCode::OK);
    assert_eq!(get(&booted, "/limited", THERE).await.status, StatusCode::OK);
}

#[tokio::test]
async fn requests_the_csrf_check_refuses_are_counted() {
    let booted = boot().await;
    let first = send(&booted, Method::POST, "/guarded", HERE, "", "").await;
    let second = send(&booted, Method::POST, "/guarded", HERE, "", "").await;

    assert_eq!(first.status, StatusCode::FORBIDDEN);
    assert_eq!(second.status, StatusCode::TOO_MANY_REQUESTS);
}

#[tokio::test]
async fn a_throttled_login_is_a_429_with_retry_after() {
    let booted = boot().await;
    let form = "login=ada@example.test&password=wrong";
    for _ in 0..5 {
        let response = send(&booted, Method::POST, "/try", HERE, "", form).await;
        assert_eq!(response.status, StatusCode::OK);
    }

    let refused = send(&booted, Method::POST, "/try", HERE, "", form).await;
    assert_eq!(refused.status, StatusCode::TOO_MANY_REQUESTS);
    assert!(refused.headers.contains_key(header::RETRY_AFTER));
    assert!(!refused.headers.contains_key("ratelimit-limit"));
}

#[tokio::test]
async fn forwarded_addresses_count_only_from_a_trusted_proxy() {
    let proxy = "10.0.0.1";
    let open = boot().await;
    let response = send(&open, Method::GET, "/from", proxy, THERE, "").await;
    assert_eq!(&response.body[..], proxy.as_bytes());

    let mut config = Config::default();
    config.set("http.trusted_proxies", serde_json::json!(["10.0.0.0/8"]));
    let behind = boot_with(config).await;
    let response = send(&behind, Method::GET, "/from", proxy, THERE, "").await;
    assert_eq!(&response.body[..], THERE.as_bytes());
}
