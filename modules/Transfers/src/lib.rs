//! An opt-in starter: CSV imports and exports that run on the queue, a history of
//! them for whoever started them, and downloads only they can fetch. Each check is
//! made when a transfer is asked for, again when its job runs, and again when its
//! file is fetched.
//!
//! Workspaces offers the `workspace-records` type; an application adds its own
//! with a filter on [`TRANSFER_TYPES`]. A finished export sends whoever asked for
//! it a notification.

use std::sync::{Arc, LazyLock};

use lynx::{
    Auth, Authorizer, Config, Connections, Error, Field, Filters, Hooks, Import, Imports, Input, ModuleContext,
    Notifications, Queue, Request, Response, Result, Schema, Storage, header,
};
use module_workspaces::{RECORDS, Workspaces};
use serde::Deserialize;
use serde_json::{Value, json};

mod catalog;
mod transfers;

pub use catalog::{Catalog, ExportRows, Exporting, Scope, TRANSFER_TYPES, Transferring};
pub use transfers::{EXPORT_READY, ExportReady, MAX_BYTES, RunTransfer, Settings, TABLE, Transfers};

include!(concat!(env!("OUT_DIR"), "/embedded.rs"));

/// The import behind the built-in `workspace-records` type.
pub const WORKSPACE_RECORDS: &str = "transfers.workspace-records";

pub fn module(m: &mut ModuleContext) {
    m.version("1.0.0")
        .requires("Workspaces", "^1.0")
        .embedded(embedded())
        .config("disk", "local")
        .config("download_ttl", 86_400)
        .config("pending_ttl", 604_800)
        .config("allow_authenticated", false)
        .config("notify", true);

    m.services(|s| {
        s.singleton(|b| {
            Ok(Transfers::new(
                b.get::<Connections>()?,
                b.get::<Storage>()?,
                b.get::<Imports>()?,
                b.get::<Queue>()?,
                b.get::<Filters>()?,
                b.get::<Hooks>()?,
                b.get::<Authorizer>()?,
                b.get::<Auth>()?,
                b.get::<Workspaces>()?,
                b.get::<Notifications>()?,
                Settings::from_config(b.get::<Config>()?.as_ref()),
            ))
        });
    });

    m.capability("transfers.use", "Run CSV transfers of your own account's data.")
        .role("transfers.user", &["transfers.use"], &[]);

    m.job(|job: RunTransfer, transfers: Arc<Transfers>| async move { transfers.process(&job.id).await });

    m.import(Import::given(
        WORKSPACE_RECORDS,
        RECORD_ROW.clone(),
        |row, given, tx| {
            Box::pin(async move {
                let transfer = Transferring::of(given)?;
                let scope = transfer.workspace()?;
                let id = row["id"].as_str().unwrap_or_default();
                let value = row["value"].as_str().unwrap_or_default();
                transfer
                    .workspaces
                    .save_record(tx, &transfer.ctx, scope, id, value)
                    .await
                    .map(drop)
            })
        },
    ));

    m.filters(|f| {
        f.add(TRANSFER_TYPES, 0, |_, catalog: Catalog| {
            Ok(catalog
                .import("workspace-records", Scope::Workspace, WORKSPACE_RECORDS)
                .export("workspace-records", Scope::Workspace, |job| {
                    Box::pin(workspace_records(job))
                }))
        })
    });

    m.commands(|c| {
        c.add("transfers:prune", prune)?
            .describe("Remove the files and import data of expired transfers; their history stays.")
            .option("limit", None, Some("100"));
        Ok(())
    });

    m.routes(|r| {
        r.get("/transfers", listing).name("transfers.index").auth();
        r.get("/transfers/catalog", types).name("transfers.catalog").auth();
        r.post("/transfers/imports/{type}", start_import)
            .name("transfers.imports.create")
            .auth()
            .rate_limit("10/1m");
        r.post("/transfers/exports/{type}", start_export)
            .name("transfers.exports.create")
            .auth()
            .rate_limit("10/1m");
        r.get("/transfers/{id}", status).name("transfers.status").auth();
        r.get("/transfers/{id}/download", download)
            .name("transfers.download")
            .auth();
        r.get("/transfers/{id}/rejections", rejections)
            .name("transfers.rejections")
            .auth();
    });
}

static RECORD_ROW: LazyLock<Schema> = LazyLock::new(|| {
    Schema::new()
        .field(Field::string("id").pattern("[a-z0-9][a-z0-9_-]{0,63}", "a lowercase slug of up to 64 characters"))
        .field(Field::string("value").length(1..=4096))
});

static WORKSPACE: LazyLock<Schema> =
    LazyLock::new(|| Schema::new().field(Field::string("workspace").length(32..=32).optional()));

#[derive(Deserialize)]
struct Chosen {
    workspace: Option<String>,
}

#[derive(Deserialize)]
struct Record {
    id: String,
    value: String,
}

