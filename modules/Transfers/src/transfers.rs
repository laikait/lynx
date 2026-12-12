//! Transfers: their records, the checks on every access, and the work a job does.

use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use lynx::{
    Auth, Authorizer, Config, Connections, Database, Error, Filters, HookKey, Hooks, Identity, ImportStatus, Imports,
    Job, Notice, Notifications, Query, Queue, RequestContext, Result, Storage, Transaction, Value, write_csv_record,
};
use module_workspaces::{TenantScope, Workspaces};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::catalog::{Catalog, Exporting, Scope, TRANSFER_TYPES, Transferring};

pub const TABLE: &str = "transfers";
/// The largest file an import takes and an export writes.
pub const MAX_BYTES: usize = 100 * 1024 * 1024;
const PAGE: u64 = 100;
const LONGEST_USER_ID: usize = 191;

/// Announced once an export is ready to download and its notice is sent.
pub const EXPORT_READY: HookKey<ExportReady> = HookKey::new("transfers.export.ready");

#[derive(Clone, Debug)]
pub struct ExportReady {
    pub transfer: String,
    pub owner: String,
    pub workspace: Option<String>,
}

/// The queued work of one transfer. It carries the id alone: who it runs for,
/// and whether they still may, is read again when it runs.
#[derive(Serialize, Deserialize)]
pub struct RunTransfer {
    pub id: String,
}

impl Job for RunTransfer {
    const NAME: &'static str = "transfers.run";
}

/// `config/Transfers.toml`.
#[derive(Clone, Debug)]
pub struct Settings {
    pub disk: String,
    pub download_ttl: i64,
    pub pending_ttl: i64,
    pub allow_authenticated: bool,
    /// Whether a finished export sends its owner a notification.
    pub notify: bool,
}

impl Settings {
    pub fn from_config(config: &Config) -> Self {
        let seconds =
            |key: &str, default: u64| i64::try_from(config.u64(key, default).clamp(60, 2_592_000)).unwrap_or(86_400);
        Self {
            disk: config.str("Transfers.disk").unwrap_or("local").to_owned(),
            download_ttl: seconds("Transfers.download_ttl", 86_400),
            pending_ttl: seconds("Transfers.pending_ttl", 604_800),
            allow_authenticated: config.bool("Transfers.allow_authenticated", false),
            notify: config.bool("Transfers.notify", true),
        }
    }
}

#[derive(Deserialize)]
struct Stored {
    id: String,
    owner: String,
    workspace_id: Option<String>,
    kind: String,
    transfer_type: String,
    state: String,
    disk: String,
    path: Option<String>,
    import_id: Option<i64>,
    created_at: i64,
    expires_at: i64,
    last_error: Option<String>,
}

impl Stored {
    fn summary(&self, now: i64) -> serde_json::Value {
        let state = if self.expires_at <= now {
            "expired"
        } else {
            self.state.as_str()
        };
        json!({
            "id": self.id,
            "workspace": self.workspace_id,
            "kind": self.kind,
            "type": self.transfer_type,
            "state": state,
            "created_at": self.created_at,
            "expires_at": self.expires_at,
            "last_error": self.last_error,
        })
    }

    fn is_export(&self) -> bool {
        self.kind == "export"
    }
}

pub struct Transfers {
    connections: Arc<Connections>,
    storage: Arc<Storage>,
    imports: Arc<Imports>,
    queue: Arc<Queue>,
    filters: Arc<Filters>,
    hooks: Arc<Hooks>,
    authorizer: Arc<Authorizer>,
    auth: Arc<Auth>,
    workspaces: Arc<Workspaces>,
    notifications: Arc<Notifications>,
    settings: Settings,
}

