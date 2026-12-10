//! Signing in with another site: Google, Microsoft, Apple, GitHub, Facebook, or
//! any OpenID Connect issuer.
//!
//! The flow is the authorization-code flow with PKCE. The state, the PKCE verifier
//! and the OpenID nonce are made for each sign-in, kept in a short-lived cookie
//! that is encrypted, and checked on the way back: a callback that does not carry
//! this browser's state is refused, which is what stops somebody logging a victim
//! into the attacker's account. A cookie rather than the session, so that the
//! flow is kept apart from whoever the session says the visitor is.
//!
//! This crate only says who the other site says somebody is: [`SocialUser`]. Which
//! account that is, is for the application's user store to decide.

mod apple;
mod facebook;
mod github;
mod jwt;
mod oauth;
mod oidc;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use lynx_cache::Cache;
use lynx_client::Client;
use lynx_core::{BoxFuture, Cipher, Config, Error, Result};
use lynx_http::{Cookie, Request, Response};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

pub use apple::AppleSettings;
pub use facebook::Facebook;
pub use github::GitHub;
pub use oidc::{Oidc, OidcSettings};

/// The cookie that holds a sign-in while the visitor is on the other site.
pub const COOKIE: &str = "lynx_social";
/// How long a visitor has there, in seconds.
pub const TTL: u64 = 600;

/// Who another site says somebody is. `id` is the only thing that identifies them,
/// together with the provider: it never changes and is never reused. An email
/// address can be changed, recycled or, on some sites, typed in without proof,
/// which is why `verified_email` exists.
#[derive(Clone, PartialEq, Serialize)]
pub struct SocialUser {
    pub provider: String,
    pub id: String,
    pub email: Option<String>,
    /// The provider vouches that this address is theirs.
    pub verified_email: bool,
    pub name: String,
    pub avatar: Option<String>,
}

impl std::fmt::Debug for SocialUser {
    // Without the address.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SocialUser")
            .field("provider", &self.provider)
            .field("id", &self.id)
            .finish_non_exhaustive()
    }
}

/// One site people can sign in with. [`Social`] owns the flow, so a provider only
/// says where to send the visitor and how to turn the code that comes back into a
/// [`SocialUser`].
pub trait Provider: Send + Sync + 'static {
    fn name(&self) -> &str;

    /// Where to send the visitor. `challenge` is the PKCE S256 code challenge.
    fn authorization_url<'a>(
        &'a self,
        redirect_uri: &'a str,
        state: &'a str,
        challenge: &'a str,
        nonce: &'a str,
    ) -> BoxFuture<'a, Result<String>>;

    /// Exchanges the code for the user.
    fn user<'a>(
        &'a self,
        code: &'a str,
        redirect_uri: &'a str,
        verifier: &'a str,
        nonce: &'a str,
    ) -> BoxFuture<'a, Result<SocialUser>>;
}

#[derive(Serialize, Deserialize)]
struct Flow {
    /// The provider.
    p: String,
    /// State.
    s: String,
    /// PKCE verifier.
    v: String,
    /// Nonce.
    n: String,
    /// Where to land afterwards, a path on this site.
    r: Option<String>,
    /// Expires, in seconds since 1970.
    x: u64,
    /// The account this links the other site to, instead of signing in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    a: Option<String>,
}

/// What a finished callback gives.
#[derive(Debug)]
pub struct Arrived {
    pub user: SocialUser,
    /// A path on this site, if the sign-in began with one.
    pub return_to: Option<String>,
    /// The id of the account this began as a link for, with
    /// [`Social::redirect_to_link`]. Who is logged in now has to be checked
    /// against it.
    pub linking: Option<String>,
}

