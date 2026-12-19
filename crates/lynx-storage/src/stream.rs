//! Files read and written piece by piece, so that a file larger than memory
//! can be kept, read and copied.

use std::sync::Arc;

use bytes::{Bytes, BytesMut};
use lynx_core::{BoxFuture, Error, Result};

use crate::Driver;

/// How much a [`Reader`] hands back at once, at most, from a folder or memory.
pub const CHUNK: usize = 1024 * 1024;

/// A file being read: what a driver gives [`Reader`].
pub trait Source: Send {
    /// The size of the file when it was opened.
    fn size(&self) -> u64;

    /// The next piece, or `None` at the end. A file that is shorter or has been
    /// replaced since it was opened is an error, never a mixture of two files.
    fn next(&mut self) -> BoxFuture<'_, Result<Option<Bytes>>>;

    /// Limits what is read to bytes `start..end` of the file (`end` at most
    /// its size), whatever has been read before.
    fn range(&mut self, start: u64, end: u64) -> BoxFuture<'_, Result<()>>;
}

/// A file being written: what a driver gives [`Writer`]. Nothing shows at the
/// file's path until `finish`; a sink dropped without it leaves nothing.
pub trait Sink: Send {
    fn write(&mut self, chunk: Bytes) -> BoxFuture<'_, Result<()>>;

    /// Puts the file in its place, replacing what was there.
    fn finish(self: Box<Self>) -> BoxFuture<'static, Result<()>>;

    /// Throws away what was written. Dropping does the same, but cannot say
    /// whether it worked.
    fn abort(self: Box<Self>) -> BoxFuture<'static, Result<()>>;
}

/// A file being read, a piece at a time: see [`crate::Disk::reader`].
pub struct Reader {
    source: Box<dyn Source>,
}

impl Reader {
    pub(crate) fn new(source: Box<dyn Source>) -> Self {
        Self { source }
    }

    /// The size of the file when it was opened.
    pub fn size(&self) -> u64 {
        self.source.size()
    }

    /// The next piece, or `None` after the last. An empty file has none.
    pub async fn next(&mut self) -> Result<Option<Bytes>> {
        self.source.next().await
    }

    /// Limits what is read to bytes `start..end` of the file, counted from its
    /// start whatever was read before. A window outside the file is an error.
    pub async fn range(&mut self, start: u64, end: u64) -> Result<()> {
        if start > end || end > self.size() {
            return Err(Error::internal("storage: a range outside the file"));
        }
        self.source.range(start, end).await
    }
}

/// A file being written, a piece at a time: see [`crate::Disk::writer`]. The
/// file is not there until [`Writer::finish`]; a writer dropped before that, or
/// [`Writer::abort`]ed, leaves nothing, and what was at the path stays.
pub struct Writer {
    sink: Box<dyn Sink>,
    written: u64,
}

impl Writer {
    pub(crate) fn new(sink: Box<dyn Sink>) -> Self {
        Self { sink, written: 0 }
    }

    /// How many bytes have been given so far.
    pub fn written(&self) -> u64 {
        self.written
    }

    pub async fn write(&mut self, chunk: impl Into<Bytes>) -> Result<()> {
        let chunk = chunk.into();
        let length = chunk.len() as u64;
        self.sink.write(chunk).await?;
        self.written += length;
        Ok(())
    }

    /// Puts the file in its place and says how many bytes it holds.
    pub async fn finish(self) -> Result<u64> {
        let written = self.written;
        self.sink.finish().await?;
        Ok(written)
    }

    pub async fn abort(self) -> Result<()> {
        self.sink.abort().await
    }
}

// For a driver that cannot stream: the file as one piece in memory.
pub(crate) struct Whole {
    content: Bytes,
    at: usize,
    end: usize,
}

impl Whole {
    pub(crate) fn new(content: Bytes) -> Self {
        let end = content.len();
        Self { content, at: 0, end }
    }
}

impl Source for Whole {
    fn size(&self) -> u64 {
        self.content.len() as u64
    }

    fn next(&mut self) -> BoxFuture<'_, Result<Option<Bytes>>> {
        Box::pin(async move {
            if self.at >= self.end {
                return Ok(None);
            }
            let end = (self.at + CHUNK).min(self.end);
            let piece = self.content.slice(self.at..end);
            self.at = end;
            Ok(Some(piece))
        })
    }

    fn range(&mut self, start: u64, end: u64) -> BoxFuture<'_, Result<()>> {
        Box::pin(async move {
            self.at = usize::try_from(start).unwrap_or(usize::MAX);
            self.end = usize::try_from(end).unwrap_or(usize::MAX).min(self.content.len());
            Ok(())
        })
    }
}

// For a driver that cannot stream: pieces gathered in memory, put at the end.
pub(crate) struct Gathered {
    pub(crate) driver: Arc<dyn Driver>,
    pub(crate) path: String,
    pub(crate) content: BytesMut,
    pub(crate) most: u64,
}

impl Sink for Gathered {
    fn write(&mut self, chunk: Bytes) -> BoxFuture<'_, Result<()>> {
        Box::pin(async move {
            if self.content.len() as u64 + chunk.len() as u64 > self.most {
                return Err(Error::internal(format!(
                    "storage: this disk keeps a file in memory while it is written, at most {} bytes",
                    self.most
                )));
            }
            self.content.extend_from_slice(&chunk);
            Ok(())
        })
    }

    fn finish(self: Box<Self>) -> BoxFuture<'static, Result<()>> {
        Box::pin(async move { self.driver.put(&self.path, self.content.freeze()).await })
    }

    fn abort(self: Box<Self>) -> BoxFuture<'static, Result<()>> {
        Box::pin(async { Ok(()) })
    }
}
