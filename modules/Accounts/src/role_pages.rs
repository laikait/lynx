//! Where somebody who may manage roles makes, changes and deletes the roles kept in
//! the database, and gives them to accounts and takes them away.
//!
//! The same limits as for API tokens: the password is asked for again, a token
//! limited to some scopes is turned away, and nobody gives, changes or takes away
//! a role that holds anything they do not hold themselves, so that managing
//! roles is not a way to become an administrator. Nobody changes their own roles
//! here either: another manager, or the command line, does that.

use std::collections::BTreeSet;
use std::sync::Arc;

use lynx::{Auth, Authorizer, Error, Identity, Request, Response, Result, Sessions, Urls, Views, header};

use crate::{Accounts, normalised};

pub(crate) const MANAGE: &str = "accounts.roles.manage";

async fn manager(request: &Request, auth: &Auth) -> Result<Identity> {
    let identity = auth.identity(&request.ctx).await?;
    if identity.scopes.is_some() {
        return Err(Error::http(403, "A token limited to some scopes cannot manage roles."));
    }
    Ok(identity)
}

async fn back(request: &Request, sessions: &Sessions, urls: &Urls, status: &str) -> Result<Response> {
    sessions.open(&request.ctx).await?.flash("status", status)?;
    Response::redirect(&urls.to("account.roles", &[])?)
}

// What the role grants among the declared capabilities, whichever kind it is.
// `None` when there is no such role.
async fn capabilities_of(accounts: &Accounts, authorizer: &Authorizer, role: &str) -> Result<Option<Vec<String>>> {
    if let Some(declared) = authorizer.role_capabilities(role) {
        return Ok(Some(declared.into_iter().map(str::to_owned).collect()));
    }
    let stored = accounts.stored_roles().await?;
    Ok(stored.into_iter().find(|r| r.name == role).map(|r| {
        r.capabilities
            .into_iter()
            .filter(|c| authorizer.has_capability(c))
            .collect()
    }))
}

// Whether the manager holds everything the role grants.
fn holds_all(authorizer: &Authorizer, identity: &Identity, capabilities: &[String]) -> bool {
    let held: BTreeSet<&str> = authorizer.capabilities_for(identity).into_iter().collect();
    capabilities.iter().all(|c| held.contains(c.as_str()))
}

pub(crate) async fn page(
    request: Request,
    auth: Arc<Auth>,
    accounts: Arc<Accounts>,
    authorizer: Arc<Authorizer>,
    sessions: Arc<Sessions>,
    views: Arc<Views>,
) -> Result<Response> {
    let identity = manager(&request, &auth).await?;
    let mut roles = Vec::new();
    for (name, role) in authorizer.roles() {
        let capabilities = authorizer.role_capabilities(name).unwrap_or_default();
        roles.push(serde_json::json!({
            "name": name,
            "declared": true,
            "grants": role.grants,
            "inherits": role.inherits,
            "capabilities": capabilities,
            "holders": accounts.holders(name).await?,
            "mine": holds_all(&authorizer, &identity, &capabilities.iter().map(|c| (*c).to_owned()).collect::<Vec<_>>()),
        }));
    }
    for role in accounts.stored_roles().await? {
        let capabilities: Vec<String> = role
            .capabilities
            .iter()
            .filter(|c| authorizer.has_capability(c))
            .cloned()
            .collect();
        roles.push(serde_json::json!({
            "name": role.name,
            "declared": false,
            "capabilities": capabilities,
            "holders": accounts.holders(&role.name).await?,
            "mine": holds_all(&authorizer, &identity, &capabilities),
        }));
    }
    let held: Vec<_> = authorizer
        .capabilities_for(&identity)
        .into_iter()
        .map(|name| {
            let about = authorizer
                .permissions()
                .find(|(declared, _)| *declared == name)
                .map(|(_, permission)| permission.description.clone());
            serde_json::json!({ "name": name, "description": about })
        })
        .collect();
    let data = serde_json::json!({
        "status": sessions.open(&request.ctx).await?.get::<String>("status"),
        "roles": roles,
        "capabilities": held,
    });
    let page = views.render(&request.ctx, "@Accounts/roles", data).await?;
    Ok(page_headers(Response::html(page)))
}

fn page_headers(response: Response) -> Response {
    response.with_header(header::CACHE_CONTROL, header::HeaderValue::from_static("no-store"))
}

// The manager, if they typed their password right: otherwise the answer to give.
async fn confirmed(
    request: &Request,
    auth: &Auth,
    accounts: &Accounts,
) -> Result<std::result::Result<Identity, &'static str>> {
    let identity = manager(request, auth).await?;
    let email = accounts.email_of(&identity.id).await?;
    let password = request.input("current_password").unwrap_or_default();
    Ok(match auth.verify(&request.ctx, &email, &password).await? {
        Some(_) => Ok(identity),
        None => Err("The current password is not right."),
    })
}

