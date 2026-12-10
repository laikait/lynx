//! An HTTP proxy that requests go through: an egress proxy in front of the
//! machine. HTTPS goes through a `CONNECT` tunnel, so the proxy sees only where it
//! goes; HTTP is sent to the proxy whole.

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use http::HeaderValue;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

use crate::Failure;

/// How long a proxy's answer to `CONNECT` may be.
const LONGEST_ANSWER: usize = 8192;

#[derive(Clone)]
pub(crate) struct Proxy {
    pub(crate) host: String,
    pub(crate) port: u16,
    pub(crate) authorization: Option<HeaderValue>,
}

impl Proxy {
    /// `http://host:port`, or `http://user:password@host:port`, the user and the
    /// password percent-encoded.
    pub(crate) fn parse(url: &str) -> Result<Self, String> {
        let rest = url
            .strip_prefix("http://")
            .ok_or("a proxy is an http:// address: an HTTPS proxy is not supported")?;
        let rest = rest.trim_end_matches('/');
        if rest.contains(['/', '?', '#']) {
            return Err("a proxy address has no path".to_owned());
        }
        let (user, address) = match rest.rsplit_once('@') {
            Some((user, address)) => (Some(user), address),
            None => (None, rest),
        };
        let (host, port) = match address.rsplit_once(':') {
            Some((host, port)) if !host.ends_with(']') || address.starts_with('[') => (
                host,
                port.parse::<u16>().map_err(|_| "the proxy's port is not a number")?,
            ),
            _ => (address, 80),
        };
        let host = host.trim_matches(['[', ']']).to_owned();
        if host.is_empty() {
            return Err("the proxy has no host".to_owned());
        }
        let authorization = match user {
            None => None,
            Some(user) => {
                let decoded = percent_encoding::percent_decode_str(user)
                    .decode_utf8()
                    .map_err(|_| "the proxy's user is not UTF-8")?;
                let mut value = HeaderValue::from_str(&format!("Basic {}", STANDARD.encode(decoded.as_bytes())))
                    .map_err(|_| "the proxy's user cannot be sent")?;
                value.set_sensitive(true);
                Some(value)
            }
        };
        Ok(Self {
            host,
            port,
            authorization,
        })
    }
}

/// Whether a request to `host` goes through the proxy. `skip` names the hosts that
/// are reached directly: a name, a `.domain` and everything under it, or `*`.
pub(crate) fn applies(host: &str, skip: &[String]) -> bool {
    let host = host.to_ascii_lowercase();
    !skip.iter().any(|skip| {
        skip == "*" || *skip == host || (skip.starts_with('.') && (host.ends_with(skip.as_str()) || host == skip[1..]))
    })
}

/// Asks the proxy for a tunnel to `destination` (`host:port`).
pub(crate) async fn tunnel(stream: &mut TcpStream, destination: &str, proxy: &Proxy) -> Result<(), Failure> {
    let mut head = format!("CONNECT {destination} HTTP/1.1\r\nHost: {destination}\r\n");
    if let Some(authorization) = &proxy.authorization {
        let value = authorization
            .to_str()
            .map_err(|_| Failure::Refused("the proxy's user cannot be sent".to_owned()))?;
        head.push_str(&format!("Proxy-Authorization: {value}\r\n"));
    }
    head.push_str("\r\n");
    let failed = |e: std::io::Error| Failure::Network(format!("the proxy {}: {e}", proxy.host));
    stream.write_all(head.as_bytes()).await.map_err(failed)?;
    // A byte at a time: what comes after the answer is the tunnel's, and must not
    // be read here.
    let mut answer = Vec::new();
    while !answer.ends_with(b"\r\n\r\n") {
        if answer.len() >= LONGEST_ANSWER {
            return Err(Failure::Refused(format!(
                "the proxy {} sent too long an answer",
                proxy.host
            )));
        }
        let mut byte = [0u8; 1];
        if stream.read(&mut byte).await.map_err(failed)? == 0 {
            return Err(Failure::Network(format!(
                "the proxy {} closed the connection",
                proxy.host
            )));
        }
        answer.push(byte[0]);
    }
    let status = String::from_utf8_lossy(&answer);
    let code = status.split_whitespace().nth(1).unwrap_or("");
    match code {
        c if c.starts_with('2') => Ok(()),
        "407" => Err(Failure::Refused(format!(
            "the proxy {} wants credentials, or refused the ones given",
            proxy.host
        ))),
        other => Err(Failure::Refused(format!(
            "the proxy {} would not connect: {other}",
            proxy.host
        ))),
    }
}
