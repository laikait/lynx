//! Bodies that are not held whole in memory: a response made of pieces
//! (`Response::streamed`), and a request body read piece by piece
//! (`Route::stream_body`, `Request::take_stream`).

use std::io;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

use bytes::Bytes;
use http_body_util::{BodyExt, LengthLimitError, Limited};
use hyper::body::{Body, Frame, Incoming, SizeHint};
use lynx_core::{BoxFuture, Error, Result};

/// The pieces of a response body, in order. The body's length is given up front
/// (`Content-Length`), so a stream that ends short or runs long breaks the
/// connection rather than sending a wrong body.
pub trait BodyStream: Send {
    /// The next piece, or `None` at the end. An error ends the response by
    /// closing the connection: the status line has been sent by then.
    fn next(&mut self) -> BoxFuture<'_, Result<Option<Bytes>>>;
}

/// A request body read piece by piece, on a route that asks for it with
/// `stream_body`: nothing is held in memory but the piece being read. The
/// route's limit is counted as the pieces arrive.
pub struct RequestStream {
    body: Limited<Incoming>,
    idle: Duration,
    read: u64,
}

impl RequestStream {
    pub(crate) fn new(body: Incoming, limit: usize, idle: Duration) -> Self {
        Self {
            body: Limited::new(body, limit),
            idle,
            read: 0,
        }
    }

    /// How many bytes have arrived so far.
    pub fn read(&self) -> u64 {
        self.read
    }

    /// The next piece, or `None` after the last. A body past the route's limit
    /// is a 413, one that stalls for `http.stream_idle_timeout` a 408, and one
    /// that breaks off a 400.
    pub async fn next(&mut self) -> Result<Option<Bytes>> {
        loop {
            let frame = tokio::time::timeout(self.idle, self.body.frame())
                .await
                .map_err(|_| Error::http(408, "The request body stopped arriving."))?;
            let Some(frame) = frame else {
                return Ok(None);
            };
            let frame = frame.map_err(|error| {
                if error.is::<LengthLimitError>() {
                    Error::http(413, "The request body is too large.")
                } else {
                    Error::http(400, "The request body could not be read.")
                }
            })?;
            // Trailers and the like are not data.
            if let Ok(data) = frame.into_data() {
                if data.is_empty() {
                    continue;
                }
                self.read += data.len() as u64;
                return Ok(Some(data));
            }
        }
    }
}

// What the server sends: a body in one piece, or a stream of known length.
pub(crate) enum Out {
    Whole(Option<Bytes>),
    Stream(Streaming),
}

type Step = (Box<dyn BodyStream>, Result<Option<Bytes>>);

pub(crate) struct Streaming {
    source: Option<Box<dyn BodyStream>>,
    pending: Option<BoxFuture<'static, Step>>,
    left: u64,
}

impl Out {
    pub(crate) fn whole(body: Bytes) -> Self {
        Self::Whole((!body.is_empty()).then_some(body))
    }

    pub(crate) fn stream(length: u64, source: Box<dyn BodyStream>) -> Self {
        Self::Stream(Streaming {
            source: Some(source),
            pending: None,
            left: length,
        })
    }
}

fn broken(why: &str) -> io::Error {
    io::Error::other(why.to_owned())
}

impl Body for Out {
    type Data = Bytes;
    type Error = io::Error;

    fn poll_frame(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<io::Result<Frame<Bytes>>>> {
        match &mut *self {
            Out::Whole(body) => Poll::Ready(body.take().map(|body| Ok(Frame::data(body)))),
            Out::Stream(stream) => loop {
                if stream.pending.is_none() {
                    let Some(mut source) = stream.source.take() else {
                        return Poll::Ready(None);
                    };
                    stream.pending = Some(Box::pin(async move {
                        let piece = source.next().await;
                        (source, piece)
                    }));
                }
                let pending = stream.pending.as_mut().expect("just made");
                let (source, piece) = match pending.as_mut().poll(cx) {
                    Poll::Pending => return Poll::Pending,
                    Poll::Ready(step) => step,
                };
                stream.pending = None;
                match piece {
                    Err(error) => {
                        tracing::warn!(%error, "a streamed response failed part way");
                        return Poll::Ready(Some(Err(broken("the response body could not be read"))));
                    }
                    Ok(None) if stream.left > 0 => {
                        tracing::warn!(missing = stream.left, "a streamed response ended short");
                        return Poll::Ready(Some(Err(broken("the response body ended short"))));
                    }
                    Ok(None) => return Poll::Ready(None),
                    Ok(Some(piece)) if piece.is_empty() => stream.source = Some(source),
                    Ok(Some(piece)) => {
                        let Some(left) = stream.left.checked_sub(piece.len() as u64) else {
                            tracing::warn!("a streamed response ran past its length");
                            return Poll::Ready(Some(Err(broken("the response body ran long"))));
                        };
                        stream.left = left;
                        stream.source = Some(source);
                        return Poll::Ready(Some(Ok(Frame::data(piece))));
                    }
                }
            },
        }
    }

    fn is_end_stream(&self) -> bool {
        match self {
            Out::Whole(body) => body.is_none(),
            Out::Stream(stream) => stream.left == 0 && stream.pending.is_none() && stream.source.is_none(),
        }
    }

    fn size_hint(&self) -> SizeHint {
        match self {
            Out::Whole(body) => SizeHint::with_exact(body.as_ref().map_or(0, |b| b.len() as u64)),
            Out::Stream(stream) => SizeHint::with_exact(stream.left),
        }
    }
}

#[cfg(test)]
mod tests {
    use http_body_util::BodyExt;

    use super::*;

    struct Pieces(Vec<&'static str>);

    impl BodyStream for Pieces {
        fn next(&mut self) -> BoxFuture<'_, Result<Option<Bytes>>> {
            Box::pin(async move { Ok((!self.0.is_empty()).then(|| Bytes::from(self.0.remove(0)))) })
        }
    }

    async fn collect(length: u64, pieces: Vec<&'static str>) -> io::Result<Bytes> {
        Out::stream(length, Box::new(Pieces(pieces)))
            .collect()
            .await
            .map(|c| c.to_bytes())
    }

    #[tokio::test]
    async fn a_stream_of_the_length_given_is_sent_whole() {
        assert_eq!(collect(7, vec!["abc", "", "defg"]).await.unwrap(), "abcdefg");
        assert_eq!(collect(0, vec![]).await.unwrap(), "");
        assert_eq!(Out::stream(7, Box::new(Pieces(vec![]))).size_hint().exact(), Some(7));
    }

    #[tokio::test]
    async fn a_stream_that_ends_short_or_runs_long_breaks_the_response() {
        assert!(collect(8, vec!["abc", "defg"]).await.is_err());
        assert!(collect(5, vec!["abc", "defg"]).await.is_err());
    }
}
