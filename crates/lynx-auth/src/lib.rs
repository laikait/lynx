//! Who is making a request, following LPHP.
//!
//! - The engine does not know what a user is: a module implements `UserProvider`.
//! - The session keeps an account id, and the account is read again on every
//!   request, so suspending it takes effect at once.
//! - Nothing is looked up until something asks who the request is.
//! - An API token is asked before the session cookie: see `TokenProvider`.
//! - Every failed login is the same failure.
//! - Password guessing is limited, without shutting out a browser known to the account.
//! - What somebody may do comes from the roles their account holds.

mod access;
mod password;
mod throttle;
mod token;
pub mod totp;

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard};

use lynx_core::{BoxFuture, Error, HookKey, Hooks, RequestContext, Result};
use lynx_http::Bearer;
use lynx_security::{CsrfExempt, KnownDevices, RateLimiter};
use lynx_session::Sessions;
use serde::Serialize;

pub use access::{AUTHORIZATION_DECISION, Access, Authorizer, Decision, Permission, Role};
pub use password::Passwords;
pub use throttle::Throttle;
pub use token::{TokenProvider, generate_token, token_fingerprint};

/// Fired after somebody has logged in.
pub const AUTH_LOGIN: HookKey<Identity> = HookKey::new("auth.login");
/// Fired after somebody has logged out.
pub const AUTH_LOGOUT: HookKey<Identity> = HookKey::new("auth.logout");
/// Fired after a password check has failed, with the login that was tried.
pub const AUTH_FAILED: HookKey<String> = HookKey::new("auth.failed");
/// Fired when a login is refused unchecked, with the name of the limit reached.
pub const AUTH_THROTTLED: HookKey<String> = HookKey::new("auth.throttled");

// Reserved session keys: application code cannot write them.
const ID: &str = "_auth.id";
const REVISION: &str = "_auth.revision";

/// Who a request is. A guest is an identity too, with an empty id.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct Identity {
    pub id: String,
    pub name: String,
    /// Roles that modules declare.
    pub roles: Vec<String>,
    /// Roles the provider keeps itself, such as in a database, each with what it
    /// grants. Kept apart from `roles`, so that such a role never gets the grants
    /// of a declared one with the same name.
    pub stored_roles: BTreeMap<String, Vec<String>>,
    /// An email address the provider has proven to be this user's, such as by a
    /// link sent to it. Never shown or logged with the identity.
    #[serde(skip)]
    pub verified_email: Option<String>,
    /// Set when the request was made with an API token that is limited to part of
    /// its account's access: capabilities in the form roles grant them (`orders.read`,
    /// `invoice.*`). The identity then holds only what its roles and these both
    /// cover. `None` for a session, and for a token with no limit.
    pub scopes: Option<Vec<String>>,
}

impl Identity {
    pub fn guest() -> Self {
        Self {
            name: "guest".to_owned(),
            ..Self::default()
        }
    }

    /// A guest holding these declared roles: what `auth.guest_roles` gives to
    /// everybody who is not logged in. A guest never holds a role of the provider's.
    pub fn guest_with(roles: &[String]) -> Self {
        Self {
            roles: roles.to_vec(),
            ..Self::guest()
        }
    }

    pub fn is_guest(&self) -> bool {
        self.id.is_empty()
    }

    /// The same person with only these declared roles, and none the provider
    /// keeps: for a scope that has its own, such as membership of a workspace.
    pub fn with_roles(&self, roles: &[&str]) -> Self {
        Self {
            roles: roles.iter().map(|r| (*r).to_owned()).collect(),
            stored_roles: BTreeMap::new(),
            ..self.clone()
        }
    }
}

/// What a `UserProvider` hands back. No `Debug`: it holds the password hash.
#[derive(Clone)]
pub struct Account {
    pub identity: Identity,
    /// An account without one cannot log in with a password.
    pub password_hash: Option<String>,
    pub active: bool,
    /// Change this to end the sessions started before, as after a password change.
    pub revision: Option<String>,
}

impl Account {
    fn can_use_password(&self) -> bool {
        self.active && self.password_hash.as_deref().is_some_and(|h| !h.is_empty())
    }
}

/// Where the application keeps its users. A module implements this on one of its
/// services and names it with `ModuleContext::user_provider`.
pub trait UserProvider: Send + Sync + 'static {
    /// Called on every request of somebody logged in.
    fn by_id<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<Option<Account>>>;

    /// `login` is whatever was typed: a name, an email address.
    fn by_login<'a>(&'a self, login: &'a str) -> BoxFuture<'a, Result<Option<Account>>>;

    /// Stores a fresh hash of an unchanged password, offered at login when the
    /// stored one was made with older settings. By default it is dropped.
    fn rehash<'a>(&'a self, _id: &'a str, _hash: &'a str) -> BoxFuture<'a, Result<()>> {
        Box::pin(async { Ok(()) })
    }
}

