use std::net::IpAddr;

use bytes::Bytes;
use http::header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE, HeaderName, HeaderValue, LOCATION, SET_COOKIE};
use http::{HeaderMap, Method, StatusCode};
use lynx_core::{Cipher, Error, RequestContext, Result};
use lynx_schema::Schema;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::stream::{BodyStream, RequestStream};
use crate::upload::{self, Part};
use crate::{Cookie, Cookies, UploadedFile};

/// The token of an `Authorization: Bearer` header. The pipeline puts it in the
/// request context. No `Debug`: it is a credential.
pub struct Bearer(String);

impl Bearer {
    pub(crate) fn parse(headers: &HeaderMap) -> Option<Self> {
        let value = headers.get(AUTHORIZATION)?.to_str().ok()?;
        let (scheme, token) = value.split_once(' ')?;
        let token = token.trim();
        // The scheme is not case sensitive.
        (scheme.eq_ignore_ascii_case("bearer") && !token.is_empty()).then(|| Self(token.to_owned()))
    }

    pub fn token(&self) -> &str {
        &self.0
    }
}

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
    pub(crate) stream: Option<RequestStream>,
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
            stream: None,
        })
    }

    /// The body, to read a piece at a time, on a route that asked for it with
    /// `stream_body`. `None` on any other route (its body is `request.body`),
    /// and the second time. On such a route `body` is empty, so no form field,
    /// JSON or upload is read from it, and a CSRF token has to come in a header.
    pub fn take_stream(&mut self) -> Option<RequestStream> {
        self.stream.take()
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

    /// The first value of that name in the query string.
    pub fn query_value(&self, name: &str) -> Option<String> {
        form_urlencoded::parse(self.query.as_deref()?.as_bytes())
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.into_owned())
    }

    /// The page asked for with `?page=`. Anything that is not a page number is
    /// the first page.
    pub fn page_number(&self) -> u64 {
        let asked = self.query_value("page").and_then(|p| p.parse().ok());
        asked.filter(|page| *page > 0).unwrap_or(1)
    }

    // The media type of the body, without parameters, in lower case.
    fn media_type(&self) -> Option<String> {
        let kind = self.headers.get(CONTENT_TYPE)?.to_str().ok()?;
        Some(kind.split(';').next().unwrap_or(kind).trim().to_ascii_lowercase())
    }

    fn is_form(&self) -> bool {
        self.media_type()
            .is_some_and(|kind| kind == "application/x-www-form-urlencoded")
    }

    fn is_json(&self) -> bool {
        self.media_type().is_some_and(|kind| {
            kind == "application/json" || kind.starts_with("application/") && kind.ends_with("+json")
        })
    }

    fn is_multipart(&self) -> bool {
        self.media_type().is_some_and(|kind| kind == "multipart/form-data")
    }

    // A body that is not what it says is a 400.
    fn parts(&self) -> Result<Vec<Part>> {
        let kind = self.headers.get(CONTENT_TYPE).and_then(|v| v.to_str().ok());
        upload::parse(kind.unwrap_or_default(), &self.body)
    }

    // The text fields of a multipart body, in order.
    fn multipart_fields(&self) -> Result<Vec<(String, String)>> {
        let fields = self.parts()?.into_iter().filter_map(|part| match part {
            Part::Text(name, value) => Some((name, String::from_utf8_lossy(&value).into_owned())),
            Part::File(..) => None,
        });
        Ok(fields.collect())
    }

    /// The first file chosen in the field of that name, in a
    /// `multipart/form-data` body.
    pub fn file(&self, name: &str) -> Result<Option<UploadedFile>> {
        Ok(self.files(name)?.into_iter().next())
    }

    /// Every file of a field, as `<input type="file" multiple>` sends them. A
    /// field named `name[]` is the same one. A field with no file chosen has
    /// none, and so has a body that is not multipart.
    pub fn files(&self, name: &str) -> Result<Vec<UploadedFile>> {
        if !self.is_multipart() {
            return Ok(Vec::new());
        }
        let files = self.parts()?.into_iter().filter_map(|part| match part {
            Part::File(field, file) => (field.strip_suffix("[]").unwrap_or(&field) == name).then_some(file),
            Part::Text(..) => None,
        });
        Ok(files.collect())
    }

    /// A field of a submitted form: the first of that name in an
    /// `application/x-www-form-urlencoded` or `multipart/form-data` body. The
    /// query string is not looked at.
    pub fn input(&self, name: &str) -> Option<String> {
        if self.is_multipart() {
            let fields = self.multipart_fields().ok()?;
            return fields.into_iter().find(|(key, _)| key == name).map(|(_, value)| value);
        }
        if !self.is_form() {
            return None;
        }
        form_urlencoded::parse(&self.body)
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.into_owned())
    }

    /// The body, form or JSON, as data for `schema`, not yet validated. No body
    /// is an empty object, and a body of another kind is a 415. Files are not
    /// part of it: see [`Request::file`].
    pub fn data(&self, schema: &Schema) -> Result<Value> {
        if !self.body.is_empty() && self.is_json() {
            return serde_json::from_slice(&self.body).map_err(|_| Error::http(400, "The body is not valid JSON."));
        }
        if !self.body.is_empty() && self.is_multipart() {
            return Ok(schema.form(&self.multipart_fields()?));
        }
        if !self.body.is_empty() && !self.is_form() {
            return Err(Error::http(415, "Send a form or JSON."));
        }
        let pairs: Vec<(String, String)> = form_urlencoded::parse(&self.body).into_owned().collect();
        Ok(schema.form(&pairs))
    }

    /// The body, checked against `schema`. [`Error::Invalid`] says what is
    /// wrong with it; left to `?`, that is a 400.
    pub fn read<T: DeserializeOwned>(&self, schema: &Schema) -> Result<T> {
        schema.deserialize(&self.data(schema)?)
    }

    pub fn cookie(&self, name: &str) -> Option<String> {
        Cookies::parse(&self.headers).get(name).map(str::to_owned)
    }

    /// A cookie made by [`Cookie::encrypted`], decrypted: see [`Cookies::decrypted`].
    pub fn decrypted_cookie(&self, cipher: &(impl Cipher + ?Sized), name: &str) -> Option<String> {
        Cookies::parse(&self.headers).decrypted(cipher, name)
    }

    pub fn wants_json(&self) -> bool {
        self.headers
            .get(ACCEPT)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.contains("json"))
    }
}

