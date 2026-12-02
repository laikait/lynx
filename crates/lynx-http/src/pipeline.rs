use std::panic::AssertUnwindSafe;
use std::sync::Arc;

use futures_util::FutureExt;
use http::StatusCode;
use http::header::{ALLOW, HeaderValue};
use lynx_core::{BoxFuture, Error, Filters, HookKey, Hooks, RequestContext, Result, Services};
use lynx_routing::{Match, Router};

use crate::{Request, Response};

pub type Handler = Arc<dyn Fn(Request) -> BoxFuture<'static, Result<Response>> + Send + Sync>;

#[derive(Clone)]
pub struct RequestInfo {
    pub method: Arc<str>,
    pub path: Arc<str>,
}

pub const REQUEST_RECEIVED: HookKey<RequestInfo> = HookKey::new("request.received");
pub const ROUTE_MATCHED: HookKey<RequestInfo> = HookKey::new("route.matched");
pub const DISPATCH_BEFORE: HookKey<RequestInfo> = HookKey::new("dispatch.before");
pub const DISPATCH_AFTER: HookKey<RequestInfo> = HookKey::new("dispatch.after");
pub const REQUEST_FAILED: HookKey<Arc<str>> = HookKey::new("request.failed");
pub const ERROR_RESPONSE: HookKey<Response> = HookKey::new("error.response");
pub const RESPONSE_INSTANCE: HookKey<Response> = HookKey::new("response.instance");

pub struct HttpApp {
    router: Router<Handler>,
    hooks: Arc<Hooks>,
    filters: Arc<Filters>,
    services: Services,
}

impl HttpApp {
    pub fn new(router: Router<Handler>, hooks: Arc<Hooks>, filters: Arc<Filters>, services: Services) -> Self {
        Self {
            router,
            hooks,
            filters,
            services,
        }
    }

    pub fn router(&self) -> &Router<Handler> {
        &self.router
    }

    /// Always produces a response: failures and panics become error documents.
    pub async fn handle(&self, mut request: Request) -> Response {
        request.services = self.services.clone();
        let ctx = request.ctx.clone();
        let json = request.wants_json();
        let head = request.method == http::Method::HEAD;

        let outcome = AssertUnwindSafe(self.run(request)).catch_unwind().await;
        let response = match outcome {
            Ok(Ok(response)) => response,
            Ok(Err(error)) => self.failed(&ctx, error, json).await,
            Err(_) => self.failed(&ctx, Error::internal("a handler panicked"), json).await,
        };

        let mut response = match self.filters.apply(RESPONSE_INSTANCE, &ctx, response).await {
            Ok(response) => response,
            Err(error) => {
                tracing::error!(request = ctx.id(), %error, "response filter failed");
                document(500, "Internal Server Error", json)
            }
        };
        if head {
            response
                .headers
                .insert(http::header::CONTENT_LENGTH, response.body.len().into());
            response.body = Default::default();
        }
        response
    }

    async fn run(&self, mut request: Request) -> Result<Response> {
        let ctx = request.ctx.clone();
        // The payload is only built if something listens.
        let listening = self.hooks.has(REQUEST_RECEIVED)
            || self.hooks.has(ROUTE_MATCHED)
            || self.hooks.has(DISPATCH_BEFORE)
            || self.hooks.has(DISPATCH_AFTER);
        let info = listening.then(|| RequestInfo {
            method: request.method.as_str().into(),
            path: request.path.as_str().into(),
        });

        self.fire(REQUEST_RECEIVED, &ctx, &info).await?;

        let handler = match self.router.find(request.method.as_str(), &request.path) {
            Match::Found { route, params } => {
                request.params = params;
                route.handler.clone()
            }
            Match::MethodNotAllowed(allowed) => {
                let allow = HeaderValue::from_str(&allowed.join(", ")).map_err(Error::internal)?;
                let json = request.wants_json();
                return Ok(document(405, "Method Not Allowed", json).with_header(ALLOW, allow));
            }
            Match::NotFound => return Err(Error::not_found()),
        };

        self.fire(ROUTE_MATCHED, &ctx, &info).await?;
        self.fire(DISPATCH_BEFORE, &ctx, &info).await?;
        let response = handler(request).await?;
        self.fire(DISPATCH_AFTER, &ctx, &info).await?;
        Ok(response)
    }

    async fn fire(&self, key: HookKey<RequestInfo>, ctx: &RequestContext, info: &Option<RequestInfo>) -> Result<()> {
        match info {
            Some(info) => self.hooks.fire(key, ctx, info).await,
            None => Ok(()),
        }
    }

    // Only a client error carries its message out; everything else is logged and generic.
    async fn failed(&self, ctx: &RequestContext, error: Error, json: bool) -> Response {
        let (status, message) = match &error {
            Error::Http { status, message } => (*status, message.clone()),
            _ => {
                tracing::error!(request = ctx.id(), %error, "request failed");
                (500, "Internal Server Error".to_owned())
            }
        };
        if self.hooks.has(REQUEST_FAILED) {
            let described: Arc<str> = error.to_string().into();
            if let Err(error) = self.hooks.fire(REQUEST_FAILED, ctx, &described).await {
                tracing::error!(request = ctx.id(), %error, "request.failed listener failed");
            }
        }
        let response = document(status, &message, json);
        match self.filters.apply(ERROR_RESPONSE, ctx, response).await {
            Ok(response) => response,
            Err(error) => {
                tracing::error!(request = ctx.id(), %error, "error.response filter failed");
                document(500, "Internal Server Error", json)
            }
        }
    }
}

pub(crate) fn document(status: u16, message: &str, json: bool) -> Response {
    let status = StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let title = status.canonical_reason().unwrap_or("Error");
    if json {
        let body = serde_json::json!({ "status": status.as_u16(), "title": title, "message": message });
        if let Ok(response) = Response::json(&body) {
            return response.with_status(status);
        }
    }
    Response::text(format!("{} {message}", status.as_u16())).with_status(status)
}
