//! A CSV file imported in the background: bad rows rejected into a report, the
//! import resuming after a failure, and a file that changed or cannot be read.

use std::sync::atomic::{AtomicBool, Ordering};

use lynx::{
    Booted, Config, Connections, Engine, Executor, Field, Import, ImportStatus, Imports, Migrator, ModuleContext,
    Query, RequestContext, Schema, Storage,
};
use serde_json::json;

static CRASH: AtomicBool = AtomicBool::new(false);

fn probe(m: &mut ModuleContext) {
    let schema = Schema::new()
        .field(Field::string("name").trim().length(1..=20))
        .field(Field::int("age").range(0..=150).optional());
    m.import(Import::new("people", schema, |row, tx| {
        Box::pin(async move {
            let name = row["name"].as_str().unwrap_or_default().to_owned();
            // Written before the handler refuses a row: must be undone with it.
            Query::table("touched")
                .insert(tx, vec![("name", name.as_str().into())])
                .await?;
            if name == "crash" && CRASH.swap(false, Ordering::SeqCst) {
                return Err(lynx::Error::internal("the database went away"));
            }
            if name == "refused" {
                return Err(lynx::Error::Invalid(lynx::Invalid::default()));
            }
            let age = row["age"].as_i64().unwrap_or(-1);
            Query::table("people")
                .insert(tx, vec![("name", name.as_str().into()), ("age", age.into())])
                .await
                .map(drop)
        })
    }));
}

async fn boot(max_mb: u64) -> Booted {
    let mut config = Config::default();
    config.set("database.connections.default.url", "sqlite::memory:");
    config.set("queue.store", "database");
    config.set("cache.store", "memory");
    config.set("storage.disks.scratch.driver", "memory");
    config.set("imports.max_mb", max_mb);
    let booted = Engine::new(config, "no-such-directory")
        .module("Probe", probe)
        .boot()
        .unwrap();
    let mut db = booted.services.get::<Connections>().unwrap().get(None).unwrap();
    Migrator::new(db.clone(), &booted.migrations).migrate().await.unwrap();
    for sql in [
        "CREATE TABLE people (name TEXT NOT NULL UNIQUE, age INTEGER NOT NULL)",
        "CREATE TABLE touched (name TEXT NOT NULL)",
    ] {
        db.execute(sql, vec![]).await.unwrap();
    }
    booted
}

async fn put(booted: &Booted, path: &str, text: &str) {
    let disk = booted.services.get::<Storage>().unwrap().disk("scratch").unwrap();
    disk.put(path, text.to_owned()).await.unwrap();
}

async fn start(booted: &Booted, path: &str) -> lynx::Result<i64> {
    let imports = booted.services.get::<Imports>().unwrap();
    imports.start(&RequestContext::new(), "people", "scratch", path).await
}

async fn status(booted: &Booted, id: i64) -> ImportStatus {
    booted
        .services
        .get::<Imports>()
        .unwrap()
        .status(id)
        .await
        .unwrap()
        .unwrap()
}

async fn people(booted: &Booted) -> Vec<String> {
    let mut db = booted.services.get::<Connections>().unwrap().get(None).unwrap();
    let rows = Query::table("people").order_by("name").get(&mut db).await.unwrap();
    rows.iter().map(|r| r.text("name").unwrap().to_owned()).collect()
}

const FILE: &str = "name,age,ignored\r\n\
    Ann,30,x\r\n\
    ,5,x\r\n\
    Bob,200,x\r\n\
    \"Cy, Jr\",41,x\r\n\
    Ann,31,x\r\n\
    refused,1,x\r\n\
    =cmd,7,x\r\n\
    Dee,7\r\n";

