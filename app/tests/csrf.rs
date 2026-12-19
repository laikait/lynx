//! CSRF protection through the real pipeline.

use std::path::PathBuf;
use std::sync::Arc;

use lynx::{
    Booted, Config, Connections, Engine, Method, Migrator, ModuleContext, Request, Response, Result, Sessions, header,
};
use module_accounts::Accounts;

const KEY: &str = "base64:MDEyMzQ1Njc4OWFiY2RlZjAxMjM0NTY3ODlhYmNkZWY=";
const NAME: &str = "__Host-XSRF-TOKEN";

fn probe(m: &mut ModuleContext) {
    m.routes(|r| {
        r.get("/page", |_: Request| async { Ok(Response::html("<p>hi</p>")) });
        r.get("/data", |_: Request| async { Ok(Response::text("hi")) });
        r.post("/act", |_: Request| async { Ok(Response::text("done")) });
        r.put("/act", |_: Request| async { Ok(Response::text("done")) });
        r.patch("/act", |_: Request| async { Ok(Response::text("done")) });
        r.delete("/act", |_: Request| async { Ok(Response::text("done")) });
        r.post("/sign-in", login);
        r.post("/hook", |_: Request| async { Ok(Response::text("done")) })
            .without_csrf();
    });
}

async fn login(request: Request, sessions: Arc<Sessions>) -> Result<Response> {
    let session = sessions.open(&request.ctx).await?;
    session.regenerate_for_privilege_change();
    session.set("user", 1)?;
    Response::redirect("/page")
}

async fn boot(settings: &[(&str, serde_json::Value)]) -> Booted {
    let mut config = Config::default();
    config.set("database.connections.default.url", "sqlite::memory:");
    config.set("security.key", KEY);
    for (key, value) in settings {
        config.set(key, value.clone());
    }
    let templates = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../templates");
    let booted = app::install(Engine::new(config, templates))
        .module("Probe", probe)
        .boot()
        .unwrap();
    let database = booted.services.get::<Connections>().unwrap().get(None).unwrap();
    Migrator::new(database, &booted.migrations).migrate().await.unwrap();
    booted
}

#[derive(Default)]
struct Send<'a> {
    cookie: Option<String>,
    form: Option<String>,
    headers: &'a [(&'static str, &'a str)],
    peer: Option<&'a str>,
}

impl Send<'_> {
    async fn to(self, booted: &Booted, method: Method, path: &str) -> Response {
        let mut request = Request::new(method, path).unwrap();
        request.headers.insert(header::HOST, "app.test:8080".parse().unwrap());
        if let Some(cookie) = self.cookie {
            request.headers.insert(header::COOKIE, cookie.parse().unwrap());
        }
        if let Some(form) = self.form {
            let kind = "application/x-www-form-urlencoded; charset=UTF-8";
            request.headers.insert(header::CONTENT_TYPE, kind.parse().unwrap());
            request.body = form.into();
        }
        for (name, value) in self.headers {
            request.headers.insert(*name, value.parse().unwrap());
        }
        request.peer = self.peer.map(|peer| peer.parse().unwrap());
        booted.http.handle(request).await
    }
}

fn body(response: &Response) -> String {
    String::from_utf8(response.body.to_vec()).unwrap()
}

/// The value the response set for that cookie.
fn set(response: &Response, name: &str) -> Option<String> {
    response
        .headers
        .get_all(header::SET_COOKIE)
        .iter()
        .filter_map(|v| v.to_str().unwrap().strip_prefix(name)?.strip_prefix('='))
        .map(|rest| rest.split(';').next().unwrap().to_owned())
        .next()
}

async fn token(booted: &Booted) -> String {
    let page = Send::default().to(booted, Method::GET, "/page").await;
    set(&page, NAME).expect("a token cookie")
}

async fn post(booted: &Booted, cookie: &str, field: &str) -> Response {
    let send = Send {
        cookie: Some(format!("{NAME}={cookie}")),
        form: Some(format!("_token={field}")),
        ..Send::default()
    };
    send.to(booted, Method::POST, "/act").await
}

