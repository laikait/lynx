//! Route declarations and matching, with LPHP's semantics. Knows nothing about HTTP types.

use std::collections::HashMap;
use std::time::Duration;

use lynx_core::{Error, Result};
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
use regex::Regex;
use unicode_normalization::UnicodeNormalization;

pub const METHODS: [&str; 7] = ["DELETE", "GET", "HEAD", "OPTIONS", "PATCH", "POST", "PUT"];

const SEGMENT: &AsciiSet = &NON_ALPHANUMERIC.remove(b'-').remove(b'_').remove(b'.').remove(b'~');

/// How often something may happen: so many times in a window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limit {
    pub attempts: u32,
    pub window: Duration,
}

impl Limit {
    /// Reads `"60/1m"`, `"5/15m"`, `"1000/h"`: attempts, then a number of
    /// seconds, minutes, hours or days. Anything else is refused, not guessed at.
    pub fn parse(text: &str) -> Result<Self> {
        Self::read(text).ok_or_else(|| {
            Error::boot(format!(
                "rate limit \"{text}\" cannot be read: write <attempts>/<window>, as in \"60/1m\""
            ))
        })
    }

    fn read(text: &str) -> Option<Self> {
        let (attempts, window) = text.split_once('/')?;
        let window = window.trim();
        let unit = window.chars().next_back()?;
        let seconds: u64 = match unit.to_ascii_lowercase() {
            's' => 1,
            'm' => 60,
            'h' => 3600,
            'd' => 86400,
            _ => return None,
        };
        let count = window[..window.len() - unit.len_utf8()].trim();
        let count: u32 = if count.is_empty() { 1 } else { count.parse().ok()? };
        let attempts: u32 = attempts.trim().parse().ok()?;
        (attempts > 0 && count > 0).then(|| Self {
            attempts,
            window: Duration::from_secs(u64::from(count) * seconds),
        })
    }
}

#[derive(Clone)]
pub struct Route<H> {
    pub method: &'static str,
    pub path: String,
    pub name: Option<String>,
    pub module: &'static str,
    pub handler: H,
    /// On unless the route opts out.
    pub csrf: bool,
    /// Off unless the route asks: the link must have been signed here.
    pub signed: bool,
    /// Off unless the route asks: a repeated request with the same `Idempotency-Key`
    /// gets the first answer back and does not run again.
    pub idempotent: bool,
    /// The feature flag the route is behind: a 404 while it is off for the caller.
    pub feature: Option<String>,
    /// Off unless the route asks: somebody must be logged in.
    pub auth: bool,
    /// Capabilities the caller must hold, all of them.
    pub can: Vec<&'static str>,
    /// Per client address. An unreadable one keeps its text, to stop the boot.
    pub rate_limit: Option<std::result::Result<Limit, String>>,
    /// The largest request body this route takes, in bytes, instead of
    /// `http.max_body_bytes`; past it, a 413.
    pub max_body: Option<usize>,
    /// Off unless the route asks: the body is read piece by piece by the handler
    /// (`Request::take_stream`) and never held whole; `max_body` is its limit.
    pub stream_body: bool,
    /// What the API description says about the route; without it the route is left out.
    pub openapi: Option<lynx_openapi::Operation>,
    constraints: HashMap<String, String>,
}

impl<H> Route<H> {
    pub fn new(method: &'static str, path: impl Into<String>, module: &'static str, handler: H) -> Self {
        Self {
            method,
            path: path.into(),
            name: None,
            module,
            handler,
            csrf: true,
            signed: false,
            idempotent: false,
            feature: None,
            auth: false,
            can: Vec::new(),
            rate_limit: None,
            max_body: None,
            stream_body: false,
            openapi: None,
            constraints: HashMap::new(),
        }
    }

    /// The same route with another kind of handler.
    pub fn try_map<T>(self, map: impl FnOnce(H) -> Result<T>) -> Result<Route<T>> {
        Ok(Route {
            handler: map(self.handler)?,
            method: self.method,
            path: self.path,
            name: self.name,
            module: self.module,
            csrf: self.csrf,
            signed: self.signed,
            idempotent: self.idempotent,
            feature: self.feature,
            auth: self.auth,
            can: self.can,
            rate_limit: self.rate_limit,
            max_body: self.max_body,
            stream_body: self.stream_body,
            openapi: self.openapi,
            constraints: self.constraints,
        })
    }

    pub fn name(&mut self, name: impl Into<String>) -> &mut Self {
        self.name = Some(name.into());
        self
    }