/// The providers an application has configured, and the flow.
pub struct Social {
    providers: BTreeMap<String, Arc<dyn Provider>>,
    cipher: Arc<dyn Cipher>,
    secure: bool,
    register: bool,
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

fn random(bytes: usize) -> Result<String> {
    let mut buffer = vec![0u8; bytes];
    getrandom::fill(&mut buffer).map_err(Error::internal)?;
    Ok(jwt::encode(&buffer))
}

// Only a path on this site: "/x", never "//evil.example" or "https://...".
fn local_path(path: Option<&str>) -> Option<String> {
    let path = path?;
    let good = path.starts_with('/')
        && !path.starts_with("//")
        && !path.starts_with("/\\")
        && !path.chars().any(char::is_control);
    good.then(|| path.to_owned())
}

// A name as it may be shown: no control characters, at most 100 characters.
fn shown_name(name: &str) -> String {
    name.chars()
        .filter(|c| !c.is_control())
        .take(100)
        .collect::<String>()
        .trim()
        .to_owned()
}

fn parameter(request: &Request, name: &str) -> Option<String> {
    request
        .query_value(name)
        .or_else(|| request.input(name))
        .filter(|v| !v.is_empty())
}

fn strings(table: &Value, key: &str, provider: &str) -> Result<Option<Vec<String>>> {
    let Some(value) = table.get(key) else {
        return Ok(None);
    };
    let list = value.as_array().map(|items| {
        items
            .iter()
            .map(|v| v.as_str().map(str::to_owned))
            .collect::<Option<Vec<_>>>()
    });
    match list {
        Some(Some(list)) => Ok(Some(list)),
        _ => Err(oauth::misconfigured(provider, &format!("{key} is a list of text."))),
    }
}

fn pairs(table: &Value, provider: &str) -> Result<Vec<(String, String)>> {
    let Some(value) = table.get("parameters") else {
        return Ok(Vec::new());
    };
    let map = value.as_object().filter(|m| m.values().all(Value::is_string));
    match map {
        Some(map) => Ok(map
            .iter()
            .filter_map(|(k, v)| v.as_str().map(|v| (k.clone(), v.to_owned())))
            .collect()),
        None => Err(oauth::misconfigured(provider, "parameters is a table of text.")),
    }
}

fn setting<'a>(table: &'a Value, key: &str) -> &'a str {
    table.get(key).and_then(Value::as_str).unwrap_or("")
}

impl Social {
    pub fn new(cipher: Arc<dyn Cipher>, secure: bool, register: bool) -> Self {
        Self {
            providers: BTreeMap::new(),
            cipher,
            secure,
            register,
        }
    }

    /// Adds a provider, or replaces one: a built-in one configured in code, or
    /// your own.
    pub fn extend(&mut self, provider: Arc<dyn Provider>) {
        self.providers.insert(provider.name().to_owned(), provider);
    }

    /// What `auth.social` in the configuration says: `register`, and a table for
    /// each provider under `providers`, named for the provider (`google`,
    /// `microsoft`, `apple`, `github`, `facebook`) or with a `driver` (`oidc`, and the
    /// others). A mistake stops the boot.
    pub fn from_config(
        config: &Config,
        client: &Client,
        cache: Option<Arc<Cache>>,
        cipher: Arc<dyn Cipher>,
    ) -> Result<Self> {
        let register = config.bool("auth.social.register", false);
        let mut social = Self::new(cipher, config.bool("session.cookie.secure", true), register);
        let Some(Value::Object(providers)) = config.get("auth.social.providers") else {
            return Ok(social);
        };
        for (name, table) in providers {
            let named = !name.is_empty()
                && name
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_');
            if !named || !table.is_object() {
                return Err(Error::boot(format!(
                    "auth.social.providers.{name}: a provider is a table, named in lowercase letters, digits, \"-\" and \"_\""
                )));
            }
            let driver = Some(setting(table, "driver")).filter(|d| !d.is_empty()).unwrap_or(name);
            let (id, secret) = (setting(table, "client_id"), setting(table, "client_secret"));
            let (scopes, parameters) = (strings(table, "scopes", name)?, pairs(table, name)?);
            let provider: Arc<dyn Provider> = match driver {
                "google" | "microsoft" | "oidc" => {
                    let tenant = Some(setting(table, "tenant"))
                        .filter(|t| !t.is_empty())
                        .unwrap_or("common");
                    let issuer = match driver {
                        "google" => "https://accounts.google.com".to_owned(),
                        "microsoft" => format!("https://login.microsoftonline.com/{}/v2.0", tenant.replace('/', "")),
                        _ => setting(table, "issuer").to_owned(),
                    };
                    let mut settings = OidcSettings::new(name, &issuer, id, secret);
                    (settings.scopes, settings.parameters) = (scopes, parameters);
                    Arc::new(Oidc::new(client, cache.clone(), settings)?)
                }
                "apple" => {
                    let private_key = match (setting(table, "private_key"), setting(table, "private_key_file")) {
                        ("", "") => {
                            return Err(oauth::misconfigured(name, "private_key or private_key_file is needed."));
                        }
                        ("", file) => std::fs::read_to_string(file).map_err(|e| {
                            oauth::misconfigured(name, &format!("private_key_file cannot be read: {e}."))
                        })?,
                        (key, _) => key.to_owned(),
                    };
                    let settings = AppleSettings {
                        name: name.clone(),
                        client_id: id.to_owned(),
                        team_id: setting(table, "team_id").to_owned(),
                        key_id: setting(table, "key_id").to_owned(),
                        private_key,
                        scopes,
                        parameters,
                    };
                    Arc::new(Oidc::apple(client, cache.clone(), settings)?)
                }
                "github" => Arc::new(GitHub::new(client, id, secret, scopes, parameters)?),
                "facebook" => {
                    let trust = table.get("trust_email").and_then(Value::as_bool).unwrap_or(false);
                    Arc::new(Facebook::new(client, id, secret, scopes, parameters, trust)?)
                }
                other => {
                    return Err(oauth::misconfigured(
                        name,
                        &format!("there is no driver \"{other}\": google, microsoft, apple, github, facebook or oidc."),
                    ));
                }
            };
            // A provider keeps the name it was configured under, so that the
            // callback address and the stored links say the same thing.
            social
                .providers
                .insert(name.clone(), Arc::new(Named(name.clone(), provider)));
        }
        Ok(social)
    }

