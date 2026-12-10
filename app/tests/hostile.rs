//! Random and malformed input, wherever a client chooses what the application
//! reads. Nothing may answer with a server error, panic or send a browser to
//! another site.
//!
//! The input is random but the same on every run. To look further:
//! `LYNX_FUZZ_SEED=7 LYNX_FUZZ_ROUNDS=100000 cargo test -p app --test hostile`

use std::collections::BTreeSet;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use lynx::{
    Booted, Config, Connections, Database, Engine, Error, Executor, Method, Migrator, Query, Request, Response,
    ServerOptions, StatusCode, Value, header, serve,
};
use module_accounts::Accounts;

const PASSWORD: &str = "correct horse battery";
const PROXY: &str = "10.0.0.1";

// SplitMix64: enough to vary input, and repeatable.
struct Random(u64);

impl Random {
    fn seeded(offset: u64) -> Self {
        Self(setting("LYNX_FUZZ_SEED", 1).wrapping_add(offset))
    }

    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }

    fn one_in(&mut self, n: usize) -> bool {
        self.below(n) == 0
    }

    fn pick<'a, T>(&mut self, from: &'a [T]) -> &'a T {
        &from[self.below(from.len())]
    }

    // Pieces that parsers tend to get wrong, strung together.
    fn junk(&mut self) -> String {
        const PIECES: &[&str] = &[
            "",
            "a",
            "1",
            "0",
            "-1",
            "+4",
            " ",
            "/",
            "//",
            "\\",
            "..",
            ".",
            "?",
            "#",
            "&",
            "=",
            ";",
            ",",
            ":",
            "@",
            "%",
            "%0",
            "%00",
            "%0d%0a",
            "%2f",
            "%25",
            "%ff",
            "%c3",
            "+",
            "\"",
            "'",
            "<script>",
            "{{ 7*7 }}",
            "{",
            "}",
            "[",
            "]",
            "[]",
            "null",
            "true",
            "NaN",
            "inf",
            "1e999",
            "9223372036854775807",
            "18446744073709551615",
            "99999999999999999999999999",
            "é",
            "e\u{301}",
            "\u{202e}",
            "\u{0}",
            "\t",
            "\r\n",
            "😀",
            "title",
            "page",
            "next",
            "_token",
            "login",
            "password",
            "ada@example.test",
            "https://evil.test",
            "//evil.test",
            "/\\evil.test",
        ];
        let mut text = String::new();
        for _ in 0..self.below(5) {
            let piece = *self.pick(PIECES);
            let times = if self.one_in(200) { 2000 } else { 1 };
            (0..times).for_each(|_| text.push_str(piece));
        }
        text
    }

    // A few bytes changed, removed, added or repeated.
    fn damage(&mut self, bytes: &mut Vec<u8>) {
        for _ in 0..=self.below(4) {
            if bytes.is_empty() {
                bytes.push(self.next() as u8);
                continue;
            }
            let at = self.below(bytes.len());
            match self.below(5) {
                0 => bytes[at] = self.next() as u8,
                1 => drop(bytes.remove(at)),
                2 => bytes.insert(at, self.next() as u8),
                3 => bytes.truncate(at),
                _ => {
                    let end = (at + 1 + self.below(64)).min(bytes.len());
                    let again = bytes[at..end].to_vec();
                    bytes.splice(at..at, again);
                }
            }
        }
    }
}

fn setting(name: &str, otherwise: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(otherwise)
}

fn rounds(otherwise: u64) -> u64 {
    setting("LYNX_FUZZ_ROUNDS", otherwise)
}

async fn boot() -> Booted {
    let mut config = Config::default();
    config.set("database.connections.default.url", "sqlite::memory:");
    config.set("http.trusted_proxies", vec![PROXY]);
    config.set("security.key", "base64:MDEyMzQ1Njc4OWFiY2RlZjAxMjM0NTY3ODlhYmNkZWY=");
    config.set("app.url", "https://app.example.test");
    config.set("mail.transport", "memory");
    config.set("mail.from.address", "app@example.test");
    let templates = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../templates");
    let booted = app::install(Engine::new(config, templates)).boot().unwrap();
    let database = booted.services.get::<Connections>().unwrap().get(None).unwrap();
    Migrator::new(database, &booted.migrations).migrate().await.unwrap();
    let accounts: Arc<Accounts> = booted.services.get().unwrap();
    accounts.create("ada@example.test", "Ada", PASSWORD).await.unwrap();
    booted
}