    /// Refuses a request whose link was not signed by this application, or was
    /// changed, with a 403; one that has expired, with a 410. Links are made with
    /// `SignedUrls`. The boot stops without `security.key`.
    pub fn signed(&mut self) -> &mut Self {
        self.signed = true;
        self
    }

    /// A request that carries an `Idempotency-Key` header runs once: the same key
    /// again, by the same caller, gets the first answer back, so a client that
    /// retries after a timeout does not charge a card twice. Without the header
    /// the request runs as usual. Needs the `idempotency_keys` table (`migrate`).
    pub fn idempotent(&mut self) -> &mut Self {
        self.idempotent = true;
        self
    }

    /// Answers 404 unless the feature flag `name` is on for the caller, so that a
    /// page that is switched off looks like no page at all. It is checked after the
    /// rate limit and before the login, and the boot stops if no such flag is
    /// configured (`features.toml`; a module may give it a default with `false`).
    pub fn feature(&mut self, name: impl Into<String>) -> &mut Self {
        self.feature = Some(name.into());
        self
    }

    /// Refuses anybody not logged in, with a 401.
    pub fn auth(&mut self) -> &mut Self {
        self.auth = true;
        self
    }

    /// Refuses anybody without this capability: a 401 for a guest, a 403 for
    /// somebody logged in. Implies `auth`.
    pub fn can(&mut self, capability: &'static str) -> &mut Self {
        self.auth = true;
        self.can.push(capability);
        self
    }

    /// At most this often from one client address, as in `"60/1m"`; past it, a 429.
    pub fn rate_limit(&mut self, limit: &str) -> &mut Self {
        self.rate_limit = Some(Limit::parse(limit).map_err(|_| limit.to_owned()));
        self
    }

    /// The largest request body this route takes, in bytes, instead of
    /// `http.max_body_bytes`: more for an upload, less for a route that takes
    /// a few fields. A body over it is refused with a 413 before the handler
    /// runs. Every request in progress counts against `http.max_buffered_bytes`.
    pub fn max_body(&mut self, bytes: usize) -> &mut Self {
        self.max_body = Some(bytes);
        self
    }

    /// The handler reads the body a piece at a time (`Request::take_stream`)
    /// instead of having it held whole, for a body too large for memory: a
    /// backup, a video. `max_bytes` is the most it may be, instead of
    /// `http.max_body_bytes`; past it, a 413. Nothing is counted against
    /// `http.max_buffered_bytes`. `request.body` stays empty, so no form,
    /// JSON or upload is read from it and the CSRF token has to come in a
    /// header (or the route be `without_csrf` and `auth`). The whole request may
    /// take `http.stream_timeout`, and a body that stops arriving for
    /// `http.stream_idle_timeout` is a 408.
    pub fn stream_body(&mut self, max_bytes: usize) -> &mut Self {
        self.max_body = Some(max_bytes);
        self.stream_body = true;
        self
    }

    /// Accepts unsafe requests without a CSRF token. Only for callers that prove
    /// themselves another way, such as a bearer token or a signed webhook.
    pub fn without_csrf(&mut self) -> &mut Self {
        self.csrf = false;
        self
    }

    /// Puts the route in the API description (`openapi:export`, and `openapi.route`).
    /// Only routes that say so are listed.
    pub fn document(&mut self, operation: lynx_openapi::Operation) -> &mut Self {
        self.openapi = Some(operation);
        self
    }

    /// The patterns of the parameters that have one, by name.
    pub fn constraints(&self) -> Vec<(String, String)> {
        let mut all: Vec<_> = self.constraints.iter().map(|(n, p)| (n.clone(), p.clone())).collect();
        all.sort();
        all
    }

    /// A regular expression one parameter's segment must match in full.
    pub fn constrain(&mut self, parameter: impl Into<String>, pattern: impl Into<String>) -> &mut Self {
        self.constraints.insert(parameter.into(), pattern.into());
        self
    }
}

pub enum Match<'a, H> {
    Found {
        route: &'a Route<H>,
        params: Vec<(String, String)>,
    },
    MethodNotAllowed(Vec<&'static str>),
    NotFound,
}

#[derive(Default)]
struct Node {
    literals: HashMap<String, Node>,
    params: Vec<Param>,
    route: Option<usize>,
    optional: Option<usize>,
}

struct Param {
    name: String,
    pattern: Option<String>,
    regex: Option<Regex>,
    node: Node,
}