pub(crate) struct Streamed {
    pub(crate) length: u64,
    pub(crate) source: std::sync::Mutex<Box<dyn BodyStream>>,
}

pub struct Response {
    pub status: StatusCode,
    pub headers: HeaderMap,
    pub body: Bytes,
    // In a mutex only so that a response is `Sync`, as a held `&Response` has to be.
    // Boxed so that a response stays small: it is often an `Err`.
    pub(crate) stream: Option<Box<Streamed>>,
}

impl Response {
    pub fn new(status: StatusCode, body: impl Into<Bytes>) -> Self {
        Self {
            status,
            headers: HeaderMap::new(),
            body: body.into(),
            stream: None,
        }
    }

    /// A body of `length` bytes sent as `stream` gives them, never all held
    /// at once: a file, say. `Content-Length` is `length`, and a stream that
    /// ends short or runs long breaks the connection. A route that is
    /// `idempotent` must not return one: its answer cannot be kept.
    pub fn streamed(status: StatusCode, length: u64, stream: Box<dyn BodyStream>) -> Self {
        let mut response = Self::new(status, Bytes::new());
        response.stream = Some(Box::new(Streamed {
            length,
            source: std::sync::Mutex::new(stream),
        }));
        response
    }

    /// The length of the body a streamed response will send.
    pub fn is_streamed(&self) -> bool {
        self.stream.is_some()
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
