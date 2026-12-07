//! Workspaces, their members and invitations, and the scope that every access to
//! a workspace's data goes through.

use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use lynx::{
    Audit, AuditChange, AuditEntry, Auth, Authorizer, Connections, Database, Error, Executor, Identity, Query,
    RequestContext, Result, Transaction, Value, generate_token, token_fingerprint,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

pub const WORKSPACES: &str = "workspaces";
pub const MEMBERS: &str = "workspace_members";
pub const INVITES: &str = "workspace_invites";
pub const RECORDS: &str = "workspace_records";

pub const OWNER: &str = "workspace.owner";
pub const EDITOR: &str = "workspace.editor";
pub const VIEWER: &str = "workspace.viewer";

/// How long an invitation can be accepted.
const INVITE_SECONDS: i64 = 86_400;
const PAGE: u64 = 100;
const LONGEST_NAME: usize = 120;
const LONGEST_USER_ID: usize = 191;

/// A workspace someone belongs to, and their role in it.
#[derive(Debug, Serialize, Deserialize)]
pub struct Listed {
    pub id: String,
    pub name: String,
    pub role: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Member {
    pub user_id: String,
    pub role: String,
}

/// Proof that `actor` belongs to the workspace `id`, with `role`. Only
/// [`Workspaces::within`] makes one, so code that is handed a scope may trust it.
/// Each request and each job makes its own: membership is checked again every time.
#[derive(Clone, Debug)]
pub struct TenantScope {
    id: String,
    actor: Identity,
    role: String,
}

impl TenantScope {
    pub fn id(&self) -> &str {
        &self.id
    }

    /// Who acts, with the membership role as their only role.
    pub fn actor(&self) -> &Identity {
        &self.actor
    }

    pub fn role(&self) -> &str {
        &self.role
    }

    /// `table`, limited to this workspace's rows. Group any `OR` with
    /// `filter_any`, so that the limit holds for every branch, and limit joins and
    /// SQL you write yourself the same way.
    pub fn table(&self, table: &str) -> Query {
        Query::table(table).filter("workspace_id", "=", self.id.as_str())
    }

    /// `values` with this workspace's `workspace_id` first, for an insert.
    pub fn row<'a>(&self, values: Vec<(&'a str, Value)>) -> Vec<(&'a str, Value)> {
        let mut row = vec![("workspace_id", Value::from(self.id.as_str()))];
        row.extend(values.into_iter().filter(|(column, _)| *column != "workspace_id"));
        row
    }

    /// A relative path below `workspaces/<id>/`, for a storage disk. Refuses
    /// anything that could lead out of it.
    pub fn path(&self, relative: &str) -> Result<String> {
        let safe = !relative.is_empty()
            && !relative.contains(['\\', '\0'])
            && relative.split('/').all(|s| !s.is_empty() && s != "." && s != "..");
        match safe {
            true => Ok(format!("workspaces/{}/{relative}", self.id)),
            false => Err(Error::internal("use a relative path inside the workspace")),
        }
    }

    /// A cache key prefix of this workspace's own.
    pub fn cache_prefix(&self) -> String {
        format!("workspace-{}:", &sha256(&self.id)[..32])
    }

    /// The audit `entity_id` of one record of this workspace: records of two
    /// workspaces with the same id never share a history.
    pub fn audit_id(&self, record: &str) -> String {
        sha256(&format!("{}\0{record}", self.id))
    }

    /// An error unless the membership role grants `capability`: 403.
    pub async fn authorize(&self, authorizer: &Authorizer, ctx: &RequestContext, capability: &str) -> Result<()> {
        authorizer
            .authorize_on(ctx, &self.actor, capability, Arc::new(self.clone()))
            .await
    }
}

pub struct Workspaces {
    connections: Arc<Connections>,
    authorizer: Arc<Authorizer>,
    auth: Arc<Auth>,
    audit: Arc<Audit>,
}

