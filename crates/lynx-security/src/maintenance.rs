//! Maintenance mode: answer 503 to the web while something is being changed,
//! following LPHP.
//!
//! `down` writes one file, `system/runtime/maintenance.json`; `up` removes it.
//! A running server looks at the file at most once a second, so every process
//! on the machine sees the change within that. Servers on several machines
//! each need their own `down`: the file is per machine.
//!
//! Who still gets in: the addresses `--allow` lists, as the client address
//! stands after the trusted-proxy rules, and a browser that visited
//! `/?lynx_bypass=<secret>` once. It is redirected without the secret in the
//! URL, with a cookie good for this window only. The console, queue workers and
//! the scheduler are not affected, and files under `/assets` are still served.

use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use http::StatusCode;
use http::header::{HeaderValue, RETRY_AFTER};
use lynx_core::{Error, Result};
use lynx_http::{Cookie, IpSet, Request, Response, document};
use lynx_routing::Limit;
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

use crate::{RateLimiter, client_key};

pub const BYPASS_PARAMETER: &str = "lynx_bypass";
pub const BYPASS_COOKIE: &str = "lynx_maintenance";

/// The shortest bypass secret. It is a password anybody on the internet can try
/// against the 503 page, so it has to be one that cannot be guessed in the time
/// a deployment takes. `security:key` prints one.
pub const MIN_SECRET_LENGTH: usize = 16;

/// Wrong guesses an address gets before even the right secret stops working.
const GUESSES: Limit = Limit {
    attempts: 10,
    window: Duration::from_secs(15 * 60),
};
/// How long what was read of the file is believed.
const RECHECK: Duration = Duration::from_secs(1);
const PATH: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'/')
    .remove(b'-')
    .remove(b'_')
    .remove(b'.')
    .remove(b'~');

#[derive(Clone, Serialize, Deserialize)]
struct State {
    since: u64,
    retry: u64,
    message: String,
    allow: Vec<String>,
    /// SHA-256 of the secret, in hex.
    secret: Option<String>,
}

struct Loaded {
    state: State,
    allow: IpSet,
}

/// What `down` did, for telling the person who ran it.
pub struct Down {
    pub retry: u64,
    pub allow: Vec<String>,
    /// The URL that lets a browser in, if there is a secret.
    pub bypass: Option<String>,
}

pub struct Maintenance {
    path: PathBuf,
    secure: bool,
    guesses: RateLimiter,
    seen: Mutex<Option<(Instant, Option<Arc<Loaded>>)>>,
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn hash(text: &str) -> String {
    Sha256::digest(text.as_bytes())
        .iter()
        .fold(String::new(), |mut out, b| {
            use std::fmt::Write;
            let _ = write!(out, "{b:02x}");
            out
        })
}

fn same(a: &str, b: &str) -> bool {
    bool::from(a.as_bytes().ct_eq(b.as_bytes()))
}

impl Maintenance {
    /// `file` is where the state is kept. `secure` is whether the bypass cookie
    /// is `Secure`, as the session's is.
    pub fn new(file: impl Into<PathBuf>, secure: bool) -> Self {
        Self {
            path: file.into(),
            secure,
            guesses: RateLimiter::default(),
            seen: Mutex::new(None),
        }
    }

    pub fn file(&self) -> &Path {
        &self.path
    }

    pub fn is_down(&self) -> bool {
        self.current().is_some()
    }

    /// Takes the web side down. `allow` is addresses and CIDR blocks.
    pub fn down(&self, retry: u64, message: &str, allow: &[String], secret: Option<&str>) -> Result<Down> {
        IpSet::parse(allow, "--allow")?;
        let secret = secret.filter(|s| !s.is_empty());
        if secret.is_some_and(|s| s.chars().count() < MIN_SECRET_LENGTH) {
            return Err(Error::boot(format!(
                "the bypass secret must be at least {MIN_SECRET_LENGTH} characters: it is a password the whole internet can try against the 503 page. `security:key` prints one"
            )));
        }
        let state = State {
            since: now(),
            retry,
            message: message.to_owned(),
            allow: allow.to_vec(),
            secret: secret.map(hash),
        };
        let io = |e: std::io::Error| Error::internal(format!("{}: {e}", self.path.display()));
        if let Some(directory) = self.path.parent() {
            std::fs::create_dir_all(directory).map_err(io)?;
        }
        // Written whole and then renamed: a request never reads half a file.
        let temporary = self.path.with_extension(format!("json.{}", std::process::id()));
        let text = serde_json::to_string_pretty(&state).map_err(Error::internal)?;
        std::fs::write(&temporary, text + "\n").map_err(io)?;
        std::fs::rename(&temporary, &self.path).map_err(|e| {
            let _ = std::fs::remove_file(&temporary);
            io(e)
        })?;
        *self.seen.lock().unwrap_or_else(PoisonError::into_inner) = None;
        Ok(Down {
            retry,
            allow: allow.to_vec(),
            bypass: secret.map(|s| format!("/?{BYPASS_PARAMETER}={}", utf8_percent_encode(s, PATH))),
        })
    }

