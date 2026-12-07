//! The inbox's routes, which the engine serves under `notifications.path`.

use std::sync::Arc;

use http::{HeaderValue, header};
use lynx_auth::Auth;
use lynx_core::{Binder, Error, Result, binder};
use lynx_http::{Request, Response};
use lynx_routing::Route;
use serde_json::{Value, json};

use crate::Notifications;

const ID: &str = "[0-9a-f]{64}";

/// The inbox's routes under `path`, such as `/notifications`, all needing a
/// login and named `notifications.*`. `module` is who serves them.
pub fn routes(path: &str, module: &'static str) -> Vec<Route<Binder<Request, Result<Response>>>> {
    let route = |method, suffix: &str, name: &str, handler| {
        let mut route = Route::new(method, format!("{path}{suffix}"), module, handler);
        route.name = Some(format!("notifications.{name}"));
        route.auth = true;
        if suffix.contains("{id}") {
            route.constrain("id", ID);
        }
        route
    };
    vec![
        route("GET", "", "index", binder(listing)),
        route("GET", "/unread-count", "count", binder(count)),
        route("POST", "/read-all", "read-all", binder(read_all)),
        route("GET", "/{id}", "show", binder(show)),
        route("POST", "/{id}/read", "read", binder(read)),
    ]
}

// JSON whatever the request accepts, and kept by no cache: it is one person's.
fn reply(body: Value) -> Result<Response> {
    Ok(Response::json(&body)?.with_header(header::CACHE_CONTROL, HeaderValue::from_static("private, no-store")))
}

fn id(request: &Request) -> &str {
    request.param("id").unwrap_or_default()
}

async fn listing(request: Request, inbox: Arc<Notifications>, auth: Arc<Auth>) -> Result<Response> {
    let identity = auth.identity(&request.ctx).await?;
    let offset = match request.query_value("offset") {
        None => 0,
        Some(offset) => offset
            .parse::<u64>()
            .ok()
            .filter(|o| *o <= 1_000_000)
            .ok_or_else(|| Error::http(400, "offset is a number from 0 to 1000000."))?,
    };
    let page = inbox.listing(&identity, offset).await?;
    let unread = inbox.unread_count(&identity).await?;
    reply(json!({
        "notifications": page.notifications,
        "next_offset": page.next_offset,
        "unread_count": unread,
    }))
}

async fn count(request: Request, inbox: Arc<Notifications>, auth: Arc<Auth>) -> Result<Response> {
    let identity = auth.identity(&request.ctx).await?;
    reply(json!({ "unread_count": inbox.unread_count(&identity).await? }))
}

async fn show(request: Request, inbox: Arc<Notifications>, auth: Arc<Auth>) -> Result<Response> {
    let identity = auth.identity(&request.ctx).await?;
    reply(json!(inbox.show(&identity, id(&request)).await?))
}

async fn read(request: Request, inbox: Arc<Notifications>, auth: Arc<Auth>) -> Result<Response> {
    let identity = auth.identity(&request.ctx).await?;
    inbox.mark_read(&identity, id(&request)).await?;
    reply(json!({ "read": true }))
}

async fn read_all(request: Request, inbox: Arc<Notifications>, auth: Arc<Auth>) -> Result<Response> {
    let identity = auth.identity(&request.ctx).await?;
    reply(json!({ "updated": inbox.mark_all_read(&identity).await? }))
}
