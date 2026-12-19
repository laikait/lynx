use std::panic::AssertUnwindSafe;
use std::sync::Arc;

use futures_util::FutureExt;
use http::header::{ACCEPT, ALLOW, HeaderValue, RETRY_AFTER, WWW_AUTHENTICATE};
use http::{Method, StatusCode};
use lynx_core::{Bound, BoxFuture, Error, Filters, HookKey, Hooks, Invalid, RequestContext, Result};
use lynx_routing::{Match, Route, Router};
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
use tracing::Instrument;

use crate::request_id::sent;
use crate::{
    Bearer, CORRELATION_ID_HEADER, Cookies, CorrelationId, REQUEST_ID_HEADER, Request, RequestId, Response,
    SecurityHeaders, TrustedProxies,
};

pub type Handler = Bound<Request, Result<Response>>;

/// The paths below this belong to published files, not to routes.
pub const ASSET_PREFIX: &str = "/assets";

/// Answers every request under [`ASSET_PREFIX`].
pub type Files = Box<dyn Fn(Request) -> BoxFuture<'static, Response> + Send + Sync>;

/// Looks at a request once its route is known and before anything handles it.
/// An error refuses the request. A check that has to wait for something returns
/// the rest of its work, so that routes without one allocate nothing.
/// Looks at every request that is not for a static file, before any route is
/// asked, and may answer it itself: maintenance mode. Cookies and the client's
/// address are known by then. Nothing after it runs for a request it answers.
pub type Interceptor = Box<dyn Fn(&Request) -> Option<Response> + Send + Sync>;

pub type Guard = Box<dyn Fn(&Request, &Route<Handler>) -> Result<Option<Pending>> + Send + Sync>;

/// Makes a request that carries an `Idempotency-Key` run once. The engine gives
/// the pipeline one for routes that ask with `.idempotent()`.
pub trait Idempotency: Send + Sync {
    /// Before the handler: run it (and `finish` with the ticket), or answer with
    /// what the first request got. An error refuses the request.
    fn begin<'a>(&'a self, request: &'a Request) -> BoxFuture<'a, Result<Begun>>;

    /// After the handler: keep its answer for the key, or let the key go if it failed.
    fn finish<'a>(&'a self, ticket: i64, outcome: &'a Result<Response>) -> BoxFuture<'a, ()>;
}

pub enum Begun {
    /// Run the handler; the ticket, if there is one, goes to `finish`.
    Run(Option<i64>),
    /// The first request's answer.
    Replay(Response),
}

/// The part of a guard's check that is still running.
pub type Pending = BoxFuture<'static, Result<()>>;

#[derive(Clone)]
pub struct RequestInfo {
    pub method: Arc<str>,
    pub path: Arc<str>,
}

/// Left in the context of every request when the application is served under a
/// base path (`/shop`), for code that writes a path out by hand.
#[derive(Debug, Clone)]
pub struct BasePath(pub String);

/// The host a visitor asked a trusted proxy for (`X-Forwarded-Host`), in the
/// request context only when a proxy in `http.trusted_proxies` sent one. It is
/// what a same-origin check compares `Origin` with, in place of the `Host` the
/// proxy used to reach this server. Addresses written into pages or mail still
/// come from `app.url`.
#[derive(Debug, Clone)]
pub struct ForwardedHost(pub String);

// The path without the base, if it begins with it as a whole name.
fn inside(base: &str, path: &str) -> Option<String> {
    let rest = path.strip_prefix(base)?;
    match rest {
        "" => Some("/".to_owned()),
        _ if rest.starts_with('/') => Some(rest.to_owned()),
        _ => None,
    }
}

/// Left in the context when a browser's request for a page (a GET accepting
/// HTML) fails, so that an `error.response` filter can act on where it was going.
pub struct PageRequest {
    /// The path as the browser wrote it, base path included, encoded, with its query string.
    pub target: String,
}

// All but what a path may hold as it is.
const PATH: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'/')
    .remove(b'-')
    .remove(b'.')
    .remove(b'_')
    .remove(b'~');

fn page_request(request: &Request, base: &str) -> Option<PageRequest> {
    let accept = request.headers.get(ACCEPT)?.to_str().ok()?;
    if request.method != Method::GET || !accept.contains("text/html") {
        return None;
    }
    let mut target = format!("{base}{}", utf8_percent_encode(&request.path, PATH));
    if let Some(query) = &request.query {
        target.push('?');
        target.push_str(query);
    }
    Some(PageRequest { target })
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
    guard: Option<Guard>,
    idempotency: Option<Arc<dyn Idempotency>>,
    interceptor: Option<Interceptor>,
    proxies: TrustedProxies,
    trust_request_ids: bool,
    headers: SecurityHeaders,
    files: Option<Files>,
    base_path: String,
}

