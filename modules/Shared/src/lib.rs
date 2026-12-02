//! The module every application has: the home page and the health check.

use std::sync::Arc;

use lynx::{ModuleContext, RESPONSE_INSTANCE, Request, Response, Result, Views, header};

include!(concat!(env!("OUT_DIR"), "/embedded.rs"));

pub fn module(m: &mut ModuleContext) {
    m.version("1.0.0").embedded(embedded());

    m.routes(|r| {
        r.get("/", home).name("home");
        r.get("/health", health).name("health");
    });

    m.filters(|f| {
        f.add(RESPONSE_INSTANCE, 90, |_, mut response: Response| {
            response
                .headers
                .entry(header::X_CONTENT_TYPE_OPTIONS)
                .or_insert(header::HeaderValue::from_static("nosniff"));
            Ok(response)
        })
    });
}

async fn home(request: Request, views: Arc<Views>) -> Result<Response> {
    Ok(Response::html(views.render(&request.ctx, "home", ()).await?))
}

async fn health(_: Request) -> Result<Response> {
    Response::json(&serde_json::json!({ "status": "ok" }))
}
