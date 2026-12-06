//! Webhooks arriving at a booted application, and a handler that calls another service.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, Mutex};

use lynx::{
    Booted, Client, ClientSent, Config, Engine, Error, Fake, HTTP_SENT, Method, ModuleContext, Reply, Request,
    Response, Result, StatusCode, Webhooks, header, standard_signature,
};
use serde_json::json;

const NOW: u64 = 1_614_265_330;
static HANDLED: AtomicUsize = AtomicUsize::new(0);
static CALLS: Mutex<Vec<(String, Option<u16>)>> = Mutex::new(Vec::new());
static REMOTE: LazyLock<Fake> = LazyLock::new(|| {
    Fake::new().reply(
        "POST https://api.example.com/charges",
        Reply::new(201).json(&json!({"id": "ch_9"})),
    )
});

fn probe(m: &mut ModuleContext) {
    m.hooks(|h| {
        h.on(HTTP_SENT, 10, |_, sent: &ClientSent| {
            CALLS.lock().unwrap().push((sent.host.clone(), sent.status));
            Ok(())
        })
    });
    m.routes(|r| {
        r.post("/hooks/{source}", receive).without_csrf();
        r.post("/charge", charge).without_csrf();
    });
}

async fn receive(request: Request, webhooks: Arc<Webhooks>) -> Result<Response> {
    let source = request.param("source").unwrap_or_default().to_owned();
    let delivery = webhooks.receive(&source, &request).await?;
    if delivery.duplicate {
        return Ok(Response::text("duplicate"));
    }
    HANDLED.fetch_add(1, Ordering::SeqCst);
    Ok(Response::text(delivery.kind.unwrap_or_default()))
}

async fn charge(_: Request, client: Arc<Client>) -> Result<Response> {
    let charge = client
        .faked(&REMOTE)
        .bearer("sk_test")?
        .post("https://api.example.com/charges")
        .json(&json!({"amount": 500}))
        .send()
        .await?
        .error_for_status()?;
    Ok(Response::text(
        charge
            .json_at("id")
            .and_then(|v| v.as_str().map(str::to_owned))
            .unwrap_or_default(),
    ))
}

fn boot() -> Booted {
    let mut config = Config::default();
    config.set("database.connections.default.url", "sqlite::memory:");
    config.set("webhooks.sources.resend.format", "standard");
    config.set(
        "webhooks.sources.resend.secret",
        "whsec_MfKQ9r8GKYqrTwjUPD8ILPZIo2LaLaSw",
    );
    config.set("webhooks.sources.resend.tolerance", u64::MAX / 2);
    Engine::new(config, "no-such-directory")
        .module("Probe", probe)
        .boot()
        .unwrap()
}

fn delivery(id: &str, body: &str, secret_ok: bool) -> Request {
    let mut request = Request::new(Method::POST, "/hooks/resend").unwrap();
    let secret = if secret_ok {
        "whsec_MfKQ9r8GKYqrTwjUPD8ILPZIo2LaLaSw"
    } else {
        "whsec_bm90IHRoZSBzZWNyZXQ="
    };
    // Far from now: the app's own clock decides, and the tolerance above is huge.
    let signature = standard_signature(secret, id, NOW, body.as_bytes());
    for (name, value) in [
        ("webhook-id", id),
        ("webhook-timestamp", &NOW.to_string()),
        ("webhook-signature", &signature),
    ] {
        request.headers.insert(
            header::HeaderName::from_bytes(name.as_bytes()).unwrap(),
            header::HeaderValue::from_str(value).unwrap(),
        );
    }
    request.body = body.to_owned().into();
    request
}

#[tokio::test]
async fn a_signed_delivery_is_handled_once_and_a_forged_one_is_refused() {
    let booted = boot();
    let before = HANDLED.load(Ordering::SeqCst);

    let response = booted
        .http
        .handle(delivery("msg_1", r#"{"type":"email.sent"}"#, true))
        .await;
    assert_eq!(
        (response.status, response.body.as_ref()),
        (StatusCode::OK, b"email.sent".as_slice())
    );
    // The sender tried again: it is told all is well, and nothing is done twice.
    let response = booted
        .http
        .handle(delivery("msg_1", r#"{"type":"email.sent"}"#, true))
        .await;
    assert_eq!(
        (response.status, response.body.as_ref()),
        (StatusCode::OK, b"duplicate".as_slice())
    );
    assert_eq!(HANDLED.load(Ordering::SeqCst), before + 1);

    let response = booted
        .http
        .handle(delivery("msg_2", r#"{"type":"email.sent"}"#, false))
        .await;
    assert_eq!(response.status, StatusCode::BAD_REQUEST);
    assert_eq!(HANDLED.load(Ordering::SeqCst), before + 1);

    // A source nobody configured is the application's mistake, not the sender's.
    let mut request = delivery("msg_3", "{}", true);
    request.path = "/hooks/nobody".to_owned();
    let response = booted.http.handle(request).await;
    assert_eq!(response.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert!(!String::from_utf8_lossy(&response.body).contains("resend"));
}

#[tokio::test]
async fn a_handler_calls_another_service_and_the_call_is_announced() {
    let booted = boot();
    let response = booted.http.handle(Request::new(Method::POST, "/charge").unwrap()).await;
    assert_eq!(
        (response.status, response.body.as_ref()),
        (StatusCode::OK, b"ch_9".as_slice())
    );
    assert!(
        CALLS
            .lock()
            .unwrap()
            .contains(&("api.example.com".to_owned(), Some(201)))
    );
    let sent = REMOTE.requests();
    assert_eq!(sent.last().unwrap().header("authorization"), Some("Bearer sk_test"));
    assert_eq!(sent.last().unwrap().text(), r#"{"amount":500}"#);
}

#[test]
fn a_source_without_a_secret_stops_the_boot() {
    let mut config = Config::default();
    config.set("database.connections.default.url", "sqlite::memory:");
    config.set("webhooks.sources.stripe.format", "stripe");
    let error = Engine::new(config, "no-such-directory")
        .boot()
        .err()
        .expect("it should not boot");
    assert!(
        matches!(&error, Error::Boot(m) if m.contains("WEBHOOK_STRIPE_SECRET")),
        "{error}"
    );
}
