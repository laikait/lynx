//! What a module leans on: links by route name, page numbers and duplicates.

use std::path::PathBuf;
use std::sync::Arc;

use lynx::{
    Booted, Config, Connections, Engine, Method, Migrator, ModuleContext, Request, RequestContext, Response, Result,
    StatusCode, Urls, seed,
};
use module_notes::Notes;

fn probe(m: &mut ModuleContext) {
    m.routes(|r| {
        r.get("/renamed/{id}", |request: Request| async move {
            Ok(Response::text(request.page_number().to_string()))
        })
        .name("probe.show");
        // Left to `?`, the second insert is the client's mistake, not a fault.
        r.post("/twice", |request: Request, notes: Arc<Notes>| async move {
            notes.add(&request.ctx, "Twice").await?;
            Ok(Response::text("added"))
        })
        .without_csrf();
    });
}

async fn boot() -> Booted {
    let mut config = Config::default();
    config.set("database.connections.default.url", "sqlite::memory:");
    let templates = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../templates");
    let booted = app::install(Engine::new(config, templates))
        .module("Probe", probe)
        .boot()
        .unwrap();
    let database = booted.services.get::<Connections>().unwrap().get(None).unwrap();
    Migrator::new(database.clone(), &booted.migrations)
        .migrate()
        .await
        .unwrap();
    seed(&database, &booted.seeders, None).await.unwrap();
    booted
}

async fn send(booted: &Booted, method: Method, target: &str) -> (StatusCode, String) {
    let response = booted.http.handle(Request::new(method, target).unwrap()).await;
    (response.status, String::from_utf8(response.body.to_vec()).unwrap())
}

#[tokio::test]
async fn links_are_written_by_route_name() -> Result<()> {
    let booted = boot().await;
    let urls: Arc<Urls> = booted.services.get()?;
    assert_eq!(
        urls.to("probe.show", &[("id", "a b"), ("page", "2")])?,
        "/renamed/a%20b?page=2"
    );

    let notes: Arc<Notes> = booted.services.get()?;
    for n in 0..30 {
        notes.add(&RequestContext::new(), &format!("note {n}")).await?;
    }
    let (status, page) = send(&booted, Method::GET, "/notes?page=2").await;
    assert_eq!(status, StatusCode::OK);
    for link in ["action=\"/notes\"", "href=\"/notes/1\"", "href=\"/notes?page=1\""] {
        assert!(page.contains(link), "{link} in {page}");
    }

    for (query, number) in [("", "1"), ("?page=3", "3"), ("?page=0", "1"), ("?page=x", "1")] {
        let (_, body) = send(&booted, Method::GET, &format!("/renamed/7{query}")).await;
        assert_eq!(body, number, "{query}");
    }
    Ok(())
}

#[tokio::test]
async fn a_duplicate_is_a_conflict_however_close_together() {
    let booted = Arc::new(boot().await);
    let posts: Vec<_> = (0..8)
        .map(|_| {
            let booted = booted.clone();
            tokio::spawn(async move { send(&booted, Method::POST, "/twice").await })
        })
        .collect();
    let mut statuses = Vec::new();
    for post in posts {
        let (status, body) = post.await.unwrap();
        // Nothing the database said gets out.
        assert!(!body.contains("notes_title"), "{body}");
        statuses.push(status);
    }
    statuses.sort();

    assert_eq!(statuses[0], StatusCode::OK);
    assert!(statuses[1..].iter().all(|s| *s == StatusCode::CONFLICT), "{statuses:?}");
}
