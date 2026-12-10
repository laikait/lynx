//! A stand-in for the network, so that code that calls another service can be
//! tested without one.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, PoisonError};

use bytes::Bytes;
use http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode};
use serde::Serialize;

use crate::{Failure, Prepared, Response};

/// What a [`Fake`] answers.
#[derive(Debug, Clone)]
pub struct Reply {
    status: StatusCode,
    headers: HeaderMap,
    body: Bytes,
}

impl Reply {
    /// # Panics
    /// On a status that is not a number from 100 to 999.
    pub fn new(status: u16) -> Self {
        Self {
            status: StatusCode::from_u16(status).expect("a reply needs a real status"),
            headers: HeaderMap::new(),
            body: Bytes::new(),
        }
    }

    pub fn body(mut self, body: impl Into<Bytes>) -> Self {
        self.body = body.into();
        self
    }

    /// # Panics
    /// If the value cannot be turned into JSON.
    pub fn json(mut self, value: &impl Serialize) -> Self {
        self.body = Bytes::from(serde_json::to_vec(value).expect("a reply needs a body that is JSON"));
        self.header("content-type", "application/json")
    }

    /// # Panics
    /// On a name or value that cannot be in a header.
    pub fn header(mut self, name: &str, value: &str) -> Self {
        self.headers.insert(
            HeaderName::from_bytes(name.as_bytes()).expect("a header name"),
            HeaderValue::from_str(value).expect("a header value"),
        );
        self
    }
}

/// What was sent to a [`Fake`].
#[derive(Debug, Clone)]
pub struct Recorded {
    pub method: Method,
    pub url: String,
    pub headers: HeaderMap,
    pub body: Bytes,
}

impl Recorded {
    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }

    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name)?.to_str().ok()
    }
}

struct Route {
    method: Option<Method>,
    prefix: String,
    replies: VecDeque<Reply>,
}

#[derive(Default)]
struct State {
    routes: Vec<Route>,
    sent: Vec<Recorded>,
}

/// Answers requests from a list instead of the network, and remembers them.
///
/// A route is a URL prefix, optionally after a method: `"POST https://api.example.com/charges"`.
/// The replies of a route are given in turn, and the last one goes on being
/// given. A request no route matches fails, so that a test finds out about a
/// call it did not expect.
#[derive(Clone, Default)]
pub struct Fake {
    state: Arc<Mutex<State>>,
}

impl Fake {
    pub fn new() -> Self {
        Self::default()
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    #[must_use]
    pub fn reply(self, route: &str, reply: Reply) -> Self {
        let (method, prefix) = match route.split_once(' ') {
            Some((m, rest)) if m.bytes().all(|b| b.is_ascii_uppercase()) => {
                (Method::from_bytes(m.as_bytes()).ok(), rest)
            }
            _ => (None, route),
        };
        {
            let mut state = self.state();
            match state
                .routes
                .iter_mut()
                .find(|r| r.method == method && r.prefix == prefix)
            {
                Some(existing) => existing.replies.push_back(reply),
                None => state.routes.push(Route {
                    method,
                    prefix: prefix.to_owned(),
                    replies: VecDeque::from([reply]),
                }),
            }
        }
        self
    }

    /// [`Fake::reply`] for a route that already has replies: they are dropped, and
    /// this is the only one, given from now on. For a test whose answer to the next
    /// request depends on what an earlier one said.
    #[must_use]
    pub fn replace(self, route: &str, reply: Reply) -> Self {
        let (method, prefix) = match route.split_once(' ') {
            Some((m, rest)) if m.bytes().all(|b| b.is_ascii_uppercase()) => {
                (Method::from_bytes(m.as_bytes()).ok(), rest)
            }
            _ => (None, route),
        };
        self.state()
            .routes
            .retain(|r| !(r.method == method && r.prefix == prefix));
        self.reply(route, reply)
    }

    /// Every request made so far, oldest first.
    pub fn requests(&self) -> Vec<Recorded> {
        self.state().sent.clone()
    }

    pub(crate) fn respond(&self, request: &Prepared) -> Result<Response, Failure> {
        let url = request.uri.to_string();
        let mut state = self.state();
        state.sent.push(Recorded {
            method: request.method.clone(),
            url: url.clone(),
            headers: request.headers.clone(),
            body: request.body.clone(),
        });
        let route = state
            .routes
            .iter_mut()
            .find(|r| r.method.as_ref().is_none_or(|m| *m == request.method) && url.starts_with(&r.prefix));
        let Some(route) = route else {
            return Err(Failure::Refused(format!(
                "no fake reply is set for {} {}",
                request.method,
                crate::wire::host_of(&request.uri)
            )));
        };
        let reply = match route.replies.len() {
            0 => unreachable!("a route is made with a reply"),
            1 => route.replies[0].clone(),
            _ => route.replies.pop_front().expect("more than one"),
        };
        Ok(Response::new(
            reply.status,
            reply.headers,
            reply.body,
            crate::wire::host_of(&request.uri),
        ))
    }
}
