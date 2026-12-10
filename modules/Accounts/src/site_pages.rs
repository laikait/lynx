//! Where somebody sees the sites they can sign in with, links another, and
//! unlinks one.
//!
//! Linking adds a way into the account, so it asks for the password again when
//! the account has one, as making a token does: a browser left logged in is not
//! enough. The other site sends the visitor back to the sign-in callback, which
//! links only if who is logged in then is who began it. The last way in is never
//! taken away: an account without a password keeps its last site.

use std::sync::Arc;

use lynx::{Auth, Error, Request, Response, Result, Sessions, Urls, Views, header};

use crate::social::label;
use crate::{Accounts, SocialSignIn, utc};

// Who is asking, if they may manage the sites they sign in with.
async fn owner(request: &Request, auth: &Auth) -> Result<lynx::Identity> {
    let identity = auth.identity(&request.ctx).await?;
    if identity.scopes.is_some() {
        return Err(Error::http(
            403,
            "A token limited to some scopes cannot manage the sites you sign in with.",
        ));
    }
    Ok(identity)
}

pub(crate) async fn back(request: &Request, sessions: &Sessions, urls: &Urls, status: &str) -> Result<Response> {
    sessions.open(&request.ctx).await?.flash("status", status)?;
    Response::redirect(&urls.to("account.sites", &[])?)
}

// Whether the password given is right, for an account that has one.
async fn confirmed(request: &Request, auth: &Auth, accounts: &Accounts, id: i64) -> Result<bool> {
    if !accounts.has_password(id).await? {
        return Ok(true);
    }
    let email = accounts.email_of(&id.to_string()).await?;
    let password = request.input("current_password").unwrap_or_default();
    Ok(auth.verify(&request.ctx, &email, &password).await?.is_some())
}

pub(crate) async fn page(
    request: Request,
    auth: Arc<Auth>,
    accounts: Arc<Accounts>,
    signin: Arc<SocialSignIn>,
    sessions: Arc<Sessions>,
    views: Arc<Views>,
) -> Result<Response> {
    let identity = owner(&request, &auth).await?;
    let id: i64 = identity.id.parse().map_err(Error::internal)?;
    let linked = accounts.links_of(id).await?;
    let mut sites: Vec<serde_json::Value> = signin
        .names()
        .into_iter()
        .map(|name| {
            let since = linked.iter().find(|(p, _)| *p == name).map(|(_, at)| utc(*at));
            serde_json::json!({ "name": name, "label": label(&name), "linked": since })
        })
        .collect();
    // A link to a site that is no longer configured can still be removed.
    for (provider, at) in &linked {
        if !signin.names().contains(provider) {
            sites.push(
                serde_json::json!({ "name": provider, "label": label(provider), "linked": utc(*at), "gone": true }),
            );
        }
    }
    let has_password = accounts.has_password(id).await?;
    let data = serde_json::json!({
        "status": sessions.open(&request.ctx).await?.get::<String>("status"),
        "sites": sites,
        "has_password": has_password,
        "last": !has_password && linked.len() <= 1,
    });
    let page = views.render(&request.ctx, "@Accounts/sites", data).await?;
    Ok(Response::html(page).with_header(header::CACHE_CONTROL, header::HeaderValue::from_static("no-store")))
}

pub(crate) async fn link(
    request: Request,
    auth: Arc<Auth>,
    accounts: Arc<Accounts>,
    signin: Arc<SocialSignIn>,
    sessions: Arc<Sessions>,
    urls: Arc<Urls>,
) -> Result<Response> {
    let identity = owner(&request, &auth).await?;
    let id: i64 = identity.id.parse().map_err(Error::internal)?;
    let provider = request.param("provider").unwrap_or_default().to_owned();
    if !signin.names().contains(&provider) {
        return Err(Error::not_found());
    }
    if !confirmed(&request, &auth, &accounts, id).await? {
        return back(&request, &sessions, &urls, "The current password is not right.").await;
    }
    if accounts.links_of(id).await?.iter().any(|(p, _)| *p == provider) {
        let status = format!(
            "{} is already linked. Unlink it first to link another.",
            label(&provider)
        );
        return back(&request, &sessions, &urls, &status).await;
    }
    let to = urls.to("account.sites", &[])?;
    signin.start_link(&provider, &identity.id, &to).await
}

pub(crate) async fn unlink(
    request: Request,
    auth: Arc<Auth>,
    accounts: Arc<Accounts>,
    sessions: Arc<Sessions>,
    urls: Arc<Urls>,
) -> Result<Response> {
    let identity = owner(&request, &auth).await?;
    let id: i64 = identity.id.parse().map_err(Error::internal)?;
    let provider = request.param("provider").unwrap_or_default().to_owned();
    let linked = accounts.links_of(id).await?;
    if !linked.iter().any(|(p, _)| *p == provider) {
        return back(&request, &sessions, &urls, "That site is not linked.").await;
    }
    if !confirmed(&request, &auth, &accounts, id).await? {
        return back(&request, &sessions, &urls, "The current password is not right.").await;
    }
    if !accounts.has_password(id).await? && linked.len() <= 1 {
        let status = "This is the only way you sign in. Set a password first: log out and use the page for a forgotten password.";
        return back(&request, &sessions, &urls, status).await;
    }
    accounts.social_unlink(id, &provider).await?;
    let status = format!("{} is no longer linked.", label(&provider));
    back(&request, &sessions, &urls, &status).await
}
