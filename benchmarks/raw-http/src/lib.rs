//! What all three servers share, so that they answer identically.

use std::net::SocketAddr;

pub const PLAINTEXT: &str = "Hello, World!";
pub const TEXT_TYPE: &str = "text/plain; charset=utf-8";
pub const JSON_TYPE: &str = "application/json";

#[derive(serde::Serialize)]
pub struct Message {
    pub message: &'static str,
}

#[derive(serde::Serialize)]
pub struct User<'a> {
    pub id: &'a str,
}

/// The first argument, or port 8100 on loopback.
pub fn address() -> SocketAddr {
    std::env::args()
        .nth(1)
        .unwrap_or_else(|| "127.0.0.1:8100".to_owned())
        .parse()
        .expect("an address such as 127.0.0.1:8100")
}