impl Workspaces {
    pub fn new(connections: Arc<Connections>, authorizer: Arc<Authorizer>, auth: Arc<Auth>, audit: Arc<Audit>) -> Self {
        Self {
            connections,
            authorizer,
            auth,
            audit,
        }
    }

    pub fn db(&self) -> Result<Database> {
        self.connections.get(None)
    }

    /// A new workspace, with `actor` as its owner. Its id.
    pub async fn create(&self, actor: &Identity, name: &str) -> Result<String> {
        if actor.is_guest() {
            return Err(Error::http(401, "You need to be logged in."));
        }
        let name = name.trim();
        if name.is_empty() || name.chars().count() > LONGEST_NAME || actor.id.len() > LONGEST_USER_ID {
            return Err(Error::http(400, "Send a workspace name of up to 120 characters."));
        }
        let id = random_id()?;
        let mut tx = self.db()?.begin().await?;
        let row = vec![
            ("id", id.as_str().into()),
            ("name", name.into()),
            ("created_at", now()?.into()),
        ];
        Query::table(WORKSPACES).insert(&mut tx, row).await?;
        Query::table(MEMBERS)
            .insert(&mut tx, member_row(&id, &actor.id, OWNER))
            .await?;
        tx.commit().await?;
        Ok(id)
    }

    /// The workspaces `actor` belongs to, 100 at a time.
    pub async fn listing(&self, actor: &Identity, offset: u64) -> Result<Vec<Listed>> {
        if actor.is_guest() {
            return Ok(Vec::new());
        }
        let mut db = self.db()?;
        let memberships: Vec<Membership> = Query::table(MEMBERS)
            .select(&["workspace_id", "role"])
            .filter("user_id", "=", actor.id.as_str())
            .order_by("workspace_id")
            .limit(PAGE)
            .offset(offset)
            .get_as(&mut db)
            .await?;
        if memberships.is_empty() {
            return Ok(Vec::new());
        }
        let ids: Vec<&str> = memberships.iter().map(|m| m.workspace_id.as_str()).collect();
        let names: Vec<Named> = Query::table(WORKSPACES)
            .select(&["id", "name"])
            .filter_in("id", ids)
            .get_as(&mut db)
            .await?;
        Ok(memberships
            .into_iter()
            .filter_map(|m| {
                let named = names.iter().find(|n| n.id == m.workspace_id)?;
                Some(Listed {
                    name: named.name.clone(),
                    id: m.workspace_id,
                    role: m.role,
                })
            })
            .collect())
    }

    /// The scope of workspace `id` for `actor`, once their membership grants
    /// `capability`. A workspace they do not belong to, or that does not exist,
    /// is 404 alike; a role without the capability is 403.
    pub async fn within(
        &self,
        ctx: &RequestContext,
        actor: &Identity,
        id: &str,
        capability: &str,
    ) -> Result<TenantScope> {
        if actor.is_guest() || !is_workspace_id(id) {
            return Err(Error::not_found());
        }
        let role = Query::table(MEMBERS)
            .filter("workspace_id", "=", id)
            .filter("user_id", "=", actor.id.as_str())
            .value(&mut self.db()?, "role")
            .await?
            .and_then(text)
            .filter(|role| [OWNER, EDITOR, VIEWER].contains(&role.as_str()))
            .ok_or_else(Error::not_found)?;
        let scope = TenantScope {
            id: id.to_owned(),
            actor: actor.with_roles(&[role.as_str()]),
            role,
        };
        scope.authorize(&self.authorizer, ctx, capability).await?;
        Ok(scope)
    }

    /// `within` for work done later, such as a job: the account is loaded again
    /// by id, so a suspended one or a member removed since is refused. Put the
    /// user and workspace ids in the job, never a scope.
    pub async fn for_job(
        &self,
        ctx: &RequestContext,
        user_id: &str,
        id: &str,
        capability: &str,
    ) -> Result<TenantScope> {
        let actor = self.auth.by_id(user_id).await?.ok_or_else(Error::not_found)?;
        self.within(ctx, &actor, id, capability).await
    }

