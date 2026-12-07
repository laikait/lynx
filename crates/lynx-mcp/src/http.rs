//! MCP over HTTP: one JSON-RPC message per `POST`, stateless, bearer tokens only.

use http::StatusCode;
use lynx_auth::Auth;
use lynx_http::header::{ACCEPT, ALLOW, AUTHORIZATION, CONTENT_TYPE, HOST, HeaderValue, ORIGIN, WWW_AUTHENTICATE};
use lynx_http::{Request, Response};

use crate::server::{LARGEST_MESSAGE, PROTOCOL_VERSIONS, REFUSED_REQUEST, Server, Session, refusal};

const VERSION_HEADER: &str = "mcp-protocol-version";

fn refuse(status: StatusCode, message: &str) -> Response {
    let mut response = Response::new(status, refusal(REFUSED_REQUEST, message));
    response
        .headers
        .insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    response
}

fn header(request: &Request, name: impl lynx_http::header::AsHeaderName) -> Option<&str> {
    request.headers.get(name).and_then(|v| v.to_str().ok())
}

// A browser on another site (or a rebound DNS name) sends an `Origin` that is not ours.
fn same_origin(server: &Server, request: &Request) -> bool {
    let Some(origin) = header(request, ORIGIN) else {
        return true;
    };
    let origin = origin.trim().to_ascii_lowercase();
    match &server.settings().origin {
        Some(ours) => origin == *ours,
        None => {
            let host = header(request, HOST).unwrap_or_default().to_ascii_lowercase();
            !host.is_empty() && origin.split_once("://").is_some_and(|(_, authority)| authority == host)
        }
    }
}

/// Answers `POST mcp.path`. The route is declared without the CSRF check, so a
/// session cookie identifies nobody: only a bearer token does.
pub async fn serve_http(server: &Server, auth: &Auth, request: Request) -> Response {
    if !server.settings().enabled || !server.settings().http {
        return Response::new(StatusCode::NOT_FOUND, "404 Not Found");
    }
    if request.method != http::Method::POST {
        let mut response = refuse(StatusCode::METHOD_NOT_ALLOWED, "Only POST is served.");
        response.headers.insert(ALLOW, HeaderValue::from_static("POST"));
        return response;
    }
    if !same_origin(server, &request) {
        return refuse(StatusCode::FORBIDDEN, "Another site may not call this server.");
    }
    if let Some(accept) = header(&request, ACCEPT) {
        let accept = accept.to_ascii_lowercase();
        if !["application/json", "application/*", "*/*"]
            .iter()
            .any(|t| accept.contains(t))
        {
            return refuse(StatusCode::NOT_ACCEPTABLE, "The answer is application/json.");
        }
    }
    let json = header(&request, CONTENT_TYPE).is_some_and(|t| {
        t.split(';')
            .next()
            .unwrap_or_default()
            .trim()
            .eq_ignore_ascii_case("application/json")
    });
    if !json {
        return refuse(StatusCode::UNSUPPORTED_MEDIA_TYPE, "The body must be application/json.");
    }
    if let Some(version) = header(&request, VERSION_HEADER)
        && !PROTOCOL_VERSIONS.contains(&version)
    {
        return refuse(StatusCode::BAD_REQUEST, "This protocol version is not supported.");
    }
    if request.body.len() > LARGEST_MESSAGE {
        return refuse(StatusCode::BAD_REQUEST, "The message is too large.");
    }
    let identity = match auth.identity(&request.ctx).await {
        Ok(identity) => identity,
        Err(error) => {
            tracing::error!(%error, "MCP could not tell who is calling");
            return refuse(StatusCode::INTERNAL_SERVER_ERROR, "The server failed.");
        }
    };
    // A token that was sent and refused is never taken for a guest.
    let sent_token = request.headers.contains_key(AUTHORIZATION);
    if identity.is_guest() && (sent_token || !server.settings().allow_guests) {
        let mut response = refuse(StatusCode::UNAUTHORIZED, "A bearer token is needed.");
        response
            .headers
            .insert(WWW_AUTHENTICATE, HeaderValue::from_static("Bearer realm=\"mcp\""));
        return response;
    }
    let Ok(message) = std::str::from_utf8(&request.body) else {
        return refuse(StatusCode::BAD_REQUEST, "The message is not UTF-8.");
    };
    let session = Session {
        identity,
        transport: "http",
        ctx: request.ctx.clone(),
    };
    match server.handle(message, &session).await {
        Some(answer) => {
            let mut response = Response::new(StatusCode::OK, answer);
            response
                .headers
                .insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
            response
        }
        None => Response::new(StatusCode::ACCEPTED, ""),
    }
}
