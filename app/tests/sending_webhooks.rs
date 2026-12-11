//! Webhooks this application sends: signed, queued, tried again while the
//! receiver fails, and given up on when it refuses.

use std::sync::{LazyLock, Mutex};

use lynx::{
    Booted, Client, Config, Connections, Engine, Fake, Migrator, ModuleContext, Outcome, Query, Queue, Reply,
    RequestContext, WEBHOOK_REFUSED, WebhookEndpoint, WebhookLog, WebhookRefused, WebhookSender, standard_signature,
};
use serde_json::json;

const SECRET: &str = "whsec_MfKQ9r8GKYqrTwjUPD8ILPZIo2LaLaSw";

static RECEIVERS: LazyLock<Fake> = LazyLock::new(|| {
    Fake::new()
        .reply("POST https://hooks.example.com/ok", Reply::new(204))
        .reply("POST https://hooks.example.com/signed", Reply::new(204))
        .reply("POST https://hooks.example.com/flaky", Reply::new(503))
        .reply("POST https://hooks.example.com/flaky", Reply::new(200))
        .reply("POST https://hooks.example.com/gone", Reply::new(410))
        .reply("POST https://hooks.example.com/logged", Reply::new(500))
        .reply("POST https://hooks.example.com/logged", Reply::new(204))
        .reply("POST https://hooks.example.com/turned-away", Reply::new(404))
        .reply("POST https://hooks.example.com/quiet", Reply::new(204))
        .reply("POST https://hooks.example.com/fan-a", Reply::new(204))
        .reply("POST https://hooks.example.com/fan-b", Reply::new(204))
        .reply("POST https://hooks.example.com/again", Reply::new(204))
        .reply("POST https://hooks.example.com/down", Reply::new(503))
});
static REFUSED: Mutex<Vec<(String, u16)>> = Mutex::new(Vec::new());

fn probe(m: &mut ModuleContext) {
    // Every request the engine's sender makes is answered by the fake.
    m.services(|s| s.singleton(|_| Ok(Client::new().faked(&RECEIVERS))));
    m.hooks(|h| {
        h.on(WEBHOOK_REFUSED, 10, |_, refused: &WebhookRefused| {
            REFUSED.lock().unwrap().push((refused.url.clone(), refused.status));
            Ok(())
        })
    });
}

async fn boot(settings: &[(&str, serde_json::Value)]) -> Booted {
    let mut config = Config::default();
    config.set("database.connections.default.url", "sqlite::memory:");
    config.set("queue.store", "database");
    for (key, value) in settings {
        config.set(key, value.clone());
    }
    let booted = Engine::new(config, "no-such-directory")
        .module("Probe", probe)
        .boot()
        .unwrap();
    let connections = booted.services.get::<Connections>().unwrap();
    Migrator::new(connections.get(None).unwrap(), &booted.migrations)
        .migrate()
        .await
        .unwrap();
    booted
}

fn endpoint(path: &str) -> WebhookEndpoint {
    WebhookEndpoint::new(format!("https://hooks.example.com/{path}"), SECRET).keyed(path)
}

async fn send(booted: &Booted, path: &str) -> String {
    let sender = booted.services.get::<WebhookSender>().unwrap();
    sender
        .send(
            &RequestContext::new(),
            &endpoint(path),
            "invoice.paid",
            &json!({ "invoice": 7 }),
        )
        .await
        .unwrap()
}

async fn run(booted: &Booted) -> Option<Outcome> {
    booted
        .services
        .get::<Queue>()
        .unwrap()
        .run_next("default")
        .await
        .unwrap()
}

fn sent_to(path: &str) -> Vec<lynx::Recorded> {
    let url = format!("https://hooks.example.com/{path}");
    RECEIVERS.requests().into_iter().filter(|r| r.url == url).collect()
}

