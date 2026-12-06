//! One request over one connection. No pooling: the cost of a handshake is
//! paid for the certainty that the connection goes to the address that was
//! checked.

use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, OnceLock};

use bytes::Bytes;
use http::header::{CONNECTION, HOST};
use http::{HeaderValue, Uri};
use http_body_util::{BodyExt, Full};
use hyper_util::rt::TokioIo;
use rustls::pki_types::ServerName;
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;

use crate::net::is_public;
use crate::{Failure, Prepared, Response};

pub(crate) async fn exchange(request: &Prepared, public_only: bool, max_body: usize) -> Result<Response, Failure> {
    let host = host_of(&request.uri);
    let https = request.uri.scheme_str() == Some("https");
    let port = request.uri.port_u16().unwrap_or(if https { 443 } else { 80 });

    let addresses = resolve(&host, port, public_only).await?;
    let tcp = connect(&addresses).await?;

    if https {
        let name =
            ServerName::try_from(host.clone()).map_err(|_| Failure::Refused(format!("{host} is not a host name")))?;
        let tls = tls_config()?;
        let stream = TlsConnector::from(tls)
            .connect(name, tcp)
            .await
            .map_err(|e| Failure::Network(format!("the TLS handshake with {host} failed: {e}")))?;
        send(TokioIo::new(stream), request, &host, max_body).await
    } else {
        send(TokioIo::new(tcp), request, &host, max_body).await
    }
}

/// The host without the brackets of an IPv6 literal.
pub(crate) fn host_of(uri: &Uri) -> String {
    uri.host().unwrap_or_default().trim_matches(['[', ']']).to_owned()
}

async fn resolve(host: &str, port: u16, public_only: bool) -> Result<Vec<SocketAddr>, Failure> {
    let addresses: Vec<SocketAddr> = match host.parse::<IpAddr>() {
        Ok(ip) => vec![SocketAddr::new(ip, port)],
        Err(_) => tokio::net::lookup_host((host, port))
            .await
            .map_err(|_| Failure::Network(format!("{host} cannot be resolved")))?
            .collect(),
    };
    if addresses.is_empty() {
        return Err(Failure::Network(format!("{host} has no address")));
    }
    // Every address, not the first: whichever is tried must be fit to be.
    if public_only && let Some(bad) = addresses.iter().find(|a| !is_public(a.ip())) {
        return Err(Failure::Refused(format!(
            "{host} is {}, which is not on the public internet",
            bad.ip()
        )));
    }
    Ok(addresses)
}

async fn connect(addresses: &[SocketAddr]) -> Result<TcpStream, Failure> {
    let mut last = None;
    for address in addresses {
        match TcpStream::connect(address).await {
            Ok(stream) => {
                // A request is one write; waiting to fill a packet only delays it.
                let _ = stream.set_nodelay(true);
                return Ok(stream);
            }
            Err(e) => last = Some(e),
        }
    }
    Err(Failure::Network(match last {
        Some(e) => format!("no connection: {e}"),
        None => "no connection".to_owned(),
    }))
}

fn tls_config() -> Result<Arc<rustls::ClientConfig>, Failure> {
    static CONFIG: OnceLock<Result<Arc<rustls::ClientConfig>, String>> = OnceLock::new();
    CONFIG
        .get_or_init(|| {
            let mut roots = rustls::RootCertStore::empty();
            let found = rustls_native_certs::load_native_certs();
            roots.add_parsable_certificates(found.certs);
            if roots.is_empty() {
                return Err("this machine has no trusted certificate authorities".to_owned());
            }
            let provider = Arc::new(rustls::crypto::ring::default_provider());
            let mut config = rustls::ClientConfig::builder_with_provider(provider)
                .with_safe_default_protocol_versions()
                .map_err(|e| e.to_string())?
                .with_root_certificates(roots)
                .with_no_client_auth();
            config.alpn_protocols = vec![b"http/1.1".to_vec()];
            Ok(Arc::new(config))
        })
        .clone()
        .map_err(Failure::Refused)
}

async fn send<I>(io: I, request: &Prepared, host: &str, max_body: usize) -> Result<Response, Failure>
where
    I: hyper::rt::Read + hyper::rt::Write + Unpin + Send + 'static,
{
    let network = |what: &str, e: &dyn std::fmt::Display| Failure::Network(format!("{what} {host}: {e}"));
    let (mut sender, connection) = hyper::client::conn::http1::handshake::<_, Full<Bytes>>(io)
        .await
        .map_err(|e| network("could not talk to", &e))?;
    // The connection is closed after one answer, which ends this task.
    tokio::spawn(async move {
        let _ = connection.await;
    });

    let mut builder = http::Request::builder()
        .method(request.method.clone())
        .uri(request.uri.path_and_query().map_or("/", |p| p.as_str()));
    let headers = builder.headers_mut().expect("a fresh builder");
    headers.extend(request.headers.clone());
    let authority = request.uri.authority().map_or("", |a| a.as_str());
    headers.insert(
        HOST,
        HeaderValue::from_str(authority).map_err(|_| Failure::Refused(format!("{host} is not a host name")))?,
    );
    headers.insert(CONNECTION, HeaderValue::from_static("close"));
    let message = builder
        .body(Full::new(request.body.clone()))
        .map_err(|e| Failure::Refused(format!("the request to {host} is not valid: {e}")))?;

    let response = sender
        .send_request(message)
        .await
        .map_err(|e| network("no answer from", &e))?;
    let (parts, mut body) = response.into_parts();

    if parts.headers.get(http::header::CONTENT_LENGTH).is_some_and(|length| {
        length
            .to_str()
            .ok()
            .and_then(|l| l.parse::<usize>().ok())
            .is_some_and(|l| l > max_body)
    }) {
        return Err(Failure::Refused(format!("{host} sent more than {max_body} bytes")));
    }
    let mut collected = Vec::new();
    while let Some(frame) = body.frame().await {
        let frame = frame.map_err(|e| network("the answer was cut short by", &e))?;
        if let Ok(data) = frame.into_data() {
            if collected.len() + data.len() > max_body {
                return Err(Failure::Refused(format!("{host} sent more than {max_body} bytes")));
            }
            collected.extend_from_slice(&data);
        }
    }
    Ok(Response::new(
        parts.status,
        parts.headers,
        Bytes::from(collected),
        host.to_owned(),
    ))
}