pub struct Router<H> {
    routes: Vec<Route<H>>,
    fixed: HashMap<&'static str, HashMap<String, usize>>,
    trees: HashMap<&'static str, Node>,
    named: HashMap<String, usize>,
    urls: Urls,
}

/// The paths of the named routes, so that links are written by name and survive
/// a path being changed.
#[derive(Default)]
pub struct Urls {
    named: HashMap<String, Vec<Part>>,
    // The site's own address, such as `https://example.com`.
    address: Option<String>,
    // Where under its host the site is, such as `/shop`: before every path made here.
    base: String,
}

enum Part {
    Literal(String),
    Parameter {
        name: String,
        optional: bool,
        constraint: Option<Regex>,
    },
}

impl Urls {
    /// [`Router::compile`] is what refuses a duplicate name or a bad constraint.
    pub fn new<H>(routes: &[Route<H>]) -> Self {
        let part = |route: &Route<H>, segment: &str| {
            let Some(inner) = segment.strip_prefix('{').and_then(|s| s.strip_suffix('}')) else {
                return Part::Literal(segment.to_owned());
            };
            let (name, optional) = match inner.strip_suffix('?') {
                Some(name) => (name, true),
                None => (inner, false),
            };
            let constraint = route.constraints.get(name);
            Part::Parameter {
                name: name.to_owned(),
                optional,
                constraint: constraint.and_then(|p| Regex::new(&format!("^(?:{p})$")).ok()),
            }
        };
        let named = routes
            .iter()
            .filter_map(|route| {
                let path = normalize(&route.path);
                let parts = segments(&path).into_iter().map(|s| part(route, s)).collect();
                Some((route.name.clone()?, parts))
            })
            .collect();
        Self {
            named,
            address: None,
            base: String::new(),
        }
    }

    /// Where under its host the site is served, `/shop` or nothing: put before
    /// every path [`Urls::to`] makes. `Config::base_path` is what checks it.
    pub fn under(mut self, base: &str) -> Self {
        self.base = base.to_owned();
        self
    }

    /// The path of a page of this application that is not a named route, such as
    /// `/login` written out: with the base before it. Not for another site's.
    pub fn path(&self, path: &str) -> String {
        format!("{}{path}", self.base)
    }

    /// Sets the site's address, which [`Urls::full`] puts before a path:
    /// `http` or `https`, a host and optionally a port, and nothing else.
    pub fn at(mut self, address: &str) -> Result<Self> {
        let trimmed = address.strip_suffix('/').unwrap_or(address);
        let authority = trimmed
            .strip_prefix("https://")
            .or_else(|| trimmed.strip_prefix("http://"))
            .unwrap_or_default();
        let plain = |b: u8| b.is_ascii_alphanumeric() || b".-_:[]".contains(&b);
        if authority.is_empty() || authority.starts_with(':') || !authority.bytes().all(plain) {
            return Err(Error::boot(
                "app.url must be an address such as https://example.com, with no path",
            ));
        }
        self.address = Some(trimmed.to_owned());
        Ok(self)
    }

    /// The site's address, such as `https://example.com`, when `app.url` is set.
    pub fn address(&self) -> Option<&str> {
        self.address.as_deref()
    }

    pub fn has_address(&self) -> bool {
        self.address.is_some()
    }

    /// [`Urls::to`] as a whole address, for a link that leaves the page, as in a
    /// mail. It comes from `app.url`, never from what a request says its host is.
    pub fn full(&self, name: &str, values: &[(&str, &str)]) -> Result<String> {
        let address = self
            .address
            .as_ref()
            .ok_or_else(|| Error::internal("a whole address needs app.url"))?;
        Ok(format!("{address}{}", self.to(name, values)?))
    }

    /// The path of the route called `name`. Values its path does not declare
    /// become the query string.
    pub fn to(&self, name: &str, values: &[(&str, &str)]) -> Result<String> {
        let route = self
            .named
            .get(name)
            .ok_or_else(|| Error::internal(format!("no route is named \"{name}\"")))?;
        let encode = |text| utf8_percent_encode(text, SEGMENT).to_string();
        let mut path = Vec::new();
        let mut used = Vec::new();
        for part in route {
            match part {
                Part::Literal(literal) => path.push(literal.clone()),
                Part::Parameter {
                    name: parameter,
                    optional,
                    constraint,
                } => match values.iter().find(|(k, _)| k == parameter) {
                    Some((_, value)) => {
                        if constraint.as_ref().is_some_and(|regex| !regex.is_match(value)) {
                            return Err(Error::internal(format!(
                                "\"{parameter}\" is rejected by route \"{name}\""
                            )));
                        }
                        used.push(parameter.as_str());
                        path.push(encode(value));
                    }
                    None if *optional => {}
                    None => return Err(Error::internal(format!("route \"{name}\" needs \"{parameter}\""))),
                },
            }
        }
        let query: Vec<String> = values
            .iter()
            .filter(|(k, _)| !used.contains(k))
            .map(|(k, v)| format!("{}={}", encode(k), encode(v)))
            .collect();
        let path = format!("{}/{}", self.base, path.join("/"));
        Ok(match query.is_empty() {
            true => path,
            false => format!("{path}?{}", query.join("&")),
        })
    }
}