    pub fn has(&self, name: &str) -> bool {
        self.providers.contains_key(name)
    }

    pub fn names(&self) -> Vec<&str> {
        self.providers.keys().map(String::as_str).collect()
    }

    /// Whether a first sign-in may make an account (`auth.social.register`).
    pub fn registers(&self) -> bool {
        self.register
    }

    fn provider(&self, name: &str) -> Result<&Arc<dyn Provider>> {
        self.providers.get(name).ok_or_else(Error::not_found)
    }

    /// Sends the visitor to the provider, and keeps the flow in a cookie.
    /// `callback` is the whole address the provider sends them back to.
    pub async fn redirect(&self, name: &str, callback: &str, return_to: Option<&str>) -> Result<Response> {
        self.begin(name, callback, return_to, None).await
    }

    /// As [`Social::redirect`], to link the account with id `account` to who the
    /// visitor is at the other site, instead of signing in: [`Arrived::linking`]
    /// says so on the way back.
    pub async fn redirect_to_link(
        &self,
        name: &str,
        callback: &str,
        account: &str,
        return_to: Option<&str>,
    ) -> Result<Response> {
        self.begin(name, callback, return_to, Some(account.to_owned())).await
    }

    async fn begin(
        &self,
        name: &str,
        callback: &str,
        return_to: Option<&str>,
        linking: Option<String>,
    ) -> Result<Response> {
        let provider = self.provider(name)?;
        let flow = Flow {
            p: name.to_owned(),
            s: random(32)?,
            v: random(48)?,
            n: random(32)?,
            r: local_path(return_to),
            x: now() + TTL,
            a: linking,
        };
        let challenge = jwt::encode(&Sha256::digest(flow.v.as_bytes()));
        let url = provider
            .authorization_url(callback, &flow.s, &challenge, &flow.n)
            .await?;
        let json = serde_json::to_string(&flow).map_err(Error::internal)?;
        let mut cookie = Cookie::encrypted(self.cipher.as_ref(), COOKIE, &json)?;
        cookie.max_age = Some(TTL);
        cookie.secure = self.secure;
        // Lax: the provider sends the visitor back with a GET, a top-level
        // navigation, which brings it. One that posts its answer from its own
        // site (Apple) is sent on as a GET by `bounce`, so None is never needed.
        Response::redirect(&url)?.with_cookie(&cookie)
    }