    /// An invitation to `email` with `role`, an editor's or a viewer's. The token
    /// is shown once, to be handed over; only its fingerprint is kept.
    pub async fn invite(&self, ctx: &RequestContext, scope: &TenantScope, email: &str, role: &str) -> Result<String> {
        scope.authorize(&self.authorizer, ctx, "workspace.members").await?;
        let role = invitable(role)?;
        let email = email.trim().to_lowercase();
        if !plausible_email(&email) {
            return Err(Error::http(400, "Send a valid email address."));
        }
        let token = generate_token()?;
        let row = scope.row(vec![
            ("fingerprint", token_fingerprint(&token).into()),
            ("email", email.into()),
            ("role", role.into()),
            ("expires_at", (now()? + INVITE_SECONDS).into()),
        ]);
        Query::table(INVITES).insert(&mut self.db()?, row).await?;
        Ok(token)
    }

    /// Joins the workspace an invitation is for, once. The invitation must be
    /// to the address the account has proven is its own. The workspace's id.
    pub async fn accept(&self, actor: &Identity, token: &str) -> Result<String> {
        let Some(email) = actor
            .verified_email
            .as_deref()
            .filter(|_| actor.id.len() <= LONGEST_USER_ID)
        else {
            return Err(Error::http(
                403,
                "Verify your account's email address before accepting a workspace invitation.",
            ));
        };
        let now = now()?;
        let open = Query::table(INVITES)
            .filter("fingerprint", "=", token_fingerprint(token))
            .filter("email", "=", email.trim().to_lowercase())
            .filter_null("used_at")
            .filter("expires_at", ">", now);
        let mut tx = self.db()?.begin().await?;
        let invite: Invite = open.first_as(&mut tx).await?.ok_or_else(Error::not_found)?;
        let role = invitable(&invite.role)?;
        // Two acceptances at once: only one marks it used.
        if open.update(&mut tx, vec![("used_at", now.into())]).await? != 1 {
            return Err(Error::not_found());
        }
        // Someone already a member keeps the role they have.
        tx.insert_unique(MEMBERS, member_row(&invite.workspace_id, &actor.id, role))
            .await?;
        tx.commit().await?;
        Ok(invite.workspace_id)
    }

    /// The members, 100 at a time, for an owner.
    pub async fn members(&self, ctx: &RequestContext, scope: &TenantScope, offset: u64) -> Result<Vec<Member>> {
        scope.authorize(&self.authorizer, ctx, "workspace.members").await?;
        scope
            .table(MEMBERS)
            .select(&["user_id", "role"])
            .order_by("user_id")
            .limit(PAGE)
            .offset(offset)
            .get_as(&mut self.db()?)
            .await
    }

    /// Makes a member who is not an owner an editor or a viewer.
    pub async fn change_role(&self, ctx: &RequestContext, scope: &TenantScope, user: &str, role: &str) -> Result<()> {
        scope.authorize(&self.authorizer, ctx, "workspace.members").await?;
        let role = invitable(role)?;
        let changed = editable(scope, user)
            .update(&mut self.db()?, vec![("role", role.into())])
            .await?;
        if changed == 0 {
            return Err(Error::not_found());
        }
        Ok(())
    }

    /// Removes a member who is not an owner.
    pub async fn remove(&self, ctx: &RequestContext, scope: &TenantScope, user: &str) -> Result<()> {
        scope.authorize(&self.authorizer, ctx, "workspace.members").await?;
        if editable(scope, user).delete(&mut self.db()?).await? == 0 {
            return Err(Error::not_found());
        }
        Ok(())
    }

    /// The workspace's name.
    pub async fn name(&self, scope: &TenantScope) -> Result<String> {
        let name = Query::table(WORKSPACES)
            .filter("id", "=", scope.id())
            .value(&mut self.db()?, "name")
            .await?;
        Ok(name.and_then(text).unwrap_or_default())
    }

