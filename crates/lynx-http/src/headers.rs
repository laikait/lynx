//! The headers that tell a browser what it may do with a response, as LPHP sends
//! them. A header a response already has is never overwritten.

use http::HeaderMap;
use http::header::{CONTENT_SECURITY_POLICY, CONTENT_TYPE, HeaderName, HeaderValue, STRICT_TRANSPORT_SECURITY};
use lynx_core::{Config, Error, Result};

// On every response.
const DEFAULTS: [(&str, &str); 5] = [
    ("x-content-type-options", "nosniff"),
    ("x-frame-options", "SAMEORIGIN"),
    ("referrer-policy", "strict-origin-when-cross-origin"),
    ("cross-origin-opener-policy", "same-origin"),
    (
        "permissions-policy",
        "camera=(), microphone=(), geolocation=(), payment=()",
    ),
];

// On HTML pages when no policy is configured. Scripts come from this origin only,
// so an injected `<script>` or `onclick` does not run.
const PAGE_POLICY: &str = "default-src 'self'; script-src 'self'; style-src 'self' 'unsafe-inline'; \
    img-src 'self' data:; object-src 'none'; base-uri 'self'; frame-ancestors 'self'; form-action 'self'";

/// `security.headers.*`.
#[derive(Clone)]
pub struct SecurityHeaders {
    always: Vec<(HeaderName, HeaderValue)>,
    page_policy: Option<HeaderValue>,
    // Strict-Transport-Security, for requests that arrived over HTTPS.
    hsts: Option<HeaderValue>,
}

impl Default for SecurityHeaders {
    fn default() -> Self {
        Self {
            always: DEFAULTS
                .map(|(name, value)| (HeaderName::from_static(name), HeaderValue::from_static(value)))
                .into(),
            page_policy: Some(HeaderValue::from_static(PAGE_POLICY)),
            hsts: None,
        }
    }
}

fn value(key: &str, text: &str) -> Result<HeaderValue> {
    HeaderValue::from_str(text).map_err(|_| Error::boot(format!("{key} cannot be sent in a header")))
}

impl SecurityHeaders {
    /// `extra` adds headers or replaces defaults, and an empty value removes one.
    /// `csp` replaces the page policy on every response, and `""` sends none.
    pub fn from_config(config: &Config) -> Result<Self> {
        let mut headers = Self::default();
        if let Some(extra) = config.get("security.headers.extra") {
            let extra = extra
                .as_object()
                .ok_or_else(|| Error::boot("security.headers.extra must be a table"))?;
            for (name, text) in extra {
                let key = format!("security.headers.extra.{name}");
                let name = HeaderName::from_bytes(name.as_bytes())
                    .map_err(|_| Error::boot(format!("{key} is not a header name")))?;
                let text = text
                    .as_str()
                    .ok_or_else(|| Error::boot(format!("{key} must be a string")))?;
                headers.always.retain(|(n, _)| *n != name);
                if !text.is_empty() {
                    headers.always.push((name, value(&key, text)?));
                }
            }
        }
        if let Some(policy) = config.get("security.headers.csp") {
            let key = "security.headers.csp";
            let policy = policy
                .as_str()
                .ok_or_else(|| Error::boot(format!("{key} must be a string")))?;
            headers.page_policy = None;
            if !policy.is_empty() {
                headers.always.push((CONTENT_SECURITY_POLICY, value(key, policy)?));
            }
        }
        let days = match config.get("security.headers.hsts_days") {
            None => 0,
            Some(days) => days
                .as_u64()
                .ok_or_else(|| Error::boot("security.headers.hsts_days must be a whole number of days"))?,
        };
        if days > 0 {
            let mut text = format!("max-age={}", days.saturating_mul(86400));
            if config.bool("security.headers.hsts_subdomains", false) {
                text.push_str("; includeSubDomains");
            }
            headers.hsts = Some(value("security.headers.hsts_days", &text)?);
        }
        Ok(headers)
    }

    /// `secure` says the request arrived over HTTPS.
    pub(crate) fn apply(&self, headers: &mut HeaderMap, secure: bool) {
        for (name, value) in &self.always {
            add(headers, name, value);
        }
        if let Some(policy) = &self.page_policy
            && is_page(headers)
        {
            add(headers, &CONTENT_SECURITY_POLICY, policy);
        }
        if secure && let Some(hsts) = &self.hsts {
            add(headers, &STRICT_TRANSPORT_SECURITY, hsts);
        }
    }
}

fn add(headers: &mut HeaderMap, name: &HeaderName, value: &HeaderValue) {
    if !headers.contains_key(name) {
        headers.insert(name, value.clone());
    }
}

// A response that does not say what it is counts as a page.
fn is_page(headers: &HeaderMap) -> bool {
    headers.get(CONTENT_TYPE).is_none_or(|kind| {
        kind.as_bytes()
            .get(..9)
            .is_some_and(|start| start.eq_ignore_ascii_case(b"text/html"))
    })
}
