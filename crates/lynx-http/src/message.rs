use std::net::IpAddr;

use bytes::Bytes;
use http::header::{ACCEPT, CONTENT_TYPE, HeaderName, HeaderValue, LOCATION, SET_COOKIE};
use http::{HeaderMap, Method, StatusCode};
use lynx_core::{Error, RequestContext, Result};
use serde::Serialize;

use crate::{Cookie, Cookies};

/// One request, owned by whoever is handling it. Nothing here is shared with
/// other requests.
pub struct Request {
    pub method: Method,
    /// Percent-decoded.
    pub path: String,
    pub query: Option<String>,
    pub headers: HeaderMap,
    pub body: Bytes,
    /// The other end of the connection: a proxy, if there is one in front.
    /// `ctx.client_ip()` is who the request is from.
    pub peer: Option<IpAddr>,
    pub ctx: RequestContext,
    pub(crate) params: Vec<(String, String)>,
}

impl Request {
    /// For tests and the server: `target` is a path, optionally with a query.
    pub fn new(method: Method, target: &str) -> Result<Self> {
        let (path, query) = match target.split_once('?') {
            Some((path, query)) => (path, Some(query.to_owned())),
            None => (target, None),
        };
        let path = percent_encoding::percent_decode_str(path)
            .decode_utf8()
            .map_err(|_| Error::http(400, "Bad Request"))?
            .into_owned();
        Ok(Self {
            method,
            path,
            query,
            headers: HeaderMap::new(),
            body: Bytes::new(),
            peer: None,
            ctx: RequestContext::new(),
            params: Vec::new(),
        })
    }

    pub fn param(&self, name: &str) -> Option<&str> {
        self.params.iter().find(|(n, _)| n == name).map(|(_, v)| v.as_str())
    }

    /// A route parameter as a number. Anything else is a 404.
    pub fn param_int(&self, name: &str) -> Result<i64> {
        self.param(name)
            .and_then(|v| v.parse().ok())
            .ok_or_else(Error::not_found)
    }

    /// A field of a submitted form: the first of that name in an
    /// `application/x-www-form-urlencoded` body. The query string is not looked
    /// at, and multipart bodies are not read yet.
    pub fn input(&self, name: &str) -> Option<String> {
        let kind = self.headers.get(CONTENT_TYPE)?.to_str().ok()?;
        let kind = kind.split(';').next().unwrap_or(kind).trim();
        if !kind.eq_ignore_ascii_case("application/x-www-form-urlencoded") {
            return None;
        }
        form_urlencoded::parse(&self.body)
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.into_owned())
    }

    pub fn cookie(&self, name: &str) -> Option<String> {
        Cookies::parse(&self.headers).get(name).map(str::to_owned)
    }

    pub fn wants_json(&self) -> bool {
        self.headers
            .get(ACCEPT)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.contains("json"))
    }
}

pub struct Response {
    pub status: StatusCode,
    pub headers: HeaderMap,
    pub body: Bytes,
}

impl Response {
    pub fn new(status: StatusCode, body: impl Into<Bytes>) -> Self {
        Self {
            status,
            headers: HeaderMap::new(),
            body: body.into(),
        }
    }

    pub fn text(body: impl Into<Bytes>) -> Self {
        Self::new(StatusCode::OK, body).typed("text/plain; charset=utf-8")
    }

    pub fn html(body: impl Into<Bytes>) -> Self {
        Self::new(StatusCode::OK, body).typed("text/html; charset=utf-8")
    }

    pub fn json(value: &impl Serialize) -> Result<Self> {
        let body = serde_json::to_vec(value).map_err(Error::internal)?;
        Ok(Self::new(StatusCode::OK, body).typed("application/json"))
    }

    /// 303 See Other: the browser follows with a GET, whatever the request was.
    pub fn redirect(location: &str) -> Result<Self> {
        let location = HeaderValue::from_str(location).map_err(Error::internal)?;
        Ok(Self::new(StatusCode::SEE_OTHER, Bytes::new()).with_header(LOCATION, location))
    }

    /// Adds a cookie, keeping any already added.
    pub fn with_cookie(mut self, cookie: &Cookie) -> Result<Self> {
        let value = HeaderValue::from_str(&cookie.header()?).map_err(Error::internal)?;
        self.headers.append(SET_COOKIE, value);
        Ok(self)
    }

    pub fn with_status(mut self, status: StatusCode) -> Self {
        self.status = status;
        self
    }

    pub fn with_header(mut self, name: HeaderName, value: HeaderValue) -> Self {
        self.headers.insert(name, value);
        self
    }

    fn typed(self, content_type: &'static str) -> Self {
        self.with_header(CONTENT_TYPE, HeaderValue::from_static(content_type))
    }
}