    /// One record's value.
    pub async fn record(&self, ctx: &RequestContext, scope: &TenantScope, id: &str) -> Result<Option<String>> {
        scope.authorize(&self.authorizer, ctx, "workspace.read").await?;
        let value = scope
            .table(RECORDS)
            .filter("id", "=", id)
            .value(&mut self.db()?, "value")
            .await?;
        Ok(value.and_then(text))
    }

    /// Stores a record in the caller's transaction, such as a request's or a
    /// CSV row's, with an audit entry beside it. Whether it is new.
    pub async fn save_record(
        &self,
        tx: &mut Transaction,
        ctx: &RequestContext,
        scope: &TenantScope,
        id: &str,
        value: &str,
    ) -> Result<bool> {
        scope.authorize(&self.authorizer, ctx, "workspace.write").await?;
        let record = scope.table(RECORDS).filter("id", "=", id);
        let row = scope.row(vec![("id", id.into()), ("value", value.into())]);
        let created = tx.insert_unique(RECORDS, row).await?;
        let mut change = AuditChange::new(&scope.actor.id, "workspace.record.save", RECORDS, scope.audit_id(id))
            .after(serde_json::json!({ "value": value }));
        if !created {
            let before = record.clone().lock_for_update().value(tx, "value").await?;
            let before = before.and_then(text);
            record.update(tx, vec![("value", value.into())]).await?;
            change = change.before(serde_json::json!({ "value": before }));
        }
        self.audit.record(tx, change).await?;
        Ok(created)
    }

    /// The latest changes to one record, newest first, for an owner.
    pub async fn history(&self, ctx: &RequestContext, scope: &TenantScope, id: &str) -> Result<Vec<AuditEntry>> {
        scope.authorize(&self.authorizer, ctx, "workspace.members").await?;
        let mut db = self.db()?;
        self.audit
            .history(&mut db as &mut dyn Executor, RECORDS, scope.audit_id(id), 100)
            .await
    }
}

#[derive(Deserialize)]
struct Membership {
    workspace_id: String,
    role: String,
}

#[derive(Deserialize)]
struct Named {
    id: String,
    name: String,
}

#[derive(Deserialize)]
struct Invite {
    workspace_id: String,
    role: String,
}

// Owners are not changed or removed here: a workspace always keeps its owner.
fn editable(scope: &TenantScope, user: &str) -> Query {
    scope
        .table(MEMBERS)
        .filter("user_id", "=", user)
        .filter("role", "<>", OWNER)
}

fn member_row<'a>(workspace: &str, user: &str, role: &str) -> Vec<(&'a str, Value)> {
    vec![
        ("workspace_id", workspace.into()),
        ("user_id", user.into()),
        ("role", role.into()),
    ]
}

fn invitable(role: &str) -> Result<&'static str> {
    match role {
        EDITOR => Ok(EDITOR),
        VIEWER => Ok(VIEWER),
        _ => Err(Error::http(
            400,
            "The role must be workspace.editor or workspace.viewer.",
        )),
    }
}

pub(crate) fn is_workspace_id(id: &str) -> bool {
    id.len() == 32 && id.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

// Not a full check: enough that a typo is caught. Only the owner of the
// address can accept, because acceptance needs it verified.
fn plausible_email(email: &str) -> bool {
    let Some((local, domain)) = email.split_once('@') else {
        return false;
    };
    email.len() <= 254
        && !local.is_empty()
        && domain.contains('.')
        && !domain.starts_with('.')
        && !domain.ends_with('.')
        && !domain.contains('@')
        && !email.chars().any(|c| c.is_whitespace() || c.is_control())
}

fn text(value: Value) -> Option<String> {
    match value {
        Value::Text(text) => Some(text),
        _ => None,
    }
}

fn random_id() -> Result<String> {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).map_err(Error::internal)?;
    Ok(hex(&bytes))
}

fn sha256(text: &str) -> String {
    hex(&Sha256::digest(text.as_bytes()))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn now() -> Result<i64> {
    let seconds = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(Error::internal)?
        .as_secs();
    i64::try_from(seconds).map_err(Error::internal)
}