    /// Brings it back. False when it was not down.
    pub fn up(&self) -> Result<bool> {
        *self.seen.lock().unwrap_or_else(PoisonError::into_inner) = None;
        match std::fs::remove_file(&self.path) {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(Error::internal(format!("{}: {e}", self.path.display()))),
        }
    }

    /// What the request is answered with while down: `None` to carry on as usual.
    pub fn intercept(&self, request: &Request) -> Option<Response> {
        let loaded = self.current()?;
        let json = request.wants_json();

        if let Some(secret) = &loaded.state.secret
            && let Some(candidate) = request.query_value(BYPASS_PARAMETER)
            && self.bypass_matches(request, secret, &candidate)
        {
            return Some(
                self.admit(request, &loaded.state)
                    .unwrap_or_else(|_| document(500, "Internal Server Error", json)),
            );
        }
        if self.allows(request, &loaded) {
            return None;
        }
        let message = match loaded.state.message.as_str() {
            "" => "The application is down for maintenance.",
            message => message,
        };
        let mut response = document(StatusCode::SERVICE_UNAVAILABLE.as_u16(), message, json);
        if loaded.state.retry > 0 {
            response
                .headers
                .insert(RETRY_AFTER, HeaderValue::from(loaded.state.retry));
        }
        Some(response)
    }

    /// The secret, tried at most [`GUESSES`] times per address. Maintenance
    /// answers before any route, so no route's limit applies, and without this
    /// the 503 page would be a place to try secrets as fast as it answers. Past
    /// the limit even the right one is refused, so the page never confirms a guess.
    fn bypass_matches(&self, request: &Request, secret: &str, candidate: &str) -> bool {
        let key = format!("maintenance-bypass:{}", client_key(request.ctx.client_ip()));
        if self.guesses.attempt_local(&key, GUESSES).is_err() {
            return false;
        }
        let right = same(secret, &hash(candidate));
        if right {
            self.guesses.clear_local(&key);
        }
        right
    }

    /// Redirects to where the visitor was going, without the secret, with the cookie.
    fn admit(&self, request: &Request, state: &State) -> Result<Response> {
        let rest: Vec<(String, String)> = request
            .query
            .as_deref()
            .map(|q| {
                form_urlencoded::parse(q.as_bytes())
                    .filter(|(name, _)| name != BYPASS_PARAMETER)
                    .map(|(k, v)| (k.into_owned(), v.into_owned()))
                    .collect()
            })
            .unwrap_or_default();
        // One leading "/", whatever the path began with: "//evil" and "/\evil" are
        // both read by browsers as a link to another host.
        let base = request.ctx.get::<lynx_http::BasePath>().map(|base| base.0.clone());
        let path = format!(
            "{}/{}",
            base.unwrap_or_default(),
            request.path.trim_start_matches(['/', '\\'])
        );
        let mut location = utf8_percent_encode(&path, PATH).to_string();
        if !rest.is_empty() {
            let mut query = form_urlencoded::Serializer::new(String::new());
            query.extend_pairs(&rest);
            location.push('?');
            location.push_str(&query.finish());
        }
        let mut cookie = Cookie::new(BYPASS_COOKIE, cookie_value(state));
        cookie.secure = self.secure;
        Response::redirect(&location)?.with_cookie(&cookie)
    }

    fn allows(&self, request: &Request, loaded: &Loaded) -> bool {
        let address: Option<IpAddr> = request.ctx.client_ip();
        if address.is_some_and(|a| loaded.allow.contains(a)) {
            return true;
        }
        match (&loaded.state.secret, request.cookie(BYPASS_COOKIE)) {
            (Some(_), Some(cookie)) => same(&cookie_value(&loaded.state), &cookie),
            _ => false,
        }
    }

    fn current(&self) -> Option<Arc<Loaded>> {
        let mut seen = self.seen.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some((at, loaded)) = &*seen
            && at.elapsed() < RECHECK
        {
            return loaded.clone();
        }
        let loaded = self.read().map(Arc::new);
        *seen = Some((Instant::now(), loaded.clone()));
        loaded
    }

    fn read(&self) -> Option<Loaded> {
        let text = match std::fs::read_to_string(&self.path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
            // A file that cannot be read still means down: someone ran `down`, and
            // failing open would put a half-migrated site in front of visitors.
            Err(_) => String::new(),
        };
        let state = serde_json::from_str(&text).unwrap_or(State {
            since: 0,
            retry: 60,
            message: String::new(),
            allow: Vec::new(),
            secret: None,
        });
        // An entry that cannot be read is left out, not trusted.
        let allow = state
            .allow
            .iter()
            .filter_map(|entry| IpSet::parse(std::slice::from_ref(entry), "maintenance").ok())
            .fold(Vec::new(), |mut all, set| {
                all.push(set);
                all
            });
        Some(Loaded {
            allow: IpSet::from_sets(allow),
            state,
        })
    }
}

/// Derived from the secret's hash, which never leaves the server, and the window's
/// start: it does not reveal the secret, and is different after the next `down`.
fn cookie_value(state: &State) -> String {
    hash(&format!(
        "lynx-maintenance|{}|{}",
        state.since,
        state.secret.as_deref().unwrap_or_default()
    ))
}

#[cfg(test)]
mod tests;
