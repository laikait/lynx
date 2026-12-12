//! The first end-to-end slice: migration, seeder, model, repository, routes,
//! command, templates, a layout slot, a typed hook and MCP tools.

use std::sync::{Arc, LazyLock};

use lynx::{
    Auth, Config, Connections, Database, Error, Field, HookKey, Hooks, Input, McpContent, McpResource, McpTool, Model,
    ModuleContext, Page, Query, ReadCall, Request, RequestContext, Response, Result, Schema, Sessions, ToolCall,
    ToolReply, Tracked, Urls, Views,
};
use serde::{Deserialize, Serialize};

include!(concat!(env!("OUT_DIR"), "/embedded.rs"));

/// Fired with the title after a note has been stored.
pub const NOTE_ADDED: HookKey<String> = HookKey::new("note.added");

#[derive(Serialize, Deserialize)]
pub struct Note {
    id: Option<i64>,
    title: String,
}

impl Model for Note {
    const TABLE: &'static str = "notes";
    type Id = i64;
    const COLUMNS: &'static [&'static str] = &["id", "title"];

    fn id_mut(&mut self) -> &mut Option<i64> {
        &mut self.id
    }
}

/// What a note is made from, whether it comes from a form, JSON or the
/// command line.
#[derive(Serialize, Deserialize)]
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
    Query::table(Note::TABLE).select(Note::COLUMNS).order_by_desc("id")
}

// A repository: a service whose methods are named after what the module does.
impl Notes {
    fn db(&self) -> Result<Database> {
        self.connections.get(None)
    }

    pub async fn latest(&self) -> Result<Vec<Note>> {
        newest_first().limit(self.page_size).get_as(&mut self.db()?).await
    }

    pub async fn page(&self, page: u64) -> Result<Page<Note>> {
        let rows = newest_first().page(&mut self.db()?, page, self.page_size).await?;
        rows.read()
    }

    pub async fn find(&self, id: i64) -> Result<Option<Note>> {
        let note = lynx::find::<Note>(&mut self.db()?, id).await?;
        Ok(note.map(Tracked::into_inner))
    }

    /// `Error::Duplicate` if there is already a note with that title: the
    /// database decides, so two requests at once cannot both pass.
    pub async fn add(&self, ctx: &RequestContext, title: &str) -> Result<()> {
        let new = NEW_NOTE.check(&NewNote {
            title: title.to_owned(),
        })?;
        let mut note = Tracked::new(Note {
            id: None,
            title: new.title,
        });
        lynx::store(&mut self.db()?, &mut note).await?;
        self.hooks.fire(NOTE_ADDED, ctx, &note.title).await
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
        // Anyone may read; adding takes a login.
        r.post("/notes", store).name("notes.store").auth();
        r.get("/notes/{id}", show).name("notes.show").constrain("id", r"\d+");
    });

    m.commands(|c| {
        c.add("notes:add", add)?
            .describe("Store a note.")
            .argument("title", true);
        Ok(())
    });

    m.slot_with("layout.sidebar", "@Notes/sidebar", 20, sidebar);

    // What an AI client may do. Reading is open to anyone signed in, as the
    // page is; adding takes a capability (admins have every one).
    m.capability("notes.write", "Add notes from an MCP client.");
    m.mcp_tool(McpTool::new(
        "notes.latest",
        "The newest notes, newest first.",
        Schema::new(),
        latest,
    ));
    m.mcp_tool(
        McpTool::new("notes.add", "Store a note with this title.", NEW_NOTE.clone(), add_tool)
            .permission("notes.write"),
    );
    m.mcp_resource(McpResource::new("note://{id}", "One note, as JSON.", note_resource));
}

async fn latest(_: ToolCall, notes: Arc<Notes>) -> Result<ToolReply> {
    let latest = notes.latest().await?;
    let summary = format!("{} note(s).", latest.len());
    Ok(ToolReply::structured(serde_json::json!({ "notes": latest }), summary))
}

async fn add_tool(call: ToolCall, notes: Arc<Notes>) -> Result<ToolReply> {
    let title = call.arguments["title"].as_str().unwrap_or_default();
    match notes.add(&call.ctx, title).await {
        Ok(()) => Ok(ToolReply::text(format!("Added \"{}\".", title.trim()))),
        // Something the model can put right; anything else is a failure.
        Err(Error::Duplicate(_)) => Ok(ToolReply::error("There is already a note with that title.")),
        Err(Error::Invalid(problems)) => Ok(ToolReply::error(problems.to_string())),
        Err(error) => Err(error),
    }
}

async fn note_resource(read: ReadCall, notes: Arc<Notes>) -> Result<McpContent> {
    let id = read.params["id"].parse::<i64>().map_err(|_| Error::not_found())?;
    let note = notes.find(id).await?.ok_or_else(Error::not_found)?;
    Ok(McpContent::json(&serde_json::to_value(note).map_err(Error::internal)?))
}

async fn index(
    request: Request,
    notes: Arc<Notes>,
    views: Arc<Views>,
    sessions: Arc<Sessions>,
    auth: Arc<Auth>,
) -> Result<Response> {
    let status = sessions.open(&request.ctx).await?.get::<String>("status");
    let data = serde_json::json!({
        "notes": notes.page(request.page_number()).await?,
        "status": status,
        "signed_in": auth.check(&request.ctx).await?,
    });
    let page = views.render(&request.ctx, "@Notes/index", data).await?;
    Ok(Response::html(page))
}

// The login and the CSRF token were checked before this runs.
async fn store(request: Request, notes: Arc<Notes>, sessions: Arc<Sessions>, urls: Arc<Urls>) -> Result<Response> {
    let added = match request.read::<NewNote>(&NEW_NOTE) {
        Ok(NewNote { title }) => notes.add(&request.ctx, &title).await,
        Err(error) => Err(error),
    };
    // The page says what was wrong.
    let status = match added {
        Ok(()) => "Note added.".to_owned(),
        Err(Error::Duplicate(_)) => "There is already a note with that title.".to_owned(),
        Err(Error::Invalid(problems)) => problems.to_string(),
        Err(error) => return Err(error),
    };
    sessions.open(&request.ctx).await?.flash("status", status)?;
    Response::redirect(&urls.to("notes.index", &[])?)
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
