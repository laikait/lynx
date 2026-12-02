//! Schemas on requests to the real pipeline.

use std::sync::{Arc, LazyLock};

use lynx::{
    Booted, Config, Engine, Field, Method, ModuleContext, Request, Response, Result, Schema, StatusCode, header,
};
use serde::{Deserialize, Serialize};

#[derive(Deserialize, Serialize)]
struct Signup {
    email: String,
    age: Option<i64>,
    tags: Vec<String>,
}

static SIGNUP: LazyLock<Schema> = LazyLock::new(|| {
    Schema::new()
        .field(
            Field::string("email")
                .trim()
                .check("an email address", |v| v.contains('@')),
        )
        .field(Field::int("age").optional().range(18..))
        .field(Field::list("tags", Field::string("tag")).default(serde_json::json!([])))
});

async fn signup(request: Request) -> Result<Response> {
    Response::json(&request.read::<Signup>(&SIGNUP)?)
}

fn probe(m: &mut ModuleContext) {
    m.routes(|r| {
        r.post("/signup", signup).without_csrf();
    });
}

fn boot() -> Booted {
    Engine::new(Config::default(), "templates")
        .module("Probe", probe)
        .boot()
        .unwrap()
}

async fn post(booted: &Booted, kind: &str, accept: &str, body: &str) -> (StatusCode, String) {
    let mut request = Request::new(Method::POST, "/signup").unwrap();
    request.headers.insert(header::CONTENT_TYPE, kind.parse().unwrap());
    request.headers.insert(header::ACCEPT, accept.parse().unwrap());
    request.body = body.to_owned().into();
    let response = booted.http.handle(request).await;
    (response.status, String::from_utf8_lossy(&response.body).into_owned())
}

const JSON: &str = "application/json";
const FORM: &str = "application/x-www-form-urlencoded; charset=UTF-8";

#[tokio::test]
async fn forms_and_json_are_read_alike_and_unknown_keys_dropped() {
    let booted = boot();
    let expected = r#"{"email":"ada@example.test","age":36,"tags":["a","b"]}"#;

    for (kind, body) in [
        (FORM, "email=+ada%40example.test+&age=36&tags=a&tags=b&admin=1"),
        (
            "application/vnd.api+json",
            r#"{"email":"ada@example.test","age":36,"tags":["a","b"],"admin":true}"#,
        ),
    ] {
        assert_eq!(
            post(&booted, kind, JSON, body).await,
            (StatusCode::OK, expected.to_owned())
        );
    }
}

#[tokio::test]
async fn what_is_wrong_is_a_400_naming_every_field() {
    let booted = boot();

    let (status, body) = post(&booted, JSON, JSON, r#"{"age":"3","tags":["a",null]}"#).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let body: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(
        body["fields"],
        serde_json::json!({
            "age": ["must be at least 18"], "email": ["is required"], "tags.1": ["must not be null"],
        })
    );

    let (status, body) = post(&booted, FORM, "text/html", "email=nobody&age=").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(body.ends_with("\nemail must be an email address"), "{body}");
}

#[tokio::test]
async fn a_body_that_cannot_be_read_is_refused() {
    let booted = boot();
    assert_eq!(post(&booted, JSON, JSON, "{").await.0, StatusCode::BAD_REQUEST);
    assert_eq!(
        post(&booted, "text/plain", JSON, "email=a@b").await.0,
        StatusCode::UNSUPPORTED_MEDIA_TYPE
    );
    // No body at all is simply a body with nothing in it.
    let (status, body) = post(&booted, JSON, JSON, "").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(body.contains("is required"), "{body}");
}

#[tokio::test]
async fn a_note_is_checked_the_same_from_the_command_line() {
    let mut config = Config::default();
    config.set("database.connections.default.url", "sqlite::memory:");
    let booted = app::install(Engine::new(config, "templates")).boot().unwrap();
    let notes: Arc<module_notes::Notes> = booted.services.get().unwrap();
    let ctx = lynx::RequestContext::new();

    for (title, expected) in [
        ("   ", "title must be at least 1 character long"),
        (&"x".repeat(201), "title must be at most 200 characters long"),
    ] {
        let error = notes.add(&ctx, title).await.unwrap_err();
        assert_eq!(error.to_string(), expected);
    }
}
