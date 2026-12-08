//! Jobs through a booted application: run at once or by a worker, stopped when
//! they take too long, and what is stored of them. How workers share a queue is
//! in `databases.rs`.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use lynx::{
    Booted, Config, Connections, Database, Engine, Error, JOB_FAILED, JOB_FINISHED, JOB_QUEUED, JOB_STARTED, Job, Mail,
    Mailer, Migrator, ModuleContext, Outcome, Query, Queue, RequestContext, WorkOptions, Worked,
};
use serde::{Deserialize, Serialize};

const KEY: &str = "base64:MDEyMzQ1Njc4OWFiY2RlZjAxMjM0NTY3ODlhYmNkZWY=";

// What jobs were given and what hooks were told.
#[derive(Default)]
struct Seen(Mutex<Vec<String>>);

static HEARD: Mutex<Vec<String>> = Mutex::new(Vec::new());
static STARTED: AtomicUsize = AtomicUsize::new(0);

#[derive(Serialize, Deserialize)]
struct Say(String);

impl Job for Say {
    const NAME: &'static str = "probe.say";
}

#[derive(Serialize, Deserialize)]
enum Trouble {
    Error,
    Panic,
    Hang,
}

impl Job for Trouble {
    const NAME: &'static str = "probe.trouble";
    const QUEUE: &'static str = "risky";
}

// Declared by no module.
#[derive(Serialize, Deserialize)]
struct Unknown;

impl Job for Unknown {
    const NAME: &'static str = "probe.unknown";
}

fn probe(m: &mut ModuleContext) {
    m.services(|s| s.singleton(|_| Ok(Seen::default())));
    m.job(|job: Say, seen: Arc<Seen>| async move {
        seen.0.lock().unwrap().push(job.0);
        Ok(())
    });
    m.job(|job: Trouble| async move {
        match job {
            Trouble::Error => Err(Error::internal("it did not work")),
            Trouble::Panic => panic!("meant to"),
            Trouble::Hang => {
                tokio::time::sleep(Duration::from_secs(60)).await;
                Ok(())
            }
        }
    });
}

async fn boot(extra: &[(&str, &str)]) -> Booted {
    boot_with(extra, Config::default()).await
}

async fn boot_with(extra: &[(&str, &str)], mut config: Config) -> Booted {
    config.set("database.connections.default.url", "sqlite::memory:");
    for (key, value) in extra {
        config.set(key, *value);
    }
    let booted = Engine::new(config, "no-such-directory")
        .module("Probe", probe)
        .boot()
        .unwrap();
    Migrator::new(database(&booted), &booted.migrations)
        .migrate()
        .await
        .unwrap();
    booted
}

fn database(booted: &Booted) -> Database {
    booted.services.get::<Connections>().unwrap().get(None).unwrap()
}

fn queue(booted: &Booted) -> Arc<Queue> {
    booted.services.get::<Queue>().unwrap()
}

fn said(booted: &Booted) -> Vec<String> {
    booted.services.get::<Seen>().unwrap().0.lock().unwrap().clone()
}

async fn stored(booted: &Booted) -> String {
    let rows = Query::table("jobs").get(&mut database(booted)).await.unwrap();
    rows[0].text("payload").unwrap().to_owned()
}

fn listener(m: &mut ModuleContext) {
    m.hooks(|h| {
        for key in [JOB_QUEUED, JOB_STARTED, JOB_FINISHED, JOB_FAILED] {
            h.on(key, 10, move |_, job| {
                let error = job.error.as_deref().unwrap_or("-");
                HEARD
                    .lock()
                    .unwrap()
                    .push(format!("{} {} {error}", key.name(), job.name));
                Ok(())
            })?;
        }
        h.on(JOB_STARTED, 20, |_, _| {
            STARTED.fetch_add(1, Ordering::SeqCst);
            Err(Error::internal("a listener of its own"))
        })
    });
}

#[tokio::test]
async fn without_a_queue_a_job_runs_where_it_is_pushed() {
    let mut config = Config::default();
    config.set("database.connections.default.url", "sqlite::memory:");
    let booted = Engine::new(config, "no-such-directory")
        .module("Probe", probe)
        .module("Listener", listener)
        .boot()
        .unwrap();
    let (queue, ctx) = (queue(&booted), RequestContext::new());
    assert!(!queue.deferred());

    // Nothing was migrated: no table is touched. A listener that fails changes nothing.
    queue.push(&ctx, &Say("now".to_owned())).await.unwrap();
    queue
        .later(&ctx, Duration::from_secs(3600), &Say("cannot wait".to_owned()))
        .await
        .unwrap();
    let failed = queue.push(&ctx, &Trouble::Error).await;

    assert_eq!(said(&booted), ["now", "cannot wait"]);
    assert_eq!(failed.unwrap_err().to_string(), "it did not work");
    assert_eq!(STARTED.load(Ordering::SeqCst), 3);
    assert_eq!(
        HEARD.lock().unwrap()[6..],
        [
            "job.queued probe.trouble -",
            "job.started probe.trouble -",
            "job.failed probe.trouble it did not work",
        ]
    );
    assert!(queue.push(&ctx, &Unknown).await.is_err());
    assert!(queue.work(&WorkOptions::default(), async {}).await.is_err());
}