fn cookies_of(response: &Response) -> Vec<(String, String)> {
    response
        .headers
        .get_all(header::SET_COOKIE)
        .iter()
        .filter_map(|c| c.to_str().ok()?.split(';').next()?.split_once('='))
        .map(|(name, value)| (name.to_owned(), value.to_owned()))
        .collect()
}

fn form(method: Method, path: &str, cookie: &str, token: &str, body: String) -> Request {
    let mut request = Request::new(method, path).unwrap();
    let headers = &mut request.headers;
    headers.insert(header::COOKIE, cookie.parse().unwrap());
    headers.insert(
        header::CONTENT_TYPE,
        "application/x-www-form-urlencoded".parse().unwrap(),
    );
    headers.insert("x-csrf-token", token.parse().unwrap());
    request.body = body.into();
    request
}

// A real CSRF token and a real logged-in session, so that input gets past the
// checks and as far as the handlers.
async fn logged_in(booted: &Booted) -> (String, String) {
    let page = booted.http.handle(Request::new(Method::GET, "/login").unwrap()).await;
    let (name, token) = cookies_of(&page).remove(0);
    let body = format!("login=ada%40example.test&password={}", PASSWORD.replace(' ', "+"));
    let response = booted
        .http
        .handle(form(Method::POST, "/login", &format!("{name}={token}"), &token, body))
        .await;
    assert_eq!(response.status, StatusCode::SEE_OTHER);
    let mut jar = vec![(name, token.clone())];
    for (name, value) in cookies_of(&response) {
        jar.retain(|(n, _)| *n != name);
        jar.push((name, value));
    }
    let token = jar.iter().find(|(n, _)| n.ends_with("XSRF-TOKEN")).unwrap().1.clone();
    let cookie: Vec<String> = jar.iter().map(|(n, v)| format!("{n}={v}")).collect();
    (cookie.join("; "), token)
}

fn stays_here(response: &Response, sent: &str) {
    let Some(location) = response.headers.get(header::LOCATION) else {
        return;
    };
    let location = location.to_str().unwrap();
    // A browser reads `\` as `/`, and drops tabs and line breaks first.
    let read: String = location
        .chars()
        .filter(|c| {
            !"	
"
            .contains(*c)
        })
        .collect();
    let read = read.replace('\\', "/");
    assert!(
        read.starts_with('/') && !read.starts_with("//"),
        "redirect to {location:?} for {sent}"
    );
}

// Any bytes a header may hold, including those that are not text.
fn put(request: &mut Request, name: &'static str, value: &[u8]) {
    let allowed: Vec<u8> = value
        .iter()
        .copied()
        .filter(|b| *b == b'\t' || (*b >= 32 && *b != 127))
        .collect();
    request
        .headers
        .append(name, header::HeaderValue::from_bytes(&allowed).unwrap());
}

fn target(random: &mut Random, paths: &[String]) -> String {
    let mut target = if random.one_in(10) {
        format!("/{}", random.junk())
    } else {
        let parts = random.pick(paths).split('/').map(|part| {
            if part.starts_with('{') {
                random.junk()
            } else {
                part.to_owned()
            }
        });
        parts.collect::<Vec<_>>().join("/")
    };
    if random.one_in(2) {
        let name = random.pick(&["page", "next", "q", "cursor"]);
        target.push_str(&format!("?{name}={}", random.junk()));
        if random.one_in(3) {
            target.push_str(&format!("&{}={}", random.junk(), random.junk()));
        }
    }
    target
}