impl Transfers {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        connections: Arc<Connections>,
        storage: Arc<Storage>,
        imports: Arc<Imports>,
        queue: Arc<Queue>,
        filters: Arc<Filters>,
        hooks: Arc<Hooks>,
        authorizer: Arc<Authorizer>,
        auth: Arc<Auth>,
        workspaces: Arc<Workspaces>,
        notifications: Arc<Notifications>,
        settings: Settings,
    ) -> Self {
        Self {
            connections,
            storage,
            imports,
            queue,
            filters,
            hooks,
            authorizer,
            auth,
            workspaces,
            notifications,
            settings,
        }
    }

    fn db(&self) -> Result<Database> {
        self.connections.get(None)
    }

    async fn catalog(&self, ctx: &RequestContext) -> Result<Catalog> {
        self.filters.apply(TRANSFER_TYPES, ctx, Catalog::default()).await
    }

    /// The scope a transfer of `actor` works in: their workspace's, checked for
    /// `workspace.transfers` (and `workspace.read` with `read`), or none for their
    /// own data, checked for `transfers.use`.
    async fn access(
        &self,
        ctx: &RequestContext,
        actor: &Identity,
        workspace: Option<&str>,
        read: bool,
    ) -> Result<Option<TenantScope>> {
        if actor.is_guest() {
            return Err(Error::http(401, "You need to be logged in."));
        }
        match workspace {
            Some(id) => {
                let scope = self.workspaces.within(ctx, actor, id, "workspace.transfers").await?;
                if read {
                    scope.authorize(&self.authorizer, ctx, "workspace.read").await?;
                }
                Ok(Some(scope))
            }
            None => {
                if !self.settings.allow_authenticated {
                    self.authorizer.authorize(ctx, actor, "transfers.use").await?;
                }
                Ok(None)
            }
        }
    }

    /// The import and export types `actor` can start there.
    pub async fn types(
        &self,
        ctx: &RequestContext,
        actor: &Identity,
        workspace: Option<&str>,
    ) -> Result<(Vec<String>, Vec<String>)> {
        let scope = self.access(ctx, actor, workspace, false).await?;
        Ok(self.catalog(ctx).await?.names(Scope::of(scope.as_ref())))
    }

    /// The transfers `actor` started there, newest first, 100 at a time.
    pub async fn listing(
        &self,
        ctx: &RequestContext,
        actor: &Identity,
        workspace: Option<&str>,
        offset: u64,
    ) -> Result<Vec<serde_json::Value>> {
        let scope = self.access(ctx, actor, workspace, false).await?;
        let mine = Query::table(TABLE).filter("owner", "=", actor.id.as_str());
        let mine = match &scope {
            Some(scope) => mine.filter("workspace_id", "=", scope.id()),
            None => mine.filter_null("workspace_id"),
        };
        let rows: Vec<Stored> = mine
            .order_by_desc("created_at")
            .order_by_desc("id")
            .limit(PAGE)
            .offset(offset)
            .get_as(&mut self.db()?)
            .await?;
        let now = now()?;
        Ok(rows.iter().map(|row| row.summary(now)).collect())
    }

    /// Keeps `file` and queues its import. The transfer's id.
    pub async fn start_import(
        &self,
        ctx: &RequestContext,
        actor: &Identity,
        workspace: Option<&str>,
        name: &str,
        file: Vec<u8>,
    ) -> Result<String> {
        let scope = self.access(ctx, actor, workspace, false).await?;
        let catalog = self.catalog(ctx).await?;
        let kind = catalog
            .import_named(name, Scope::of(scope.as_ref()))
            .ok_or_else(Error::not_found)?
            .kind;
        if !self.imports.declares(kind) {
            return Err(Error::internal(format!(
                "the transfer type \"{name}\" names the import \"{kind}\", which no module declares"
            )));
        }
        if file.len() > MAX_BYTES {
            return Err(Error::http(413, "The file is larger than 100 MiB."));
        }
        let (id, row) = self.new_record(actor, scope.as_ref(), "import", name)?;
        let path = format!("{}/input.csv", directory(scope.as_ref().map(TenantScope::id), &id));
        let mut row = row;
        row.push(("state", "uploading".into()));
        row.push(("path", path.as_str().into()));
        Query::table(TABLE).insert(&mut self.db()?, row).await?;
        let uploading = Query::table(TABLE)
            .filter("id", "=", id.as_str())
            .filter("state", "=", "uploading");
        let started = async {
            self.storage.disk(&self.settings.disk)?.put(&path, file).await?;
            let import = self.imports.prepare(kind, &self.settings.disk, &path).await?;
            uploading
                .clone()
                .update(&mut self.db()?, vec![("import_id", import.into())])
                .await?;
            let mut tx = self.db()?.begin().await?;
            let queued = uploading
                .clone()
                .filter("expires_at", ">", now()?)
                .update(&mut tx, vec![("state", "queued".into())])
                .await?;
            if queued != 1 {
                return Err(Error::http(409, "The transfer expired during the upload."));
            }
            self.enqueue(ctx, &id, tx).await
        };
        if let Err(error) = started.await {
            // Nothing will run it: it waits for transfers:prune to remove its file.
            let failed = vec![("expires_at", now()?.into()), ("last_error", failure(&error).into())];
            let _ = uploading.update(&mut self.db()?, failed).await;
            return Err(error);
        }
        Ok(id)
    }

    /// Queues an export. The transfer's id.
    pub async fn start_export(
        &self,
        ctx: &RequestContext,
        actor: &Identity,
        workspace: Option<&str>,
        name: &str,
    ) -> Result<String> {
        let scope = self.access(ctx, actor, workspace, true).await?;
        if self
            .catalog(ctx)
            .await?
            .export_named(name, Scope::of(scope.as_ref()))
            .is_none()
        {
            return Err(Error::not_found());
        }
        let (id, mut row) = self.new_record(actor, scope.as_ref(), "export", name)?;
        row.push(("state", "queued".into()));
        let mut tx = self.db()?.begin().await?;
        Query::table(TABLE).insert(&mut tx, row).await?;
        self.enqueue(ctx, &id, tx).await?;
        Ok(id)
    }

    /// How a transfer is getting on, with the import's progress.
    pub async fn status(&self, ctx: &RequestContext, actor: &Identity, id: &str) -> Result<serde_json::Value> {
        let row = self.owned(actor, id).await?;
        self.access(ctx, actor, row.workspace_id.as_deref(), false).await?;
        let now = now()?;
        let mut status = row.summary(now);
        if let Some(import) = row.import_id.filter(|_| row.expires_at > now)
            && let Some(progress) = self.imports.status(import).await?
        {
            status["progress"] = progress_json(&progress);
        }
        Ok(status)
    }

    /// The file of a ready export.
    pub async fn download(&self, ctx: &RequestContext, actor: &Identity, id: &str) -> Result<Vec<u8>> {
        let row = self.owned(actor, id).await?;
        self.access(ctx, actor, row.workspace_id.as_deref(), row.is_export())
            .await?;
        let path = match (&row.path, row.is_export() && ready(&row)?) {
            (Some(path), true) => path,
            _ => return Err(Error::not_found()),
        };
        let file = self.storage.disk(&row.disk)?.get(path).await?;
        Ok(file.ok_or_else(Error::not_found)?.to_vec())
    }

    /// The rejected rows of a finished import, as CSV.
    pub async fn rejections(&self, ctx: &RequestContext, actor: &Identity, id: &str) -> Result<String> {
        let row = self.owned(actor, id).await?;
        self.access(ctx, actor, row.workspace_id.as_deref(), false).await?;
        match row.import_id {
            Some(import) if ready(&row)? => self.imports.report(import).await?.ok_or_else(Error::not_found),
            _ => Err(Error::not_found()),
        }
    }

    /// The job's work. An account gone or suspended, a membership gone, or a type
    /// no longer offered blocks the transfer for good; any other failure is kept as
    /// `last_error` and left to the queue to retry.
    pub async fn process(&self, id: &str) -> Result<()> {
        let pending = Query::table(TABLE).filter("id", "=", id).filter("state", "=", "queued");
        let Some(row) = pending
            .clone()
            .filter("expires_at", ">", now()?)
            .first_as::<Stored>(&mut self.db()?)
            .await?
        else {
            return Ok(());
        };
        let blocked = || async {
            pending
                .clone()
                .update(&mut self.db()?, vec![("state", "blocked".into())])
                .await
                .map(drop)
        };
        let result = self.work(&row, &pending).await;
        match result {
            Ok(()) => Ok(()),
            Err(Error::Http { status, .. }) if [401, 403, 404].contains(&status) => blocked().await,
            Err(error) => {
                let noted = vec![("last_error", failure(&error).into())];
                let _ = pending.clone().update(&mut self.db()?, noted).await;
                Err(error)
            }
        }
    }

    async fn work(&self, row: &Stored, pending: &Query) -> Result<()> {
        let ctx = RequestContext::new();
        let actor = self.auth.by_id(&row.owner).await?.ok_or_else(Error::not_found)?;
        let scope = self
            .access(&ctx, &actor, row.workspace_id.as_deref(), row.is_export())
            .await?;
        let catalog = self.catalog(&ctx).await?;
        let kind = Scope::of(scope.as_ref());
        if let Some(import) = row.import_id {
            let wanted = catalog
                .import_named(&row.transfer_type, kind)
                .ok_or_else(Error::not_found)?;
            // The type must still be the one the import was started for.
            let status = self.imports.status(import).await?.ok_or_else(Error::not_found)?;
            if status.kind != wanted.kind {
                return Err(Error::not_found());
            }
            let given = Transferring {
                ctx,
                actor,
                workspace: scope,
                workspaces: self.workspaces.clone(),
            };
            self.imports.run_with(import, Some(Arc::new(given))).await?;
            self.mark_ready(pending, None, None).await?;
            return Ok(());
        }
        let export = catalog
            .export_named(&row.transfer_type, kind)
            .ok_or_else(Error::not_found)?;
        let rows = (export.rows)(Exporting {
            ctx: ctx.clone(),
            db: self.db()?,
            actor: actor.clone(),
            workspace: scope,
        })
        .await?;
        let mut csv = String::new();
        for cells in &rows {
            write_csv_record(&mut csv, cells.iter().map(String::as_str));
            if csv.len() > MAX_BYTES {
                return Err(Error::internal("the export is larger than 100 MiB"));
            }
        }
        // Each attempt writes a file of its own, so that a retry never overwrites
        // what an earlier one made ready.
        let path = format!(
            "{}/export-{}.csv",
            directory(row.workspace_id.as_deref(), &row.id),
            random_id()?
        );
        let disk = self.storage.disk(&row.disk)?;
        disk.put(&path, csv).await?;
        let notice = self.settings.notify.then(|| {
            Notice::new(
                row.owner.as_str(),
                "Your export is ready",
                "Download your CSV before the export expires.",
            )
            .link("transfers.download", &[("id", &row.id)])
            .once(format!("transfers.export.ready:{}", row.id))
        });
        let published = self.mark_ready(pending, Some(&path), notice).await;
        if !matches!(published, Ok(true)) {
            disk.delete(&path).await?;
        }
        if published? {
            let ready = ExportReady {
                transfer: row.id.clone(),
                owner: row.owner.clone(),
                workspace: row.workspace_id.clone(),
            };
            if let Err(error) = self.hooks.fire(EXPORT_READY, &ctx, &ready).await {
                lynx::tracing::error!(%error, transfer = row.id, "a listener of transfers.export.ready failed");
            }
        }
        Ok(())
    }

    // Ready, and its notice sent, together or not at all: a notice that cannot be
    // sent leaves the export to be tried again.
    async fn mark_ready(&self, pending: &Query, path: Option<&str>, notice: Option<Notice>) -> Result<bool> {
        let now = now()?;
        let mut fields: Vec<(&str, Value)> = vec![
            ("state", "ready".into()),
            ("last_error", Value::Null),
            ("expires_at", (now + self.settings.download_ttl).into()),
        ];
        if let Some(path) = path {
            fields.push(("path", path.into()));
        }
        let mut tx = self.db()?.begin().await?;
        let updated = pending
            .clone()
            .filter("expires_at", ">", now)
            .update(&mut tx, fields)
            .await?;
        if updated != 1 {
            tx.rollback().await?;
            return Ok(false);
        }
        if let Some(notice) = notice {
            self.notifications.send_in(&mut tx, notice).await?;
        }
        tx.commit().await?;
        Ok(true)
    }

    /// Removes the files and import data of up to `limit` expired transfers. Their
    /// summaries stay. How many were cleaned.
    pub async fn prune(&self, limit: u64) -> Result<u64> {
        let now = now()?;
        let expired = Query::table(TABLE)
            .filter("expires_at", "<=", now)
            .filter_null("cleaned_at");
        let rows: Vec<Stored> = expired
            .clone()
            .order_by("expires_at")
            .limit(limit.clamp(1, 1000))
            .get_as(&mut self.db()?)
            .await?;
        let mut cleaned = 0;
        for row in rows {
            let entry = expired.clone().filter("id", "=", row.id.as_str());
            // Expired first, so that a job still running cannot publish a file
            // after the files are listed.
            entry
                .clone()
                .update(&mut self.db()?, vec![("state", "expired".into())])
                .await?;
            let disk = self.storage.disk(&row.disk)?;
            for file in disk.list(&directory(row.workspace_id.as_deref(), &row.id)).await? {
                disk.delete(&file).await?;
            }
            if let Some(import) = row.import_id {
                self.imports.forget(import).await?;
            }
            let done = vec![
                ("path", Value::Null),
                ("import_id", Value::Null),
                ("cleaned_at", now.into()),
            ];
            cleaned += entry.update(&mut self.db()?, done).await?;
        }
        Ok(cleaned)
    }

    async fn enqueue(&self, ctx: &RequestContext, id: &str, mut tx: Transaction) -> Result<()> {
        let job = RunTransfer { id: id.to_owned() };
        if self.queue.transactional() {
            // Queued with the transfer's row, or not at all.
            self.queue.push_in(ctx, &mut tx, &job).await?;
            tx.commit().await
        } else {
            tx.commit().await?;
            self.queue.push(ctx, &job).await
        }
    }

    fn new_record(
        &self,
        actor: &Identity,
        scope: Option<&TenantScope>,
        kind: &str,
        name: &str,
    ) -> Result<(String, Vec<(&'static str, Value)>)> {
        if actor.id.len() > LONGEST_USER_ID {
            return Err(Error::http(400, "This account's id is too long for a transfer."));
        }
        let id = random_id()?;
        let now = now()?;
        let row = vec![
            ("id", id.as_str().into()),
            ("owner", actor.id.as_str().into()),
            ("workspace_id", scope.map_or(Value::Null, |s| s.id().into())),
            ("kind", kind.into()),
            ("transfer_type", name.into()),
            ("disk", self.settings.disk.as_str().into()),
            ("created_at", now.into()),
            ("expires_at", (now + self.settings.pending_ttl).into()),
        ];
        Ok((id, row))
    }

    // One of the caller's own transfers. Someone else's is 404, as is one that
    // does not exist.
    async fn owned(&self, actor: &Identity, id: &str) -> Result<Stored> {
        if actor.is_guest() || !is_id(id) {
            return Err(Error::not_found());
        }
        Query::table(TABLE)
            .filter("id", "=", id)
            .filter("owner", "=", actor.id.as_str())
            .first_as(&mut self.db()?)
            .await?
            .ok_or_else(Error::not_found)
    }
}

