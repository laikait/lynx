//! A connection that gives up on a client reading its response too slowly.

use std::io::{self, IoSlice};
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::time::{Instant, Sleep, sleep_until};

// The most offered to the system at once. Windows takes a whole buffer of any
// size when none is waiting, so that a large write would never have to wait.
const MOST: usize = 64 * 1024;

/// Once a write has had to wait, what is being sent must be gone within the
/// allowance plus the time its size takes at the minimum rate. A client that
/// takes a few bytes now and then gets no more time for it.
pub(crate) struct Timed<S> {
    stream: S,
    allowance: Duration,
    /// Bytes a second.
    rate: u64,
    /// Accepted since everything was last sent. Much of it may still be in the
    /// system's buffer, so it counts towards the time even when taken at once.
    written: u64,
    /// Made only when a write waits, so a client that keeps up costs nothing.
    waiting: Option<(Instant, Pin<Box<Sleep>>)>,
}

impl<S> Timed<S> {
    pub(crate) fn new(stream: S, allowance: Duration, rate: u64) -> Self {
        Self {
            stream,
            allowance,
            rate: rate.max(1),
            written: 0,
            waiting: None,
        }
    }

    // The stream could not take more: fails if that has gone on too long.
    fn wait<T>(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<T>> {
        let earned = Duration::from_secs(self.written / self.rate);
        let allowed = self.allowance.saturating_add(earned);
        let (since, sleep) = self.waiting.get_or_insert_with(|| {
            let now = Instant::now();
            (now, Box::pin(sleep_until(now)))
        });
        // Past the end of the clock is as good as never.
        let deadline = since.checked_add(allowed);
        let Some(deadline) = deadline else {
            return Poll::Pending;
        };
        if sleep.deadline() != deadline {
            sleep.as_mut().reset(deadline);
        }
        match sleep.as_mut().poll(cx) {
            Poll::Ready(()) => Poll::Ready(Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "the client read too slowly",
            ))),
            Poll::Pending => Poll::Pending,
        }
    }

    fn wrote(&mut self, cx: &mut Context<'_>, result: Poll<io::Result<usize>>) -> Poll<io::Result<usize>> {
        match result {
            Poll::Ready(Ok(n)) => {
                self.written = self.written.saturating_add(n as u64);
                Poll::Ready(Ok(n))
            }
            Poll::Pending => self.wait(cx),
            error => error,
        }
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for Timed<S> {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_read(cx, buf)
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for Timed<S> {
    fn poll_write(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        let buf = &buf[..buf.len().min(MOST)];
        let result = Pin::new(&mut self.stream).poll_write(cx, buf);
        self.wrote(cx, result)
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        if bufs.iter().map(|b| b.len()).sum::<usize>() > MOST {
            // Hyper comes back with what is left.
            let first = bufs.iter().find(|b| !b.is_empty()).map_or(&[][..], |b| b);
            return self.poll_write(cx, first);
        }
        let result = Pin::new(&mut self.stream).poll_write_vectored(cx, bufs);
        self.wrote(cx, result)
    }

    fn is_write_vectored(&self) -> bool {
        self.stream.is_write_vectored()
    }

    // Hyper flushes when it has nothing left to write, which ends the wait.
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match Pin::new(&mut self.stream).poll_flush(cx) {
            Poll::Ready(result) => {
                self.written = 0;
                self.waiting = None;
                Poll::Ready(result)
            }
            Poll::Pending => self.wait(cx),
        }
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match Pin::new(&mut self.stream).poll_shutdown(cx) {
            Poll::Pending => self.wait(cx),
            done => done,
        }
    }
}

#[cfg(test)]
mod tests {
    use tokio::io::{AsyncReadExt, AsyncWriteExt, duplex};

    use super::*;

    // A pipe holding 1 KiB stands for the system's buffer. Writes `size` bytes
    // to a reader taking `step` of them each second.
    async fn send(size: usize, step: usize) -> (io::Result<()>, Duration) {
        let (near, mut far) = duplex(1024);
        let mut timed = Timed::new(near, Duration::from_secs(10), 100);
        let reader = tokio::spawn(async move {
            let mut buffer = vec![0; step.max(1)];
            loop {
                tokio::time::sleep(Duration::from_secs(1)).await;
                if step > 0 && far.read(&mut buffer).await.unwrap_or(0) == 0 {
                    break;
                }
            }
        });
        let start = Instant::now();
        let sent = async {
            timed.write_all(&vec![0; size]).await?;
            timed.flush().await
        };
        let sent = sent.await;
        reader.abort();
        (sent, start.elapsed())
    }

    #[tokio::test(start_paused = true)]
    async fn a_reader_above_the_rate_gets_all_of_it_however_long_it_takes() {
        let (sent, took) = send(64 * 1024, 512).await;
        sent.unwrap();
        assert!(took > Duration::from_secs(100), "{took:?}");
    }

    #[tokio::test(start_paused = true)]
    async fn a_reader_that_stops_or_only_trickles_is_given_up_on() {
        for step in [0, 1] {
            let (sent, took) = send(64 * 1024, step).await;
            assert_eq!(sent.unwrap_err().kind(), io::ErrorKind::TimedOut, "{step}");
            // The allowance and what the first 1 KiB earned.
            assert!(
                (Duration::from_secs(20)..Duration::from_secs(25)).contains(&took),
                "{took:?}"
            );
        }
    }
}
