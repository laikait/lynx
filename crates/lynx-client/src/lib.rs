//! Calling other services: `Client` makes the request and `Response` is what
//! comes back.
//!
//! ```ignore
//! let charge = client
//!     .bearer(&key)?
//!     .timeout(Duration::from_secs(10))
//!     .retry(2)
//!     .post("https://api.example.com/charges")
//!     .json(&json!({ "amount": 500 }))
//!     .send()
//!     .await?
//!     .error_for_status()?
//!     .json_at("id");
//! ```

mod cookies;
mod fake;
mod multipart;
mod net;
mod proxy;
mod response;
mod wire;

use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use http::header::{ACCEPT, ACCEPT_ENCODING, AUTHORIZATION, CONTENT_LENGTH, CONTENT_TYPE, COOKIE, USER_AGENT};
use http::{HeaderMap, HeaderName, HeaderValue, Method, Uri};
use lynx_core::{Config, Error, HookKey, Hooks, RequestContext, Result};
use serde::Serialize;

pub use cookies::CookieJar;
pub use fake::{Fake, Recorded, Reply};
pub use multipart::Multipart;
pub use net::is_public;
pub use response::Response;

/// After each try of a request, with how it went. The path and the query are
/// left out, and so is every header: they are where tokens live.
pub const HTTP_SENT: HookKey<ClientSent> = HookKey::new("http.client.sent");

#[derive(Debug, Clone)]
pub struct ClientSent {
    pub method: String,
    pub host: String,
    /// `None` when there was no answer.
    pub status: Option<u16>,
    pub milliseconds: u64,
    /// 1 for the first try.
    pub attempt: u32,
}

const MAX_REDIRECTS: usize = 5;
const MAX_RETRY_WAIT: Duration = Duration::from_secs(60);
/// Headers that are about what is wanted, not who is asking: the only ones a
/// redirect to another origin takes along.
const PORTABLE: [HeaderName; 4] = [ACCEPT, ACCEPT_ENCODING, USER_AGENT, http::header::ACCEPT_LANGUAGE];

/// Why a try failed. A refusal is final; a network failure may pass.
pub(crate) enum Failure {
    Refused(String),
    Network(String),
}

pub(crate) struct Prepared {
    pub(crate) method: Method,
    pub(crate) uri: Uri,
    pub(crate) headers: HeaderMap,
    pub(crate) body: Bytes,
}

#[derive(Clone)]
struct Settings {
    base: Option<String>,
    headers: HeaderMap,
    timeout: Duration,
    retries: u32,
    retry_delay: Duration,
    retry_always: bool,
    public_only: bool,
    follow: bool,
    max_body: usize,
    cookies: Option<CookieJar>,
    proxy: Option<proxy::Proxy>,
    no_proxy: Vec<String>,
    // With a client certificate; `None` uses the shared configuration.
    tls: Option<Arc<rustls::ClientConfig>>,
}

/// Makes requests. Immutable: every setting returns a new client, so one
/// configured where it is built can be shared, and one caller's token never
/// ends up in another's request.
#[derive(Clone)]
pub struct Client {
    settings: Arc<Settings>,
    hooks: Option<Arc<Hooks>>,
    fake: Option<Fake>,
}

impl Default for Client {
    fn default() -> Self {
        Self::new()
    }
}

impl Client {
    pub fn new() -> Self {
        let mut headers = HeaderMap::new();
        headers.insert(USER_AGENT, HeaderValue::from_static("LYNX"));
        headers.insert(ACCEPT, HeaderValue::from_static("application/json, */*;q=0.8"));
        // Bodies are read as they come; asking for them compressed would need decoding.
        headers.insert(ACCEPT_ENCODING, HeaderValue::from_static("identity"));
        Self {
            settings: Arc::new(Settings {
                base: None,
                headers,
                timeout: Duration::from_secs(30),
                retries: 0,
                retry_delay: Duration::from_millis(100),
                retry_always: false,
                public_only: false,
                follow: true,
                max_body: 10 * 1024 * 1024,
                cookies: None,
                proxy: None,
                no_proxy: Vec::new(),
                tls: None,
            }),
            hooks: None,
            fake: None,
        }
    }