/// The provider of an application that has none: every request is a guest.
pub struct NoUsers;

impl UserProvider for NoUsers {
    fn by_id<'a>(&'a self, _: &'a str) -> BoxFuture<'a, Result<Option<Account>>> {
        Box::pin(async { Ok(None) })
    }

    fn by_login<'a>(&'a self, _: &'a str) -> BoxFuture<'a, Result<Option<Account>>> {
        Box::pin(async { Ok(None) })
    }
}

// Who this request has turned out to be, and whether the session cookie said so.
#[derive(Default)]
struct Current(Mutex<Option<(Identity, bool)>>);

impl Current {
    fn lock(&self) -> MutexGuard<'_, Option<(Identity, bool)>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// The authentication service.
pub struct Auth {
    users: Arc<dyn UserProvider>,
    sessions: Arc<Sessions>,
    passwords: Arc<Passwords>,
    hooks: Arc<Hooks>,
    // None when `auth.throttle.enabled` is false.
    throttle: Option<(Throttle, Arc<RateLimiter>)>,
    devices: Arc<KnownDevices>,
    // None when no module keeps API tokens.
    tokens: Option<Arc<dyn TokenProvider>>,
    // Declared roles that everybody not logged in holds (`auth.guest_roles`).
    guest_roles: Vec<String>,
}

impl Auth {
    pub fn new(
        users: Arc<dyn UserProvider>,
        sessions: Arc<Sessions>,
        passwords: Arc<Passwords>,
        hooks: Arc<Hooks>,
        throttle: Option<(Throttle, Arc<RateLimiter>)>,
        devices: Arc<KnownDevices>,
    ) -> Self {
        Self {
            users,
            sessions,
            passwords,
            hooks,
            throttle,
            devices,
            tokens: None,
            guest_roles: Vec::new(),
        }
    }

    /// Gives these declared roles to everybody who is not logged in. Checks
    /// of what a guest may do, in code, then see them; a route that is
    /// `.auth()` or `.can(..)` still asks for a login first.
    pub fn with_guest_roles(mut self, roles: Vec<String>) -> Self {
        self.guest_roles = roles;
        self
    }

    /// Who somebody not logged in is.
    pub fn guest(&self) -> Identity {
        Identity::guest_with(&self.guest_roles)
    }

    /// Lets requests say who they are with an API token.
    pub fn with_tokens(mut self, tokens: Arc<dyn TokenProvider>) -> Self {
        self.tokens = Some(tokens);
        self
    }

    /// Who this request is: whoever its API token stands for, or else whoever the
    /// session says. A token goes first because the client put it there on
    /// purpose, while a browser attaches a cookie by itself. For the same reason,
    /// on a route without the CSRF check the session cookie identifies nobody.
    pub async fn identity(&self, ctx: &RequestContext) -> Result<Identity> {
        let exempt = ctx.get::<CsrfExempt>().is_some();
        let current = ctx.get_or_insert_with(Current::default);
        if let Some((identity, by_session)) = current.lock().as_ref() {
            return Ok(if exempt && *by_session {
                self.guest()
            } else {
                identity.clone()
            });
        }
        if let Some(identity) = self.by_token(ctx).await? {
            *current.lock() = Some((identity.clone(), false));
            return Ok(identity);
        }
        if exempt {
            return Ok(self.guest());
        }
        let found = self.resume(ctx).await?;
        let by_session = found.is_some();
        let identity = found.unwrap_or_else(|| self.guest());
        *current.lock() = Some((identity.clone(), by_session));
        Ok(identity)
    }

    async fn by_token(&self, ctx: &RequestContext) -> Result<Option<Identity>> {
        let (Some(tokens), Some(bearer)) = (&self.tokens, ctx.get::<Bearer>()) else {
            return Ok(None);
        };
        let account = tokens.by_token(bearer.token()).await?;
        Ok(account
            .filter(|a| a.active && !a.identity.is_guest())
            .map(|a| a.identity))
    }

    async fn resume(&self, ctx: &RequestContext) -> Result<Option<Identity>> {
        // A visitor without a session cookie costs no query.
        if !self.sessions.is_resumable(ctx) {
            return Ok(None);
        }
        let session = self.sessions.open(ctx).await?;
        let Some(id) = session.reserved::<String>(ID).filter(|id| !id.is_empty()) else {
            return Ok(None);
        };
        let account = self.users.by_id(&id).await?;
        Ok(account
            .filter(|a| a.active && a.revision == session.reserved::<String>(REVISION))
            .map(|a| a.identity))
    }

    /// The active account with this login, or else this id, for a session that is
    /// not a request (`mcp:stdio --user`). `None` for an unknown or inactive one alike.
    pub async fn find(&self, login: &str) -> Result<Option<Identity>> {
        let account = match self.users.by_login(login).await? {
            Some(account) => Some(account),
            None => self.users.by_id(login).await?,
        };
        Ok(account
            .filter(|a| a.active && !a.identity.is_guest())
            .map(|a| a.identity))
    }