#[tokio::test]
async fn a_webhook_is_signed_as_standard_webhooks_and_sent_by_the_worker() {
    let booted = boot(&[]).await;
    let id = send(&booted, "signed").await;
    assert!(id.starts_with("msg_"), "{id}");
    assert!(sent_to("signed").is_empty(), "it waits for a worker");

    assert_eq!(run(&booted).await, Some(Outcome::Done));
    let sent = sent_to("signed");
    assert_eq!(sent.len(), 1);
    let request = &sent[0];
    assert_eq!(request.header("webhook-id"), Some(id.as_str()));
    assert_eq!(request.header("content-type"), Some("application/json"));
    let timestamp: u64 = request.header("webhook-timestamp").unwrap().parse().unwrap();
    assert_eq!(
        request.header("webhook-signature").unwrap(),
        standard_signature(SECRET, &id, timestamp, &request.body)
    );
    let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
    assert_eq!(body["type"], "invoice.paid");
    assert_eq!(body["data"], json!({ "invoice": 7 }));
    assert!(body["timestamp"].as_str().unwrap().ends_with('Z'));
}

#[tokio::test]
async fn a_failing_receiver_gets_the_same_message_again() {
    let booted = boot(&[]).await;
    let id = send(&booted, "flaky").await;
    assert_eq!(run(&booted).await, Some(Outcome::Retrying));
    // Past its wait.
    let connections = booted.services.get::<Connections>().unwrap();
    Query::table("jobs")
        .filter_null("failed_at")
        .update(&mut connections.get(None).unwrap(), vec![("available_at", 0.into())])
        .await
        .unwrap();
    assert_eq!(run(&booted).await, Some(Outcome::Done));
    let sent = sent_to("flaky");
    assert_eq!(sent.len(), 2);
    assert!(sent.iter().all(|r| r.header("webhook-id") == Some(id.as_str())));
}

#[tokio::test]
async fn a_receiver_that_refuses_is_not_tried_again_and_listeners_hear_of_it() {
    let booted = boot(&[]).await;
    send(&booted, "gone").await;
    assert_eq!(run(&booted).await, Some(Outcome::Done));
    assert_eq!(run(&booted).await, None);
    assert_eq!(sent_to("gone").len(), 1);
    assert!(
        REFUSED
            .lock()
            .unwrap()
            .contains(&("https://hooks.example.com/gone".to_owned(), 410))
    );
}

#[tokio::test]
async fn a_bad_endpoint_is_refused_where_it_is_given() {
    let booted = boot(&[]).await;
    let sender = booted.services.get::<WebhookSender>().unwrap();
    let ctx = RequestContext::new();
    let mut plain = endpoint("ok");
    plain.url = "http://hooks.example.com/ok".to_owned();
    let mut unsigned = endpoint("ok");
    unsigned.secret.clear();
    let mut user = endpoint("ok");
    user.url = "https://good@evil.example/".to_owned();
    for (wrong, why) in [(plain, "https"), (unsigned, "secret"), (user, "no user")] {
        let error = sender.send(&ctx, &wrong, "x", &1).await.unwrap_err();
        assert!(error.to_string().contains(why), "{error}");
    }
    let large = "x".repeat(300 * 1024);
    let error = sender.send(&ctx, &endpoint("ok"), "x", &large).await.unwrap_err();
    assert!(error.to_string().contains("max_body"), "{error}");
}

#[test]
fn private_addresses_are_never_allowed_in_production() {
    let mut config = Config::default();
    config.set("database.connections.default.url", "sqlite::memory:");
    config.set("webhooks.outgoing.allow_private", true);
    let Err(error) = Engine::new(config, "no-such-directory").boot() else {
        panic!("it booted");
    };
    assert!(error.to_string().contains("allow_private"), "{error}");
}

async fn due_now(booted: &Booted) {
    let connections = booted.services.get::<Connections>().unwrap();
    Query::table("jobs")
        .filter_null("failed_at")
        .update(&mut connections.get(None).unwrap(), vec![("available_at", 0.into())])
        .await
        .unwrap();
}

