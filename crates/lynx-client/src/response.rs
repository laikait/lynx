use bytes::Bytes;
use http::{HeaderMap, HeaderName, StatusCode};
use lynx_core::{Error, Result};
use serde::de::DeserializeOwned;

/// What the other end answered.
#[derive(Debug, Clone)]
pub struct Response {
    status: StatusCode,
    headers: HeaderMap,
    body: Bytes,
    /// The host answered, for messages; never the path or the query.
    host: String,
}

impl Response {
    pub(crate) fn new(status: StatusCode, headers: HeaderMap, body: Bytes, host: String) -> Self {
        Self {
            status,
            headers,
            body,
            host,
        }
    }

    pub(crate) fn host(&self) -> &str {
        &self.host
    }

    pub(crate) fn without_body(self) -> Self {
        Self {
            body: Bytes::new(),
            ..self
        }
    }

    pub fn status(&self) -> StatusCode {
        self.status
    }

    pub fn headers(&self) -> &HeaderMap {
        &self.headers
    }

    /// The first header of this name, if it is text.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .get(HeaderName::from_bytes(name.as_bytes()).ok()?)?
            .to_str()
            .ok()
    }

    pub fn bytes(&self) -> &Bytes {
        &self.body
    }

    /// The body as text; what is not UTF-8 is replaced.
    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }

    pub fn json<T: DeserializeOwned>(&self) -> Result<T> {
        serde_json::from_slice(&self.body)
            .map_err(|e| Error::internal(format!("the answer of {} is not the JSON expected: {e}", self.host)))
    }

    /// One value of the JSON body, by a path like `data.items.0.id`. `None`
    /// when the body is not JSON or the path leads nowhere.
    pub fn json_at(&self, path: &str) -> Option<serde_json::Value> {
        let mut value: serde_json::Value = serde_json::from_slice(&self.body).ok()?;
        for part in path.split('.').filter(|p| !p.is_empty()) {
            value = match value {
                serde_json::Value::Array(mut items) => {
                    let index: usize = part.parse().ok()?;
                    (index < items.len()).then(|| items.swap_remove(index))?
                }
                serde_json::Value::Object(mut map) => map.remove(part)?,
                _ => return None,
            };
        }
        Some(value)
    }

    pub fn successful(&self) -> bool {
        self.status.is_success()
    }

    pub fn client_error(&self) -> bool {
        self.status.is_client_error()
    }

    pub fn server_error(&self) -> bool {
        self.status.is_server_error()
    }

    /// A 4xx or 5xx.
    pub fn failed(&self) -> bool {
        self.client_error() || self.server_error()
    }

    /// The response itself, or an error when it is a 4xx or 5xx. The error
    /// names the status and the host, and says nothing of the body, which may
    /// hold what you sent.
    pub fn error_for_status(self) -> Result<Self> {
        if self.failed() {
            return Err(Error::internal(format!("{} answered {}", self.host, self.status)));
        }
        Ok(self)
    }
}