impl<H> Router<H> {
    /// Compiles once. The result is never mutated, so requests share it freely.
    pub fn compile(routes: Vec<Route<H>>) -> Result<Self> {
        let mut router = Self {
            routes: Vec::new(),
            fixed: HashMap::new(),
            trees: HashMap::new(),
            named: HashMap::new(),
            urls: Urls::new(&routes),
        };
        for (index, route) in routes.iter().enumerate() {
            if !METHODS.contains(&route.method) {
                return Err(Error::boot(format!("unsupported method {}", route.method)));
            }
            if let Some(name) = &route.name
                && let Some(other) = router.named.insert(name.clone(), index)
            {
                return Err(Error::boot(format!(
                    "route name \"{name}\" is used by both {} and {}",
                    routes[other].module, route.module
                )));
            }
            router.insert(index, route, &routes)?;
        }
        router.routes = routes;
        Ok(router)
    }

    // A later declaration of the same method and path replaces an earlier one.
    fn insert(&mut self, index: usize, route: &Route<H>, routes: &[Route<H>]) -> Result<()> {
        let path = normalize(&route.path);
        if !path.contains('{') {
            let replaced = self.fixed.entry(route.method).or_default().insert(path, index);
            return replaced.map_or(Ok(()), |old| keeps_protections(route, &routes[old]));
        }
        let segments = segments(&path);
        let mut node = self.trees.entry(route.method).or_default();
        for (position, segment) in segments.iter().enumerate() {
            let Some(inner) = segment.strip_prefix('{').and_then(|s| s.strip_suffix('}')) else {
                node = node.literals.entry((*segment).to_owned()).or_default();
                continue;
            };
            let (name, optional) = match inner.strip_suffix('?') {
                Some(name) => (name, true),
                None => (inner, false),
            };
            if optional {
                if position + 1 != segments.len() {
                    return Err(Error::boot(format!("only the last parameter may be optional: {path}")));
                }
                if let Some(old) = node.optional.replace(index) {
                    keeps_protections(route, &routes[old])?;
                }
            }
            let pattern = route.constraints.get(name).cloned();
            let at = match node.params.iter().position(|p| p.name == name && p.pattern == pattern) {
                Some(at) => at,
                None => {
                    let regex = pattern
                        .as_ref()
                        .map(|p| Regex::new(&format!("^(?:{p})$")))
                        .transpose()
                        .map_err(|e| Error::boot(format!("bad constraint on {path}: {e}")))?;
                    node.params.push(Param {
                        name: name.to_owned(),
                        pattern,
                        regex,
                        node: Node::default(),
                    });
                    node.params.len() - 1
                }
            };
            node = &mut node.params[at].node;
        }
        if let Some(old) = node.route.replace(index) {
            keeps_protections(route, &routes[old])?;
        }
        Ok(())
    }

    /// `path` must already be percent-decoded.
    pub fn find(&self, method: &str, path: &str) -> Match<'_, H> {
        let path = normalize(path);
        let found = self
            .find_method(method, &path)
            .or_else(|| (method == "HEAD").then(|| self.find_method("GET", &path)).flatten());
        if let Some((index, params)) = found {
            return Match::Found {
                route: &self.routes[index],
                params,
            };
        }
        let mut allowed: Vec<&'static str> = METHODS
            .into_iter()
            .filter(|m| *m != method && self.find_method(m, &path).is_some())
            .collect();
        if allowed.contains(&"GET") && !allowed.contains(&"HEAD") && method != "HEAD" {
            allowed.push("HEAD");
        }
        if allowed.is_empty() {
            return Match::NotFound;
        }
        allowed.sort_unstable();
        Match::MethodNotAllowed(allowed)
    }

    fn find_method(&self, method: &str, path: &str) -> Option<(usize, Vec<(String, String)>)> {
        if let Some(index) = self.fixed.get(method).and_then(|paths| paths.get(path)) {
            return Some((*index, Vec::new()));
        }
        let tree = self.trees.get(method)?;
        let mut params = Vec::new();
        walk(tree, &segments(path), &mut params).map(|index| (index, params))
    }

    pub fn url(&self, name: &str, values: &[(&str, &str)]) -> Result<String> {
        self.urls.to(name, values)
    }

    pub fn routes(&self) -> &[Route<H>] {
        &self.routes
    }
}