#[tokio::test]
async fn each_attempt_is_logged_under_the_endpoint_with_its_host_and_never_its_path() {
    let booted = boot(&[]).await;
    let id = send(&booted, "logged").await;
    assert_eq!(run(&booted).await, Some(Outcome::Retrying));
    due_now(&booted).await;
    assert_eq!(run(&booted).await, Some(Outcome::Done));

    let log = booted.services.get::<WebhookLog>().unwrap();
    let attempts = log.for_message(&id).await.unwrap();
    let seen: Vec<(i64, Option<i64>, &str)> = attempts
        .iter()
        .map(|a| (a.attempt, a.status, a.outcome.as_str()))
        .collect();
    assert_eq!(seen, [(1, Some(500), "failed"), (2, Some(204), "delivered")]);
    for attempt in &attempts {
        assert_eq!(attempt.host, "hooks.example.com");
        assert_eq!(attempt.event, "invoice.paid");
        assert_eq!(attempt.endpoint_key.as_deref(), Some("logged"));
        assert!(attempt.attempted_at > 0 && attempt.error.is_none());
    }
    let newest = log.for_endpoint("logged", 10).await.unwrap();
    assert_eq!(newest.iter().map(|a| a.attempt).collect::<Vec<_>>(), [2, 1]);
    assert!(log.for_endpoint("someone-else", 10).await.unwrap().is_empty());
}

#[tokio::test]
async fn a_refusal_and_no_answer_are_logged_as_such() {
    let booted = boot(&[]).await;
    let refused = send(&booted, "turned-away").await;
    assert_eq!(run(&booted).await, Some(Outcome::Done));
    let unanswered = send(&booted, "nowhere").await;
    assert_eq!(run(&booted).await, Some(Outcome::Retrying));

    let log = booted.services.get::<WebhookLog>().unwrap();
    let refused = &log.for_message(&refused).await.unwrap()[0];
    assert_eq!((refused.status, refused.outcome.as_str()), (Some(404), "refused"));
    let unanswered = &log.for_message(&unanswered).await.unwrap()[0];
    assert_eq!((unanswered.status, unanswered.outcome.as_str()), (None, "failed"));
    let error = unanswered.error.as_deref().unwrap();
    assert!(
        error.contains("hooks.example.com") && !error.contains("/nowhere"),
        "{error}"
    );
}

#[tokio::test]
async fn the_log_can_be_switched_off_and_old_attempts_are_pruned() {
    let booted = boot(&[("webhooks.outgoing.log", json!(false))]).await;
    let id = send(&booted, "quiet").await;
    assert_eq!(run(&booted).await, Some(Outcome::Done));
    let log = booted.services.get::<WebhookLog>().unwrap();
    assert!(log.for_message(&id).await.unwrap().is_empty());

    let booted = boot(&[("webhooks.outgoing.log_days", json!(1))]).await;
    let id = send(&booted, "quiet").await;
    assert_eq!(run(&booted).await, Some(Outcome::Done));
    let log = booted.services.get::<WebhookLog>().unwrap();
    assert_eq!(log.for_message(&id).await.unwrap().len(), 1);
    let now = i64::try_from(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs(),
    )
    .unwrap();
    assert_eq!(log.prune(now).await.unwrap(), 0);
    assert_eq!(log.prune(now + 2 * 86_400).await.unwrap(), 1);
    assert!(log.for_message(&id).await.unwrap().is_empty());
}

#[tokio::test]
async fn an_endpoint_key_is_checked_where_it_is_given() {
    let booted = boot(&[]).await;
    let sender = booted.services.get::<WebhookSender>().unwrap();
    for key in [String::new(), "k".repeat(192)] {
        let endpoint = endpoint("ok").keyed(key);
        let error = sender
            .send(&RequestContext::new(), &endpoint, "x", &1)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("key"), "{error}");
    }
}

#[tokio::test]
async fn the_latest_attempts_can_be_listed_and_narrowed() {
    let booted = boot(&[]).await;
    let refused = send(&booted, "turned-away").await;
    assert_eq!(run(&booted).await, Some(Outcome::Done));
    send(&booted, "ok").await;
    assert_eq!(run(&booted).await, Some(Outcome::Done));

    let log = booted.services.get::<WebhookLog>().unwrap();
    let all = log.recent(None, 10).await.unwrap();
    let keys: Vec<Option<&str>> = all.iter().map(|a| a.endpoint_key.as_deref()).collect();
    assert_eq!(keys, [Some("ok"), Some("turned-away")], "newest first");
    let only = log.recent(Some("refused"), 10).await.unwrap();
    assert_eq!(only.len(), 1);
    assert_eq!(only[0].message_id, refused);
    assert_eq!(log.recent(None, 1).await.unwrap().len(), 1);
}