    fn flow(&self, request: &Request) -> Option<Flow> {
        let json = request.decrypted_cookie(self.cipher.as_ref(), COOKIE)?;
        serde_json::from_str::<Flow>(&json).ok().filter(|flow| flow.x >= now())
    }

    /// Who the provider says the visitor is. A client error, which is the
    /// visitor's to fix by starting again, for a stale, replayed or denied sign-in.
    pub async fn callback(&self, name: &str, request: &Request, callback: &str) -> Result<Arrived> {
        let provider = self.provider(name)?;
        if let Some(error) = parameter(request, "error") {
            let said: String = error.chars().filter(|c| c.is_ascii_graphic()).take(60).collect();
            return Err(Error::http(400, format!("The provider did not sign you in: {said}.")));
        }
        let stale = || Error::http(400, "This sign-in link is stale. Start again.");
        let (state, code) = (parameter(request, "state"), parameter(request, "code"));
        let (Some(flow), Some(state), Some(code)) = (self.flow(request), state, code) else {
            return Err(stale());
        };
        if flow.p != name || !bool::from(flow.s.as_bytes().ct_eq(state.as_bytes())) {
            return Err(stale());
        }
        let mut user = provider.user(&code, callback, &flow.v, &flow.n).await?;
        // Apple says a name only in its first answer, and not in the token:
        // `bounce` carries it here. Only ever a name to show.
        if user.name.trim().is_empty()
            && let Some(name) = parameter(request, "name")
        {
            user.name = shown_name(&name);
        }
        Ok(Arrived {
            user,
            return_to: flow.r,
            linking: flow.a,
        })
    }

    /// The answer to a provider that posts its callback from its own site, as
    /// Apple does: the browser is sent on to `callback`, the same address, with
    /// a `GET` that carries what was posted. A `POST` from another site brings
    /// no `Lax` cookie, so neither this flow's nor the session's would be there;
    /// a top-level `GET` brings both. The route takes the `POST` without a CSRF
    /// token, since it comes from the provider: the flow's state is what is
    /// checked, on the `GET`.
    pub fn bounce(&self, name: &str, request: &Request, callback: &str) -> Result<Response> {
        self.provider(name)?;
        let mut query = form_urlencoded::Serializer::new(String::new());
        for key in ["code", "state", "error"] {
            if let Some(value) = request.input(key).filter(|v| !v.is_empty() && v.len() <= 4096) {
                query.append_pair(key, &value);
            }
        }
        // {"name": {"firstName", "lastName"}, "email"}: the name only. The address
        // is in the id_token, where it is signed.
        let posted = request
            .input("user")
            .and_then(|user| serde_json::from_str::<Value>(&user).ok());
        if let Some(name) = posted.as_ref().and_then(|user| user.get("name")) {
            let parts = [name.get("firstName"), name.get("lastName")];
            let full = parts
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join(" ");
            let full = shown_name(&full);
            if !full.is_empty() {
                query.append_pair("name", &full);
            }
        }
        let joiner = if callback.contains('?') { '&' } else { '?' };
        Response::redirect(&format!("{callback}{joiner}{}", query.finish()))
    }

    /// Clears the flow cookie: add it to the callback's answer.
    pub fn forget(&self) -> Cookie {
        let mut cookie = Cookie::new(COOKIE, "");
        cookie.max_age = Some(0);
        cookie.secure = self.secure;
        cookie
    }
}

// A provider under the name it was configured with.
struct Named(String, Arc<dyn Provider>);

impl Provider for Named {
    fn name(&self) -> &str {
        &self.0
    }

    fn authorization_url<'a>(
        &'a self,
        r: &'a str,
        s: &'a str,
        c: &'a str,
        n: &'a str,
    ) -> BoxFuture<'a, Result<String>> {
        self.1.authorization_url(r, s, c, n)
    }

    fn user<'a>(&'a self, code: &'a str, r: &'a str, v: &'a str, n: &'a str) -> BoxFuture<'a, Result<SocialUser>> {
        let provider = self.0.clone();
        let user = self.1.user(code, r, v, n);
        Box::pin(async move {
            // Whatever it calls itself, it is stored under the name it has here.
            let mut user = user.await?;
            user.provider = provider;
            Ok(user)
        })
    }
}
