//! Security headers on responses from the real pipeline.

use lynx::{Booted, Config, Engine, Method, ModuleContext, Request, Response, header};

const PROXY: &str = "10.0.0.1";

fn probe(m: &mut ModuleContext) {
    m.routes(|r| {
        r.get("/page", |_: Request| async { Ok(Response::html("<p>hello</p>")) });
        r.get("/data", |_: Request| async { Response::json(&1) });
        r.get("/own", |_: Request| async {
            let policy = header::HeaderValue::from_static("default-src 'none'");
            Ok(Response::html("").with_header(header::CONTENT_SECURITY_POLICY, policy))
        });
        r.get("/panic", |_: Request| async {
            if std::hint::black_box(true) {
                panic!("boom");
            }
            Ok(Response::text(""))
        });
    });
}

fn boot(settings: &[(&str, serde_json::Value)]) -> Booted {
    let mut config = Config::default();
    for (key, value) in settings {
        config.set(key, value.clone());
    }
    Engine::new(config, "templates").module("Probe", probe).boot().unwrap()
}

async fn get(booted: &Booted, path: &str) -> Response {
    booted.http.handle(Request::new(Method::GET, path).unwrap()).await
}

// Through a peer that says the request arrived over HTTPS.
async fn forwarded(booted: &Booted, peer: &str) -> Response {
    let mut request = Request::new(Method::GET, "/page").unwrap();
    request.peer = Some(peer.parse().unwrap());
    request.headers.insert("x-forwarded-proto", "https".parse().unwrap());
    booted.http.handle(request).await
}

#[tokio::test]
async fn every_response_gets_them_errors_included() {
    let booted = boot(&[]);
    for path in ["/page", "/data", "/missing", "/panic"] {
        let response = get(&booted, path).await;

        assert_eq!(response.headers["x-content-type-options"], "nosniff", "{path}");
        assert_eq!(response.headers["x-frame-options"], "SAMEORIGIN", "{path}");
        assert!(response.headers.contains_key("referrer-policy"), "{path}");
        assert!(response.headers.contains_key("cross-origin-opener-policy"), "{path}");
        assert!(response.headers.contains_key("permissions-policy"), "{path}");
        assert!(!response.headers.contains_key("strict-transport-security"), "{path}");
    }
}

#[tokio::test]
async fn pages_get_a_content_policy_unless_they_bring_one() {
    let booted = boot(&[]);

    let page = get(&booted, "/page").await;
    let policy = page.headers[header::CONTENT_SECURITY_POLICY].to_str().unwrap();
    assert!(policy.contains("script-src 'self';"), "{policy}");
    assert!(
        !get(&booted, "/data")
            .await
            .headers
            .contains_key(header::CONTENT_SECURITY_POLICY)
    );
    let own = get(&booted, "/own").await;
    assert_eq!(own.headers[header::CONTENT_SECURITY_POLICY], "default-src 'none'");
}

#[tokio::test]
async fn configuration_adds_replaces_and_removes() {
    let booted = boot(&[
        ("security.headers.csp", "default-src 'none'".into()),
        (
            "security.headers.extra",
            serde_json::json!({ "X-Frame-Options": "", "Referrer-Policy": "no-referrer", "X-Extra": "yes" }),
        ),
    ]);

    let response = get(&booted, "/data").await;

    assert_eq!(response.headers[header::CONTENT_SECURITY_POLICY], "default-src 'none'");
    assert!(!response.headers.contains_key("x-frame-options"));
    assert_eq!(response.headers["referrer-policy"], "no-referrer");
    assert_eq!(response.headers["x-extra"], "yes");

    let none = boot(&[("security.headers.csp", "".into())]);
    assert!(
        !get(&none, "/page")
            .await
            .headers
            .contains_key(header::CONTENT_SECURITY_POLICY)
    );
}

#[tokio::test]
async fn hsts_is_sent_only_over_https_behind_a_trusted_proxy() {
    let booted = boot(&[
        ("http.trusted_proxies", serde_json::json!([PROXY])),
        ("security.headers.hsts_days", 2.into()),
        ("security.headers.hsts_subdomains", true.into()),
    ]);

    let secure = forwarded(&booted, PROXY).await;
    assert_eq!(
        secure.headers["strict-transport-security"],
        "max-age=172800; includeSubDomains"
    );
    for response in [forwarded(&booted, "198.51.100.1").await, get(&booted, "/page").await] {
        assert!(!response.headers.contains_key("strict-transport-security"));
    }
}

#[test]
fn a_setting_that_cannot_be_used_stops_the_boot() {
    for (key, value) in [
        ("security.headers.csp", serde_json::json!("a\nb")),
        ("security.headers.csp", serde_json::json!(false)),
        ("security.headers.hsts_days", serde_json::json!("365")),
        ("security.headers.extra", serde_json::json!({ "not a name": "x" })),
        ("security.headers.extra", serde_json::json!({ "X-Number": 1 })),
    ] {
        let mut config = Config::default();
        config.set(key, value.clone());
        let Err(error) = Engine::new(config, "templates").boot() else {
            panic!("booted with {key} = {value}");
        };
        assert!(error.to_string().contains("security.headers"), "{error}");
    }
}
