//! Sessions kept in the database, behaving as LPHP's do.
//!
//! - Nothing is read until code asks, and a request that never asks gets no cookie.
//! - Only the SHA-256 of an id is stored, and an id the store does not know is never adopted.
//! - A request writes what it changed, not what it read, so parallel requests
//!   from one browser do not undo each other.
//! - After `regenerate`, the old id leads to the new one for a short grace period.

mod session;
mod store;

use std::sync::Arc;

use lynx_core::{Config, Error, RequestContext, Result};
use lynx_database::{Connections, Database};
use lynx_http::{Cookie, Cookies, Response, SameSite, header};
use tokio::sync::OnceCell;

pub use session::Session;
pub use store::{MIGRATION, MIGRATION_NAME};

/// One per request context, so every caller in a request shares one session.
#[derive(Default)]
struct Opened(OnceCell<Session>);

/// Whether this request has asked for a new session id or ended its session.
/// Whatever is bound to the old identity, such as a CSRF token, must be replaced.
pub fn identity_changed(ctx: &RequestContext) -> bool {
    let Some(session) = ctx.get::<Opened>().and_then(|o| o.0.get().cloned()) else {
        return false;
    };
    let state = session.state();
    state.renew.is_some() || state.invalidated
}

/// The session service. Settings come from `session.*`.
pub struct Sessions {
    connections: Arc<Connections>,
    connection: Option<String>,
    /// Seconds of inactivity before a session ends.
    idle: i64,
    /// Seconds a session may last however busy it is; zero for no limit.
    absolute: i64,
    grace: i64,
    cookie: Cookie,
}

impl Sessions {
    pub fn from_config(config: &Config, connections: Arc<Connections>) -> Result<Self> {
        let text = |key: &str, default: &str| config.str(key).unwrap_or(default).to_owned();
        let seconds = |key: &str, default: u64| i64::try_from(config.u64(key, default)).unwrap_or(i64::MAX);

        let mut cookie = Cookie::new(text("session.cookie.name", "session"), "");
        cookie.path = text("session.cookie.path", "/");
        cookie.domain = config
            .str("session.cookie.domain")
            .filter(|d| !d.is_empty())
            .map(str::to_owned);
        cookie.max_age = Some(config.u64("session.cookie.lifetime", 0)).filter(|n| *n > 0);
        // Does not follow the request: it is on unless switched off.
        cookie.secure = config.bool("session.cookie.secure", true);
        let same_site = text("session.cookie.same_site", "Lax");
        cookie.same_site = match same_site.as_str() {
            "Strict" => SameSite::Strict,
            "Lax" => SameSite::Lax,
            "None" if cookie.secure => SameSite::None,
            "None" => return Err(Error::boot("session.cookie.same_site \"None\" needs a secure cookie")),
            _ => return Err(Error::boot("session.cookie.same_site must be Strict, Lax or None")),
        };
        // A browser accepts a `__Host-` cookie only from this exact host over
        // HTTPS, so a sibling subdomain cannot plant one holding its own session.
        let host_only = cookie.secure && cookie.path == "/" && cookie.domain.is_none();
        if host_only && config.bool("session.cookie.host_prefix", true) && !cookie.name.starts_with("__") {
            cookie.name = format!("__Host-{}", cookie.name);
        }
        // Fails now, not on the first login, if a setting cannot go in a header.
        Response::text("")
            .with_cookie(&cookie)
            .map_err(|e| Error::boot(format!("session.cookie: {e}")))?;

        Ok(Self {
            connections,
            connection: config
                .str("session.connection")
                .filter(|c| !c.is_empty())
                .map(str::to_owned),
            idle: seconds("session.idle", 7200),
            absolute: seconds("session.absolute", 7 * 86400),
            grace: seconds("session.grace", 30),
            cookie,
        })
    }

    pub fn cookie_name(&self) -> &str {
        &self.cookie.name
    }

    fn database(&self) -> Result<Database> {
        self.connections.get(self.connection.as_deref())
    }

    /// Whether there is a session to look at: one already opened, or a cookie
    /// naming one. Asking does not open it.
    pub fn is_resumable(&self, ctx: &RequestContext) -> bool {
        ctx.get::<Opened>().is_some_and(|o| o.0.get().is_some())
            || ctx.get::<Cookies>().is_some_and(|c| c.get(&self.cookie.name).is_some())
    }

    /// This request's session, read the first time it is asked for. Changes are
    /// saved when the response leaves; a response with a 5xx status saves nothing.
    pub async fn open(&self, ctx: &RequestContext) -> Result<Session> {
        let opened = ctx.get_or_insert_with(Opened::default);
        let session = opened.0.get_or_try_init(|| async {
            let cookies = ctx.get::<Cookies>();
            let id = cookies.as_ref().and_then(|c| c.get(&self.cookie.name));
            self.read(id).await
        });
        session.await.cloned()
    }

    /// Saves the session if the request opened one. The engine calls this.
    pub async fn commit(&self, ctx: &RequestContext, mut response: Response) -> Result<Response> {
        let Some(session) = ctx.get::<Opened>().and_then(|o| o.0.get().cloned()) else {
            return Ok(response);
        };
        // What was built from a session must not be served to someone else.
        response
            .headers
            .entry(header::CACHE_CONTROL)
            .or_insert(header::HeaderValue::from_static("no-store"));
        if response.status.is_server_error() {
            return Ok(response);
        }
        let mut cookie = self.cookie.clone();
        match self.write(&session).await? {
            store::Browser::Keep => return Ok(response),
            store::Browser::Send(id) => cookie.value = id,
            store::Browser::Remove => cookie.max_age = Some(0),
        }
        response.with_cookie(&cookie)
    }
}