fn ready(row: &Stored) -> Result<bool> {
    Ok(row.state == "ready" && row.expires_at > now()?)
}

fn progress_json(status: &ImportStatus) -> serde_json::Value {
    json!({
        "state": status.state,
        "total": status.total,
        "processed": status.processed,
        "accepted": status.accepted,
        "rejected": status.rejected,
        "error": status.error,
    })
}

// What is kept of an error: a client's message, or a word for anything else,
// which the log has in full.
fn failure(error: &Error) -> String {
    match error {
        Error::Http { status, message } if *status < 500 => message.clone(),
        _ => "It stopped on an error. See the log.".to_owned(),
    }
}

/// Where a transfer's files are: below the workspace's own folder for one of a
/// workspace, as `TenantScope::path` makes it.
fn directory(workspace: Option<&str>, id: &str) -> String {
    match workspace {
        Some(workspace) => format!("workspaces/{workspace}/transfers/{id}"),
        None => format!("transfers/{id}"),
    }
}

pub(crate) fn is_id(id: &str) -> bool {
    id.len() == 32 && id.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn random_id() -> Result<String> {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).map_err(Error::internal)?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

fn now() -> Result<i64> {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(Error::internal)?
        .as_secs();
    i64::try_from(secs).map_err(Error::internal)
}
