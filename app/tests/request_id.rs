//! Request ids: made or taken from a trusted proxy, sent back, and in the log.

use lynx::{
    Booted, Config, Connections, Engine, Logs, Method, Migrator, ModuleContext, Query, Request, RequestId, Response,
};

const PROXY: &str = "10.0.0.1";

fn probe(m: &mut ModuleContext) {
    m.routes(|r| {
        r.get("/said", |request: Request| async move {
            tracing::warn!(target: "app", "inside the handler");
            let id = request.ctx.get::<RequestId>().expect("every request has one");
            Ok(Response::text(id.to_string()))
        });
    });
}

fn config(settings: &[(&str, serde_json::Value)]) -> Config {
    let mut config = Config::default();
    config.set("database.connections.default.url", "sqlite::memory:");
    for (key, value) in settings {
        config.set(key, value.clone());
    }
    config
}

fn boot(settings: &[(&str, serde_json::Value)]) -> Booted {
    Engine::new(config(settings), "no-such-directory")
        .module("Probe", probe)
        .boot()
        .unwrap()
}

async fn get(booted: &Booted, peer: Option<&str>, sent: &[&str]) -> Response {
    let mut request = Request::new(Method::GET, "/said").unwrap();
    request.peer = peer.map(|peer| peer.parse().unwrap());
    for id in sent {
        request.headers.append("x-request-id", id.parse().unwrap());
    }
    booted.http.handle(request).await
}

fn id_of(response: &Response) -> String {
    response.headers["x-request-id"].to_str().unwrap().to_owned()
}

fn body(response: &Response) -> String {
    String::from_utf8(response.body.to_vec()).unwrap()
}

#[tokio::test]
async fn every_response_carries_the_id_its_handler_saw() {
    let booted = boot(&[]);
    let first = get(&booted, None, &[]).await;
    let second = get(&booted, None, &[]).await;
    assert_eq!(id_of(&first).len(), 24);
    assert_eq!(id_of(&first), body(&first));
    assert_ne!(id_of(&first), id_of(&second));

    // Errors too.
    let missing = booted.http.handle(Request::new(Method::GET, "/missing").unwrap()).await;
    assert_eq!(missing.status, 404);
    assert_eq!(id_of(&missing).len(), 24);
}

#[tokio::test]
async fn an_id_from_outside_is_used_only_from_a_trusted_proxy_that_is_allowed_to_send_one() {
    let sent = "lb-0001-abcdef";
    let proxies = ("http.trusted_proxies", serde_json::json!([PROXY]));

    // Not allowed: the id is the application's own, whoever sent it.
    let booted = boot(std::slice::from_ref(&proxies));
    assert_ne!(id_of(&get(&booted, Some(PROXY), &[sent]).await), sent);

    let booted = boot(&[proxies, ("http.trust_request_ids", true.into())]);
    let response = get(&booted, Some(PROXY), &[sent]).await;
    assert_eq!((id_of(&response), body(&response)), (sent.to_owned(), sent.to_owned()));
    // A client that is not the proxy cannot choose it.
    assert_ne!(id_of(&get(&booted, Some("203.0.113.9"), &[sent]).await), sent);
    // Nor can anyone send one that could not be written into a log line, or two.
    for bad in [&["short"][..], &["has a space in it"], &[sent, "lb-0002-abcdef"]] {
        let response = get(&booted, Some(PROXY), bad).await;
        assert_eq!(id_of(&response).len(), 24, "{bad:?}");
    }
}

#[test]
fn trusting_request_ids_without_a_trusted_proxy_stops_the_boot() {
    let config = config(&[("http.trust_request_ids", true.into())]);
    let Err(error) = Engine::new(config, "no-such-directory").boot() else {
        panic!("it booted");
    };
    assert!(error.to_string().contains("http.trusted_proxies"), "{error}");
}

#[tokio::test]
async fn what_a_handler_logs_carries_the_id() {
    use tracing::instrument::WithSubscriber as _;
    use tracing_subscriber::layer::SubscriberExt as _;

    let settings = [
        ("logging.writers", serde_json::json!(["database"])),
        ("logging.level", "info".into()),
    ];
    let booted = boot(&settings);
    let connections = booted.services.get::<Connections>().unwrap();
    Migrator::new(connections.get(None).unwrap(), &booted.migrations)
        .migrate()
        .await
        .unwrap();
    let logs = Logs::new();
    logs.configure(&lynx::LogSettings::from_config(&config(&settings), None).unwrap());
    logs.attach_database(connections.clone()).unwrap();
    let subscriber = tracing_subscriber::registry().with(logs.layer());
    let response = get(&booted, None, &[]).with_subscriber(subscriber).await;
    logs.flush().await;

    let mut db = connections.get(None).unwrap();
    let rows = Query::table("logs")
        .select(&["message", "context"])
        .get(&mut db)
        .await
        .unwrap();
    let said = rows
        .iter()
        .find(|row| row.text("message").unwrap() == "inside the handler")
        .expect("the handler's line was written");
    let context: serde_json::Value = serde_json::from_str(said.text("context").unwrap()).unwrap();
    assert_eq!(context["request_id"], id_of(&response));
    logs.shutdown().await;
}