    /// What `config/client.toml` says: `timeout` (seconds), `max_body` (bytes),
    /// `user_agent`, `proxy` and `no_proxy`, and `certificate` and `key` (paths to
    /// PEM files) for a client certificate shown to every site.
    pub fn from_config(config: &Config) -> Result<Self> {
        let mut client = Self::new();
        let timeout = config.u64("client.timeout", 30);
        if timeout == 0 {
            return Err(Error::boot(
                "client.timeout is 0: it is a number of seconds, at least 1",
            ));
        }
        client = client.timeout(Duration::from_secs(timeout));
        let max = config.u64("client.max_body", 10 * 1024 * 1024);
        client = client.max_body(usize::try_from(max).map_err(|_| Error::boot("client.max_body is too large"))?);
        if let Some(proxy) = config.str("client.proxy").filter(|p| !p.is_empty()) {
            client = client
                .proxy(proxy)
                .map_err(|e| Error::boot(format!("client.proxy: {e}")))?;
        }
        let skip = config.strings("client.no_proxy");
        client = client.no_proxy(&skip.iter().map(String::as_str).collect::<Vec<_>>());
        match (config.str("client.certificate"), config.str("client.key")) {
            (None, None) => {}
            (Some(certificate), Some(key)) => {
                let read = |path: &str| {
                    std::fs::read(path).map_err(|e| Error::boot(format!("client certificate: cannot read {path}: {e}")))
                };
                client = client
                    .identity(&read(certificate)?, &read(key)?)
                    .map_err(|e| Error::boot(format!("client.certificate: {e}")))?;
            }
            _ => {
                return Err(Error::boot(
                    "client.certificate and client.key go together: set both or neither",
                ));
            }
        }
        if let Some(agent) = config.str("client.user_agent") {
            client = client
                .header("user-agent", agent)
                .map_err(|_| Error::boot("client.user_agent cannot be sent in a header"))?;
        }
        Ok(client)
    }

    /// Announces each try on [`HTTP_SENT`].
    #[must_use]
    pub fn with_hooks(&self, hooks: Arc<Hooks>) -> Self {
        Self {
            hooks: Some(hooks),
            ..self.clone()
        }
    }

    /// Answers from a [`Fake`] instead of the network.
    #[must_use]
    pub fn faked(&self, fake: &Fake) -> Self {
        Self {
            fake: Some(fake.clone()),
            ..self.clone()
        }
    }

    fn edit(&self, change: impl FnOnce(&mut Settings)) -> Self {
        let mut settings = (*self.settings).clone();
        change(&mut settings);
        Self {
            settings: Arc::new(settings),
            ..self.clone()
        }
    }

    /// Put before every URL that does not begin with `http://` or `https://`.
    #[must_use]
    pub fn base_url(&self, url: &str) -> Self {
        let url = url.trim_end_matches('/').to_owned();
        self.edit(|s| s.base = Some(url))
    }

    /// Sent with every request. Fails on a name or value a header cannot hold.
    pub fn header(&self, name: &str, value: &str) -> Result<Self> {
        let (name, value) = parse_header(name, value)?;
        Ok(self.edit(|s| {
            s.headers.insert(name, value);
        }))
    }

    /// `Authorization: Bearer <token>`.
    pub fn bearer(&self, token: &str) -> Result<Self> {
        let mut value = HeaderValue::try_from(format!("Bearer {token}"))
            .map_err(|_| Error::internal("a token cannot be sent in a header"))?;
        value.set_sensitive(true);
        Ok(self.edit(|s| {
            s.headers.insert(AUTHORIZATION, value);
        }))
    }

    #[must_use]
    pub fn timeout(&self, timeout: Duration) -> Self {
        self.edit(|s| s.timeout = timeout.max(Duration::from_millis(1)))
    }

    /// Try again up to `times` more when the request failed in a way that may pass:
    /// no connection, a timeout, a 429 or a 5xx. Only requests that can be sent
    /// twice (GET, HEAD, PUT, DELETE, OPTIONS) are; see [`Client::retry_always`].
    #[must_use]
    pub fn retry(&self, times: u32) -> Self {
        self.edit(|s| s.retries = times)
    }

    /// The first wait before a retry; it doubles each time. A `Retry-After` of
    /// seconds is honoured instead, up to a minute.
    #[must_use]
    pub fn retry_delay(&self, delay: Duration) -> Self {
        self.edit(|s| s.retry_delay = delay)
    }