// A module may take over another's path, but one that forgot a requirement
// would open to everybody what was closed.
fn keeps_protections<H>(new: &Route<H>, old: &Route<H>) -> Result<()> {
    let dropped = if old.auth && !new.auth {
        "the login requirement"
    } else if old.can.iter().any(|c| !new.can.contains(c)) {
        "a required capability"
    } else if old.csrf && !new.csrf {
        "the CSRF check"
    } else if old.rate_limit.is_some() && new.rate_limit.is_none() {
        "the rate limit"
    } else if old.max_body.is_some_and(|old| new.max_body.is_none_or(|new| new > old)) {
        "the body size limit"
    } else {
        return Ok(());
    };
    Err(Error::boot(format!(
        "route {} {} (module {}) replaces the one from module {} without {dropped}",
        new.method, new.path, new.module, old.module
    )))
}

fn walk(node: &Node, segments: &[&str], params: &mut Vec<(String, String)>) -> Option<usize> {
    let Some((segment, rest)) = segments.split_first() else {
        return node.route.or(node.optional);
    };
    if let Some(child) = node.literals.get(*segment)
        && let Some(found) = walk(child, rest, params)
    {
        return Some(found);
    }
    for param in &node.params {
        if param.regex.as_ref().is_some_and(|r| !r.is_match(segment)) {
            continue;
        }
        params.push((param.name.clone(), (*segment).to_owned()));
        if let Some(found) = walk(&param.node, rest, params) {
            return Some(found);
        }
        params.pop();
    }
    None
}

fn normalize(path: &str) -> String {
    let path: String = path.trim_start_matches('/').nfc().collect();
    format!("/{}", path.trim_end_matches('/'))
}

