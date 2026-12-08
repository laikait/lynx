//! Correlation ids: a request's reaches the jobs it queues, and the jobs those
//! queue, in the `jobs` table and in what each of them logs.

use std::sync::Arc;

use lynx::{
    Booted, Config, Connections, CorrelationId, Engine, Job, Logs, Method, Migrator, ModuleContext, Query, Queue,
    Request, RequestContext, Response,
};
use serde::{Deserialize, Serialize};
use tracing::instrument::WithSubscriber as _;
use tracing_subscriber::layer::SubscriberExt as _;

const PROXY: &str = "10.0.0.1";

// Queues another of itself until `hops` runs out.
#[derive(Serialize, Deserialize)]
struct Relay {
    hops: u32,
}

impl Job for Relay {
    const NAME: &'static str = "probe.relay";
}

fn probe(m: &mut ModuleContext) {
    m.job(|job: Relay, queue: Arc<Queue>| async move {
        tracing::info!(target: "app", hops = job.hops, "relay ran");
        if job.hops > 0 {
            // A fresh context, as a handler has: the chain is carried for it.
            queue
                .push(&RequestContext::new(), &Relay { hops: job.hops - 1 })
                .await?;
        }
        Ok(())
    });
    m.routes(|r| {
        r.post("/start", |request: Request, queue: Arc<Queue>| async move {
            queue.push(&request.ctx, &Relay { hops: 1 }).await?;
            let correlation = request.ctx.get::<CorrelationId>().expect("every request has one");
            Ok(Response::text(correlation.to_string()))
        })
        .without_csrf();
    });
}

fn config(trust: bool) -> Config {
    let mut config = Config::default();
    config.set("database.connections.default.url", "sqlite::memory:");
    config.set("queue.store", "database");
    config.set("http.trusted_proxies", serde_json::json!([PROXY]));
    config.set("http.trust_request_ids", trust);
    config.set("logging.writers", vec!["database"]);
    config.set("logging.level", "info");
    config
}

async fn boot(trust: bool) -> (Booted, Logs) {
    let config = config(trust);
    let booted = Engine::new(config.clone(), "no-such-directory")
        .module("Probe", probe)
        .boot()
        .unwrap();
    let connections = booted.services.get::<Connections>().unwrap();
    Migrator::new(connections.get(None).unwrap(), &booted.migrations)
        .migrate()
        .await
        .unwrap();
    let logs = Logs::new();
    logs.configure(&lynx::LogSettings::from_config(&config, None).unwrap());
    logs.attach_database(connections).unwrap();
    (booted, logs)
}

async fn start(booted: &Booted, sent: Option<&str>) -> Response {
    let mut request = Request::new(Method::POST, "/start").unwrap();
    request.peer = Some(PROXY.parse().unwrap());
    if let Some(sent) = sent {
        request.headers.insert("x-correlation-id", sent.parse().unwrap());
    }
    booted.http.handle(request).await
}

async fn waiting(booted: &Booted) -> Vec<Option<String>> {
    let connections = booted.services.get::<Connections>().unwrap();
    let rows = Query::table("jobs")
        .select(&["correlation_id"])
        .order_by("id")
        .get(&mut connections.get(None).unwrap())
        .await
        .unwrap();
    rows.iter()
        .map(|row| row.text("correlation_id").ok().map(str::to_owned))
        .collect()
}

// Runs every waiting job, with the log layer listening.
async fn work(booted: &Booted, logs: &Logs) {
    let queue = booted.services.get::<Queue>().unwrap();
    let subscriber = tracing_subscriber::registry().with(logs.layer());
    async { while queue.run_next("default").await.unwrap().is_some() {} }
        .with_subscriber(subscriber)
        .await;
    logs.flush().await;
}

// The context of each "relay ran" line, in order.
async fn relays(booted: &Booted) -> Vec<serde_json::Value> {
    let connections = booted.services.get::<Connections>().unwrap();
    let rows = Query::table("logs")
        .select(&["context"])
        .filter("message", "=", "relay ran")
        .order_by("id")
        .get(&mut connections.get(None).unwrap())
        .await
        .unwrap();
    rows.iter()
        .map(|row| serde_json::from_str(row.text("context").unwrap()).unwrap())
        .collect()
}

#[tokio::test]
async fn a_proxys_correlation_id_follows_the_jobs_a_request_caused() {
    let (booted, logs) = boot(true).await;
    let sent = "trace-from-the-gateway";
    let response = start(&booted, Some(sent)).await;
    assert_eq!(response.status, 200, "{}", String::from_utf8_lossy(&response.body));
    assert_eq!(response.headers["x-correlation-id"], sent);
    assert_ne!(response.headers["x-request-id"], sent);
    assert_eq!(waiting(&booted).await, [Some(sent.to_owned())]);

    work(&booted, &logs).await;
    let said = relays(&booted).await;
    assert_eq!(said.len(), 2, "the job and the one it queued ran");
    for context in &said {
        assert_eq!(context["correlation_id"], sent, "{context}");
        assert!(context["job_id"].is_i64(), "{context}");
        assert_eq!(context["job"], "probe.relay", "{context}");
    }
    assert_ne!(said[0]["job_id"], said[1]["job_id"]);
    logs.shutdown().await;
}

#[tokio::test]
async fn without_one_the_request_id_is_the_correlation() {
    let (booted, logs) = boot(false).await;
    let response = start(&booted, Some("ignored-from-anyone")).await;
    let request_id = response.headers["x-request-id"].to_str().unwrap().to_owned();
    // Not sent back when it says nothing more.
    assert!(!response.headers.contains_key("x-correlation-id"));
    assert_eq!(String::from_utf8_lossy(&response.body), request_id);
    assert_eq!(waiting(&booted).await, [Some(request_id.clone())]);
    work(&booted, &logs).await;
    let said = relays(&booted).await;
    assert_eq!(said.len(), 2);
    assert!(
        said.iter().all(|c| c["correlation_id"] == request_id.as_str()),
        "{said:?}"
    );
    logs.shutdown().await;
}

#[tokio::test]
async fn a_job_queued_by_nothing_traced_starts_a_chain_of_its_own() {
    let (booted, logs) = boot(false).await;
    let queue = booted.services.get::<Queue>().unwrap();
    queue.push(&RequestContext::new(), &Relay { hops: 1 }).await.unwrap();
    assert_eq!(waiting(&booted).await, [None]);

    work(&booted, &logs).await;
    let said = relays(&booted).await;
    assert_eq!(said.len(), 2);
    let chain = said[0]["correlation_id"].as_str().unwrap();
    assert_eq!(chain.len(), 24);
    assert_eq!(said[1]["correlation_id"], chain, "the job it queued is in its chain");
    logs.shutdown().await;
}
