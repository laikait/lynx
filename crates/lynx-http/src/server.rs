use std::convert::Infallible;
use std::future::Future;
use std::net::IpAddr;
use std::sync::Arc;
use std::time::Duration;

use bytes::BytesMut;
use http_body_util::{BodyExt, LengthLimitError, Limited};
use hyper::body::{Bytes, Incoming};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::{TokioIo, TokioTimer};
use hyper_util::server::graceful::GracefulShutdown;
use tokio::net::TcpListener;
use tokio::sync::{Semaphore, SemaphorePermit};

use crate::pipeline::Ids;
use crate::pipeline::document;
use crate::stream::{Out, RequestStream};
use crate::timed::Timed;
use crate::{HttpApp, Request, Response};
use http::StatusCode;

#[derive(Clone, Copy)]
pub struct ServerOptions {
    /// The largest request body, unless the route says otherwise; past it, a 413.
    pub max_body_bytes: usize,
    /// The memory the bodies of all requests in progress may take together; past
    /// it, a 503. Never less than one body.
    pub max_buffered_bytes: usize,
    pub max_connections: usize,
    pub header_timeout: Duration,
    /// Covers reading the body and running the handler. A handler that exceeds
    /// it is dropped, which rolls back its open transaction.
    pub request_timeout: Duration,
    /// For a route that reads its body piece by piece (`stream_body`): all the
    /// time the request may take, body included.
    pub stream_timeout: Duration,
    /// For such a body: how long it may go without a piece arriving; past it, a 408.
    pub stream_idle_timeout: Duration,
    /// For a response the client is slow to read: how long it has once the
    /// server has had to wait for it, besides what `min_write_rate` gives.
    pub write_timeout: Duration,
    /// Bytes a second. A response is given the time its size takes at this rate.
    pub min_write_rate: u64,
    pub shutdown_timeout: Duration,
}

impl Default for ServerOptions {
    fn default() -> Self {
        Self {
            max_body_bytes: 1024 * 1024,
            max_buffered_bytes: 128 * 1024 * 1024,
            max_connections: 10_000,
            header_timeout: Duration::from_secs(10),
            request_timeout: Duration::from_secs(30),
            stream_timeout: Duration::from_secs(3600),
            stream_idle_timeout: Duration::from_secs(30),
            write_timeout: Duration::from_secs(30),
            min_write_rate: 8 * 1024,
            shutdown_timeout: Duration::from_secs(10),
        }
    }
}

/// Serves until `shutdown` completes, then lets open requests finish.
pub async fn serve(
    app: Arc<HttpApp>,
    listener: TcpListener,
    options: ServerOptions,
    shutdown: impl Future<Output = ()> + Send,
) -> std::io::Result<()> {
    let connections = Arc::new(Semaphore::new(options.max_connections));
    let graceful = GracefulShutdown::new();
    let budget = options.max_buffered_bytes.max(app.largest_body(options.max_body_bytes));
    let budget = Arc::new(Semaphore::new(budget.min(Semaphore::MAX_PERMITS)));
    let mut shutdown = std::pin::pin!(shutdown);

    loop {
        let (permit, accepted) = tokio::select! {
            accepted = async {
                let permit = connections.clone().acquire_owned().await.expect("never closed");
                (permit, listener.accept().await)
            } => accepted,
            () = &mut shutdown => break,
        };
        let (stream, peer) = match accepted {
            Ok(accepted) => accepted,
            // Out of file descriptors and the like: back off rather than spin.
            Err(error) => {
                tracing::warn!(%error, "accept failed");
                tokio::time::sleep(Duration::from_millis(100)).await;
                continue;
            }
        };
        if let Err(error) = stream.set_nodelay(true) {
            tracing::debug!(%error, "could not disable Nagle");
        }

        let app = app.clone();
        let budget = budget.clone();
        let service = service_fn(move |request| respond(app.clone(), options, budget.clone(), peer.ip(), request));
        let stream = Timed::new(stream, options.write_timeout, options.min_write_rate);
        let connection = http1::Builder::new()
            .timer(TokioTimer::new())
            .header_read_timeout(options.header_timeout)
            .serve_connection(TokioIo::new(stream), service);
        let connection = graceful.watch(connection);
        tokio::spawn(async move {
            if let Err(error) = connection.await {
                tracing::debug!(%error, "connection ended with an error");
            }
            drop(permit);
        });
    }

    drop(listener);
    if tokio::time::timeout(options.shutdown_timeout, graceful.shutdown())
        .await
        .is_err()
    {
        tracing::warn!("some connections did not finish in time");
    }
    Ok(())
}