    /// Retry a POST or a PATCH as well. Only when repeating it is harmless: a
    /// charge that timed out may have gone through.
    #[must_use]
    pub fn retry_always(&self) -> Self {
        self.edit(|s| s.retry_always = true)
    }

    /// For a URL somebody else supplied: refuse any host with an address that is
    /// this machine, a private network or otherwise not on the public internet,
    /// and connect to the very address that was checked.
    #[must_use]
    pub fn public_only(&self) -> Self {
        self.edit(|s| s.public_only = true)
    }

    /// A redirect is an error instead of being followed.
    #[must_use]
    pub fn no_redirects(&self) -> Self {
        self.edit(|s| s.follow = false)
    }

    /// Keeps the cookies sites set, and sends them back, as a browser does. Every
    /// client given the same jar shares them.
    #[must_use]
    pub fn with_cookies(&self, jar: &CookieJar) -> Self {
        let jar = jar.clone();
        self.edit(|s| s.cookies = Some(jar))
    }

    /// Sends requests through an HTTP proxy: `http://host:port`, or with a user
    /// and password, percent-encoded, as `http://user:password@host:port`. HTTPS
    /// goes through a `CONNECT` tunnel; the proxy cannot read it.
    pub fn proxy(&self, url: &str) -> Result<Self> {
        let proxy = proxy::Proxy::parse(url).map_err(Error::internal)?;
        Ok(self.edit(|s| s.proxy = Some(proxy)))
    }

    /// Hosts reached without the proxy: a name, `.example.com` for it and all
    /// under it, or `*` for every host.
    #[must_use]
    pub fn no_proxy(&self, hosts: &[&str]) -> Self {
        let hosts = hosts
            .iter()
            .map(|h| h.trim().to_ascii_lowercase())
            .filter(|h| !h.is_empty())
            .collect();
        self.edit(|s| s.no_proxy = hosts)
    }

    /// Shows a client certificate to every HTTPS site: a chain of PEM certificates,
    /// the client's first, and its PEM private key. For a service that knows its
    /// callers by their certificates (mutual TLS).
    pub fn identity(&self, certificates: &[u8], key: &[u8]) -> Result<Self> {
        let tls = wire::tls_with_identity(certificates, key).map_err(Error::internal)?;
        Ok(self.edit(|s| s.tls = Some(tls)))
    }

    /// The most of an answer that is read, in bytes.
    #[must_use]
    pub fn max_body(&self, bytes: usize) -> Self {
        self.edit(|s| s.max_body = bytes)
    }

    pub fn get(&self, url: &str) -> Pending {
        self.request(Method::GET, url)
    }

    pub fn head(&self, url: &str) -> Pending {
        self.request(Method::HEAD, url)
    }

    pub fn post(&self, url: &str) -> Pending {
        self.request(Method::POST, url)
    }

    pub fn put(&self, url: &str) -> Pending {
        self.request(Method::PUT, url)
    }

    pub fn patch(&self, url: &str) -> Pending {
        self.request(Method::PATCH, url)
    }

    pub fn delete(&self, url: &str) -> Pending {
        self.request(Method::DELETE, url)
    }

    pub fn request(&self, method: Method, url: &str) -> Pending {
        Pending {
            client: self.clone(),
            method,
            url: url.to_owned(),
            query: Vec::new(),
            headers: HeaderMap::new(),
            body: Bytes::new(),
            content_type: None,
            failed: None,
        }
    }