#[tokio::test]
async fn a_job_that_panics_or_hangs_does_not_take_the_worker_with_it() {
    let mut config = Config::default();
    config.set("queue.timeout", 1);
    let booted = boot_with(&[("queue.store", "database")], config).await;
    let (queue, ctx) = (queue(&booted), RequestContext::new());
    for job in [Trouble::Panic, Trouble::Hang] {
        queue.push(&ctx, &job).await.unwrap();
    }

    for _ in 0..2 {
        assert_eq!(queue.run_next("risky").await.unwrap(), Some(Outcome::Retrying));
    }

    let rows = Query::table("jobs").order_by("id").get(&mut database(&booted)).await;
    let errors: Vec<String> = rows
        .unwrap()
        .iter()
        .map(|row| row.text("error").unwrap().to_owned())
        .collect();
    assert_eq!(errors, ["it panicked", "it took longer than 1s"]);
}

#[tokio::test]
async fn a_worker_stops_when_told_or_when_it_has_done_enough() {
    let booted = boot(&[("queue.store", "database")]).await;
    let (queue, ctx) = (queue(&booted), RequestContext::new());
    for word in ["one", "two", "three"] {
        queue.push(&ctx, &Say(word.to_owned())).await.unwrap();
    }
    let done = |done| Worked {
        done,
        ..Worked::default()
    };

    // Told before it began.
    let options = WorkOptions::default();
    assert_eq!(queue.work(&options, async {}).await.unwrap(), done(0));
    let one = WorkOptions {
        max_jobs: 1,
        ..WorkOptions::default()
    };
    assert_eq!(queue.work(&one, std::future::pending()).await.unwrap(), done(1));
    let rest = WorkOptions {
        until_empty: true,
        ..WorkOptions::default()
    };
    assert_eq!(queue.work(&rest, std::future::pending()).await.unwrap(), done(2));
    // Waiting on an empty queue.
    let stop = tokio::time::sleep(Duration::from_millis(100));
    let waited = tokio::time::timeout(Duration::from_secs(10), queue.work(&options, stop));
    assert_eq!(waited.await.unwrap().unwrap(), done(0));

    // Over its memory limit it stops between jobs; without a way to read it, it does not start.
    queue.push(&ctx, &Say("four".to_owned())).await.unwrap();
    let heavy = WorkOptions {
        max_memory: 100,
        memory: || Some(200),
        until_empty: true,
        ..WorkOptions::default()
    };
    let worked = queue.work(&heavy, std::future::pending()).await.unwrap();
    assert!(worked.over_memory && worked.done == 0, "{worked:?}");
    let blind = WorkOptions {
        memory: || None,
        ..heavy.clone()
    };
    assert!(queue.work(&blind, std::future::pending()).await.is_err());
    let light = WorkOptions {
        memory: || Some(50),
        ..heavy
    };
    assert_eq!(queue.work(&light, std::future::pending()).await.unwrap(), done(1));

    assert_eq!(said(&booted), ["one", "two", "three", "four"]);
}

#[tokio::test]
async fn with_a_key_the_stored_data_is_encrypted_and_only_its_own() {
    let booted = boot(&[("queue.store", "database"), ("security.key", KEY)]).await;
    let (queue, ctx) = (queue(&booted), RequestContext::new());
    queue.push(&ctx, &Say("a private word".to_owned())).await.unwrap();
    let payload = stored(&booted).await;
    assert!(payload.starts_with("v1.") && !payload.contains("private"), "{payload}");

    // What somebody wrote into the table is not run.
    Query::table("jobs")
        .filter_not_null("id")
        .update(&mut database(&booted), vec![("payload", "\"forged\"".into())])
        .await
        .unwrap();
    assert_eq!(queue.run_next("default").await.unwrap(), Some(Outcome::Retrying));
    assert!(said(&booted).is_empty());

    queue.push(&ctx, &Say("a private word".to_owned())).await.unwrap();
    assert_eq!(queue.run_next("default").await.unwrap(), Some(Outcome::Done));
    assert_eq!(said(&booted), ["a private word"]);
}