impl HttpApp {
    pub fn new(router: Router<Handler>, hooks: Arc<Hooks>, filters: Arc<Filters>) -> Self {
        Self {
            router,
            hooks,
            filters,
            guard: None,
            idempotency: None,
            interceptor: None,
            proxies: TrustedProxies::default(),
            trust_request_ids: false,
            headers: SecurityHeaders::default(),
            files: None,
            base_path: String::new(),
        }
    }

    /// Serves the application under `base` (`/shop`): a path that begins with it
    /// is routed without it, and one that does not is routed as it is, for a proxy
    /// that has taken the prefix off. Links the application makes carry it.
    pub fn under(mut self, base: &str) -> Self {
        self.base_path = base.to_owned();
        self
    }

    /// Routes marked `.idempotent()` run once per `Idempotency-Key`.
    pub fn idempotent(mut self, idempotency: Arc<dyn Idempotency>) -> Self {
        self.idempotency = Some(idempotency);
        self
    }

    pub fn guarded(mut self, guard: Guard) -> Self {
        self.guard = Some(guard);
        self
    }

    pub fn intercepting(mut self, interceptor: Interceptor) -> Self {
        self.interceptor = Some(interceptor);
        self
    }

    /// Whose `X-Forwarded-For` is believed.
    pub fn trusting(mut self, proxies: TrustedProxies) -> Self {
        self.proxies = proxies;
        self
    }

    /// Whether an `X-Request-Id` and an `X-Correlation-Id` sent by a trusted
    /// proxy are used. From anybody else they never are.
    pub fn trusting_request_ids(mut self, trust: bool) -> Self {
        self.trust_request_ids = trust;
        self
    }

    pub fn sending(mut self, headers: SecurityHeaders) -> Self {
        self.headers = headers;
        self
    }

    /// Static files. Their requests reach no route, hook, filter or guard, so no
    /// session is read and no module takes part; security headers still apply.
    pub fn publishing(mut self, files: Files) -> Self {
        self.files = Some(files);
        self
    }

    // For the documents the server makes without a request reaching `handle`.
    pub(crate) fn protected(&self, mut response: Response, ids: &Ids) -> Response {
        self.headers.apply(&mut response.headers, false);
        ids.stamp(&mut response);
        response
    }

    /// The request's ids, left in its context: those it already has, those a
    /// trusted proxy sent if that is allowed and they are usable, or new ones.
    /// A correlation id not sent is the request's own id.
    pub fn identify(&self, request: &Request) -> Ids {
        let ctx = &request.ctx;
        if let (Some(request), Some(correlation)) = (ctx.get::<RequestId>(), ctx.get::<CorrelationId>()) {
            return Ids {
                request: (*request).clone(),
                correlation: (*correlation).clone(),
            };
        }
        let from_proxy = self.trust_request_ids && request.peer.is_some_and(|peer| self.proxies.trusts(peer));
        let headers = &request.headers;
        let id = from_proxy
            .then(|| sent(headers, REQUEST_ID_HEADER, RequestId::parse))
            .flatten()
            .unwrap_or_default();
        let correlation = from_proxy
            .then(|| sent(headers, CORRELATION_ID_HEADER, CorrelationId::parse))
            .flatten()
            .unwrap_or_else(|| CorrelationId::from(&id));
        ctx.insert(id.clone());
        ctx.insert(correlation.clone());
        Ids {
            request: id,
            correlation,
        }
    }

    /// The largest body this request may have: its route's `max_body`, or
    /// `default`. Asked before the body is read, so the route is found as
    /// `handle` will find it.
    pub fn body_limit(&self, request: &Request, default: usize) -> usize {
        self.body_rule(request, default).0
    }

    /// [`HttpApp::body_limit`], and whether the route reads its body piece by
    /// piece (`stream_body`) instead of having it held whole.
    pub fn body_rule(&self, request: &Request, default: usize) -> (usize, bool) {
        let inner = (!self.base_path.is_empty())
            .then(|| inside(&self.base_path, &request.path))
            .flatten();
        let path = inner.as_deref().unwrap_or(&request.path);
        match self.router.find(request.method.as_str(), path) {
            Match::Found { route, .. } => (route.max_body.unwrap_or(default), route.stream_body),
            _ => (default, false),
        }
    }

