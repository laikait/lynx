//! The API description, built once at boot from the routes that have an operation.

use http::StatusCode;
use lynx_core::{Config, Error, Result};
use lynx_http::header::{CACHE_CONTROL, CONTENT_TYPE, ETAG, HeaderValue, IF_NONE_MATCH};
use lynx_http::{Request, Response};
use lynx_openapi::{Described, Settings};
use lynx_routing::Route;
use sha2::{Digest, Sha256};

/// The OpenAPI document of the application: the same bytes for the same routes.
pub struct ApiDescription {
    json: String,
    etag: String,
}

impl ApiDescription {
    pub(crate) fn build<H>(config: &Config, base_path: &str, routes: &[Route<H>]) -> Result<Self> {
        let named = |key: &str| config.str(key).filter(|v| !v.is_empty()).map(str::to_owned);
        let server = match named("app.url") {
            Some(url) => Some(format!("{}{base_path}", url.trim_end_matches('/'))),
            None => (!base_path.is_empty()).then(|| base_path.to_owned()),
        };
        let settings = Settings {
            title: named("openapi.title")
                .or_else(|| named("app.name"))
                .unwrap_or_else(|| "API".to_owned()),
            version: named("openapi.version").unwrap_or_else(|| "1.0.0".to_owned()),
            description: named("openapi.description").unwrap_or_default(),
            server,
        };
        let described: Vec<Described> = routes
            .iter()
            .filter_map(|route| {
                Some(Described {
                    method: route.method,
                    path: route.path.clone(),
                    name: route.name.clone(),
                    module: route.module,
                    guarded: route.auth,
                    capable: !route.can.is_empty(),
                    limited: route.rate_limit.is_some(),
                    constraints: route.constraints(),
                    operation: route.openapi.clone()?,
                })
            })
            .collect();
        let document = lynx_openapi::build(&settings, &described)?;
        let json = serde_json::to_string_pretty(&document).map_err(Error::internal)?;
        let digest = Sha256::digest(json.as_bytes());
        let etag = format!(
            "\"{}\"",
            digest.iter().take(16).map(|b| format!("{b:02x}")).collect::<String>()
        );
        Ok(Self { json, etag })
    }

    /// The document as text.
    pub fn json(&self) -> &str {
        &self.json
    }

    /// The document as an answer, or a 304 for a request that already has it.
    pub fn respond(&self, request: &Request) -> Response {
        let fresh = request
            .headers
            .get_all(IF_NONE_MATCH)
            .iter()
            .filter_map(|v| v.to_str().ok())
            .flat_map(|v| v.split(','))
            .map(str::trim)
            .any(|v| v == "*" || v.strip_prefix("W/").unwrap_or(v) == self.etag);
        let mut response = if fresh {
            Response::new(StatusCode::NOT_MODIFIED, bytes::Bytes::new())
        } else {
            Response::new(StatusCode::OK, self.json.clone())
        };
        if let Ok(etag) = HeaderValue::from_str(&self.etag) {
            response.headers.insert(ETAG, etag);
        }
        // Who may read it was decided by the route's own guards; a cache must not hand it on.
        response.headers.insert(
            CACHE_CONTROL,
            HeaderValue::from_static("private, max-age=0, must-revalidate"),
        );
        if !fresh {
            response
                .headers
                .insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        }
        response
    }
}