fn body(random: &mut Random) -> (&'static str, Vec<u8>) {
    const FIELDS: &[&str] = &["title", "login", "password", "next", "_token", "title[]"];
    let field = |random: &mut Random| {
        let name = if random.one_in(4) {
            random.junk()
        } else {
            (*random.pick(FIELDS)).to_owned()
        };
        (name, random.junk())
    };
    let (kind, mut bytes) = match random.below(3) {
        0 => {
            let pairs: Vec<String> = (0..random.below(5))
                .map(|_| field(random))
                .map(|(name, value)| format!("{name}={value}"))
                .collect();
            ("application/x-www-form-urlencoded", pairs.join("&").into_bytes())
        }
        1 => {
            let pairs: Vec<(String, String)> = (0..random.below(4)).map(|_| field(random)).collect();
            let fields: serde_json::Map<String, serde_json::Value> = pairs
                .into_iter()
                .map(|(name, value)| {
                    let value = match random.below(5) {
                        0 => serde_json::json!(value),
                        1 => serde_json::json!(random.next()),
                        2 => serde_json::json!([value]),
                        3 => serde_json::json!({ "title": value }),
                        _ => serde_json::Value::Null,
                    };
                    (name, value)
                })
                .collect();
            let text = match random.below(8) {
                // Deeper than a parser should follow.
                0 => "[".repeat(100_000),
                1 => serde_json::json!([fields]).to_string(),
                _ => serde_json::Value::Object(fields).to_string(),
            };
            ("application/json", text.into_bytes())
        }
        _ => (
            *random.pick(&[
                "text/plain",
                "multipart/form-data; boundary=x",
                "application/x+json",
                "; ;",
                "",
            ]),
            random.junk().into_bytes(),
        ),
    };
    if random.one_in(4) {
        random.damage(&mut bytes);
    }
    (kind, bytes)
}

#[tokio::test]
async fn hostile_requests_are_never_a_server_error() {
    const METHODS: &[&str] = &[
        "GET", "POST", "POST", "POST", "PUT", "PATCH", "DELETE", "HEAD", "OPTIONS", "BREW",
    ];
    let booted = boot().await;
    let mut paths: Vec<String> = booted.http.router().routes().iter().map(|r| r.path.clone()).collect();
    // Published files have no routes.
    paths.extend(
        [
            "/assets/template/css/site.css",
            "/assets/template/css/{name}",
            "/assets/template/{a}/{b}/{c}",
            "/assets/module/Notes/css/{name}",
            "/assets/{kind}/{name}",
        ]
        .map(str::to_owned),
    );
    let (mut cookie, mut token) = logged_in(&booted).await;
    let mut random = Random::seeded(0);
    let mut seen = BTreeSet::new();

    // Enough rounds to reach a handler that reads the body (a 415) as routes are added.
    for round in 0..rounds(6000) {
        let method: Method = random.pick(METHODS).parse().unwrap();
        let target = target(&mut random, &paths);
        // A target that cannot be read is refused before it is a request.
        let Ok(mut request) = Request::new(method.clone(), &target) else {
            continue;
        };
        let (kind, sent) = body(&mut random);
        put(&mut request, "content-type", kind.as_bytes());
        request.body = sent.clone().into();

        // Mostly the real credentials, otherwise damaged ones or none.
        let credentials = |random: &mut Random, real: &str| {
            let mut value = real.as_bytes().to_vec();
            match random.below(6) {
                0 => random.damage(&mut value),
                1 => value = random.junk().into_bytes(),
                2 => value.clear(),
                _ => {}
            }
            value
        };
        let sent_cookie = credentials(&mut random, &cookie);
        let sent_token = credentials(&mut random, &token);
        put(&mut request, "cookie", &sent_cookie);
        put(&mut request, "x-csrf-token", &sent_token);
        for name in [
            "accept",
            "origin",
            "host",
            "x-forwarded-for",
            "x-forwarded-proto",
            "if-none-match",
            "cookie",
        ] {
            if random.one_in(5) {
                let mut value = match random.below(3) {
                    0 => random.junk().into_bytes(),
                    1 => b"text/html, application/json".to_vec(),
                    _ => b"https://[::1]:99999999".to_vec(),
                };
                if random.one_in(3) {
                    random.damage(&mut value);
                }
                put(&mut request, name, &value);
            }
        }
        let peer = *random.pick(&[PROXY, "203.0.113.5", "::ffff:10.0.0.1", "::1"]);
        request.peer = Some(peer.parse().unwrap());

        let shown = format!(
            "round {round}: {method} {target:?} {:?} body {:?}",
            request.headers,
            String::from_utf8_lossy(&sent[..sent.len().min(500)])
        );
        let response = booted.http.handle(request).await;
        assert!(!response.status.is_server_error(), "{} for {shown}", response.status);
        stays_here(&response, &shown);
        seen.insert(response.status.as_u16());

        // A request that ends or replaces the session leaves these stale.
        if cookies_of(&response).iter().any(|(name, _)| name.ends_with("session")) {
            (cookie, token) = logged_in(&booted).await;
        }
    }
    // Where a login goes next is the one redirect a client chooses.
    let mut followed = 0;
    for _ in 0..rounds(4000).div_ceil(100) {
        let (cookie, token) = logged_in(&booted).await;
        let start = *random.pick(&["", "/", "//", "/\\", "/	/", "https://"]);
        let next = format!("{start}{}", random.junk());
        let encoded: String = next.bytes().map(|b| format!("%{b:02X}")).collect();
        let sent = format!(
            "login=ada%40example.test&password={}&next={encoded}",
            PASSWORD.replace(' ', "+")
        );
        let response = booted
            .http
            .handle(form(Method::POST, "/login", &cookie, &token, sent))
            .await;
        assert_eq!(response.status, StatusCode::SEE_OTHER, "next {next:?}");
        stays_here(&response, &format!("next {next:?}"));
        followed += usize::from(response.headers[header::LOCATION] != "/account");
    }
    assert!(followed > 0, "no next was ever followed");

    // Otherwise most of it was turned away at the door and proved little.
    for status in [200, 303, 400, 403, 404, 405, 415] {
        assert!(seen.contains(&status), "never got a {status}: {seen:?}");
    }
}