    async fn run(&self, request: Prepared, save_to: Option<&Path>) -> Result<Response> {
        let host = wire::host_of(&request.uri);
        let label = format!("{} {host}", request.method);
        let mut attempt = 0;
        loop {
            let started = Instant::now();
            let outcome =
                match tokio::time::timeout(self.settings.timeout, self.follow(request.clone_parts(), save_to)).await {
                    Ok(outcome) => outcome,
                    Err(_) => Err(Failure::Network(format!(
                        "{host} did not answer within {} seconds",
                        self.settings.timeout.as_secs_f64()
                    ))),
                };
            if let Some(hooks) = &self.hooks {
                let sent = ClientSent {
                    method: request.method.to_string(),
                    host: host.clone(),
                    status: outcome.as_ref().ok().map(|r| r.status().as_u16()),
                    milliseconds: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
                    attempt: attempt + 1,
                };
                if let Err(e) = hooks.fire(HTTP_SENT, &RequestContext::new(), &sent).await {
                    tracing::warn!("a listener of {} failed: {e}", HTTP_SENT.name());
                }
            }
            let retryable = match &outcome {
                Err(Failure::Network(_)) => true,
                Err(Failure::Refused(_)) => false,
                Ok(response) => response.status().as_u16() == 429 || response.server_error(),
            };
            let may = self.settings.retry_always
                || matches!(
                    request.method,
                    Method::GET | Method::HEAD | Method::PUT | Method::DELETE | Method::OPTIONS
                );
            if !retryable || attempt >= self.settings.retries || !may {
                return outcome.map_err(|failure| match failure {
                    Failure::Refused(why) | Failure::Network(why) => Error::internal(format!("{label}: {why}")),
                });
            }
            let wait = outcome
                .as_ref()
                .ok()
                .and_then(|r| r.header("retry-after"))
                .and_then(|seconds| seconds.trim().parse::<u64>().ok())
                .map_or_else(
                    || self.settings.retry_delay * 2u32.saturating_pow(attempt),
                    Duration::from_secs,
                )
                .min(MAX_RETRY_WAIT);
            tokio::time::sleep(wait).await;
            attempt += 1;
        }
    }

    /// One try, with redirects.
    async fn follow(&self, mut request: Prepared, save_to: Option<&Path>) -> std::result::Result<Response, Failure> {
        let settings = &self.settings;
        // What the caller put in the request, kept apart from what the jar adds.
        let mut own_cookie = request.headers.remove(COOKIE);
        for hop in 0.. {
            let mut sent = request.clone_parts();
            let from_jar = settings.cookies.as_ref().and_then(|jar| jar.header_for(&request.uri));
            match (&own_cookie, from_jar) {
                (Some(own), Some(jar)) => {
                    let both = format!("{}; {}", own.to_str().unwrap_or(""), jar.to_str().unwrap_or(""));
                    if let Ok(mut value) = HeaderValue::from_str(&both) {
                        value.set_sensitive(true);
                        sent.headers.insert(COOKIE, value);
                    }
                }
                (Some(own), None) => {
                    sent.headers.insert(COOKIE, own.clone());
                }
                (None, Some(jar)) => {
                    sent.headers.insert(COOKIE, jar);
                }
                (None, None) => {}
            }
            let response = match &self.fake {
                Some(fake) => {
                    let response = fake.respond(&sent)?;
                    match save_to.filter(|_| response.successful()) {
                        Some(path) => {
                            if response.bytes().len() > settings.max_body {
                                return Err(Failure::Refused(format!(
                                    "{} sent more than {} bytes",
                                    response.host(),
                                    settings.max_body
                                )));
                            }
                            let mut file = wire::Partial::create(path).await?;
                            file.write(response.bytes()).await?;
                            file.finish().await?;
                            response.without_body()
                        }
                        None => response,
                    }
                }
                None => {
                    let wire = wire::Wire {
                        public_only: settings.public_only,
                        max_body: settings.max_body,
                        proxy: settings.proxy.as_ref(),
                        no_proxy: &settings.no_proxy,
                        tls: settings.tls.as_ref(),
                        save_to,
                    };
                    wire::exchange(&sent, &wire).await?
                }
            };
            if let Some(jar) = &settings.cookies {
                jar.store(&request.uri, response.headers());
            }
            let status = response.status().as_u16();
            let location = response.header("location").map(str::to_owned);
            let Some(location) = location.filter(|_| matches!(status, 301 | 302 | 303 | 307 | 308)) else {
                return Ok(response);
            };
            if !self.settings.follow {
                return Err(Failure::Refused("this request does not follow redirects".to_owned()));
            }
            if hop >= MAX_REDIRECTS {
                return Err(Failure::Refused(format!("more than {MAX_REDIRECTS} redirects")));
            }
            let next = resolve_location(&request.uri, &location)?;
            let same_origin = origin(&next) == origin(&request.uri);
            if matches!(status, 301..=303) && request.method != Method::HEAD {
                // As browsers do: what was posted is not sent again.
                request.method = Method::GET;
                request.body = Bytes::new();
                request.headers.remove(CONTENT_TYPE);
                request.headers.remove(CONTENT_LENGTH);
            }
            if !same_origin {
                if !request.body.is_empty() {
                    return Err(Failure::Refused(
                        "the redirect would send the body to another origin".to_owned(),
                    ));
                }
                // Credentials go in headers with names of the caller's choosing; only
                // what is about content is taken along. The jar's cookies are
                // chosen again for the new address.
                request.headers.retain(|name, _| PORTABLE.contains(name));
                own_cookie = None;
            }
            request.uri = next;
        }
        unreachable!("the loop ends by returning")
    }
}