#[tokio::test]
async fn a_mail_pushed_to_the_queue_is_sent_by_the_worker() {
    let booted = boot(&[
        ("queue.store", "database"),
        ("mail.transport", "memory"),
        ("mail.from.address", "app@example.com"),
    ])
    .await;
    let (queue, ctx) = (queue(&booted), RequestContext::new());
    let mailer = booted.services.get::<Mailer>().unwrap();
    let mail = Mail::new()
        .to_named("ana@example.com", "Ana")
        .bcc("quiet@example.com")
        .subject("Later")
        .text("Sent by a worker.")
        .attach("bytes.bin", "application/octet-stream", vec![0, 159, 146, 150]);

    queue.push(&ctx, &mail).await.unwrap();
    assert!(mailer.kept().is_empty());
    assert_eq!(queue.run_next("default").await.unwrap(), Some(Outcome::Done));

    let sent = mailer.kept().pop().unwrap();
    assert_eq!(sent.recipients, ["ana@example.com", "quiet@example.com"]);
    assert_eq!(sent.text.as_deref(), Some("Sent by a worker."));
    assert!(sent.raw.contains("AJ+Slg=="), "{}", sent.raw);

    // A mistake in building it is told to whoever pushes it.
    let wrong = Mail::new().view("hello", std::collections::HashMap::from([((1, 2), 3)]));
    assert!(queue.push(&ctx, &wrong).await.is_err());
}

#[test]
fn two_jobs_of_one_name_or_an_unknown_store_stop_the_boot() {
    fn again(m: &mut ModuleContext) {
        m.job(|_: Say| async { Ok(()) });
    }
    let twice = Engine::new(Config::default(), "no-such-directory")
        .module("Probe", probe)
        .module("Again", again)
        .boot();
    let problem = twice.err().unwrap().to_string();
    assert!(problem.contains("probe.say"), "{problem}");

    let mut config = Config::default();
    config.set("queue.store", "memory");
    assert!(Engine::new(config, "no-such-directory").boot().is_err());
}

#[tokio::test]
async fn a_job_pushed_in_a_transaction_is_queued_only_if_it_commits() {
    let booted = boot(&[("queue.store", "database")]).await;
    let queue = queue(&booted);
    let db = database(&booted);

    // Rolled back: the job never existed.
    let mut tx = db.begin().await.unwrap();
    queue
        .push_in(&RequestContext::new(), &mut tx, &Say("lost".to_owned()))
        .await
        .unwrap();
    tx.rollback().await.unwrap();
    assert_eq!(Query::table("jobs").count(&mut database(&booted)).await.unwrap(), 0);

    // Dropped without a commit, as a failed request leaves it: the same.
    let mut tx = db.begin().await.unwrap();
    queue
        .push_in(&RequestContext::new(), &mut tx, &Say("dropped".to_owned()))
        .await
        .unwrap();
    drop(tx);
    assert_eq!(Query::table("jobs").count(&mut database(&booted)).await.unwrap(), 0);

    // Committed: it is there, delayed or not, and a worker runs it.
    let mut tx = db.begin().await.unwrap();
    queue
        .push_in(&RequestContext::new(), &mut tx, &Say("kept".to_owned()))
        .await
        .unwrap();
    queue
        .later_in(
            &RequestContext::new(),
            &mut tx,
            Duration::from_secs(3600),
            &Say("later".to_owned()),
        )
        .await
        .unwrap();
    tx.commit().await.unwrap();
    assert_eq!(Query::table("jobs").count(&mut database(&booted)).await.unwrap(), 2);
    assert!(queue.run_next("default").await.unwrap().is_some());
    assert!(queue.run_next("default").await.unwrap().is_none());
    assert_eq!(said(&booted), ["kept"]);

    // A job nobody declared is refused here, and so is one in a transaction.
    let mut tx = db.begin().await.unwrap();
    assert!(queue.push_in(&RequestContext::new(), &mut tx, &Unknown).await.is_err());
}

#[tokio::test]
async fn under_sync_a_job_cannot_wait_for_a_commit_and_is_refused() {
    let booted = boot(&[]).await;
    let mut tx = database(&booted).begin().await.unwrap();
    let error = queue(&booted)
        .push_in(&RequestContext::new(), &mut tx, &Say("early".to_owned()))
        .await
        .unwrap_err();
    assert!(error.to_string().contains("queue.store"), "{error}");
    assert!(said(&booted).is_empty());
}
