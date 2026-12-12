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
    config.set("queue.store", "redis");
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

// Booted as another process of the same machine would be, with `queue.store` as
// given and a storage folder to keep a file in.
async fn boot_beside(store: &str, folder: &std::path::Path, tries: u64) -> Booted {
    let mut config = Config::default();
    config.set("database.connections.default.url", "sqlite::memory:");
    config.set("queue.store", store);
    config.set("queue.tries", tries);
    Engine::new(config, "no-such-directory")
        .storage(folder)
        .module("Probe", probe)
        .boot()
        .unwrap()
}

fn until_empty() -> WorkOptions {
    WorkOptions {
        until_empty: true,
        ..WorkOptions::default()
    }
}

#[tokio::test]
async fn in_memory_a_worker_of_the_same_process_takes_what_was_pushed() {
    let booted = boot_beside("memory", std::path::Path::new("unused"), 1).await;
    let (queue, ctx) = (queue(&booted), RequestContext::new());
    assert!(queue.deferred() && queue.in_this_process() && !queue.transactional());

    queue.push(&ctx, &Say("now".to_owned())).await.unwrap();
    queue
        .later(&ctx, Duration::from_secs(3600), &Say("tomorrow".to_owned()))
        .await
        .unwrap();
    queue.push(&ctx, &Trouble::Error).await.unwrap();
    let counts = queue.counts().await.unwrap();
    let held: Vec<_> = counts.iter().map(|c| (c.queue.as_str(), c.waiting)).collect();
    assert_eq!(held, [("default", 2), ("risky", 1)]);
    assert!(said(&booted).is_empty(), "nothing runs where it is pushed");

    let worked = queue.work(&until_empty(), std::future::pending()).await.unwrap();
    assert_eq!((worked.done, said(&booted)), (1, vec!["now".to_owned()]));

    // One try, so the first failure is the last: it is kept until tried again or forgotten.
    assert_eq!(queue.run_next("risky").await.unwrap(), Some(Outcome::GaveUp));
    let failed = queue.failed(10).await.unwrap();
    assert_eq!(failed.len(), 1);
    assert_eq!(failed[0].error.as_deref(), Some("it did not work"));
    assert_eq!(queue.retry(None).await.unwrap(), 1);
    assert_eq!(queue.run_next("risky").await.unwrap(), Some(Outcome::GaveUp));
    assert!(queue.forget(failed[0].id).await.unwrap());
    assert!(queue.failed(10).await.unwrap().is_empty());

    // A job inside a transaction needs a table to be a part of.
    let mut tx = database(&booted).begin().await.unwrap();
    let error = queue
        .push_in(&ctx, &mut tx, &Say("early".to_owned()))
        .await
        .unwrap_err();
    assert!(error.to_string().contains("transaction"), "{error}");
}

#[tokio::test]
async fn in_a_file_every_process_of_the_machine_shares_the_jobs() {
    let folder = std::path::PathBuf::from(format!("E:/ClaudeTemp/lynx/tmp/queue-file-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&folder);

    let web = boot_beside("file", &folder, 3).await;
    let worker = boot_beside("file", &folder, 3).await;
    let (web_queue, worker_queue, ctx) = (queue(&web), queue(&worker), RequestContext::new());
    assert!(web_queue.describe().contains("jobs.json"));

    for word in ["one", "two"] {
        web_queue.push(&ctx, &Say(word.to_owned())).await.unwrap();
    }
    web_queue.push(&ctx, &Trouble::Error).await.unwrap();
    assert!(folder.join("queue/jobs.json").is_file());
    assert!(!folder.join("queue/jobs.lock").exists(), "its lock is given back");

    // What the web process pushed, the worker runs, and the web process sees it done.
    let worked = worker_queue.work(&until_empty(), std::future::pending()).await.unwrap();
    assert_eq!(
        (worked.done, said(&worker)),
        (2, vec!["one".to_owned(), "two".to_owned()])
    );
    assert!(said(&web).is_empty());
    let counts = web_queue.counts().await.unwrap();
    assert_eq!(counts.len(), 1);
    assert_eq!((counts[0].queue.as_str(), counts[0].waiting), ("risky", 1));

    // Two workers at once never run a job twice.
    for n in 0..20 {
        web_queue.push(&ctx, &Say(format!("n{n}"))).await.unwrap();
    }
    let (a, b) = (web_queue.clone(), worker_queue.clone());
    let (one, two) = tokio::join!(
        async move { a.work(&until_empty(), std::future::pending()).await.unwrap() },
        async move { b.work(&until_empty(), std::future::pending()).await.unwrap() },
    );
    assert_eq!(one.done + two.done, 20);
    let mut ran = said(&web);
    ran.extend(said(&worker).into_iter().filter(|w| w.starts_with('n')));
    ran.sort();
    ran.dedup();
    assert_eq!(ran.len(), 20, "{ran:?}");
    assert_eq!(said(&web).len() + said(&worker).len() - 2, 20, "none ran twice");

    let _ = std::fs::remove_dir_all(&folder);
}

#[test]
fn a_relative_file_cannot_climb_out_of_the_storage_folder() {
    let mut config = Config::default();
    config.set("queue.store", "file");
    config.set("queue.file.path", "../elsewhere");
    let engine = Engine::new(config, "no-such-directory").storage("storage");
    assert!(engine.boot().err().unwrap().to_string().contains("queue.file.path"));

    let mut config = Config::default();
    config.set("queue.store", "file");
    let error = Engine::new(config, "no-such-directory").boot().err().unwrap();
    assert!(error.to_string().contains("storage folder"), "{error}");
}
