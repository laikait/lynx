//! Links that carry proof they were made here: an unsubscribe link, a download
//! that works for ten minutes. As in LPHP.
//!
//! ```text
//! /unsubscribe/7?expires=1760000000&signature=...
//! ```
//!
//! The signature covers the path and every query parameter, sorted, so changing
//! `?id=7` to `?id=8`, adding a parameter or stretching the expiry breaks it. It
//! does not cover the scheme, the host or the base path, so a link survives the
//! proxy and the CDN in front of the application. A route asks for the check with
//! `.signed()`. Without `security.key` nothing can be signed, and a route that
//! asks for the check stops the boot: a link anyone could forge is worse than none.
//!
//! The key is the application key; `security.previous_keys` still verify, so a key
//! can be replaced without breaking the links already sent. A signature is bound to
//! its own purpose, so a CSRF token never passes as a link or the reverse.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD as ENCODING;
use hmac::{Hmac, Mac};
use lynx_core::{Config, Error, Result};
use lynx_http::Request;
use lynx_routing::Urls;
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, percent_decode_str, utf8_percent_encode};
use sha2::Sha256;

use crate::key::mac;

/// The query parameter that carries the signature.
pub const SIGNATURE: &str = "signature";
/// The query parameter that carries the moment a link stops working, in Unix seconds.
pub const EXPIRES: &str = "expires";

const PURPOSE: &[u8] = b"signed-url\0";
const PATH: &AsciiSet = &NON_ALPHANUMERIC.remove(b'/').remove(b'-').remove(b'_').remove(b'.').remove(b'~');
const MAX_URL: usize = 8192;

/// The signed URL service. Settings are `security.key`, `security.previous_keys`
/// and `app.base_path`.
#[derive(Default)]
pub struct SignedUrls {
    // The current key first.
    keys: Vec<Hmac<Sha256>>,
    base: String,
}

fn refused() -> Error {
    Error::http(403, "This link is not valid.")
}

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
}

impl SignedUrls {
    pub fn from_config(config: &Config) -> Result<Self> {
        let base = config.base_path()?;
        let previous = match config.get("security.previous_keys") {
            None => Vec::new(),
            Some(value) => value
                .as_array()
                .and_then(|keys| keys.iter().map(|k| k.as_str()).collect())
                .ok_or_else(|| Error::boot("security.previous_keys must be a list of keys"))?,
        };
        let Some(key) = config.str("security.key").filter(|k| !k.is_empty()) else {
            return match previous.is_empty() {
                true => Ok(Self { keys: Vec::new(), base }),
                false => Err(Error::boot("security.previous_keys needs security.key")),
            };
        };
        let mut keys = vec![mac(key)?];
        for key in previous {
            keys.push(mac(key)?);
        }
        Ok(Self { keys, base })
    }

    /// False without `security.key`: nothing can then be signed or checked.
    pub fn is_configured(&self) -> bool {
        !self.keys.is_empty()
    }

    /// `url` (a path with an optional query, as `Urls::to` makes it) with an
    /// `expires` when `expires_at` is given, and the `signature`. An `expires` or
    /// `signature` it already had is replaced. Fails without a key.
    pub fn sign(&self, url: &str, expires_at: Option<i64>) -> Result<String> {
        let key = self.keys.first().ok_or_else(|| {
            Error::internal("signed URLs need security.key; make one with security:key")
        })?;
        if url.len() > MAX_URL || !url.starts_with('/') {
            return Err(Error::internal("a URL to sign is a path that begins with /"));
        }
        let (path, query) = url.split_once('?').unwrap_or((url, ""));
        let mut pairs: Vec<(String, String)> = form_urlencoded::parse(query.as_bytes())
            .filter(|(name, _)| name != SIGNATURE && name != EXPIRES)
            .map(|(name, value)| (name.into_owned(), value.into_owned()))
            .collect();
        if let Some(at) = expires_at {
            pairs.push((EXPIRES.to_owned(), at.to_string()));
        }
        let decoded = percent_decode_str(path)
            .decode_utf8()
            .map_err(|_| Error::internal("a URL to sign is not UTF-8"))?;
        let signature = self.signature(key, &decoded, &pairs);
        pairs.push((SIGNATURE.to_owned(), signature));
        let query = form_urlencoded::Serializer::new(String::new()).extend_pairs(&pairs).finish();
        Ok(format!("{path}?{query}"))
    }