fn segments(path: &str) -> Vec<&str> {
    path.split('/').filter(|s| !s.is_empty()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_site_address_is_an_origin_and_nothing_more() {
        let mut routes = [Route::new("GET", "/reset", "M", ())];
        routes[0].name("reset");
        for good in [
            "https://example.com",
            "https://example.com/",
            "http://127.0.0.1:8080",
            "http://[::1]:80",
        ] {
            let urls = Urls::new(&routes).at(good).unwrap();
            let full = urls.full("reset", &[("token", "a b")]).unwrap();
            assert_eq!(full, format!("{}/reset?token=a%20b", good.trim_end_matches('/')));
        }
        for bad in [
            "",
            "example.com",
            "//example.com",
            "ftp://example.com",
            "https://",
            "https://:80",
            "https://example.com/app",
            "https://example.com//",
            "https://user@example.com",
            "https://example.com?x",
            "https://example.com#x",
            "https://exa mple.com",
            "https://example.com
",
        ] {
            assert!(Urls::new(&routes).at(bad).is_err(), "{bad:?}");
        }
        assert!(!Urls::new(&routes).has_address());
        assert!(Urls::new(&routes).full("reset", &[]).is_err());
    }

    fn router(routes: &[(&'static str, &str, u8)]) -> Router<u8> {
        Router::compile(routes.iter().map(|(m, p, h)| Route::new(m, *p, "Test", *h)).collect()).unwrap()
    }

    fn found(router: &Router<u8>, method: &str, path: &str) -> Option<u8> {
        match router.find(method, path) {
            Match::Found { route, .. } => Some(route.handler),
            _ => None,
        }
    }

    #[test]
    fn literals_win_over_parameters_and_matching_backtracks() {
        let router = router(&[
            ("GET", "/a/{id}/edit", 1),
            ("GET", "/a/new", 2),
            ("GET", "/a/new/view", 3),
        ]);

        assert_eq!(found(&router, "GET", "/a/new"), Some(2));
        // "new" is a literal branch with no "edit" below it, so the parameter gets a turn.
        assert_eq!(found(&router, "GET", "/a/new/edit"), Some(1));
        assert_eq!(found(&router, "GET", "/a/new/view/"), Some(3));
    }

    #[test]
    fn the_last_declaration_wins_and_head_falls_back_to_get() {
        let router = router(&[("GET", "/", 1), ("GET", "/", 2)]);

        assert_eq!(found(&router, "GET", "/"), Some(2));
        assert_eq!(found(&router, "HEAD", "/"), Some(2));
    }

    #[test]
    fn a_replacement_may_add_protection_and_never_drop_it() {
        let compile = |path: &str, first: fn(&mut Route<u8>), second: fn(&mut Route<u8>)| {
            let mut routes = [Route::new("POST", path, "A", 1u8), Route::new("POST", path, "B", 2u8)];
            first(&mut routes[0]);
            second(&mut routes[1]);
            Router::compile(routes.into())
        };
        let drops: [fn(&mut Route<u8>); 4] = [
            |r| {
                r.auth();
            },
            |r| {
                r.can("x.y");
            },
            |_| {},
            |r| {
                r.rate_limit("1/1m");
            },
        ];
        for path in ["/a", "/a/{id}", "/a/{id?}"] {
            for protected in [drops[0], drops[1], drops[3]] {
                assert!(compile(path, protected, |_| {}).is_err(), "{path}");
                assert!(compile(path, |_| {}, protected).is_ok(), "{path}");
                assert!(compile(path, protected, protected).is_ok(), "{path}");
            }
            let exempt = |r: &mut Route<u8>| {
                r.without_csrf();
            };
            assert!(compile(path, drops[2], exempt).is_err(), "{path}");
            assert!(compile(path, exempt, drops[2]).is_ok(), "{path}");
        }
    }

    #[test]
    fn a_replacement_may_not_take_a_larger_body_than_the_route_it_replaces() {
        let compile = |old: Option<usize>, new: Option<usize>| {
            let make = |max: Option<usize>, module: &'static str| {
                let mut route = Route::new("POST", "/a", module, 1u8);
                if let Some(max) = max {
                    route.max_body(max);
                }
                route
            };
            Router::compile(vec![make(old, "First"), make(new, "Second")])
        };
        assert!(compile(Some(10), Some(100)).is_err());
        assert!(compile(Some(10), None).is_err());
        assert!(compile(Some(10), Some(10)).is_ok());
        assert!(compile(Some(10), Some(1)).is_ok());
        assert!(compile(None, Some(100)).is_ok());
    }

    #[test]
    fn wrong_method_lists_what_is_allowed() {
        let router = router(&[("GET", "/things", 1), ("POST", "/things", 2)]);

        match router.find("PUT", "/things") {
            Match::MethodNotAllowed(allowed) => assert_eq!(allowed, ["GET", "HEAD", "POST"]),
            _ => panic!("expected 405"),
        }
    }

    #[test]
    fn constraints_apply_to_matching_and_to_urls() {
        let mut route = Route::new("GET", "/n/{id}", "Test", 1u8);
        route.name("n.show").constrain("id", r"\d+");
        let router = Router::compile(vec![route]).unwrap();

        assert_eq!(found(&router, "GET", "/n/12"), Some(1));
        assert_eq!(found(&router, "GET", "/n/abc"), None);
        assert_eq!(router.url("n.show", &[("id", "12")]).unwrap(), "/n/12");
        assert!(router.url("n.show", &[("id", "x")]).is_err());
        assert!(router.url("n.show", &[]).is_err());
        assert_eq!(
            router
                .url("n.show", &[("page", "2"), ("id", "12"), ("q", "a&b c")])
                .unwrap(),
            "/n/12?page=2&q=a%26b%20c"
        );
    }

    #[test]
    fn limits_are_read_strictly() {
        let limit = |attempts, seconds| Limit {
            attempts,
            window: Duration::from_secs(seconds),
        };

        assert_eq!(Limit::parse("60/1m").unwrap(), limit(60, 60));
        assert_eq!(Limit::parse(" 5 / 15M ").unwrap(), limit(5, 900));
        assert_eq!(Limit::parse("1000/h").unwrap(), limit(1000, 3600));
        for bad in ["", "5", "0/1m", "5/0m", "5/1w", "5/m1", "-1/1m", "5/1.5m", "5/1é"] {
            assert!(Limit::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn an_optional_final_parameter_matches_with_and_without_it() {
        let router = router(&[("GET", "/p/{page?}", 1)]);

        assert_eq!(found(&router, "GET", "/p"), Some(1));
        assert_eq!(found(&router, "GET", "/p/2"), Some(1));
    }
}