pub(crate) async fn save(
    request: Request,
    auth: Arc<Auth>,
    accounts: Arc<Accounts>,
    authorizer: Arc<Authorizer>,
    sessions: Arc<Sessions>,
    urls: Arc<Urls>,
) -> Result<Response> {
    let identity = match confirmed(&request, &auth, &accounts).await? {
        Ok(identity) => identity,
        Err(status) => return back(&request, &sessions, &urls, status).await,
    };
    let name = request.input("role").unwrap_or_default().trim().to_owned();
    if authorizer.has_role(&name) {
        return back(
            &request,
            &sessions,
            &urls,
            "A module declares that role; it cannot be changed here.",
        )
        .await;
    }
    // Only what the manager holds is offered, and only that is taken.
    let chosen: Vec<String> = authorizer
        .capabilities_for(&identity)
        .into_iter()
        .filter(|capability| request.input(&format!("capability:{capability}")).is_some())
        .map(str::to_owned)
        .collect();
    if chosen.is_empty() {
        return back(&request, &sessions, &urls, "Tick at least one capability.").await;
    }
    // Changing a role that holds more than the manager does would let them take
    // the rest away from everybody, or hide it behind a new name.
    if let Some(existing) = capabilities_of(&accounts, &authorizer, &name).await?
        && !holds_all(&authorizer, &identity, &existing)
    {
        return back(&request, &sessions, &urls, "That role holds more than you do.").await;
    }
    let chosen: Vec<&str> = chosen.iter().map(String::as_str).collect();
    let status = match accounts.save_role(&name, &chosen).await {
        Ok(()) => format!("The role {name} is saved."),
        Err(Error::Internal(_)) => {
            "That is not a name for a role: lowercase letters and digits, joined by dots, underscores or hyphens."
                .to_owned()
        }
        Err(other) => return Err(other),
    };
    back(&request, &sessions, &urls, &status).await
}

pub(crate) async fn delete(
    request: Request,
    auth: Arc<Auth>,
    accounts: Arc<Accounts>,
    authorizer: Arc<Authorizer>,
    sessions: Arc<Sessions>,
    urls: Arc<Urls>,
) -> Result<Response> {
    let identity = match confirmed(&request, &auth, &accounts).await? {
        Ok(identity) => identity,
        Err(status) => return back(&request, &sessions, &urls, status).await,
    };
    let name = request.param("role").unwrap_or_default().to_owned();
    let status = match capabilities_of(&accounts, &authorizer, &name).await? {
        Some(_) if authorizer.has_role(&name) => "A module declares that role; it cannot be deleted here.",
        Some(held) if !holds_all(&authorizer, &identity, &held) => "That role holds more than you do.",
        Some(_) => {
            accounts.delete_role(&name).await?;
            "The role is deleted, and taken from every account that had it."
        }
        None => "There is no such role.",
    };
    back(&request, &sessions, &urls, status).await
}

async fn change(
    request: &Request,
    auth: &Auth,
    accounts: &Accounts,
    authorizer: &Authorizer,
    give: bool,
) -> Result<String> {
    let identity = match confirmed(request, auth, accounts).await? {
        Ok(identity) => identity,
        Err(status) => return Ok(status.to_owned()),
    };
    let role = request.param("role").unwrap_or_default().to_owned();
    let Some(held) = capabilities_of(accounts, authorizer, &role).await? else {
        return Ok("There is no such role.".to_owned());
    };
    if !holds_all(authorizer, &identity, &held) {
        return Ok("That role holds more than you do.".to_owned());
    }
    let target = normalised(&request.input("email").unwrap_or_default());
    if target == normalised(&accounts.email_of(&identity.id).await?) {
        return Ok("Somebody else changes your roles.".to_owned());
    }
    let done = if give {
        accounts.grant(&target, &role).await
    } else {
        accounts.revoke(&target, &role).await
    };
    Ok(match (done, give) {
        (Ok(()), true) => format!("{target} now has the role {role}."),
        (Ok(()), false) => format!("{target} no longer has the role {role}."),
        (Err(Error::Internal(_)), true) => "There is no account with that address.".to_owned(),
        (Err(Error::Internal(_)), false) => "There is no such account, or it does not have that role.".to_owned(),
        (Err(other), _) => return Err(other),
    })
}

pub(crate) async fn grant(
    request: Request,
    auth: Arc<Auth>,
    accounts: Arc<Accounts>,
    authorizer: Arc<Authorizer>,
    sessions: Arc<Sessions>,
    urls: Arc<Urls>,
) -> Result<Response> {
    let status = change(&request, &auth, &accounts, &authorizer, true).await?;
    back(&request, &sessions, &urls, &status).await
}

pub(crate) async fn revoke(
    request: Request,
    auth: Arc<Auth>,
    accounts: Arc<Accounts>,
    authorizer: Arc<Authorizer>,
    sessions: Arc<Sessions>,
    urls: Arc<Urls>,
) -> Result<Response> {
    let status = change(&request, &auth, &accounts, &authorizer, false).await?;
    back(&request, &sessions, &urls, &status).await
}
