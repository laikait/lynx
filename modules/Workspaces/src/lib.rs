//! An opt-in starter: workspaces, their members and invitations, and an example
//! of data that belongs to one workspace (records), reached only through a
//! checked [`TenantScope`].

use std::sync::{Arc, LazyLock};

use lynx::{
    Audit, Auth, Authorizer, Connections, Error, Field, ModuleContext, Request, RequestContext, Response, Result,
    Schema, Sessions, header,
};
use serde::Deserialize;
use serde_json::{Value, json};

mod workspaces;

pub use workspaces::{
    EDITOR, INVITES, Listed, MEMBERS, Member, OWNER, RECORDS, TenantScope, VIEWER, WORKSPACES, Workspaces,
};

include!(concat!(env!("OUT_DIR"), "/embedded.rs"));

// The session key of the workspace chosen last: a preference, checked again on use.
const CURRENT: &str = "workspaces.current";

pub fn module(m: &mut ModuleContext) {
    m.version("1.0.0").embedded(embedded());
    m.services(|s| {
        s.singleton(|b| {
            Ok(Workspaces::new(
                b.get::<Connections>()?,
                b.get::<Authorizer>()?,
                b.get::<Auth>()?,
                b.get::<Audit>()?,
            ))
        });
    });

    // What a membership grants. These roles count only within a workspace:
    // `within` gives the actor their membership role and no other.
    m.capability("workspace.read", "Read a workspace's data.")
        .capability("workspace.write", "Change a workspace's data.")
        .capability("workspace.members", "Manage a workspace's members.")
        .capability("workspace.transfers", "Run data transfers for a workspace.")
        .role(VIEWER, &["workspace.read"], &[])
        .role(EDITOR, &["workspace.write", "workspace.transfers"], &[VIEWER])
        .role(OWNER, &["workspace.members"], &[EDITOR]);

    m.routes(|r| {
        r.get("/workspaces", listing).name("workspaces.index").auth();
        r.post("/workspaces", create)
            .name("workspaces.create")
            .auth()
            .rate_limit("10/1m");
        r.get("/workspaces/current", current).name("workspaces.current").auth();
        r.post("/workspaces/accept", accept)
            .name("workspaces.accept")
            .auth()
            .rate_limit("10/1m");
        r.get("/workspaces/{workspace}", show).name("workspaces.show").auth();
        r.post("/workspaces/{workspace}/switch", switch)
            .name("workspaces.switch")
            .auth();
        r.get("/workspaces/{workspace}/members", members)
            .name("workspaces.members.index")
            .auth();
        r.post("/workspaces/{workspace}/invitations", invite)
            .name("workspaces.invitations.create")
            .auth()
            .rate_limit("10/1m");
        r.patch("/workspaces/{workspace}/members/{user}", change_role)
            .name("workspaces.members.update")
            .auth();
        r.delete("/workspaces/{workspace}/members/{user}", remove)
            .name("workspaces.members.remove")
            .auth();
        r.get("/workspaces/{workspace}/records/{record}", record)
            .name("workspaces.records.show")
            .auth();
        r.put("/workspaces/{workspace}/records/{record}", save)
            .name("workspaces.records.save")
            .auth()
            .idempotent();
        r.get("/workspaces/{workspace}/records/{record}/audit", audit)
            .name("workspaces.records.audit")
            .auth();
    });
}

static NAME: LazyLock<Schema> = LazyLock::new(|| Schema::new().field(Field::string("name").trim().length(1..=120)));
static INVITATION: LazyLock<Schema> = LazyLock::new(|| {
    Schema::new()
        .field(Field::string("email").trim().length(3..=254))
        .field(Field::string("role").one_of([EDITOR, VIEWER]))
});
static TOKEN: LazyLock<Schema> = LazyLock::new(|| Schema::new().field(Field::string("token").length(1..=200)));
static ROLE: LazyLock<Schema> = LazyLock::new(|| Schema::new().field(Field::string("role").one_of([EDITOR, VIEWER])));
static VALUE: LazyLock<Schema> = LazyLock::new(|| Schema::new().field(Field::string("value").length(0..=4096)));