#[tokio::test]
async fn damaged_bytes_do_not_stop_the_server() {
    static PANICS: AtomicUsize = AtomicUsize::new(0);
    // The server runs on this thread. Panics on others belong to other tests.
    let server = std::thread::current().id();
    let report = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |panic| {
        if std::thread::current().id() == server {
            PANICS.fetch_add(1, Ordering::SeqCst);
        }
        report(panic);
    }));

    let booted = boot().await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let options = ServerOptions {
        header_timeout: Duration::from_secs(1),
        request_timeout: Duration::from_secs(2),
        max_body_bytes: 4096,
        ..ServerOptions::default()
    };
    tokio::spawn(serve(booted.http.clone(), listener, options, std::future::pending()));

    let client = tokio::task::spawn_blocking(move || {
        // The status line of the first answer, if one comes. The sending side stays
        // open: a server may drop a client that closes it before reading.
        let send = |bytes: &[u8], patience: Duration| {
            let mut stream = TcpStream::connect(address).unwrap();
            stream.set_read_timeout(Some(patience)).unwrap();
            // The server may answer and close before it has taken everything.
            let _ = stream.write_all(bytes);
            let mut answer = [0; 200];
            let mut length = 0;
            while length < 12 {
                match stream.read(&mut answer[length..]) {
                    Ok(0) | Err(_) => break,
                    Ok(read) => length += read,
                }
            }
            String::from_utf8_lossy(&answer[..length]).into_owned()
        };
        let valid: [&[u8]; 4] = [
            b"GET /notes?page=2 HTTP/1.1\r\nHost: a\r\nCookie: session=x\r\n\r\n",
            b"POST /login HTTP/1.1\r\nHost: a\r\nContent-Type: application/x-www-form-urlencoded\r\n\
              Content-Length: 19\r\n\r\nlogin=a&password=bb",
            b"POST /notes HTTP/1.1\r\nHost: a\r\nContent-Type: application/json\r\n\
              Transfer-Encoding: chunked\r\n\r\n7\r\n{\"a\":1}\r\n0\r\n\r\n",
            b"HEAD /health HTTP/1.1\r\nHost: a\r\nConnection: keep-alive\r\n\r\nGET / HTTP/1.1\r\nHost: a\r\n\r\n",
        ];
        let mut random = Random::seeded(1);
        let mut seen = BTreeSet::new();
        for round in 0..rounds(600) {
            let mut bytes = random.pick(&valid).to_vec();
            match random.below(8) {
                0 => bytes = (0..random.below(300)).map(|_| random.next() as u8).collect(),
                1 => {
                    bytes =
                        format!("GET /{} HTTP/1.1\r\nHost: a\r\n\r\n", "a".repeat(random.below(100_000))).into_bytes();
                }
                _ => random.damage(&mut bytes),
            }
            // Most that get no answer are waiting for the rest of a request.
            let answer = send(&bytes, Duration::from_millis(100));
            let Some(status) = answer.split(' ').nth(1) else {
                continue;
            };
            // 503 is the answer to a body that does not finish arriving.
            assert!(
                !status.starts_with('5') || status == "503" || status == "505",
                "round {round}: {:?} answered {answer:?}",
                String::from_utf8_lossy(&bytes[..bytes.len().min(500)])
            );
            seen.insert(status.to_owned());
        }
        // Otherwise little of it was read as a request.
        for status in ["200", "400", "403"] {
            assert!(seen.contains(status), "never got a {status}: {seen:?}");
        }
        let health = b"GET /health HTTP/1.1
Host: a

";
        let answer = send(health, Duration::from_secs(10));
        assert!(answer.starts_with("HTTP/1.1 200"), "{answer:?}");
    });
    client.await.unwrap();
    // A panic while serving closes only its connection, so it has to be counted.
    assert_eq!(PANICS.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn a_forged_cursor_is_refused_or_only_moves_the_position() {
    let mut db = Database::open("sqlite::memory:", 1).unwrap();
    db.execute("CREATE TABLE items (id INTEGER PRIMARY KEY, name TEXT)", Vec::new())
        .await
        .unwrap();
    let rows = (0..20).map(|n| vec![("name", Value::Text(format!("n{n}")))]).collect();
    Query::table("items").insert_many(&mut db, rows).await.unwrap();
    // Whatever the cursor says, rows the query leaves out stay out.
    let query = Query::table("items").filter("id", "<=", 10).order_by("name");
    let honest = query.cursor(&mut db, 3, None).await.unwrap().next.unwrap();

    let mut random = Random::seeded(2);
    let (mut served, mut refused) = (0, 0);
    for round in 0..rounds(2000) {
        let cursor = match random.below(3) {
            0 => {
                let mut bytes = honest.clone().into_bytes();
                random.damage(&mut bytes);
                String::from_utf8_lossy(&bytes).into_owned()
            }
            1 => {
                let mut json = URL_SAFE_NO_PAD.decode(&honest).unwrap();
                random.damage(&mut json);
                URL_SAFE_NO_PAD.encode(json)
            }
            // Well formed, with values of any type, not always as many as asked.
            _ => {
                let count = if random.one_in(4) { random.below(4) } else { 2 };
                let mut value = || {
                    let text = random.junk();
                    match random.below(4) {
                        0 => serde_json::json!({ "i": random.next() as i64 }),
                        1 => serde_json::json!({ "f": text }),
                        2 => serde_json::json!({ "s": text }),
                        _ => serde_json::json!({ "b": random.one_in(2) }),
                    }
                };
                let values: Vec<_> = (0..count).map(|_| value()).collect();
                let json = serde_json::json!({ "o": ["name:asc", "id:asc"], "v": values, "b": random.one_in(2) });
                URL_SAFE_NO_PAD.encode(json.to_string())
            }
        };
        match query.cursor(&mut db, 3, Some(&cursor)).await {
            Ok(page) => {
                served += 1;
                let beyond = page.items.iter().any(|row| row.int("id").unwrap() > 10);
                assert!(!beyond, "round {round}: {cursor:?} reached a filtered row");
            }
            Err(Error::Invalid(_)) => refused += 1,
            Err(error) => panic!("round {round}: {cursor:?} gave {error}"),
        }
    }
    assert!(served > 0 && refused > 0, "{served} served, {refused} refused");
}