#[tokio::test]
async fn good_rows_are_imported_and_bad_rows_are_reported() {
    let booted = boot(100).await;
    put(&booted, "people.csv", FILE).await;
    let id = start(&booted, "people.csv").await.unwrap();
    let queued = status(&booted, id).await;
    assert_eq!(
        (queued.state.as_str(), queued.total, queued.processed),
        ("queued", 8, 0)
    );

    booted.services.get::<Imports>().unwrap().run(id).await.unwrap();
    let done = status(&booted, id).await;
    assert_eq!(done.state, "done");
    assert_eq!((done.processed, done.accepted, done.rejected), (8, 3, 5));
    assert!(done.finished_at.is_some());
    assert_eq!(people(&booted).await, ["=cmd", "Ann", "Cy, Jr"]);

    // What a refused row wrote before it was refused is gone with it.
    let mut db = booted.services.get::<Connections>().unwrap().get(None).unwrap();
    assert_eq!(Query::table("touched").count(&mut db).await.unwrap(), 3);

    let report = booted
        .services
        .get::<Imports>()
        .unwrap()
        .report(id)
        .await
        .unwrap()
        .unwrap();
    let lines: Vec<&str> = report.lines().collect();
    assert_eq!(lines[0], "line,problem,name,age,ignored");
    assert_eq!(lines.len(), 6, "{report}");
    assert!(lines[1].starts_with("3,") && lines[1].contains("name"), "{report}");
    assert!(lines[2].starts_with("4,") && lines[2].contains("age"), "{report}");
    assert!(
        lines[3].starts_with("6,") && lines[3].contains("exists already"),
        "{report}"
    );
    assert!(
        lines[5].starts_with("9,") && lines[5].contains("2 cells and the header has 3"),
        "{report}"
    );

    // A second run of a finished import changes nothing.
    booted.services.get::<Imports>().unwrap().run(id).await.unwrap();
    assert_eq!(status(&booted, id).await.accepted, 3);
}

#[tokio::test]
async fn a_failed_import_carries_on_after_the_last_committed_row() {
    let booted = boot(100).await;
    put(&booted, "p.csv", "name,age\nAnn,1\nBob,2\ncrash,3\nDee,4\n").await;
    CRASH.store(true, Ordering::SeqCst);
    let id = start(&booted, "p.csv").await.unwrap();
    let imports = booted.services.get::<Imports>().unwrap();

    assert!(imports.run(id).await.is_err());
    let stopped = status(&booted, id).await;
    assert_eq!(
        (stopped.state.as_str(), stopped.processed, stopped.accepted),
        ("failed", 2, 2)
    );
    // The reason is for the log: a failed import's status tells a client nothing private.
    assert!(!stopped.error.unwrap().contains("database"));
    assert_eq!(people(&booted).await, ["Ann", "Bob"]);

    imports.run(id).await.unwrap();
    let done = status(&booted, id).await;
    assert_eq!(
        (done.state.as_str(), done.processed, done.accepted, done.rejected),
        ("done", 4, 4, 0)
    );
    assert_eq!(people(&booted).await, ["Ann", "Bob", "Dee", "crash"]);
}

#[tokio::test]
async fn a_file_that_changes_between_runs_stops_the_import() {
    let booted = boot(100).await;
    put(&booted, "p.csv", "name,age\nAnn,1\n").await;
    let id = start(&booted, "p.csv").await.unwrap();
    put(&booted, "p.csv", "name,age\nAnn,1\nBob,2\n").await;
    // A failure a retry cannot cure is not an error for the queue to repeat.
    booted.services.get::<Imports>().unwrap().run(id).await.unwrap();
    let stopped = status(&booted, id).await;
    assert_eq!((stopped.state.as_str(), stopped.processed), ("failed", 0));
    assert!(stopped.error.unwrap().contains("changed"));
    assert!(people(&booted).await.is_empty());
}