    /// [`SignedUrls::sign`] for a link that stops working `lifetime` from now.
    pub fn sign_for(&self, url: &str, lifetime: Duration) -> Result<String> {
        let at = now().saturating_add(i64::try_from(lifetime.as_secs()).unwrap_or(i64::MAX));
        self.sign(url, Some(at))
    }

    /// A signed link to the route called `name`, under the base path. `lifetime`
    /// is how long it works; `None` is for ever.
    pub fn to(
        &self,
        urls: &Urls,
        name: &str,
        values: &[(&str, &str)],
        lifetime: Option<Duration>,
    ) -> Result<String> {
        let url = urls.to(name, values)?;
        match lifetime {
            Some(lifetime) => self.sign_for(&url, lifetime),
            None => self.sign(&url, None),
        }
    }

    /// [`SignedUrls::to`] as a whole address, for a link in a mail. It needs `app.url`.
    pub fn full(
        &self,
        urls: &Urls,
        name: &str,
        values: &[(&str, &str)],
        lifetime: Option<Duration>,
    ) -> Result<String> {
        let address = urls
            .address()
            .ok_or_else(|| Error::internal("a whole address needs app.url"))?;
        Ok(format!("{address}{}", self.to(urls, name, values, lifetime)?))
    }

    /// Refuses a request whose link was not signed here, or was changed, with a 403,
    /// and one that has expired with a 410. The engine calls this for a route that
    /// asks for it.
    pub fn verify(&self, request: &Request) -> Result<()> {
        self.verify_at(request, now())
    }

    pub(crate) fn verify_at(&self, request: &Request, now: i64) -> Result<()> {
        if self.keys.is_empty() {
            return Err(refused());
        }
        let query = request.query.as_deref().unwrap_or("");
        let mut given = None;
        let mut pairs = Vec::new();
        for (name, value) in form_urlencoded::parse(query.as_bytes()) {
            match name == SIGNATURE {
                // A second signature is somebody's attempt, not a link we made.
                true if given.is_some() => return Err(refused()),
                true => given = Some(value.into_owned()),
                false => pairs.push((name.into_owned(), value.into_owned())),
            }
        }
        let given = given
            .and_then(|text| ENCODING.decode(text).ok())
            .ok_or_else(refused)?;
        let canonical = canonical(&request.path, &pairs);
        // Any of the keys, the one that matches is not told.
        let valid = self.keys.iter().any(|key| {
            let mut mac = key.clone();
            mac.update(PURPOSE);
            mac.update(canonical.as_bytes());
            mac.verify_slice(&given).is_ok()
        });
        if !valid {
            return Err(refused());
        }
        // Signed, so what is here was written by us.
        let expires = pairs.iter().find(|(name, _)| name == EXPIRES);
        if let Some((_, text)) = expires {
            let at: i64 = text.parse().map_err(|_| refused())?;
            if at < now {
                return Err(Error::http(410, "This link has expired."));
            }
        }
        Ok(())
    }

    fn signature(&self, key: &Hmac<Sha256>, path: &str, pairs: &[(String, String)]) -> String {
        // The base path is not signed: a proxy may take it off or leave it.
        let path = match self.base.is_empty() {
            true => path,
            false => match path.strip_prefix(self.base.as_str()) {
                Some("") => "/",
                Some(rest) if rest.starts_with('/') => rest,
                _ => path,
            },
        };
        let mut mac = key.clone();
        mac.update(PURPOSE);
        mac.update(canonical(path, pairs).as_bytes());
        ENCODING.encode(mac.finalize().into_bytes())
    }
}

// The path and query in one spelling, whatever order or encoding the browser used.
// The path is encoded so that a `?` in it cannot be taken for the start of a query.
fn canonical(path: &str, pairs: &[(String, String)]) -> String {
    let mut sorted: Vec<_> = pairs.iter().collect();
    sorted.sort();
    let query = form_urlencoded::Serializer::new(String::new())
        .extend_pairs(sorted)
        .finish();
    format!("{}?{query}", utf8_percent_encode(path, PATH))
}

#[cfg(test)]
mod tests;