#[tokio::test]
async fn the_notes_form_carries_the_token_its_cookie_holds_and_submits() {
    let booted = boot(&[]).await;
    // Only somebody logged in is shown the form. Logging in replaces the token.
    let accounts = booted.services.get::<Accounts>().unwrap();
    accounts
        .create("ada@example.test", "Ada", "correct horse battery")
        .await
        .unwrap();
    let before = token(&booted).await;
    let login = Send {
        cookie: Some(format!("{NAME}={before}")),
        form: Some(format!(
            "_token={before}&login=ada@example.test&password=correct+horse+battery"
        )),
        ..Send::default()
    };
    let login = login.to(&booted, Method::POST, "/login").await;
    let session = set(&login, "__Host-session").unwrap();

    let visit = Send {
        cookie: Some(format!("__Host-session={session}")),
        ..Send::default()
    };
    let page = visit.to(&booted, Method::GET, "/notes").await;
    let token = set(&page, NAME).unwrap();
    assert!(body(&page).contains(&format!("name=\"_token\" value=\"{token}\"")));
    let attributes = page.headers[header::SET_COOKIE].to_str().unwrap();
    assert!(
        attributes.ends_with("; Path=/; Max-Age=7200; Secure; SameSite=Lax"),
        "{attributes}"
    );

    let stored = Send {
        cookie: Some(format!("{NAME}={token}; __Host-session={session}")),
        form: Some(format!("_token={token}&title=From+a+%3Cform%3E")),
        ..Send::default()
    };
    let stored = stored.to(&booted, Method::POST, "/notes").await;
    assert_eq!(stored.status, 303);

    let back = Send {
        cookie: Some(format!("{NAME}={token}; __Host-session={session}")),
        ..Send::default()
    };
    let back = back.to(&booted, Method::GET, "/notes").await;
    assert!(body(&back).contains("Note added."));
    assert!(body(&back).contains("From a &lt;form&gt;"));
    // The browser's token is still good, so it is not replaced.
    assert_eq!(set(&back, NAME), None);

    // A blank title is a message too, naming the field.
    let blank = Send {
        cookie: Some(format!("{NAME}={token}; __Host-session={session}")),
        form: Some(format!("_token={token}&title=++")),
        ..Send::default()
    };
    assert_eq!(blank.to(&booted, Method::POST, "/notes").await.status, 303);
    let shown = Send {
        cookie: Some(format!("{NAME}={token}; __Host-session={session}")),
        ..Send::default()
    };
    let shown = shown.to(&booted, Method::GET, "/notes").await;
    assert!(body(&shown).contains("title is required"));

    // The same title again is a message, not a failure.
    let again = Send {
        cookie: Some(format!("{NAME}={token}; __Host-session={session}")),
        form: Some(format!("_token={token}&title=From+a+%3Cform%3E")),
        ..Send::default()
    };
    assert_eq!(again.to(&booted, Method::POST, "/notes").await.status, 303);
}

#[tokio::test]
async fn every_unsafe_method_needs_the_token_from_a_field_or_a_header() {
    let booted = boot(&[]).await;
    let token = token(&booted).await;
    let cookie = Some(format!("{NAME}={token}"));

    for method in [Method::POST, Method::PUT, Method::PATCH, Method::DELETE] {
        let bare = Send {
            cookie: cookie.clone(),
            ..Send::default()
        };
        assert_eq!(bare.to(&booted, method.clone(), "/act").await.status, 403, "{method}");

        for name in ["x-csrf-token", "x-xsrf-token"] {
            let headers = [(name, token.as_str())];
            let with = Send {
                cookie: cookie.clone(),
                headers: &headers,
                ..Send::default()
            };
            assert_eq!(
                with.to(&booted, method.clone(), "/act").await.status,
                200,
                "{method} {name}"
            );
        }
    }
    assert_eq!(post(&booted, &token, &token).await.status, 200);
}

#[tokio::test]
async fn a_refusal_says_what_was_missing() {
    let booted = boot(&[]).await;
    let ours = token(&booted).await;
    let other = token(&booted).await;
    let forged = "0".repeat(64);

    let none = Send::default().to(&booted, Method::POST, "/act").await;
    assert!(body(&none).contains("no __Host-XSRF-TOKEN cookie"), "{}", body(&none));
    assert!(body(&post(&booted, &ours, &other).await).contains("does not match"));
    // Matching is not enough: this application has to have signed it.
    for planted in [forged.clone(), format!("{forged}.{forged}")] {
        let refused = post(&booted, &planted, &planted).await;
        assert_eq!(refused.status, 403);
        assert!(body(&refused).contains("not issued by this application"));
    }
}

