//! The first end-to-end slice: migration, seeder, repository, routes, command,
//! templates, a layout slot and a typed hook.

use std::sync::Arc;

use lynx::{
    Config, Connections, Error, HookKey, Hooks, Input, ModuleContext, Query, Request, RequestContext, Response, Result,
    Row, Views,
};
use serde::Serialize;

include!(concat!(env!("OUT_DIR"), "/embedded.rs"));

/// Fired with the title after a note has been stored.
pub const NOTE_ADDED: HookKey<String> = HookKey::new("note.added");

#[derive(Serialize)]
pub struct Note {
    id: i64,
    title: String,
}

pub struct Notes {
    connections: Arc<Connections>,
    hooks: Arc<Hooks>,
    page_size: u64,
}

impl Notes {
    pub async fn latest(&self) -> Result<Vec<Note>> {
        let mut db = self.connections.get(None)?;
        let rows = Query::table("notes")
            .select(&["id", "title"])
            .order_by_desc("id")
            .limit(self.page_size)
            .get(&mut db)
            .await?;
        rows.iter().map(note).collect()
    }

    pub async fn find(&self, id: i64) -> Result<Option<Note>> {
        let mut db = self.connections.get(None)?;
        let row = Query::table("notes").filter("id", "=", id).first(&mut db).await?;
        row.as_ref().map(note).transpose()
    }

    pub async fn add(&self, ctx: &RequestContext, title: &str) -> Result<()> {
        let title = title.trim();
        if title.is_empty() {
            return Err(Error::internal("a note needs a title"));
        }
        let mut db = self.connections.get(None)?;
        Query::table("notes")
            .insert(&mut db, vec![("title", title.into())])
            .await?;
        self.hooks.fire(NOTE_ADDED, ctx, &title.to_owned()).await
    }
}

fn note(row: &Row) -> Result<Note> {
    Ok(Note {
        id: row.int("id")?,
        title: row.text("title")?.to_owned(),
    })
}

pub fn module(m: &mut ModuleContext) {
    m.version("1.0.0")
        .requires("Shared", "^1.0")
        .embedded(embedded())
        .config("page_size", 25);

    m.services(|s| {
        s.singleton(|b| {
            Ok(Notes {
                connections: b.get::<Connections>()?,
                hooks: (*b.get::<Arc<Hooks>>()?).clone(),
                page_size: b.get::<Config>()?.u64("Notes.page_size", 25),
            })
        });
    });

    m.routes(|r| {
        r.get("/notes", index).name("notes.index");
        r.get("/notes/{id}", show).name("notes.show").constrain("id", r"\d+");
    });

    m.commands(|c| {
        c.add("notes:add", add)?
            .describe("Store a note.")
            .argument("title", true);
        Ok(())
    });

    m.slot("layout.sidebar", "@Notes/sidebar", 20);
}

async fn index(request: Request) -> Result<Response> {
    let notes = request.service::<Notes>()?.latest().await?;
    let page = request
        .service::<Views>()?
        .render("@Notes/index", serde_json::json!({ "notes": notes }))?;
    Ok(Response::html(page))
}

async fn show(request: Request) -> Result<Response> {
    let id = request.param_int("id")?;
    let note = request
        .service::<Notes>()?
        .find(id)
        .await?
        .ok_or_else(Error::not_found)?;
    Response::json(&note)
}

async fn add(input: Input) -> Result<()> {
    let title = input.required("title")?.to_owned();
    input.services.get::<Notes>()?.add(&input.ctx, &title).await?;
    println!("added \"{title}\"");
    Ok(())
}
