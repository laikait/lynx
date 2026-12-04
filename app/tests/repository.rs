//! Pagination and typed reads against a real database.

use std::task::Poll;

use lynx::{Config, Database, Engine, Error, Executor, Method, Query, Request, StatusCode, Value};
use serde::Deserialize;

#[derive(Debug, Deserialize, PartialEq)]
struct Item {
    id: i64,
    score: i64,
    active: bool,
    note: Option<String>,
}

// Scores repeat, so that the key has to break ties.
async fn items(count: i64) -> Database {
    let mut db = Database::open("sqlite::memory:", 1).unwrap();
    db.execute(
        "CREATE TABLE items (id INTEGER PRIMARY KEY AUTOINCREMENT, score BIGINT, active BIGINT, note TEXT)",
        Vec::new(),
    )
    .await
    .unwrap();
    let rows = (0..count)
        .map(|n| vec![("score", Value::Int(n % 3)), ("active", Value::Int(n % 2))])
        .collect();
    let written = Query::table("items").insert_many(&mut db, rows).await.unwrap();
    assert_eq!(written, count as u64);
    db
}

fn ids(items: &[Item]) -> Vec<i64> {
    items.iter().map(|i| i.id).collect()
}

#[tokio::test]
async fn a_cursor_walks_every_row_once_forwards_and_back() {
    let mut db = items(23).await;
    for query in [
        Query::table("items"),
        Query::table("items").order_by("score"),
        Query::table("items").order_by_desc("score"),
        Query::table("items").order_by("score").order_by_desc("id"),
        Query::table("items")
            .order_by_desc("active")
            .order_by("score")
            .filter("id", ">", 2),
    ] {
        // Everything in one page, which needs no seeking, is what to expect.
        let all = query.cursor(&mut db, 1000, None).await.unwrap();
        assert_eq!((&all.next, &all.previous), (&None, &None));
        let all = all.read::<Item>().unwrap().items;
        let mut pages = Vec::new();
        let mut cursor = None;
        loop {
            let page = query.cursor(&mut db, 5, cursor.as_deref()).await.unwrap();
            assert_eq!(page.previous.is_some(), !pages.is_empty());
            cursor = page.next.clone();
            pages.push(page.read::<Item>().unwrap());
            if cursor.is_none() {
                break;
            }
        }
        let walked: Vec<i64> = pages.iter().flat_map(|p| ids(&p.items)).collect();
        assert_eq!(walked, ids(&all));

        // Back from the last page gives the pages already seen.
        let mut back = pages.last().unwrap().previous.clone();
        for seen in pages.iter().rev().skip(1) {
            let page = query.cursor(&mut db, 5, back.as_deref()).await.unwrap();
            back = page.previous.clone();
            assert!(page.next.is_some());
            assert_eq!(ids(&page.read::<Item>().unwrap().items), ids(&seen.items));
        }
        assert_eq!(back, None);
    }
}

#[tokio::test]
async fn a_cursor_is_good_only_for_the_order_it_was_made_for() {
    let mut db = items(10).await;
    let query = Query::table("items").select(&["active"]).order_by("score");
    // The order columns are read even when not selected.
    let first = query.cursor(&mut db, 2, Some("")).await.unwrap();
    let next = first.next.unwrap();
    query.cursor(&mut db, 2, Some(&next)).await.unwrap();

    for (query, cursor) in [
        (Query::table("items").order_by_desc("score"), next.as_str()),
        (Query::table("items"), next.as_str()),
        (query.clone(), "not a cursor"),
        (query.clone(), "e30"),
    ] {
        let refused = query.cursor(&mut db, 2, Some(cursor)).await;
        assert!(matches!(refused, Err(Error::Invalid(_))), "{cursor}");
    }
}

