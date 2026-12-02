//! Proof that an unsafe request came from this application's own pages, as in LPHP.
//!
//! Two checks, either of which refuses the request: the `Origin` header, when
//! there is one, must name this host; and the token in the CSRF cookie must come
//! back in a `_token` field or an `X-CSRF-TOKEN` header. Another site can make a
//! browser send the cookie but cannot read it, so it cannot echo it.
//!
//! This does not survive XSS, and it binds a token to a browser, not to a login.

use std::sync::{Mutex, MutexGuard};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use hmac::{Hmac, Mac};
use lynx_core::{Config, Error, RequestContext, Result};
use lynx_http::{Cookie, Cookies, Method, Request, Response, header};
use sha2::Sha256;
use subtle::ConstantTimeEq;

/// The form field that carries the token.
pub const CSRF_FIELD: &str = "_token";

const HEADERS: [&str; 2] = ["x-csrf-token", "x-xsrf-token"];
// The de-facto standard name, so that script libraries echo it unasked.
const COOKIE: &str = "XSRF-TOKEN";
const KEY_PREFIX: &str = "base64:";
const KEY_BYTES: usize = 32;
// What a signature is bound to, so a CSRF token is never valid as anything else.
const PURPOSE: &[u8] = b"csrf\0";

/// In the request context of a route that opted out. Nothing proves such a
/// request is the browser user's own, so a session must not identify anyone there.
pub struct CsrfExempt;

// One token per request, so the form and the cookie agree.
#[derive(Default)]
struct Issued(Mutex<State>);

#[derive(Default)]
struct State {
    token: Option<String>,
    rotated: bool,
}

/// A new application key, in the form `security.key` expects.
pub fn generate_key() -> Result<String> {
    Ok(format!("{KEY_PREFIX}{}", BASE64.encode(random()?)))
}