// Past its wait.
async fn make_due(booted: &Booted) {
    let connections = booted.services.get::<Connections>().unwrap();
    Query::table("jobs")
        .filter_null("failed_at")
        .update(&mut connections.get(None).unwrap(), vec![("available_at", 0.into())])
        .await
        .unwrap();
}

#[tokio::test]
async fn an_event_is_sent_to_each_endpoint_with_a_message_of_its_own() {
    let booted = boot(&[]).await;
    let sender = booted.services.get::<WebhookSender>().unwrap();
    let endpoints = [
        endpoint("fan-a"),
        WebhookEndpoint::new("http://hooks.example.com/plain", SECRET),
        endpoint("fan-b"),
    ];
    let sent = sender
        .send_each(
            &RequestContext::new(),
            &endpoints,
            "invoice.paid",
            &json!({ "invoice": 7 }),
        )
        .await
        .unwrap();
    assert_eq!(sent.len(), 3);
    let (a, b) = (sent[0].as_ref().unwrap(), sent[2].as_ref().unwrap());
    assert_ne!(a, b, "each message has its own id");
    assert!(
        sent[1].as_ref().unwrap_err().to_string().contains("https"),
        "refused in its place"
    );

    assert_eq!(run(&booted).await, Some(Outcome::Done));
    assert_eq!(run(&booted).await, Some(Outcome::Done));
    assert_eq!(run(&booted).await, None, "the refused one was never queued");
    assert_eq!(sent_to("fan-a")[0].header("webhook-id"), Some(a.as_str()));
    assert_eq!(sent_to("fan-b")[0].header("webhook-id"), Some(b.as_str()));
    let log = booted.services.get::<WebhookLog>().unwrap();
    assert_eq!(log.for_endpoint("fan-a", 10).await.unwrap().len(), 1);

    // What is wrong with the event itself is wrong for all.
    let error = sender
        .send_each(&RequestContext::new(), &endpoints, "", &1)
        .await
        .unwrap_err();
    assert!(error.to_string().contains("type"), "{error}");
}

#[tokio::test]
async fn a_message_can_be_sent_again_by_hand_under_its_id() {
    let booted = boot(&[]).await;
    let sender = booted.services.get::<WebhookSender>().unwrap();
    let id = send(&booted, "again").await;
    assert_eq!(run(&booted).await, Some(Outcome::Done));

    let again = sender
        .send_again(
            &RequestContext::new(),
            &endpoint("again"),
            &id,
            "invoice.paid",
            &json!({ "invoice": 7 }),
        )
        .await
        .unwrap();
    assert_eq!(again, id);
    assert_eq!(run(&booted).await, Some(Outcome::Done));
    let sent = sent_to("again");
    assert_eq!(sent.len(), 2);
    assert!(sent.iter().all(|r| r.header("webhook-id") == Some(id.as_str())));
    let log = booted.services.get::<WebhookLog>().unwrap();
    let numbers: Vec<i64> = log.for_message(&id).await.unwrap().iter().map(|a| a.attempt).collect();
    assert_eq!(numbers, [1, 2], "the log goes on from where it was");

    for bad in ["", "abc", "msg_ x", "msg_../x"] {
        let error = sender
            .send_again(&RequestContext::new(), &endpoint("again"), bad, "x", &1)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("msg_"), "{bad}: {error}");
    }
}

#[tokio::test]
async fn webhooks_have_a_number_of_tries_of_their_own() {
    // The queue's one try would give up at once; the webhook's own are more.
    let booted = boot(&[("queue.tries", json!(1))]).await;
    send(&booted, "down").await;
    for _ in 0..7 {
        assert_eq!(run(&booted).await, Some(Outcome::Retrying));
        make_due(&booted).await;
    }
    assert_eq!(run(&booted).await, Some(Outcome::GaveUp), "the eighth is the last");
    assert_eq!(sent_to("down").len(), 8);

    let booted = boot(&[("webhooks.outgoing.tries", json!(2))]).await;
    send(&booted, "down").await;
    assert_eq!(run(&booted).await, Some(Outcome::Retrying));
    make_due(&booted).await;
    assert_eq!(run(&booted).await, Some(Outcome::GaveUp));
}