#[tokio::test]
async fn numbered_pages_counts_and_typed_rows() {
    let mut db = items(7).await;
    let query = Query::table("items").order_by("id");

    let page = query.page(&mut db, 3, 3).await.unwrap().read::<Item>().unwrap();
    assert_eq!(
        (page.total, page.pages, page.page, ids(&page.items)),
        (7, 3, 3, vec![7])
    );
    assert!(query.page(&mut db, u64::MAX, 3).await.unwrap().items.is_empty());
    assert_eq!(query.page(&mut db, 0, 3).await.unwrap().page, 1);

    let first: Item = query.first_as(&mut db).await.unwrap().unwrap();
    assert_eq!(
        first,
        Item {
            id: 1,
            score: 0,
            active: false,
            note: None
        }
    );

    assert_eq!(query.clone().limit(2).count(&mut db).await.unwrap(), 7);
    assert!(query.clone().filter_null("note").exists(&mut db).await.unwrap());
    assert!(!query.clone().filter_not_null("note").exists(&mut db).await.unwrap());
    assert_eq!(
        query
            .clone()
            .filter_in("id", [2, 4])
            .column(&mut db, "id")
            .await
            .unwrap(),
        [Value::Int(2), Value::Int(4)]
    );
    assert_eq!(query.value(&mut db, "score").await.unwrap(), Some(Value::Int(0)));

    let id = Query::table("items")
        .insert_id(&mut db, vec![("score", 1.into()), ("active", 1.into())])
        .await
        .unwrap();
    assert_eq!(id, 8);

    #[derive(Deserialize)]
    struct Wrong {
        #[allow(dead_code)]
        note: String,
    }
    let Err(error) = query.first_as::<Wrong>(&mut db).await else {
        panic!("read a NULL into a String");
    };
    assert!(
        error.to_string().ends_with("column \"note\" has the wrong type"),
        "{error}"
    );
}

#[tokio::test]
async fn a_bulk_insert_is_split_and_its_rows_must_agree() {
    // More values than one statement takes.
    let mut db = items(1200).await;
    assert_eq!(Query::table("items").count(&mut db).await.unwrap(), 1200);

    let uneven = vec![vec![("score", 1.into())], vec![("active", 1.into())]];
    assert!(Query::table("items").insert_many(&mut db, uneven).await.is_err());
    assert_eq!(Query::table("items").count(&mut db).await.unwrap(), 1200);
}

#[tokio::test]
async fn the_notes_page_is_paginated() {
    let mut config = Config::default();
    config.set("database.connections.default.url", "sqlite::memory:");
    config.set("Notes.page_size", 2);
    let templates = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../templates");
    let booted = app::install(Engine::new(config, templates)).boot().unwrap();
    let database = booted.services.get::<lynx::Connections>().unwrap().get(None).unwrap();
    lynx::Migrator::new(database, &booted.migrations)
        .migrate()
        .await
        .unwrap();
    let notes = booted.services.get::<module_notes::Notes>().unwrap();
    for title in ["first", "second", "third"] {
        notes.add(&lynx::RequestContext::new(), title).await.unwrap();
    }

    for (target, shown) in [
        ("/notes", "Page 1 of 2"),
        ("/notes?page=2", "Page 2 of 2"),
        ("/notes?page=x", "Page 1 of 2"),
    ] {
        let response = booted.http.handle(Request::new(Method::GET, target).unwrap()).await;
        assert_eq!(response.status, StatusCode::OK);
        let body = String::from_utf8_lossy(&response.body);
        assert!(body.contains(shown), "{target}: {body}");
    }
}

// A request that is cut off drops its query wherever it happens to be.
#[tokio::test]
async fn an_abandoned_query_does_not_lose_an_in_memory_database() {
    let db = items(3).await;
    for polls in 0..8 {
        let mut other = db.clone();
        let mut query = Box::pin(async move { Query::table("items").count(&mut other).await });
        let mut left = polls;
        std::future::poll_fn(|context| {
            if query.as_mut().poll(context).is_ready() || left == 0 {
                return Poll::Ready(());
            }
            left -= 1;
            Poll::Pending
        })
        .await;
        drop(query);

        let mut db = db.clone();
        let count = Query::table("items").count(&mut db).await;
        assert_eq!(count.unwrap(), 3, "dropped after {polls} polls");
    }
}