fn random() -> Result<[u8; KEY_BYTES]> {
    let mut bytes = [0; KEY_BYTES];
    getrandom::fill(&mut bytes).map_err(Error::internal)?;
    Ok(bytes)
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn unhex(text: &str) -> Option<Vec<u8>> {
    if !text.len().is_multiple_of(2) || !text.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    (0..text.len())
        .step_by(2)
        .map(|at| u8::from_str_radix(&text[at..at + 2], 16).ok())
        .collect()
}

// The key never appears in a message: only what is wrong with it.
fn read_key(text: &str) -> Result<Hmac<Sha256>> {
    let encoded = text.strip_prefix(KEY_PREFIX).unwrap_or(text);
    let bytes = BASE64
        .decode(encoded)
        .map_err(|_| Error::boot("security.key is not base64; make one with security:key"))?;
    if bytes.len() < KEY_BYTES {
        return Err(Error::boot(format!(
            "security.key is shorter than {KEY_BYTES} bytes; make one with security:key"
        )));
    }
    Hmac::new_from_slice(&bytes).map_err(|_| Error::boot("security.key cannot be used"))
}

// The host name in `host`, `host:port` or `[v6]:port`.
fn host_name(authority: &str) -> &str {
    match authority.find(']') {
        Some(end) if authority.starts_with('[') => &authority[..=end],
        _ => authority.split(':').next().unwrap_or(authority),
    }
}

/// The CSRF service. Settings come from `security.csrf.*` and `security.key`.
pub struct Csrf {
    key: Option<Hmac<Sha256>>,
    enabled: bool,
    check_origin: bool,
    /// The cookie without its value.
    cookie: Cookie,
}

impl Csrf {
    pub fn from_config(config: &Config) -> Result<Self> {
        let key = config
            .str("security.key")
            .filter(|k| !k.is_empty())
            .map(read_key)
            .transpose()?;
        // Follows the session cookie unless said otherwise: both depend on HTTPS.
        let secure = config.bool("security.csrf.secure", config.bool("session.cookie.secure", true));
        // A browser accepts a `__Host-` cookie only from this exact host over
        // HTTPS, so a sibling subdomain cannot plant one.
        let prefixed = secure && config.bool("security.csrf.host_prefix", true);
        let name = if prefixed {
            format!("__Host-{COOKIE}")
        } else {
            COOKIE.to_owned()
        };

        let mut cookie = Cookie::new(name, "");
        cookie.secure = secure;
        // Script must read it to echo it. It is not a credential.
        cookie.http_only = false;
        cookie.max_age = Some(config.u64("security.csrf.lifetime", 7200)).filter(|n| *n > 0);

        Ok(Self {
            key,
            enabled: config.bool("security.csrf.enabled", true),
            check_origin: config.bool("security.csrf.check_origin", true),
            cookie,
        })
    }

    pub fn enabled(&self) -> bool {
        self.enabled
    }

    /// False without `security.key`: a cookie set by someone else then passes.
    pub fn is_signed(&self) -> bool {
        self.key.is_some()
    }

    pub fn cookie_name(&self) -> &str {
        &self.cookie.name
    }

    /// The token this request's forms must carry. Absent when CSRF is off.
    ///
    /// The browser's own token is kept while it is valid, so that two open tabs
    /// do not refuse each other. A change of session id replaces it.
    pub fn token(&self, ctx: &RequestContext) -> Result<Option<String>> {
        if !self.enabled {
            return Ok(None);
        }
        let issued = ctx.get_or_insert_with(Issued::default);
        let mut state = lock(&issued);
        if !state.rotated && lynx_session::identity_changed(ctx) {
            state.token = Some(self.issue()?);
            state.rotated = true;
        }
        if let Some(token) = &state.token {
            return Ok(Some(token.clone()));
        }
        if let Some(existing) = self.presented(ctx).filter(|t| self.verifies(t)) {
            return Ok(Some(existing));
        }
        let token = self.issue()?;
        state.token = Some(token.clone());
        Ok(Some(token))
    }

    /// Refuses an unsafe request that cannot prove where it came from, with a
    /// 403 that says which proof is missing.
    pub fn check(&self, request: &Request) -> Result<()> {
        let method = &request.method;
        let safe = [Method::GET, Method::HEAD, Method::OPTIONS, Method::TRACE].contains(method);
        if !self.enabled || safe {
            return Ok(());
        }
        if self.check_origin {
            check_origin(request)?;
        }
        let name = &self.cookie.name;
        let Some(cookie) = self.presented(&request.ctx) else {
            return Err(refused(format!(
                "This request carried no {name} cookie. Either cookies are being dropped, or the form \
                 was rendered before the cookie was issued."
            )));
        };
        let field = request.input(CSRF_FIELD).filter(|t| !t.is_empty());
        let header = || {
            HEADERS
                .iter()
                .find_map(|h| request.headers.get(*h)?.to_str().ok().map(str::to_owned))
        };
        let Some(submitted) = field.or_else(header) else {
            return Err(refused(format!(
                "This request carried no CSRF token. A form needs a {CSRF_FIELD} field; a script needs \
                 an X-CSRF-TOKEN header."
            )));
        };
        if !self.verifies(&cookie) {
            return Err(refused(format!(
                "The {name} cookie was not issued by this application. It may have been set by another \
                 site on this domain, or the application key may have changed."
            )));
        }
        if !bool::from(cookie.as_bytes().ct_eq(submitted.as_bytes())) {
            return Err(refused(
                "The submitted CSRF token does not match the cookie. The page is probably older than the cookie.",
            ));
        }
        Ok(())
    }

    /// Hands the browser the token when it needs one: with a page, after a
    /// change of session id, or when something asked for the token. The engine
    /// calls this.
    pub fn commit(&self, ctx: &RequestContext, response: Response) -> Result<Response> {
        let page = response
            .headers
            .get(header::CONTENT_TYPE)
            .is_some_and(|v| v.as_bytes().starts_with(b"text/html"));
        if !page && ctx.get::<Issued>().is_none() && !lynx_session::identity_changed(ctx) {
            return Ok(response);
        }
        let Some(token) = self.token(ctx)? else {
            return Ok(response);
        };
        if self.presented(ctx).as_deref() == Some(token.as_str()) {
            return Ok(response);
        }
        let mut cookie = self.cookie.clone();
        cookie.value = token;
        response.with_cookie(&cookie)
    }

    fn presented(&self, ctx: &RequestContext) -> Option<String> {
        let cookies = ctx.get::<Cookies>()?;
        cookies.get(&self.cookie.name).map(str::to_owned)
    }

    fn issue(&self) -> Result<String> {
        let value = hex(&random()?);
        let Some(key) = &self.key else {
            return Ok(value);
        };
        let signature = hex(&sign(key, &value).finalize().into_bytes());
        Ok(format!("{value}.{signature}"))
    }

    // Without a key there is no signature to check, only the shape: the value is
    // copied into pages and headers.
    fn verifies(&self, token: &str) -> bool {
        let plain = |t: &str| !t.is_empty() && t.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b));
        let Some(key) = &self.key else {
            return plain(token);
        };
        token
            .split_once('.')
            .filter(|(value, _)| plain(value))
            .and_then(|(value, signature)| Some((value, unhex(signature)?)))
            // `verify_slice` compares in constant time.
            .is_some_and(|(value, signature)| sign(key, value).verify_slice(&signature).is_ok())
    }
}

fn sign(key: &Hmac<Sha256>, value: &str) -> Hmac<Sha256> {
    let mut mac = key.clone();
    mac.update(PURPOSE);
    mac.update(value.as_bytes());
    mac
}

fn lock(issued: &Issued) -> MutexGuard<'_, State> {
    issued.0.lock().unwrap_or_else(|e| e.into_inner())
}

fn refused(reason: impl Into<String>) -> Error {
    Error::http(403, reason)
}

// Browsers send `Origin` on unsafe cross-origin requests and script cannot forge
// it. Absent or "null" means it cannot be told, and the token still has to match.
// `Referer` is not looked at: too much strips it.
fn check_origin(request: &Request) -> Result<()> {
    let Some(origin) = request.headers.get(header::ORIGIN) else {
        return Ok(());
    };
    let origin = String::from_utf8_lossy(origin.as_bytes());
    if origin.is_empty() || origin == "null" {
        return Ok(());
    }
    let from = origin.split_once("://").map(|(_, authority)| host_name(authority));
    let host = request
        .headers
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .map(host_name);
    match (from, host) {
        (Some(from), Some(host)) if from.eq_ignore_ascii_case(host) => Ok(()),
        _ => Err(refused(format!(
            "This request came from {origin}, which is not this site. A browser does not send that \
             Origin for a request this site's own pages made."
        ))),
    }
}
