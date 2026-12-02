//! The first end-to-end slice: migration, seeder, repository, routes, command,
//! templates, a layout slot and a typed hook.

use std::sync::{Arc, LazyLock};

use lynx::{
    Config, Connections, Error, Field, HookKey, Hooks, Input, ModuleContext, Page, Query, Request, RequestContext,
    Response, Result, Schema, Sessions, Views,
};
use serde::{Deserialize, Serialize};

include!(concat!(env!("OUT_DIR"), "/embedded.rs"));

/// Fired with the title after a note has been stored.
pub const NOTE_ADDED: HookKey<String> = HookKey::new("note.added");

#[derive(Serialize, Deserialize)]
pub struct Note {
    id: i64,
    title: String,
}

/// What a note is made from, whether it comes from a form, JSON or the
/// command line.
#[derive(Deserialize)]
struct NewNote {
    title: String,
}

static NEW_NOTE: LazyLock<Schema> =
    LazyLock::new(|| Schema::new().field(Field::string("title").trim().length(1..=200)));

pub struct Notes {
    connections: Arc<Connections>,
    hooks: Arc<Hooks>,
    page_size: u64,
}

fn newest_first() -> Query {
    Query::table("notes").select(&["id", "title"]).order_by_desc("id")
}

// A repository: a service whose methods are named after what the module does.
impl Notes {
    pub async fn latest(&self) -> Result<Vec<Note>> {
        let mut db = self.connections.get(None)?;
        newest_first().limit(self.page_size).get_as(&mut db).await
    }

    pub async fn page(&self, page: u64) -> Result<Page<Note>> {
        let mut db = self.connections.get(None)?;
        newest_first().page(&mut db, page, self.page_size).await?.read()
    }

    pub async fn find(&self, id: i64) -> Result<Option<Note>> {
        let mut db = self.connections.get(None)?;
        Query::table("notes").filter("id", "=", id).first_as(&mut db).await
    }

    pub async fn titled(&self, title: &str) -> Result<bool> {
        let mut db = self.connections.get(None)?;
        Query::table("notes").filter("title", "=", title).exists(&mut db).await
    }

    pub async fn add(&self, ctx: &RequestContext, title: &str) -> Result<()> {
        let NewNote { title } = NEW_NOTE.deserialize(&serde_json::json!({ "title": title }))?;
        let mut db = self.connections.get(None)?;
        Query::table("notes")
            .insert(&mut db, vec![("title", title.as_str().into())])
            .await?;
        self.hooks.fire(NOTE_ADDED, ctx, &title).await
    }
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
                hooks: b.get::<Hooks>()?,
                page_size: b.get::<Config>()?.u64("Notes.page_size", 25),
            })
        });
    });

    m.routes(|r| {
        r.get("/notes", index).name("notes.index");
        r.post("/notes", store).name("notes.store");
        r.get("/notes/{id}", show).name("notes.show").constrain("id", r"\d+");
    });

    m.commands(|c| {
        c.add("notes:add", add)?
            .describe("Store a note.")
            .argument("title", true);
        Ok(())
    });

    m.slot_with("layout.sidebar", "@Notes/sidebar", 20, sidebar);
}

async fn index(request: Request, notes: Arc<Notes>, views: Arc<Views>, sessions: Arc<Sessions>) -> Result<Response> {
    let status = sessions.open(&request.ctx).await?.get::<String>("status");
    // Anything that is not a page number is the first page.
    let page = request.query_value("page").and_then(|p| p.parse().ok()).unwrap_or(1);
    let data = serde_json::json!({ "notes": notes.page(page).await?, "status": status });
    let page = views.render(&request.ctx, "@Notes/index", data).await?;
    Ok(Response::html(page))
}

// The CSRF token was checked before this runs.
async fn store(request: Request, notes: Arc<Notes>, sessions: Arc<Sessions>) -> Result<Response> {
    let status = match request.read::<NewNote>(&NEW_NOTE) {
        Ok(NewNote { title }) if notes.titled(&title).await? => "There is already a note with that title.".to_owned(),
        Ok(NewNote { title }) => {
            notes.add(&request.ctx, &title).await?;
            "Note added.".to_owned()
        }
        // The page says what was wrong.
        Err(Error::Invalid(problems)) => problems.to_string(),
        Err(error) => return Err(error),
    };
    sessions.open(&request.ctx).await?.flash("status", status)?;
    Response::redirect("/notes")
}

async fn show(request: Request, notes: Arc<Notes>) -> Result<Response> {
    let id = request.param_int("id")?;
    let note = notes.find(id).await?.ok_or_else(Error::not_found)?;
    Response::json(&note)
}

// The sidebar is on every page that uses the layout, so it loads its own notes.
async fn sidebar(_: RequestContext, notes: Arc<Notes>) -> Result<serde_json::Value> {
    Ok(serde_json::json!({ "recent": notes.latest().await? }))
}

async fn add(input: Input, notes: Arc<Notes>) -> Result<()> {
    let title = input.required("title")?;
    notes.add(&input.ctx, title).await?;
    println!("added \"{title}\"");
    Ok(())
}