#[derive(Deserialize)]
struct Named {
    name: String,
}

#[derive(Deserialize)]
struct Invitation {
    email: String,
    role: String,
}

#[derive(Deserialize)]
struct Token {
    token: String,
}

#[derive(Deserialize)]
struct Role {
    role: String,
}

#[derive(Deserialize)]
struct Saved {
    value: String,
}

// Workspace data is for this caller alone: no cache keeps a copy.
fn reply(body: Value, status: u16) -> Result<Response> {
    let status = lynx::StatusCode::from_u16(status).map_err(Error::internal)?;
    Ok(Response::json(&body)?
        .with_status(status)
        .with_header(header::CACHE_CONTROL, header::HeaderValue::from_static("no-store")))
}

fn param<'a>(request: &'a Request, name: &str) -> &'a str {
    request.param(name).unwrap_or_default()
}

fn offset(request: &Request) -> u64 {
    request
        .query_value("offset")
        .and_then(|o| o.parse().ok())
        .unwrap_or(0)
        .min(1_000_000)
}

// A record id is a short slug; anything else cannot be one.
fn record_id(id: &str) -> Result<&str> {
    let valid = id.len() <= 64
        && id.starts_with(|c: char| c.is_ascii_lowercase() || c.is_ascii_digit())
        && id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-');
    if valid { Ok(id) } else { Err(Error::not_found()) }
}

async fn listing(request: Request, workspaces: Arc<Workspaces>, auth: Arc<Auth>) -> Result<Response> {
    let identity = auth.identity(&request.ctx).await?;
    let listed = workspaces.listing(&identity, offset(&request)).await?;
    reply(json!({ "workspaces": listed }), 200)
}

async fn create(request: Request, workspaces: Arc<Workspaces>, auth: Arc<Auth>) -> Result<Response> {
    let identity = auth.identity(&request.ctx).await?;
    let Named { name } = request.read(&NAME)?;
    let id = workspaces.create(&identity, &name).await?;
    reply(json!({ "id": id }), 201)
}

async fn describe(ctx: &RequestContext, workspaces: &Workspaces, auth: &Auth, id: &str) -> Result<Value> {
    let identity = auth.identity(ctx).await?;
    let scope = workspaces.within(ctx, &identity, id, "workspace.read").await?;
    let name = workspaces.name(&scope).await?;
    Ok(json!({ "id": scope.id(), "name": name, "role": scope.role() }))
}

async fn show(request: Request, workspaces: Arc<Workspaces>, auth: Arc<Auth>) -> Result<Response> {
    reply(
        describe(&request.ctx, &workspaces, &auth, param(&request, "workspace")).await?,
        200,
    )
}

async fn current(
    request: Request,
    workspaces: Arc<Workspaces>,
    auth: Arc<Auth>,
    sessions: Arc<Sessions>,
) -> Result<Response> {
    let chosen = sessions.open(&request.ctx).await?.get::<String>(CURRENT);
    let id = chosen.ok_or_else(Error::not_found)?;
    reply(describe(&request.ctx, &workspaces, &auth, &id).await?, 200)
}

async fn switch(
    request: Request,
    workspaces: Arc<Workspaces>,
    auth: Arc<Auth>,
    sessions: Arc<Sessions>,
) -> Result<Response> {
    let id = param(&request, "workspace");
    let described = describe(&request.ctx, &workspaces, &auth, id).await?;
    sessions.open(&request.ctx).await?.set(CURRENT, id)?;
    reply(described, 200)
}

async fn members(request: Request, workspaces: Arc<Workspaces>, auth: Arc<Auth>) -> Result<Response> {
    let identity = auth.identity(&request.ctx).await?;
    let id = param(&request, "workspace");
    let scope = workspaces
        .within(&request.ctx, &identity, id, "workspace.members")
        .await?;
    let members = workspaces.members(&request.ctx, &scope, offset(&request)).await?;
    reply(json!({ "members": members }), 200)
}