    /// The largest body any request may have held in memory, for sizing what is
    /// kept for bodies in progress. A body read piece by piece is not held.
    pub fn largest_body(&self, default: usize) -> usize {
        self.router
            .routes()
            .iter()
            .filter(|route| !route.stream_body)
            .filter_map(|route| route.max_body)
            .fold(default, usize::max)
    }

    pub fn router(&self) -> &Router<Handler> {
        &self.router
    }

    /// Always produces a response: failures and panics become error documents.
    /// Whatever is logged while it runs carries the request's id, and so does
    /// the response.
    pub async fn handle(&self, request: Request) -> Response {
        let ids = self.identify(&request);
        let span = tracing::info_span!("request", request_id = %ids.request, correlation_id = %ids.correlation);
        let mut response = lynx_core::serving(self.answer(request)).instrument(span).await;
        ids.stamp(&mut response);
        response
    }

    async fn answer(&self, mut request: Request) -> Response {
        let ctx = request.ctx.clone();
        if !self.base_path.is_empty() {
            if let Some(inside) = inside(&self.base_path, &request.path) {
                request.path = inside;
            }
            ctx.insert(BasePath(self.base_path.clone()));
        }
        let mut secure = false;
        if let Some(peer) = request.peer {
            ctx.set_client_ip(self.proxies.client(peer, &request.headers));
            secure = self.proxies.https(peer, &request.headers);
            if let Some(host) = self.proxies.host(peer, &request.headers) {
                ctx.insert(ForwardedHost(host));
            }
        }
        let head = request.method == Method::HEAD;
        if let Some(files) = &self.files
            && is_asset(&request.path)
        {
            let json = request.wants_json();
            let response = AssertUnwindSafe(files(request)).catch_unwind().await;
            let response = response.unwrap_or_else(|_| {
                tracing::error!("serving a file panicked");
                document(500, "Internal Server Error", json)
            });
            return self.finished(response, secure, head);
        }
        if request.headers.contains_key(http::header::COOKIE) {
            ctx.insert(Cookies::parse(&request.headers));
        }
        if let Some(bearer) = Bearer::parse(&request.headers) {
            ctx.insert(bearer);
        }
        if let Some(interceptor) = &self.interceptor
            && let Some(response) = interceptor(&request)
        {
            return self.finished(response, secure, head);
        }
        let json = request.wants_json();
        // Only worth keeping if something will look at a failure.
        let page = self
            .filters
            .has(ERROR_RESPONSE)
            .then(|| page_request(&request, &self.base_path))
            .flatten();

        let outcome = AssertUnwindSafe(self.run(request)).catch_unwind().await;
        if let Some(page) = page
            && !matches!(outcome, Ok(Ok(_)))
        {
            ctx.insert(page);
        }
        let response = match outcome {
            Ok(Ok(response)) => response,
            Ok(Err(error)) => self.failed(&ctx, error, json).await,
            Err(_) => self.failed(&ctx, Error::internal("a handler panicked"), json).await,
        };

        let response = match self.filters.apply(RESPONSE_INSTANCE, &ctx, response).await {
            Ok(response) => response,
            Err(error) => {
                tracing::error!(%error, "response filter failed");
                document(500, "Internal Server Error", json)
            }
        };
        self.finished(response, secure, head)
    }