async fn respond(
    app: Arc<HttpApp>,
    options: ServerOptions,
    budget: Arc<Semaphore>,
    peer: IpAddr,
    request: hyper::Request<Incoming>,
) -> Result<hyper::Response<Out>, Infallible> {
    let (parts, body) = request.into_parts();
    let target = parts.uri.path_and_query().map_or("/", |p| p.as_str());
    let Ok(mut request) = Request::new(parts.method, target) else {
        let response = app.protected(document(400, "Bad Request", false), &Ids::new());
        return Ok(into_hyper(response));
    };
    request.peer = Some(peer);
    request.headers = parts.headers;
    // Known before the body is read, so that every answer carries it.
    let ids = app.identify(&request);
    let (limit, streamed) = app.body_rule(&request, options.max_body_bytes);
    let work = async {
        if streamed {
            // Refused at once when it says it is too large, before it is read.
            let declared = request
                .headers
                .get(http::header::CONTENT_LENGTH)
                .and_then(|value| value.to_str().ok())
                .and_then(|value| value.parse::<u64>().ok());
            if declared.is_some_and(|length| length > limit as u64) {
                return app.protected(document(413, "Payload Too Large", request.wants_json()), &ids);
            }
            request.stream = Some(RequestStream::new(body, limit, options.stream_idle_timeout));
            return app.handle(request).await;
        }
        // `_held` counts the body against the budget until the request is over.
        let (bytes, _held) = match buffer(body, limit, &budget).await {
            Ok(buffered) => buffered,
            Err(status) => {
                let reason = StatusCode::from_u16(status).ok().and_then(|s| s.canonical_reason());
                return app.protected(document(status, reason.unwrap_or("Error"), request.wants_json()), &ids);
            }
        };
        request.body = bytes;
        app.handle(request).await
    };
    let timeout = if streamed {
        options.stream_timeout
    } else {
        options.request_timeout
    };
    let response = tokio::time::timeout(timeout, work).await.unwrap_or_else(|_| {
        tracing::warn!(request_id = %ids.request, correlation_id = %ids.correlation, "request timed out");
        app.protected(document(503, "Service Unavailable", false), &ids)
    });
    Ok(into_hyper(response))
}

// The whole body, or the status that refuses it. Bytes are counted as they
// arrive, so a body only claimed takes nothing.
async fn buffer(body: Incoming, limit: usize, budget: &Semaphore) -> Result<(Bytes, Option<SemaphorePermit<'_>>), u16> {
    let mut body = Limited::new(body, limit);
    // Nothing is taken from the shared budget until there is a body.
    let mut held: Option<SemaphorePermit<'_>> = None;
    let mut pieces = Pieces::default();
    while let Some(frame) = body.frame().await {
        let frame = frame.map_err(|e| if e.is::<LengthLimitError>() { 413u16 } else { 400 })?;
        if let Ok(data) = frame.into_data() {
            let size = u32::try_from(data.len()).map_err(|_| 413u16)?;
            // Waiting could leave every request holding part and none finishing.
            let more = budget.try_acquire_many(size).map_err(|_| 503u16)?;
            match &mut held {
                Some(held) => held.merge(more),
                None => held = Some(more),
            }
            pieces.push(data);
        }
    }
    Ok((pieces.join(), held))
}

// Below this, a piece is copied rather than kept: thousands of tiny ones would
// hold far more memory than the budget counts.
const SMALL_PIECE: usize = 4096;

// A body as it arrives. It is joined once, at the end: growing one buffer instead
// copies a large body over and over.
#[derive(Default)]
struct Pieces {
    whole: Vec<Bytes>,
    small: BytesMut,
}

impl Pieces {
    fn push(&mut self, data: Bytes) {
        if data.len() < SMALL_PIECE {
            self.small.extend_from_slice(&data);
            if self.small.len() >= SMALL_PIECE {
                self.flush();
            }
        } else {
            self.flush();
            self.whole.push(data);
        }
    }

    fn flush(&mut self) {
        if !self.small.is_empty() {
            self.whole.push(Bytes::copy_from_slice(&self.small));
            self.small.clear();
        }
    }

    fn join(mut self) -> Bytes {
        self.flush();
        if self.whole.len() <= 1 {
            return self.whole.pop().unwrap_or_default();
        }
        let mut bytes = BytesMut::with_capacity(self.whole.iter().map(Bytes::len).sum());
        for piece in &self.whole {
            bytes.extend_from_slice(piece);
        }
        bytes.freeze()
    }
}

fn into_hyper(response: Response) -> hyper::Response<Out> {
    let body = match response.stream {
        Some(streamed) => Out::stream(
            streamed.length,
            streamed
                .source
                .into_inner()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        ),
        None => Out::whole(response.body),
    };
    let mut out = hyper::Response::new(body);
    *out.status_mut() = response.status;
    *out.headers_mut() = response.headers;
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pieces_join_in_order_and_tiny_ones_are_merged() {
        let sizes = [1, 1, SMALL_PIECE, 3, SMALL_PIECE * 2, 0, 7].into_iter();
        let sizes = sizes.chain(std::iter::repeat_n(1, SMALL_PIECE * 3));
        let (mut pieces, mut sent) = (Pieces::default(), Vec::new());
        for (n, size) in sizes.enumerate() {
            let data = vec![n as u8; size];
            sent.extend_from_slice(&data);
            pieces.push(data.into());
        }
        assert!(pieces.whole.len() < 10, "{} pieces", pieces.whole.len());
        assert_eq!(pieces.join(), sent);
        assert!(Pieces::default().join().is_empty());
    }
}