impl Prepared {
    fn clone_parts(&self) -> Self {
        Self {
            method: self.method.clone(),
            uri: self.uri.clone(),
            headers: self.headers.clone(),
            body: self.body.clone(),
        }
    }
}

/// A request being put together. Nothing is sent until [`Pending::send`].
#[must_use = "a request is sent by send().await"]
pub struct Pending {
    client: Client,
    method: Method,
    url: String,
    query: Vec<(String, String)>,
    headers: HeaderMap,
    body: Bytes,
    content_type: Option<HeaderValue>,
    failed: Option<Error>,
}

impl Pending {
    /// Added to the URL, encoded.
    pub fn query<K: AsRef<str>, V: AsRef<str>>(mut self, pairs: &[(K, V)]) -> Self {
        self.query.extend(
            pairs
                .iter()
                .map(|(k, v)| (k.as_ref().to_owned(), v.as_ref().to_owned())),
        );
        self
    }

    /// For this request only.
    pub fn header(mut self, name: &str, value: &str) -> Self {
        match parse_header(name, value) {
            Ok((name, value)) => {
                self.headers.insert(name, value);
            }
            Err(e) => self.failed = self.failed.or(Some(e)),
        }
        self
    }

    /// The body as JSON.
    pub fn json(mut self, value: &impl Serialize) -> Self {
        match serde_json::to_vec(value) {
            Ok(body) => {
                self.body = Bytes::from(body);
                self.content_type = Some(HeaderValue::from_static("application/json"));
            }
            Err(e) => {
                self.failed = self
                    .failed
                    .or(Some(Error::internal(format!("the body cannot be JSON: {e}"))))
            }
        }
        self
    }

    /// The body as a form.
    pub fn form<K: AsRef<str>, V: AsRef<str>>(mut self, pairs: &[(K, V)]) -> Self {
        let mut encoded = form_urlencoded::Serializer::new(String::new());
        for (key, value) in pairs {
            encoded.append_pair(key.as_ref(), value.as_ref());
        }
        self.body = Bytes::from(encoded.finish());
        self.content_type = Some(HeaderValue::from_static("application/x-www-form-urlencoded"));
        self
    }

    /// The body as it is, with the content type if it has one.
    pub fn body(mut self, body: impl Into<Bytes>, content_type: Option<&'static str>) -> Self {
        self.body = body.into();
        self.content_type = content_type.map(HeaderValue::from_static);
        self
    }

    /// The body as `multipart/form-data`: fields and files.
    pub fn multipart(mut self, form: Multipart) -> Self {
        match form.encode() {
            Ok((content_type, body)) => match HeaderValue::from_str(&content_type) {
                Ok(value) => {
                    self.body = body;
                    self.content_type = Some(value);
                }
                Err(e) => self.failed = self.failed.or(Some(Error::internal(e))),
            },
            Err(e) => self.failed = self.failed.or(Some(e)),
        }
        self
    }

    pub async fn send(self) -> Result<Response> {
        self.go(None).await
    }

    /// Sends it and writes a successful answer's body to a file as it arrives,
    /// instead of keeping it in memory: for a download. The file is written
    /// beside `path` and put in place only when it is whole, so an answer cut
    /// short leaves what was there. The answer that comes back has no body; one
    /// that is not a success keeps its body, and the file is not touched. The
    /// client's `max_body` still applies: raise it for a large file.
    pub async fn save_to(self, path: impl AsRef<Path>) -> Result<Response> {
        self.go(Some(path.as_ref())).await
    }

