//! Defences found wanting in review.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::Arc;
use std::time::Duration;

use lynx::{Config, Csrf, Engine, Method, ModuleContext, Request, Response, ServerOptions, Sessions, header, serve};

fn routes(m: &mut ModuleContext) {
    m.routes(|r| {
        r.post(
            "/echo",
            |request: Request| async move { Ok(Response::text(request.body)) },
        )
        .without_csrf();
        r.get("/token", |request: Request, csrf: Arc<Csrf>| async move {
            Ok(Response::html(csrf.token(&request.ctx)?.unwrap_or_default()))
        });
        r.get("/page", |_: Request| async { Ok(Response::html("nothing private")) });
        r.get("/large", |_: Request| async { Ok(Response::text(vec![b'x'; LARGE])) });
    });
}

// More than the system buffers for one connection.
const LARGE: usize = 64 * 1024 * 1024;

fn engine(config: Config) -> Engine {
    Engine::new(config, "templates").module("Probe", routes)
}

#[test]
fn the_session_cookie_is_bound_to_this_host_when_it_can_be() {
    let name = |settings: &[(&str, serde_json::Value)]| {
        let mut config = Config::default();
        for (key, value) in settings {
            config.set(key, value.clone());
        }
        let sessions: Arc<Sessions> = engine(config).boot().unwrap().services.get().unwrap();
        sessions.cookie_name().to_owned()
    };

    assert_eq!(name(&[]), "__Host-session");
    assert_eq!(name(&[("session.cookie.name", "app".into())]), "__Host-app");
    for setting in [
        ("session.cookie.secure", false.into()),
        ("session.cookie.path", "/app".into()),
        ("session.cookie.domain", "example.test".into()),
        ("session.cookie.host_prefix", false.into()),
    ] {
        assert_eq!(name(&[setting]), "session");
    }
}

#[tokio::test]
async fn a_response_with_a_token_in_it_is_not_to_be_cached() {
    let booted = engine(Config::default()).boot().unwrap();
    let get = async |path: &str, cookie: Option<&str>| {
        let mut request = Request::new(Method::GET, path).unwrap();
        if let Some(cookie) = cookie {
            request.headers.insert(header::COOKIE, cookie.parse().unwrap());
        }
        booted.http.handle(request).await
    };
    let first = get("/token", None).await;
    assert_eq!(first.headers[header::CACHE_CONTROL], "no-store");

    // The browser has its token now, so nothing is set; the body still has it.
    let token = String::from_utf8(first.body.to_vec()).unwrap();
    let cookie = format!("__Host-XSRF-TOKEN={token}");
    let again = get("/token", Some(&cookie)).await;
    assert!(!again.headers.contains_key(header::SET_COOKIE));
    assert_eq!(again.headers[header::CACHE_CONTROL], "no-store");
    let page = get("/page", Some(&cookie)).await;
    assert!(!page.headers.contains_key(header::CACHE_CONTROL));
}

// A POST of `length` bytes that has sent only the first `sent` of them.
fn post(address: SocketAddr, length: usize, sent: usize) -> TcpStream {
    let mut stream = TcpStream::connect(address).unwrap();
    stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let head = format!("POST /echo HTTP/1.1\r\nHost: x\r\nConnection: close\r\nContent-Length: {length}\r\n\r\n");
    stream.write_all(head.as_bytes()).unwrap();
    stream.write_all(&vec![b'x'; sent]).unwrap();
    stream
}

fn status(mut stream: TcpStream) -> String {
    let mut response = Vec::new();
    // A refusal may reset the connection after the response has arrived.
    let _ = stream.read_to_end(&mut response);
    String::from_utf8_lossy(&response).chars().skip(9).take(3).collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn bodies_are_bounded_one_by_one_and_all_together() {
    let booted = engine(Config::default()).boot().unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let options = ServerOptions {
        max_body_bytes: 100,
        max_buffered_bytes: 150,
        ..ServerOptions::default()
    };
    tokio::spawn(serve(booted.http.clone(), listener, options, std::future::pending()));

    tokio::task::spawn_blocking(move || {
        assert_eq!(status(post(address, 101, 101)), "413");
        assert_eq!(status(post(address, 100, 100)), "200");

        // One request part way through its body leaves too little for another.
        let mut slow = post(address, 100, 99);
        std::thread::sleep(Duration::from_millis(500));
        assert_eq!(status(post(address, 100, 100)), "503");
        assert_eq!(status(post(address, 20, 20)), "200");

        slow.write_all(b"x").unwrap();
        assert_eq!(status(slow), "200");
        assert_eq!(status(post(address, 100, 100)), "200");
    })
    .await
    .unwrap();
}

// A GET of `path` on a connection of its own, nothing read yet.
fn get(address: SocketAddr, path: &str) -> TcpStream {
    let mut stream = TcpStream::connect(address).unwrap();
    stream.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    write!(
        stream,
        "GET {path} HTTP/1.1
Host: x

"
    )
    .unwrap();
    stream
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_client_that_does_not_read_or_ask_gives_its_connection_back() {
    let booted = engine(Config::default()).boot().unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    // One connection at a time, so the next waits until this one is given up.
    let options = ServerOptions {
        max_connections: 1,
        header_timeout: Duration::from_secs(1),
        write_timeout: Duration::from_secs(1),
        min_write_rate: u64::MAX,
        ..ServerOptions::default()
    };
    tokio::spawn(serve(booted.http.clone(), listener, options, std::future::pending()));

    tokio::task::spawn_blocking(move || {
        let mut unread = get(address, "/large");
        // Answered only once the first connection has been closed.
        let mut next = get(address, "/page");
        let mut first = [0; 12];
        next.read_exact(&mut first).unwrap();
        assert_eq!(&first, b"HTTP/1.1 200");

        let mut received = Vec::new();
        let _ = unread.read_to_end(&mut received);
        assert!(received.len() < LARGE, "{} bytes", received.len());

        // `next` now asks for nothing more, and is closed in its turn.
        let mut rest = Vec::new();
        next.read_to_end(&mut rest).unwrap();
        assert!(String::from_utf8_lossy(&rest).ends_with("nothing private"));

        // One that reads gets all of it.
        let mut read = get(address, "/large");
        let mut received = Vec::new();
        read.read_to_end(&mut received).unwrap();
        assert!(received.len() > LARGE, "{} bytes", received.len());
    })
    .await
    .unwrap();
}
