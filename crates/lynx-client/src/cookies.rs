//! Cookies kept between requests, as a browser keeps them, for a client that
//! talks to a site that logs in with one.

use std::sync::{Arc, Mutex, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use http::{HeaderMap, HeaderValue, Uri};

use crate::wire::host_of;

/// The most cookies a jar keeps, and the longest one, in bytes.
const MOST: usize = 300;
const LONGEST: usize = 4096;

#[derive(Clone, Debug)]
struct Stored {
    name: String,
    value: String,
    domain: String,
    /// Only for the very host that set it, not its subdomains.
    host_only: bool,
    path: String,
    secure: bool,
    /// Seconds since 1970; `None` lasts as long as the jar.
    expires: Option<u64>,
}

/// Where a client keeps the cookies sites give it. Shared: every client made
/// with the same jar sees the same cookies. Give one to a client with
/// `Client::with_cookies`. No `Debug`: the values are often what logs somebody in.
#[derive(Clone, Default)]
pub struct CookieJar(Arc<Mutex<Vec<Stored>>>);

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

fn is_ip(host: &str) -> bool {
    host.parse::<std::net::IpAddr>().is_ok()
}

fn domain_matches(host: &str, domain: &str) -> bool {
    host == domain || (host.ends_with(domain) && host[..host.len() - domain.len()].ends_with('.') && !is_ip(host))
}

fn path_matches(request: &str, cookie: &str) -> bool {
    request == cookie
        || (request.starts_with(cookie) && (cookie.ends_with('/') || request[cookie.len()..].starts_with('/')))
}

// The directory of a path, as the default path of a cookie.
fn default_path(path: &str) -> String {
    match path.rfind('/') {
        Some(0) | None => "/".to_owned(),
        Some(at) => path[..at].to_owned(),
    }
}

impl CookieJar {
    pub fn new() -> Self {
        Self::default()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Vec<Stored>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The value of a cookie that would be sent to `url`.
    pub fn get(&self, url: &str, name: &str) -> Option<String> {
        let uri: Uri = url.parse().ok()?;
        self.matching(&uri)
            .into_iter()
            .find(|c| c.name == name)
            .map(|c| c.value)
    }

    /// Forgets every cookie.
    pub fn clear(&self) {
        self.lock().clear();
    }

    pub fn len(&self) -> usize {
        let at = now();
        self.lock().iter().filter(|c| c.expires.is_none_or(|e| e > at)).count()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn matching(&self, uri: &Uri) -> Vec<Stored> {
        let host = host_of(uri).to_ascii_lowercase();
        let https = uri.scheme_str() == Some("https");
        let path = uri.path();
        let at = now();
        let mut found: Vec<Stored> = self
            .lock()
            .iter()
            .filter(|c| {
                (if c.host_only {
                    host == c.domain
                } else {
                    domain_matches(&host, &c.domain)
                }) && path_matches(path, &c.path)
                    && (https || !c.secure)
                    && c.expires.is_none_or(|e| e > at)
            })
            .cloned()
            .collect();
        // Longer paths first, as browsers send them.
        found.sort_by_key(|c| std::cmp::Reverse(c.path.len()));
        found
    }

    /// The `Cookie` header for a request to `uri`, if there is anything to send.
    pub(crate) fn header_for(&self, uri: &Uri) -> Option<HeaderValue> {
        let found = self.matching(uri);
        if found.is_empty() {
            return None;
        }
        let pairs: Vec<String> = found.iter().map(|c| format!("{}={}", c.name, c.value)).collect();
        let mut value = HeaderValue::from_str(&pairs.join("; ")).ok()?;
        value.set_sensitive(true);
        Some(value)
    }

    /// Keeps what the `Set-Cookie` headers of an answer from `uri` say.
    pub(crate) fn store(&self, uri: &Uri, headers: &HeaderMap) {
        for header in headers.get_all(http::header::SET_COOKIE) {
            if let Some(cookie) = header.to_str().ok().and_then(|text| parse(uri, text)) {
                self.keep(cookie);
            }
        }
    }

    fn keep(&self, cookie: Stored) {
        let mut jar = self.lock();
        jar.retain(|c| !(c.name == cookie.name && c.domain == cookie.domain && c.path == cookie.path));
        let at = now();
        jar.retain(|c| c.expires.is_none_or(|e| e > at));
        // One that is already over is how a site deletes a cookie.
        if cookie.expires.is_some_and(|e| e <= at) {
            return;
        }
        if jar.len() >= MOST {
            jar.remove(0);
        }
        jar.push(cookie);
    }
}

fn parse(uri: &Uri, text: &str) -> Option<Stored> {
    if text.len() > LONGEST {
        return None;
    }
    let mut parts = text.split(';');
    let (name, value) = parts.next()?.split_once('=')?;
    let (name, value) = (name.trim(), value.trim());
    let fine = |s: &str| s.bytes().all(|b| b.is_ascii_graphic() && b != b';' && b != b',');
    if name.is_empty() || !fine(name) || !fine(value.trim_matches('"')) {
        return None;
    }
    let host = host_of(uri).to_ascii_lowercase();
    let mut cookie = Stored {
        name: name.to_owned(),
        value: value.to_owned(),
        domain: host.clone(),
        host_only: true,
        path: default_path(uri.path()),
        secure: false,
        expires: None,
    };
    let mut max_age = None;
    for attribute in parts {
        let (key, val) = attribute.split_once('=').unwrap_or((attribute, ""));
        let (key, val) = (key.trim().to_ascii_lowercase(), val.trim());
        match key.as_str() {
            "domain" if !val.is_empty() => {
                let domain = val.trim_start_matches('.').to_ascii_lowercase();
                // Only this host or a site above it, and never a whole top-level
                // domain: there is no list of public suffixes here, so a domain
                // must have a dot in it.
                if !domain.contains('.') || !domain_matches(&host, &domain) {
                    return None;
                }
                cookie.domain = domain;
                cookie.host_only = false;
            }
            "path" if val.starts_with('/') => cookie.path = val.to_owned(),
            "secure" => cookie.secure = true,
            "max-age" => max_age = val.parse::<i64>().ok(),
            "expires" if cookie.expires.is_none() => cookie.expires = http_date(val),
            _ => {}
        }
    }
    if let Some(seconds) = max_age {
        cookie.expires = Some(match u64::try_from(seconds) {
            Ok(seconds) if seconds > 0 => now().saturating_add(seconds),
            _ => 0,
        });
    }
    // Over plain HTTP, a site cannot set a cookie that only goes over HTTPS.
    if cookie.secure && uri.scheme_str() != Some("https") {
        return None;
    }
    Some(cookie)
}

/// Seconds since 1970 of a date such as `Wed, 21 Oct 2015 07:28:00 GMT`, the
/// one form sites are told to send. Others are not read.
pub(crate) fn http_date(text: &str) -> Option<u64> {
    let mut words = text.split_whitespace();
    let _weekday = words.next()?;
    let day: u64 = words.next()?.parse().ok()?;
    let named = words.next()?;
    let months = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let month = months.iter().position(|m| m.eq_ignore_ascii_case(named))? as u64 + 1;
    let year: i64 = words.next()?.parse().ok()?;
    let mut clock = words.next()?.split(':').map(|n| n.parse::<u64>().ok());
    let (hour, minute, second) = (clock.next()??, clock.next()??, clock.next()??);
    if words.next()? != "GMT" || !(1..=31).contains(&day) || hour > 23 || minute > 59 || second > 60 {
        return None;
    }
    // Days from the civil date, by Howard Hinnant's method.
    let (y, m) = if month <= 2 {
        (year - 1, month + 9)
    } else {
        (year, month - 3)
    };
    let era = y.div_euclid(400);
    let of_era = y - era * 400;
    let of_year = (153 * m + 2) / 5 + day - 1;
    let of_era_days = of_era * 365 + of_era / 4 - of_era / 100 + i64::try_from(of_year).ok()?;
    let days = era * 146_097 + of_era_days - 719_468;
    let seconds = days * 86_400 + i64::try_from(hour * 3600 + minute * 60 + second).ok()?;
    Some(u64::try_from(seconds).unwrap_or(0))
}
