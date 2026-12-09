//! Where somebody makes, sees and ends their own API tokens.
//!
//! Making one asks for the password again, as changing how an account is
//! protected does: a browser left logged in is not enough, and a token cannot
//! make another. A token limited to some scopes is turned away from these pages
//! altogether. What a token may do is chosen from what its maker may do, so
//! it never holds more than they do, and one lasts 30, 90 or 365 days: a token
//! that does not expire is for an administrator to make on the command line.

use std::sync::Arc;

use lynx::{Auth, Authorizer, Error, Request, Response, Result, Sessions, Urls, Views, header};

use crate::tokens::LONGEST_NAME;
use crate::{Accounts, now, utc};

/// How many tokens one account may hold, expired ones included.
const MOST: usize = 25;
const LIFETIMES: [u32; 3] = [30, 90, 365];

fn no_store(response: Response) -> Response {
    response
        .with_header(header::CACHE_CONTROL, header::HeaderValue::from_static("no-store"))
        .with_header(header::PRAGMA, header::HeaderValue::from_static("no-cache"))
}

// Who is asking, if they may manage tokens.
async fn owner(request: &Request, auth: &Auth) -> Result<lynx::Identity> {
    let identity = auth.identity(&request.ctx).await?;
    if identity.scopes.is_some() {
        return Err(Error::http(403, "A token limited to some scopes cannot manage tokens."));
    }
    Ok(identity)
}

async fn back(request: &Request, sessions: &Sessions, urls: &Urls, status: &str) -> Result<Response> {
    sessions.open(&request.ctx).await?.flash("status", status)?;
    Response::redirect(&urls.to("account.tokens", &[])?)
}

pub(crate) async fn page(
    request: Request,
    auth: Arc<Auth>,
    accounts: Arc<Accounts>,
    authorizer: Arc<Authorizer>,
    sessions: Arc<Sessions>,
    views: Arc<Views>,
) -> Result<Response> {
    let identity = owner(&request, &auth).await?;
    let email = accounts.email_of(&identity.id).await?;
    let current = now()?;
    let tokens: Vec<_> = accounts
        .tokens(&email)
        .await?
        .into_iter()
        .map(|token| {
            serde_json::json!({
                "id": token.id,
                "name": token.name,
                "created": utc(token.created_at),
                "expires": token.expires_at.map(utc),
                "expired": token.expires_at.is_some_and(|at| at <= current),
                "scopes": token.scopes.as_deref().map(|s| s.split(',').collect::<Vec<_>>()),
            })
        })
        .collect();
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
        "tokens": tokens,
        "capabilities": held,
        "lifetimes": LIFETIMES,
        "longest_name": LONGEST_NAME,
        "full": tokens.len() >= MOST,
        "most": MOST,
    });
    let page = views.render(&request.ctx, "@Accounts/tokens", data).await?;
    Ok(no_store(Response::html(page)))
}

pub(crate) async fn make(
    request: Request,
    auth: Arc<Auth>,
    accounts: Arc<Accounts>,
    authorizer: Arc<Authorizer>,
    sessions: Arc<Sessions>,
    urls: Arc<Urls>,
    views: Arc<Views>,
) -> Result<Response> {
    let identity = owner(&request, &auth).await?;
    let email = accounts.email_of(&identity.id).await?;
    let password = request.input("current_password").unwrap_or_default();
    if auth.verify(&request.ctx, &email, &password).await?.is_none() {
        return back(&request, &sessions, &urls, "The current password is not right.").await;
    }
    let name = request.input("name").unwrap_or_default().trim().to_owned();
    if name.is_empty() || name.chars().count() > LONGEST_NAME {
        let status = format!("Name the token, in at most {LONGEST_NAME} characters.");
        return back(&request, &sessions, &urls, &status).await;
    }
    if accounts.tokens(&email).await?.len() >= MOST {
        let status = format!("An account may hold {MOST} tokens. End one first.");
        return back(&request, &sessions, &urls, &status).await;
    }
    let days = request
        .input("days")
        .and_then(|days| days.parse::<u32>().ok())
        .filter(|days| LIFETIMES.contains(days));
    let Some(days) = days else {
        return back(&request, &sessions, &urls, "Choose how long the token lasts.").await;
    };
    let token = if request.input("access").as_deref() == Some("all") {
        accounts.create_token(&email, &name, Some(days)).await?
    } else {
        let chosen: Vec<&str> = authorizer
            .capabilities_for(&identity)
            .into_iter()
            .filter(|capability| request.input(&format!("scope:{capability}")).is_some())
            .collect();
        if chosen.is_empty() {
            let status = "Tick what the token may do, or choose everything you may do.";
            return back(&request, &sessions, &urls, status).await;
        }
        accounts.create_scoped_token(&email, &name, Some(days), &chosen).await?
    };
    let data = serde_json::json!({ "name": name, "token": token, "days": days });
    let page = views.render(&request.ctx, "@Accounts/token-made", data).await?;
    Ok(no_store(Response::html(page)))
}

pub(crate) async fn end(
    request: Request,
    auth: Arc<Auth>,
    accounts: Arc<Accounts>,
    sessions: Arc<Sessions>,
    urls: Arc<Urls>,
) -> Result<Response> {
    let identity = owner(&request, &auth).await?;
    let email = accounts.email_of(&identity.id).await?;
    let status = match accounts.revoke_token(&email, request.param_int("id")?).await {
        Ok(()) => "The token no longer works.",
        Err(_) => "There is no such token.",
    };
    back(&request, &sessions, &urls, status).await
}