#[tokio::test]
async fn another_origin_is_refused_even_with_a_good_token() {
    let booted = boot(&[]).await;
    let token = token(&booted).await;

    for (origin, status) in [
        ("https://app.test", 200),
        ("https://APP.test:8080", 200),
        ("null", 200),
        ("https://evil.test", 403),
        ("https://app.test.evil.test", 403),
        ("garbage", 403),
    ] {
        let headers = [("origin", origin), ("x-csrf-token", token.as_str())];
        let send = Send {
            cookie: Some(format!("{NAME}={token}")),
            headers: &headers,
            ..Send::default()
        };
        assert_eq!(send.to(&booted, Method::POST, "/act").await.status, status, "{origin}");
    }
}

#[tokio::test]
async fn only_pages_get_a_cookie_and_only_unexempted_routes_are_checked() {
    let booted = boot(&[]).await;

    let data = Send::default().to(&booted, Method::GET, "/data").await;
    assert!(data.headers.get(header::SET_COOKIE).is_none());

    let hook = Send::default().to(&booted, Method::POST, "/hook").await;
    assert_eq!(hook.status, 200);
    assert!(hook.headers.get(header::SET_COOKIE).is_none());
}

#[tokio::test]
async fn signing_in_replaces_the_token() {
    let booted = boot(&[]).await;
    let before = token(&booted).await;

    let send = Send {
        cookie: Some(format!("{NAME}={before}")),
        form: Some(format!("_token={before}")),
        ..Send::default()
    };
    // A redirect is not a page, and still has to carry the new token.
    let signed_in = send.to(&booted, Method::POST, "/sign-in").await;

    assert_eq!(signed_in.status, 303);
    let after = set(&signed_in, NAME).expect("a new token");
    assert_ne!(after, before);
    assert_eq!(post(&booted, &after, &before).await.status, 403);
    assert_eq!(post(&booted, &after, &after).await.status, 200);
}

#[tokio::test]
async fn without_a_key_tokens_are_unsigned_and_still_have_to_match() {
    let booted = boot(&[("security.key", "".into())]).await;
    let token = token(&booted).await;

    assert!(!token.contains('.'));
    assert_eq!(post(&booted, &token, &token).await.status, 200);
    assert_eq!(post(&booted, &token, "something-else").await.status, 403);
}

#[tokio::test]
async fn switched_off_it_checks_nothing_and_sends_nothing() {
    let booted = boot(&[("security.csrf.enabled", false.into())]).await;

    let page = Send::default().to(&booted, Method::GET, "/notes").await;
    assert!(page.headers.get(header::SET_COOKIE).is_none());
    assert!(!body(&page).contains("_token"));
    assert_eq!(Send::default().to(&booted, Method::POST, "/act").await.status, 200);
}

#[test]
fn a_bad_key_stops_the_boot_without_repeating_it() {
    for key in ["not base64!", "base64:c2hvcnQ="] {
        let mut config = Config::default();
        config.set("security.key", key);

        let error = Engine::new(config, "templates").boot().err().unwrap().to_string();

        assert!(error.contains("security.key"), "{error}");
        assert!(!error.contains(key), "{error}");
    }
}

#[tokio::test]
async fn the_forwarded_host_is_the_site_only_when_a_trusted_proxy_sends_it() {
    // The proxy reaches this server as `app.test:8080` but the visitor asked it for shop.test.
    let booted = boot(&[("http.trusted_proxies", serde_json::json!(["10.0.0.0/8"]))]).await;
    let token = token(&booted).await;
    let post = |origin: &'static str, peer: Option<&'static str>| {
        let (booted, token) = (&booted, token.clone());
        async move {
            let headers = [
                ("origin", origin),
                ("x-csrf-token", token.as_str()),
                ("x-forwarded-host", "shop.test"),
            ];
            let send = Send {
                cookie: Some(format!("{NAME}={token}")),
                headers: &headers,
                peer,
                ..Send::default()
            };
            send.to(booted, Method::POST, "/act").await.status
        }
    };
    assert_eq!(post("https://shop.test", Some("10.0.0.1")).await, 200);
    assert_eq!(post("https://app.test", Some("10.0.0.1")).await, 403);
    // Not from a trusted proxy: the header is only what the client wrote.
    assert_eq!(post("https://shop.test", Some("198.51.100.7")).await, 403);
    assert_eq!(post("https://shop.test", None).await, 403);
    assert_eq!(post("https://app.test", Some("198.51.100.7")).await, 200);
}