    /// The active account with this id, for work done later on someone's behalf,
    /// such as a queued job. `None` for an unknown or inactive one alike.
    pub async fn by_id(&self, id: &str) -> Result<Option<Identity>> {
        let account = self.users.by_id(id).await?;
        Ok(account
            .filter(|a| a.active && !a.identity.is_guest())
            .map(|a| a.identity))
    }

    /// Whether somebody is logged in.
    pub async fn check(&self, ctx: &RequestContext) -> Result<bool> {
        Ok(!self.identity(ctx).await?.is_guest())
    }

    /// Checks a password and logs in if it is right. `None` for every kind of
    /// failure; do not tell the visitor which it was.
    ///
    /// Too many failures are answered with a 429 error, as `verify` describes.
    pub async fn attempt(&self, ctx: &RequestContext, login: &str, password: &str) -> Result<Option<Identity>> {
        let Some(account) = self.verify(ctx, login, password).await? else {
            return Ok(None);
        };
        self.login(ctx, &account).await?;
        Ok(Some(account.identity))
    }

    /// `attempt` without the logging in, for a second step before `login`.
    ///
    /// Failures are counted per login and client address (see `Throttle`), and for
    /// a browser that has known the password before, apart from everybody else's
    /// (see `KnownDevices`). Past a
    /// limit the password is not looked at and the result is `Error::Throttled`,
    /// so a right guess there says no more than a wrong one.
    pub async fn verify(&self, ctx: &RequestContext, login: &str, password: &str) -> Result<Option<Account>> {
        // Counted before the check, so that guesses sent all at once cannot all
        // be looked at; given back unless this one turns out to be a failure.
        let reserved = match &self.throttle {
            Some((throttle, limiter)) => {
                let device = self.devices.presented(ctx, login);
                let keys = throttle.keys(login, ctx.client_ip(), device.as_deref());
                if let Err(refused) = limiter.take(&keys.limits()).await? {
                    let name = keys.name(refused.index).to_owned();
                    self.hooks.fire(AUTH_THROTTLED, ctx, &name).await?;
                    return Err(Error::Throttled {
                        retry_after: refused.retry_after,
                        limit: None,
                    });
                }
                Some((keys, limiter))
            }
            None => None,
        };
        let checked = self.check_password(login, password).await;
        if let Some((keys, limiter)) = reserved {
            match &checked {
                Ok(Some(_)) => keys.succeeded(limiter).await?,
                Ok(None) => {}
                // Nothing was learnt about the password.
                Err(_) => keys.give_back(limiter).await?,
            }
        }
        let Some(account) = checked? else {
            self.hooks.fire(AUTH_FAILED, ctx, &login.to_owned()).await?;
            return Ok(None);
        };
        self.devices.remember(ctx, login)?;
        // The one moment the password is at hand.
        if account
            .password_hash
            .as_deref()
            .is_some_and(|h| self.passwords.needs_rehash(h))
        {
            let hash = self.passwords.hash(password).await?;
            self.users.rehash(&account.identity.id, &hash).await?;
        }
        Ok(Some(account))
    }

    // The account, if this is its password and it may use it.
    async fn check_password(&self, login: &str, password: &str) -> Result<Option<Account>> {
        let account = self.users.by_login(login).await?;
        let stored = account.as_ref().and_then(|a| a.password_hash.as_deref());
        // Runs whether or not there is an account.
        let matches = self.passwords.verify(password, stored).await?;
        Ok(account.filter(|a| matches && a.can_use_password()))
    }

    /// Makes this account the current one, without asking for a password.
    ///
    /// The session id changes and the old one stops working at once, so an id
    /// planted before the login gains nothing.
    pub async fn login(&self, ctx: &RequestContext, account: &Account) -> Result<()> {
        if !account.active || account.identity.is_guest() {
            return Err(Error::internal("a suspended or unnamed account cannot log in"));
        }
        let session = self.sessions.open(ctx).await?;
        session.regenerate_for_privilege_change();
        session.set_reserved(ID, &account.identity.id)?;
        session.set_reserved(REVISION, &account.revision)?;
        *ctx.get_or_insert_with(Current::default).lock() = Some((account.identity.clone(), false));
        self.hooks.fire(AUTH_LOGIN, ctx, &account.identity).await
    }

    /// Ends the whole session, not only the login: nothing in it is left for
    /// whoever uses the browser next.
    pub async fn logout(&self, ctx: &RequestContext) -> Result<()> {
        let previous = self.identity(ctx).await?;
        if self.sessions.is_resumable(ctx) {
            self.sessions.open(ctx).await?.invalidate();
        }
        *ctx.get_or_insert_with(Current::default).lock() = Some((self.guest(), false));
        if previous.is_guest() {
            return Ok(());
        }
        self.hooks.fire(AUTH_LOGOUT, ctx, &previous).await
    }
}
