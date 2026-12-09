//! A route's own body limit, through the real server: the body is counted
//! as it arrives, against the limit of the route it is for.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::time::Duration;

use lynx::{Config, Engine, ModuleContext, Request, Response, ServerOptions, serve};

fn routes(m: &mut ModuleContext) {
    m.routes(|r| {
        r.post("/plain", |request: Request| async move {
            Ok(Response::text(request.body.len().to_string()))
        })
        .without_csrf();
        r.post("/upload", |request: Request| async move {
            Ok(Response::text(request.body.len().to_string()))
        })
        .without_csrf()
        .max_body(1000);
        r.post("/note", |request: Request| async move {
            Ok(Response::text(request.body.len().to_string()))
        })
        .without_csrf()
        .max_body(10);
    });
}

fn post(address: SocketAddr, path: &str, length: usize) -> String {
    let mut stream = TcpStream::connect(address).unwrap();
    stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let head = format!("POST {path} HTTP/1.1\r\nHost: x\r\nConnection: close\r\nContent-Length: {length}\r\n\r\n");
    stream.write_all(head.as_bytes()).unwrap();
    stream.write_all(&vec![b'x'; length]).unwrap();
    let mut response = Vec::new();
    // A refusal may reset the connection after the response has arrived.
    let _ = stream.read_to_end(&mut response);
    let text = String::from_utf8_lossy(&response).into_owned();
    let status: String = text.chars().skip(9).take(3).collect();
    format!("{status} {}", text.rsplit("\r\n\r\n").next().unwrap_or(""))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_route_takes_the_body_it_says_and_the_rest_the_general_limit() {
    let booted = Engine::new(Config::default(), "templates")
        .module("Probe", routes)
        .boot()
        .unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let options = ServerOptions {
        max_body_bytes: 100,
        max_buffered_bytes: 150,
        ..ServerOptions::default()
    };
    tokio::spawn(serve(booted.http.clone(), listener, options, std::future::pending()));

    tokio::task::spawn_blocking(move || {
        let status = |path: &str, length: usize| post(address, path, length)[..3].to_owned();
        // The general limit.
        assert_eq!(status("/plain", 100), "200");
        assert_eq!(status("/plain", 101), "413");
        // More, though more than the general limit and the shared budget.
        assert_eq!(post(address, "/upload", 1000), "200 1000");
        assert_eq!(status("/upload", 1001), "413");
        // Less.
        assert_eq!(post(address, "/note", 10), "200 10");
        assert_eq!(status("/note", 11), "413");
        // No route: the general limit, and then the 404.
        assert_eq!(status("/nowhere", 101), "413");
        assert_eq!(status("/nowhere", 50), "404");
    })
    .await
    .unwrap();
}