async fn workspace_records(mut job: Exporting) -> Result<Vec<Vec<String>>> {
    let scope = job
        .workspace
        .as_ref()
        .ok_or_else(|| Error::internal("the workspace-records export needs a workspace"))?;
    let records: Vec<Record> = scope
        .table(RECORDS)
        .select(&["id", "value"])
        .order_by("id")
        .get_as(&mut job.db)
        .await?;
    let mut rows = vec![vec!["id".to_owned(), "value".to_owned()]];
    rows.extend(records.into_iter().map(|r| vec![r.id, r.value]));
    Ok(rows)
}

// A transfer is for its owner alone: no cache keeps a copy.
fn reply(body: Value, status: u16) -> Result<Response> {
    let status = lynx::StatusCode::from_u16(status).map_err(Error::internal)?;
    Ok(Response::json(&body)?
        .with_status(status)
        .with_header(header::CACHE_CONTROL, header::HeaderValue::from_static("no-store")))
}

fn csv(body: Vec<u8>, filename: &'static str) -> Response {
    Response::new(lynx::StatusCode::OK, body)
        .with_header(
            header::CONTENT_TYPE,
            header::HeaderValue::from_static("text/csv; charset=utf-8"),
        )
        .with_header(header::CONTENT_DISPOSITION, header::HeaderValue::from_static(filename))
        .with_header(
            header::CACHE_CONTROL,
            header::HeaderValue::from_static("private, no-store"),
        )
        .with_header(
            header::X_CONTENT_TYPE_OPTIONS,
            header::HeaderValue::from_static("nosniff"),
        )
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

// The workspace a request names, if any. An empty one is none.
fn workspace(value: Option<String>) -> Option<String> {
    value.filter(|w| !w.is_empty())
}

async fn listing(request: Request, transfers: Arc<Transfers>, auth: Arc<Auth>) -> Result<Response> {
    let identity = auth.identity(&request.ctx).await?;
    let workspace = workspace(request.query_value("workspace"));
    let listed = transfers
        .listing(&request.ctx, &identity, workspace.as_deref(), offset(&request))
        .await?;
    reply(json!({ "transfers": listed }), 200)
}

async fn types(request: Request, transfers: Arc<Transfers>, auth: Arc<Auth>) -> Result<Response> {
    let identity = auth.identity(&request.ctx).await?;
    let workspace = workspace(request.query_value("workspace"));
    let (imports, exports) = transfers.types(&request.ctx, &identity, workspace.as_deref()).await?;
    reply(json!({ "imports": imports, "exports": exports }), 200)
}

async fn start_import(request: Request, transfers: Arc<Transfers>, auth: Arc<Auth>) -> Result<Response> {
    let identity = auth.identity(&request.ctx).await?;
    let file = request
        .file("file")?
        .ok_or_else(|| Error::http(400, "Upload a CSV file in the file field."))?;
    let workspace = workspace(request.input("workspace"));
    let id = transfers
        .start_import(
            &request.ctx,
            &identity,
            workspace.as_deref(),
            param(&request, "type"),
            file.bytes().to_vec(),
        )
        .await?;
    reply(json!({ "id": id, "state": "queued" }), 202)
}

async fn start_export(request: Request, transfers: Arc<Transfers>, auth: Arc<Auth>) -> Result<Response> {
    let identity = auth.identity(&request.ctx).await?;
    let Chosen { workspace: chosen } = request.read(&WORKSPACE)?;
    let id = transfers
        .start_export(
            &request.ctx,
            &identity,
            workspace(chosen).as_deref(),
            param(&request, "type"),
        )
        .await?;
    reply(json!({ "id": id, "state": "queued" }), 202)
}

async fn status(request: Request, transfers: Arc<Transfers>, auth: Arc<Auth>) -> Result<Response> {
    let identity = auth.identity(&request.ctx).await?;
    let status = transfers.status(&request.ctx, &identity, param(&request, "id")).await?;
    reply(status, 200)
}

async fn download(request: Request, transfers: Arc<Transfers>, auth: Arc<Auth>) -> Result<Response> {
    let identity = auth.identity(&request.ctx).await?;
    let file = transfers
        .download(&request.ctx, &identity, param(&request, "id"))
        .await?;
    Ok(csv(file, "attachment; filename=\"export.csv\""))
}

async fn rejections(request: Request, transfers: Arc<Transfers>, auth: Arc<Auth>) -> Result<Response> {
    let identity = auth.identity(&request.ctx).await?;
    let report = transfers
        .rejections(&request.ctx, &identity, param(&request, "id"))
        .await?;
    Ok(csv(report.into_bytes(), "attachment; filename=\"rejections.csv\""))
}

async fn prune(input: Input, transfers: Arc<Transfers>) -> Result<()> {
    let limit = input
        .value("limit")
        .and_then(|l| l.parse().ok())
        .ok_or_else(|| Error::http(400, "--limit is a number from 1 to 1000."))?;
    let cleaned = transfers.prune(limit).await?;
    println!("Cleaned {cleaned} expired transfers.");
    Ok(())
}