    async fn go(self, save_to: Option<&Path>) -> Result<Response> {
        if let Some(e) = self.failed {
            return Err(e);
        }
        let settings = &self.client.settings;
        let uri = target(&self.url, settings.base.as_deref(), &self.query)
            .map_err(|why| Error::internal(format!("{} request: {why}", self.method)))?;
        let mut headers = settings.headers.clone();
        if let Some(content_type) = self.content_type {
            headers.insert(CONTENT_TYPE, content_type);
        }
        headers.extend(self.headers);
        let request = Prepared {
            method: self.method,
            uri,
            headers,
            body: self.body,
        };
        self.client.run(request, save_to).await
    }
}

fn parse_header(name: &str, value: &str) -> Result<(HeaderName, HeaderValue)> {
    let name = HeaderName::from_bytes(name.as_bytes())
        .map_err(|_| Error::internal(format!("\"{name}\" is not a header name")))?;
    let value = HeaderValue::from_str(value)
        .map_err(|_| Error::internal(format!("the value of header {name} cannot be sent")))?;
    Ok((name, value))
}

/// The address a request goes to. The message never holds the URL, which may
/// carry a key in its query.
fn target(url: &str, base: Option<&str>, query: &[(String, String)]) -> std::result::Result<Uri, String> {
    let lower = url.to_ascii_lowercase();
    let absolute = lower.starts_with("http://") || lower.starts_with("https://");
    let mut joined = match (absolute, base) {
        (false, Some(base)) => format!("{base}/{}", url.trim_start_matches('/')),
        _ => url.to_owned(),
    };
    // A fragment is for the browser; it is never sent.
    if let Some(at) = joined.find('#') {
        joined.truncate(at);
    }
    if !query.is_empty() {
        let mut pairs = form_urlencoded::Serializer::new(String::new());
        for (k, v) in query {
            pairs.append_pair(k, v);
        }
        joined.push(if joined.contains('?') { '&' } else { '?' });
        joined.push_str(&pairs.finish());
    }
    checked(&joined)
}

fn checked(url: &str) -> std::result::Result<Uri, String> {
    let uri: Uri = url.parse().map_err(|_| "the URL is not valid".to_owned())?;
    if !matches!(uri.scheme_str(), Some("http" | "https")) || uri.host().is_none_or(str::is_empty) {
        return Err("the URL must be absolute, with http or https".to_owned());
    }
    // Which host a URL names is where parsers disagree: http://a.example\@127.0.0.1/.
    // Credentials go in a header.
    if uri.authority().is_some_and(|a| a.as_str().contains('@')) {
        return Err("the URL has a user in it: put credentials in a header".to_owned());
    }
    Ok(uri)
}

fn resolve_location(base: &Uri, location: &str) -> std::result::Result<Uri, Failure> {
    let location = location.trim();
    let scheme = base.scheme_str().unwrap_or("http");
    let authority = base.authority().map_or("", |a| a.as_str());
    // Anything that begins with a scheme is absolute, and is refused unless it is http(s).
    let has_scheme = location.split(['/', '?']).next().is_some_and(|first| {
        first.split_once(':').is_some_and(|(scheme, _)| {
            scheme.starts_with(|c: char| c.is_ascii_alphabetic())
                && scheme
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
        })
    });
    let url = if has_scheme {
        location.to_owned()
    } else if location.starts_with("//") {
        format!("{scheme}:{location}")
    } else if location.starts_with('/') {
        format!("{scheme}://{authority}{location}")
    } else if location.starts_with('?') {
        format!("{scheme}://{authority}{}{location}", base.path())
    } else {
        let directory = base.path().rsplit_once('/').map_or("", |(dir, _)| dir);
        format!("{scheme}://{authority}{directory}/{location}")
    };
    let url = url.split('#').next().unwrap_or_default();
    checked(url).map_err(|why| Failure::Refused(format!("the redirect is to a URL that is refused: {why}")))
}

fn origin(uri: &Uri) -> (String, String, u16) {
    let scheme = uri.scheme_str().unwrap_or("http").to_owned();
    let port = uri.port_u16().unwrap_or(if scheme == "https" { 443 } else { 80 });
    (scheme, wire::host_of(uri).to_ascii_lowercase(), port)
}

#[cfg(test)]
mod tests;