    // What is done to every response on its way out.
    fn finished(&self, mut response: Response, secure: bool, head: bool) -> Response {
        self.headers.apply(&mut response.headers, secure);
        if head {
            // A 304 has no body to give the length of.
            if response.status != StatusCode::NOT_MODIFIED {
                let length = response
                    .stream
                    .as_ref()
                    .map_or(response.body.len() as u64, |streamed| streamed.length);
                response.headers.insert(http::header::CONTENT_LENGTH, length.into());
            }
            response.body = Default::default();
            response.stream = None;
        } else if let Some(streamed) = &response.stream
            && response.status != StatusCode::NOT_MODIFIED
        {
            response
                .headers
                .insert(http::header::CONTENT_LENGTH, streamed.length.into());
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

        let route = match self.router.find(request.method.as_str(), &request.path) {
            Match::Found { route, params } => {
                request.params = params;
                route
            }
            Match::MethodNotAllowed(allowed) => {
                let allow = HeaderValue::from_str(&allowed.join(", ")).map_err(Error::internal)?;
                let json = request.wants_json();
                return Ok(document(405, "Method Not Allowed", json).with_header(ALLOW, allow));
            }
            Match::NotFound => return Err(Error::not_found()),
        };

        self.fire(ROUTE_MATCHED, &ctx, &info).await?;
        if let Some(guard) = &self.guard
            && let Some(pending) = guard(&request, route)?
        {
            pending.await?;
        }
        self.fire(DISPATCH_BEFORE, &ctx, &info).await?;
        let idempotency = self.idempotency.as_ref().filter(|_| route.idempotent);
        let mut ticket = None;
        if let Some(idempotency) = idempotency {
            match idempotency.begin(&request).await? {
                Begun::Replay(response) => return Ok(response),
                Begun::Run(given) => ticket = given,
            }
        }
        let outcome = (route.handler)(request).await;
        if let (Some(idempotency), Some(ticket)) = (idempotency, ticket) {
            idempotency.finish(ticket, &outcome).await;
        }
        let response = outcome?;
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
            Error::Throttled { .. } => (429, "Too many requests. Try again later.".to_owned()),
            Error::Invalid(_) => (400, "The request could not be processed.".to_owned()),
            Error::Duplicate(_) => {
                tracing::warn!(%error, "request refused");
                (409, "That already exists.".to_owned())
            }
            Error::Stale(_) => {
                tracing::warn!(%error, "request refused");
                (409, "Somebody else changed this. Reload it and try again.".to_owned())
            }
            _ => {
                tracing::error!(%error, "request failed");
                (500, "Internal Server Error".to_owned())
            }
        };
        if self.hooks.has(REQUEST_FAILED) {
            let described: Arc<str> = error.to_string().into();
            if let Err(error) = self.hooks.fire(REQUEST_FAILED, ctx, &described).await {
                tracing::error!(%error, "request.failed listener failed");
            }
        }
        let mut response = match &error {
            Error::Invalid(problems) => invalid(&message, problems, json),
            _ => document(status, &message, json),
        };
        if let Error::Throttled { retry_after, limit } = error {
            let headers = &mut response.headers;
            headers.insert(RETRY_AFTER, retry_after.into());
            if let Some(limit) = limit {
                headers.insert("ratelimit-limit", limit.into());
                headers.insert("ratelimit-remaining", 0.into());
                headers.insert("ratelimit-reset", retry_after.into());
            }
        }
        // A 401 has to name a scheme. As LPHP does, never Basic, which would
        // make the browser show a login box of its own.
        if status == 401 {
            let scheme = HeaderValue::from_static("Bearer");
            response.headers.insert(WWW_AUTHENTICATE, scheme);
        }
        match self.filters.apply(ERROR_RESPONSE, ctx, response).await {
            Ok(response) => response,
            Err(error) => {
                tracing::error!(%error, "error.response filter failed");
                document(500, "Internal Server Error", json)
            }
        }
    }
}

/// The ids of one request, as [`HttpApp::identify`] settles them.
#[derive(Debug, Clone)]
pub struct Ids {
    pub request: RequestId,
    pub correlation: CorrelationId,
}

impl Ids {
    // For a request that never reached the pipeline.
    pub(crate) fn new() -> Self {
        let request = RequestId::new();
        let correlation = CorrelationId::from(&request);
        Self { request, correlation }
    }

    // `X-Request-Id` always; `X-Correlation-Id` when it says something more.
    fn stamp(&self, response: &mut Response) {
        let headers = &mut response.headers;
        if let Ok(value) = HeaderValue::from_str(self.request.as_str()) {
            headers.insert(REQUEST_ID_HEADER, value);
        }
        if self.correlation.as_str() != self.request.as_str()
            && let Ok(value) = HeaderValue::from_str(self.correlation.as_str())
        {
            headers.insert(CORRELATION_ID_HEADER, value);
        }
    }
}

fn is_asset(path: &str) -> bool {
    path.strip_prefix(ASSET_PREFIX)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

// A 400 that says what is wrong with each field.
fn invalid(message: &str, problems: &Invalid, json: bool) -> Response {
    let status = StatusCode::BAD_REQUEST;
    if json {
        let body = serde_json::json!({
            "status": status.as_u16(), "title": "Bad Request", "message": message, "fields": problems.fields(),
        });
        if let Ok(response) = Response::json(&body) {
            return response.with_status(status);
        }
    }
    Response::text(format!("400 {message}\n{problems}")).with_status(status)
}

/// The body of an error: JSON for a client that asked for it, text otherwise.
pub fn document(status: u16, message: &str, json: bool) -> Response {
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
