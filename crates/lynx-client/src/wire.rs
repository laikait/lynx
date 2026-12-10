//! One request over one connection. No pooling: the cost of a handshake is
//! paid for the certainty that the connection goes to the address that was
//! checked.

use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use bytes::Bytes;
use http::header::{CONNECTION, HOST, PROXY_AUTHORIZATION};
use http::{HeaderValue, Uri};
use http_body_util::{BodyExt, Full};
use hyper_util::rt::TokioIo;
use rustls::pki_types::ServerName;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;

use crate::net::is_public;
use crate::proxy::{Proxy, applies, tunnel};
use crate::{Failure, Prepared, Response};

/// How a request goes out.
pub(crate) struct Wire<'a> {
    pub(crate) public_only: bool,
    pub(crate) max_body: usize,
    pub(crate) proxy: Option<&'a Proxy>,
    pub(crate) no_proxy: &'a [String],
    /// With a client certificate; the shared one without.
    pub(crate) tls: Option<&'a Arc<rustls::ClientConfig>>,
    /// A successful answer's body goes to this file instead of memory.
    pub(crate) save_to: Option<&'a Path>,
}

pub(crate) async fn exchange(request: &Prepared, wire: &Wire<'_>) -> Result<Response, Failure> {
    let host = host_of(&request.uri);
    let https = request.uri.scheme_str() == Some("https");
    let port = request.uri.port_u16().unwrap_or(if https { 443 } else { 80 });

    let proxy = wire.proxy.filter(|_| applies(&host, wire.no_proxy));
    // Through a proxy the proxy finds the host, unless the address has to be
    // checked: then it is checked here and the proxy is sent to that very
    // address, not the name.
    let addresses = match (proxy, wire.public_only) {
        (Some(_), false) => Vec::new(),
        _ => resolve(&host, port, wire.public_only).await?,
    };
    let destination = match (wire.public_only, addresses.first()) {
        (true, Some(address)) => address.to_string(),
        _ => request
            .uri
            .authority()
            .map_or_else(|| format!("{host}:{port}"), |a| with_port(a.as_str(), port)),
    };
    let mut tcp = match proxy {
        Some(proxy) => connect(&resolve(&proxy.host, proxy.port, false).await?).await?,
        None => connect(&addresses).await?,
    };

    if https {
        if let Some(proxy) = proxy {
            tunnel(&mut tcp, &destination, proxy).await?;
        }
        let name =
            ServerName::try_from(host.clone()).map_err(|_| Failure::Refused(format!("{host} is not a host name")))?;
        let tls = match wire.tls {
            Some(tls) => tls.clone(),
            None => tls_config()?,
        };
        let stream = TlsConnector::from(tls)
            .connect(name, tcp)
            .await
            .map_err(|e| Failure::Network(format!("the TLS handshake with {host} failed: {e}")))?;
        send(TokioIo::new(stream), request, &host, wire, None).await
    } else {
        // Through a proxy, plain HTTP is sent to it whole, with the full address.
        let target = proxy.map(|proxy| {
            let path = request.uri.path_and_query().map_or("/", |p| p.as_str());
            (format!("http://{destination}{path}"), proxy.authorization.clone())
        });
        send(TokioIo::new(tcp), request, &host, wire, target).await
    }
}

fn with_port(authority: &str, port: u16) -> String {
    let has_port = authority
        .rsplit_once(':')
        .is_some_and(|(_, p)| p.bytes().all(|b| b.is_ascii_digit()))
        && !authority.ends_with(']');
    if has_port {
        authority.to_owned()
    } else {
        format!("{authority}:{port}")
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

fn roots() -> Result<Arc<rustls::RootCertStore>, String> {
    static ROOTS: OnceLock<Result<Arc<rustls::RootCertStore>, String>> = OnceLock::new();
    ROOTS
        .get_or_init(|| {
            let mut roots = rustls::RootCertStore::empty();
            let found = rustls_native_certs::load_native_certs();
            roots.add_parsable_certificates(found.certs);
            if roots.is_empty() {
                return Err("this machine has no trusted certificate authorities".to_owned());
            }
            Ok(Arc::new(roots))
        })
        .clone()
}

fn builder() -> Result<rustls::ConfigBuilder<rustls::ClientConfig, rustls::client::WantsClientCert>, String> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    Ok(rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| e.to_string())?
        .with_root_certificates(roots()?))
}

fn tls_config() -> Result<Arc<rustls::ClientConfig>, Failure> {
    static CONFIG: OnceLock<Result<Arc<rustls::ClientConfig>, String>> = OnceLock::new();
    CONFIG
        .get_or_init(|| {
            let mut config = builder()?.with_no_client_auth();
            config.alpn_protocols = vec![b"http/1.1".to_vec()];
            Ok(Arc::new(config))
        })
        .clone()
        .map_err(Failure::Refused)
}