async fn invite(request: Request, workspaces: Arc<Workspaces>, auth: Arc<Auth>) -> Result<Response> {
    let identity = auth.identity(&request.ctx).await?;
    let id = param(&request, "workspace");
    let scope = workspaces
        .within(&request.ctx, &identity, id, "workspace.members")
        .await?;
    let Invitation { email, role } = request.read(&INVITATION)?;
    let token = workspaces.invite(&request.ctx, &scope, &email, &role).await?;
    reply(json!({ "token": token }), 201)
}

async fn accept(request: Request, workspaces: Arc<Workspaces>, auth: Arc<Auth>) -> Result<Response> {
    let identity = auth.identity(&request.ctx).await?;
    let Token { token } = request.read(&TOKEN)?;
    let id = workspaces.accept(&identity, &token).await?;
    reply(json!({ "id": id }), 200)
}

async fn change_role(request: Request, workspaces: Arc<Workspaces>, auth: Arc<Auth>) -> Result<Response> {
    let identity = auth.identity(&request.ctx).await?;
    let id = param(&request, "workspace");
    let scope = workspaces
        .within(&request.ctx, &identity, id, "workspace.members")
        .await?;
    let Role { role } = request.read(&ROLE)?;
    workspaces
        .change_role(&request.ctx, &scope, param(&request, "user"), &role)
        .await?;
    reply(json!({ "changed": true }), 200)
}

async fn remove(request: Request, workspaces: Arc<Workspaces>, auth: Arc<Auth>) -> Result<Response> {
    let identity = auth.identity(&request.ctx).await?;
    let id = param(&request, "workspace");
    let scope = workspaces
        .within(&request.ctx, &identity, id, "workspace.members")
        .await?;
    workspaces.remove(&request.ctx, &scope, param(&request, "user")).await?;
    reply(json!({ "removed": true }), 200)
}

async fn record(request: Request, workspaces: Arc<Workspaces>, auth: Arc<Auth>) -> Result<Response> {
    let identity = auth.identity(&request.ctx).await?;
    let record = record_id(param(&request, "record"))?;
    let id = param(&request, "workspace");
    let scope = workspaces.within(&request.ctx, &identity, id, "workspace.read").await?;
    let value = workspaces.record(&request.ctx, &scope, record).await?;
    let value = value.ok_or_else(Error::not_found)?;
    reply(json!({ "id": record, "value": value }), 200)
}

async fn save(request: Request, workspaces: Arc<Workspaces>, auth: Arc<Auth>) -> Result<Response> {
    let identity = auth.identity(&request.ctx).await?;
    let record = record_id(param(&request, "record"))?;
    let id = param(&request, "workspace");
    let scope = workspaces
        .within(&request.ctx, &identity, id, "workspace.write")
        .await?;
    let Saved { value } = request.read(&VALUE)?;
    let mut tx = workspaces.db()?.begin().await?;
    let created = workspaces
        .save_record(&mut tx, &request.ctx, &scope, record, &value)
        .await?;
    tx.commit().await?;
    reply(json!({ "id": record, "value": value }), if created { 201 } else { 200 })
}

async fn audit(request: Request, workspaces: Arc<Workspaces>, auth: Arc<Auth>) -> Result<Response> {
    let identity = auth.identity(&request.ctx).await?;
    let record = record_id(param(&request, "record"))?;
    let id = param(&request, "workspace");
    let scope = workspaces
        .within(&request.ctx, &identity, id, "workspace.members")
        .await?;
    let history = workspaces.history(&request.ctx, &scope, record).await?;
    let entries: Vec<Value> = history
        .iter()
        .map(|e| {
            json!({
                "reference": e.reference,
                "actor": e.actor,
                "action": e.action,
                "occurred_at": e.occurred_at,
                "before": e.before(),
                "after": e.after(),
            })
        })
        .collect();
    reply(json!({ "audit": entries }), 200)
}
