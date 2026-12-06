//! The audit trail, and the webhook inbox that hands each delivery to the queue once.

use std::sync::{Arc, Mutex};

use lynx::{
    Audit, AuditChange, Booted, Config, Connections, Engine, Inbox, Job, Method, Migrator, ModuleContext, Query, Queue,
    Request, RequestContext, Webhooks, standard_signature,
};
use serde::{Deserialize, Serialize};
use serde_json::json;

const NOW: u64 = 1_614_265_330;
const SECRET: &str = "whsec_MfKQ9r8GKYqrTwjUPD8ILPZIo2LaLaSw";

#[derive(Default)]
struct Handled(Mutex<Vec<String>>);

#[derive(Serialize, Deserialize)]
struct Event(String);

impl Job for Event {
    const NAME: &'static str = "probe.event";
}

fn probe(m: &mut ModuleContext) {
    m.services(|s| s.singleton(|_| Ok(Handled::default())));
    m.job(|event: Event, handled: Arc<Handled>| async move {
        if event.0 == "boom" {
            return Err(lynx::Error::internal("it failed"));
        }
        handled.0.lock().unwrap().push(event.0);
        Ok(())
    });
}

async fn boot(store: &str) -> Booted {
    let mut config = Config::default();
    config.set("database.connections.default.url", "sqlite::memory:");
    config.set("queue.store", store);
    config.set("webhooks.sources.resend.format", "standard");
    config.set("webhooks.sources.resend.secret", SECRET);
    config.set("webhooks.sources.resend.tolerance", u64::MAX / 2);
    config.set("cache.store", "memory");
    let booted = Engine::new(config, "no-such-directory")
        .module("Probe", probe)
        .boot()
        .unwrap();
    let db = booted.services.get::<Connections>().unwrap().get(None).unwrap();
    Migrator::new(db, &booted.migrations).migrate().await.unwrap();
    booted
}

fn delivery(id: &str, body: &str) -> Request {
    let mut request = Request::new(Method::POST, "/hooks/resend").unwrap();
    let signature = standard_signature(SECRET, id, NOW, body.as_bytes());
    for (name, value) in [
        ("webhook-id", id),
        ("webhook-timestamp", &NOW.to_string()),
        ("webhook-signature", &signature),
    ] {
        request.headers.insert(name, value.parse().unwrap());
    }
    request.body = body.to_owned().into();
    request
}

fn handled(booted: &Booted) -> Vec<String> {
    booted.services.get::<Handled>().unwrap().0.lock().unwrap().clone()
}

async fn count(booted: &Booted, table: &str) -> u64 {
    let mut db = booted.services.get::<Connections>().unwrap().get(None).unwrap();
    Query::table(table).count(&mut db).await.unwrap()
}

#[tokio::test]
async fn an_audit_entry_commits_or_rolls_back_with_its_change() {
    let booted = boot("sync").await;
    let audit = booted.services.get::<Audit>().unwrap();
    let mut db = booted.services.get::<Connections>().unwrap().get(None).unwrap();

    let mut tx = db.begin().await.unwrap();
    let change = || AuditChange::new("ann", "update", "invoice", 7);
    audit
        .record(
            &mut tx,
            change().before(json!({"total": 10})).after(json!({"total": 12})),
        )
        .await
        .unwrap();
    tx.rollback().await.unwrap();
    assert_eq!(count(&booted, "audit_history").await, 0);

    let mut tx = db.begin().await.unwrap();
    audit
        .record(
            &mut tx,
            change()
                .before(json!({"total": 10, "card_number": "4242", "note": "x"}))
                .after(json!({"total": 12, "api_token": "abc"})),
        )
        .await
        .unwrap();
    let deleted = AuditChange::new("bob", "delete", "invoice", 7).before(json!({"total": 12}));
    audit.record(&mut tx, deleted).await.unwrap();
    let created = AuditChange::new("bob", "create", "invoice", 8).after(json!({"total": 1}));
    audit.record(&mut tx, created).await.unwrap();
    tx.commit().await.unwrap();

    let history = audit.history(&mut db, "invoice", 7, 100).await.unwrap();
    assert_eq!(history.len(), 2);
    // Newest first; secrets never kept.
    assert_eq!(
        (history[0].actor.as_str(), history[0].action.as_str()),
        ("bob", "delete")
    );
    assert!(history[0].after().is_null());
    assert_eq!(history[1].before()["total"], 10);
    assert_eq!(history[1].before()["card_number"], "[redacted]");
    assert_eq!(history[1].after()["api_token"], "[redacted]");
    assert_eq!(history[1].before()["note"], "x");
    // Another record has its own.
    assert_eq!(audit.history(&mut db, "invoice", 8, 100).await.unwrap().len(), 1);
}

#[tokio::test]
async fn a_delivery_is_queued_once_however_often_it_is_sent() {
    for store in ["database", "sync"] {
        let booted = boot(store).await;
        let (webhooks, inbox) = (
            booted.services.get::<Webhooks>().unwrap(),
            booted.services.get::<Inbox>().unwrap(),
        );
        let ctx = RequestContext::new();
        let first = webhooks.verify("resend", &delivery("msg_1", "{\"n\":1}")).unwrap();
        assert!(
            inbox.accept(&ctx, &first, &Event("one".to_owned())).await.unwrap(),
            "{store}"
        );
        // The same delivery sent again, and once more.
        for _ in 0..2 {
            let again = webhooks.verify("resend", &delivery("msg_1", "{\"n\":1}")).unwrap();
            assert!(
                !inbox.accept(&ctx, &again, &Event("one".to_owned())).await.unwrap(),
                "{store}"
            );
        }
        let second = webhooks.verify("resend", &delivery("msg_2", "{\"n\":2}")).unwrap();
        assert!(inbox.accept(&ctx, &second, &Event("two".to_owned())).await.unwrap());
        assert_eq!(count(&booted, "webhook_inbox").await, 2, "{store}");

        if store == "database" {
            let queue = booted.services.get::<Queue>().unwrap();
            assert!(handled(&booted).is_empty());
            while queue.run_next("default").await.unwrap().is_some() {}
        }
        assert_eq!(handled(&booted), ["one", "two"], "{store}");
    }
}

#[tokio::test]
async fn under_sync_a_delivery_whose_job_failed_is_let_go_so_the_retry_runs() {
    let booted = boot("sync").await;
    let (webhooks, inbox) = (
        booted.services.get::<Webhooks>().unwrap(),
        booted.services.get::<Inbox>().unwrap(),
    );
    let ctx = RequestContext::new();
    let verify = || webhooks.verify("resend", &delivery("msg_9", "{}")).unwrap();
    assert!(inbox.accept(&ctx, &verify(), &Event("boom".to_owned())).await.is_err());
    assert_eq!(count(&booted, "webhook_inbox").await, 0);
    assert!(inbox.accept(&ctx, &verify(), &Event("fine".to_owned())).await.unwrap());
    assert_eq!(handled(&booted), ["fine"]);
}