/// A TLS configuration that shows this certificate chain, proving it with the key:
/// for a service that wants to know which client is calling (mutual TLS).
pub(crate) fn tls_with_identity(certificates: &[u8], key: &[u8]) -> Result<Arc<rustls::ClientConfig>, String> {
    use rustls::pki_types::pem::PemObject;
    use rustls::pki_types::{CertificateDer, PrivateKeyDer};
    let chain = CertificateDer::pem_slice_iter(certificates)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("the client certificate is not PEM: {e}"))?;
    if chain.is_empty() {
        return Err("the client certificate file has no certificate".to_owned());
    }
    let key =
        PrivateKeyDer::from_pem_slice(key).map_err(|e| format!("the client key is not a PEM private key: {e}"))?;
    let mut config = builder()?
        .with_client_auth_cert(chain, key)
        .map_err(|e| format!("the client certificate and key do not go together: {e}"))?;
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(Arc::new(config))
}

async fn send<I>(
    io: I,
    request: &Prepared,
    host: &str,
    wire: &Wire<'_>,
    proxied: Option<(String, Option<HeaderValue>)>,
) -> Result<Response, Failure>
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

    let target = match &proxied {
        Some((absolute, _)) => absolute.as_str(),
        None => request.uri.path_and_query().map_or("/", |p| p.as_str()),
    };
    let mut builder = http::Request::builder().method(request.method.clone()).uri(target);
    let headers = builder.headers_mut().expect("a fresh builder");
    headers.extend(request.headers.clone());
    let authority = request.uri.authority().map_or("", |a| a.as_str());
    headers.insert(
        HOST,
        HeaderValue::from_str(authority).map_err(|_| Failure::Refused(format!("{host} is not a host name")))?,
    );
    headers.insert(CONNECTION, HeaderValue::from_static("close"));
    if let Some((_, Some(authorization))) = proxied {
        headers.insert(PROXY_AUTHORIZATION, authorization);
    }
    let message = builder
        .body(Full::new(request.body.clone()))
        .map_err(|e| Failure::Refused(format!("the request to {host} is not valid: {e}")))?;

    let response = sender
        .send_request(message)
        .await
        .map_err(|e| network("no answer from", &e))?;
    let (parts, mut body) = response.into_parts();
    let max_body = wire.max_body;

    if parts.headers.get(http::header::CONTENT_LENGTH).is_some_and(|length| {
        length
            .to_str()
            .ok()
            .and_then(|l| l.parse::<usize>().ok())
            .is_some_and(|l| l > max_body)
    }) {
        return Err(Failure::Refused(format!("{host} sent more than {max_body} bytes")));
    }
    let mut file = match wire.save_to.filter(|_| parts.status.is_success()) {
        Some(path) => Some(Partial::create(path).await?),
        None => None,
    };
    let mut collected = Vec::new();
    let mut read = 0;
    while let Some(frame) = body.frame().await {
        let frame = frame.map_err(|e| network("the answer was cut short by", &e))?;
        if let Ok(data) = frame.into_data() {
            if read + data.len() > max_body {
                return Err(Failure::Refused(format!("{host} sent more than {max_body} bytes")));
            }
            read += data.len();
            match &mut file {
                Some(file) => file.write(&data).await?,
                None => collected.extend_from_slice(&data),
            }
        }
    }
    if let Some(file) = file {
        file.finish().await?;
    }
    Ok(Response::new(
        parts.status,
        parts.headers,
        Bytes::from(collected),
        host.to_owned(),
    ))
}

/// A file being written next to where it goes, put in place only once it is whole:
/// a download cut short leaves what was there before.
pub(crate) struct Partial {
    file: Option<tokio::fs::File>,
    part: PathBuf,
    path: PathBuf,
}

impl Partial {
    pub(crate) async fn create(path: &Path) -> Result<Self, Failure> {
        let mut name = path.file_name().unwrap_or_default().to_os_string();
        name.push(".part");
        let part = path.with_file_name(name);
        let file = tokio::fs::File::create(&part)
            .await
            .map_err(|e| Failure::Refused(format!("cannot write {}: {e}", part.display())))?;
        Ok(Self {
            file: Some(file),
            part,
            path: path.to_owned(),
        })
    }

    pub(crate) async fn write(&mut self, data: &[u8]) -> Result<(), Failure> {
        let file = self.file.as_mut().expect("open until finished");
        file.write_all(data)
            .await
            .map_err(|e| Failure::Refused(format!("cannot write {}: {e}", self.part.display())))
    }

    pub(crate) async fn finish(mut self) -> Result<(), Failure> {
        let mut file = self.file.take().expect("finished once");
        let done = async {
            file.flush().await?;
            file.sync_all().await?;
            drop(file);
            tokio::fs::rename(&self.part, &self.path).await
        };
        done.await
            .map_err(|e| Failure::Refused(format!("cannot write {}: {e}", self.path.display())))
    }
}

impl Drop for Partial {
    fn drop(&mut self) {
        // Not finished: what was written is no good.
        if self.file.take().is_some() {
            let _ = std::fs::remove_file(&self.part);
        }
    }
}