#[tokio::test]
async fn a_file_that_cannot_be_imported_is_refused_when_it_is_started() {
    let booted = boot(1).await;
    for (name, text, why) in [
        ("empty.csv", String::new(), "empty"),
        ("dup.csv", "name,name\na,b\n".to_owned(), "twice"),
        ("blank.csv", "name,\na,b\n".to_owned(), "no name"),
        ("missing.csv", "age\n1\n".to_owned(), "no column name"),
        ("quote.csv", "name\n\"a\n".to_owned(), "never closed"),
        (
            "big.csv",
            format!("name\n{}", "a".repeat(1024 * 1024 + 1)),
            "larger than 1 MB",
        ),
    ] {
        put(&booted, name, &text).await;
        let error = start(&booted, name).await.unwrap_err();
        assert!(
            matches!(&error, lynx::Error::Http { status: 422, message } if message.contains(why)),
            "{name}: {error}"
        );
    }
    let disk = booted.services.get::<Storage>().unwrap().disk("scratch").unwrap();
    disk.put("bin.csv", vec![0xff_u8, 0xfe, 0x00]).await.unwrap();
    assert!(start(&booted, "bin.csv").await.is_err());
    // Nothing was queued for any of them, and nothing is imported without a declaration.
    let mut db = booted.services.get::<Connections>().unwrap().get(None).unwrap();
    assert_eq!(Query::table("csv_imports").count(&mut db).await.unwrap(), 0);
    let imports = booted.services.get::<Imports>().unwrap();
    assert!(
        imports
            .start(&RequestContext::new(), "orders", "scratch", "empty.csv")
            .await
            .is_err()
    );
    assert!(imports.status(99).await.unwrap().is_none());
    assert!(imports.report(99).await.unwrap().is_none());
    let _ = json!(null);
}

#[tokio::test]
async fn old_records_are_pruned_and_recent_ones_stay() {
    let booted = boot(100).await;
    let mut db = booted.services.get::<Connections>().unwrap().get(None).unwrap();
    let fresh = i64::MAX / 2;
    for (state, finished) in [("done", 0), ("failed", 0), ("running", 0), ("done", fresh)] {
        let id = Query::table("csv_imports")
            .insert_id(
                &mut db,
                vec![
                    ("kind", "people".into()),
                    ("disk", "scratch".into()),
                    ("file", "f.csv".into()),
                    ("fingerprint", "x".into()),
                    ("headers", "[]".into()),
                    ("state", state.into()),
                    ("total", 0.into()),
                    ("processed", 0.into()),
                    ("accepted", 0.into()),
                    ("rejected", 0.into()),
                    ("created_at", 0.into()),
                    ("finished_at", finished.into()),
                ],
            )
            .await
            .unwrap();
        let row = vec![
            ("import_id", id.into()),
            ("line", 2.into()),
            ("problem", "p".into()),
            ("cells", "[]".into()),
        ];
        Query::table("csv_import_rejections")
            .insert(&mut db, row)
            .await
            .unwrap();
    }
    let imports = booted.services.get::<Imports>().unwrap();
    assert_eq!(imports.prune(1).await.unwrap(), 2);
    assert_eq!(Query::table("csv_imports").count(&mut db).await.unwrap(), 2);
    assert_eq!(Query::table("csv_import_rejections").count(&mut db).await.unwrap(), 2);

    for (table, column, id) in [
        ("webhook_inbox", "received_at", Some("a")),
        ("audit_history", "occurred_at", None),
    ] {
        for at in [0, fresh] {
            let mut row = vec![(column, at.into())];
            match id {
                Some(_) => row.extend([("id", format!("i{at}").into()), ("source", "s".into())]),
                None => row.extend([
                    ("reference", format!("r{at}").into()),
                    ("actor", "a".into()),
                    ("action", "a".into()),
                    ("entity", "e".into()),
                    ("entity_id", "1".into()),
                    ("before_data", "null".into()),
                    ("after_data", "null".into()),
                ]),
            }
            Query::table(table).insert(&mut db, row).await.unwrap();
        }
    }
    let connections = booted.services.get::<Connections>().unwrap();
    assert_eq!(booted.services.get::<lynx::Inbox>().unwrap().prune(1).await.unwrap(), 1);
    assert_eq!(
        booted
            .services
            .get::<lynx::Audit>()
            .unwrap()
            .prune(&connections, 1)
            .await
            .unwrap(),
        1
    );
    assert_eq!(Query::table("webhook_inbox").count(&mut db).await.unwrap(), 1);
    assert_eq!(Query::table("audit_history").count(&mut db).await.unwrap(), 1);
}
