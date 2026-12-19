//! Files in an S3 bucket: Amazon's, or any service that speaks its API (MinIO,
//! Cloudflare R2, Backblaze B2, DigitalOcean Spaces, Wasabi...). Requests are
//! signed with AWS Signature Version 4 and sent with the framework's HTTP
//! client.

use std::time::Duration;

use bytes::{Bytes, BytesMut};
use hmac::{Hmac, Mac};
use lynx_client::Client;
use lynx_core::{BoxFuture, Error, Result};
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, percent_decode_str, utf8_percent_encode};
use sha2::{Digest, Sha256};

use crate::{Driver, MAX_LISTED, Sink, Source, clean};

const ALGORITHM: &str = "AWS4-HMAC-SHA256";
const EMPTY_HASH: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
/// The longest a signed address lasts, as S3 allows.
pub const MAX_URL_LIFETIME: Duration = Duration::from_secs(7 * 24 * 3600);
// What SigV4 leaves as it is: letters, digits and - . _ ~
const UNRESERVED: &AsciiSet = &NON_ALPHANUMERIC.remove(b'-').remove(b'.').remove(b'_').remove(b'~');

/// Where a bucket is, and who is asking.
#[derive(Clone, Debug, Default)]
pub struct S3Settings {
    pub bucket: String,
    /// `us-east-1` and the like. Services that have none take `auto` or `us-east-1`.
    pub region: String,
    /// The service's address, for anything but Amazon: `https://<account>.r2.cloudflarestorage.com`,
    /// `http://localhost:9000`. Empty for Amazon.
    pub endpoint: String,
    pub access_key: String,
    pub secret_key: String,
    /// For temporary credentials.
    pub session_token: Option<String>,
    /// The bucket in the path (`endpoint/bucket/key`) instead of the host
    /// (`bucket.endpoint/key`). What most services other than Amazon want.
    pub path_style: bool,
    /// A folder in the bucket that the disk keeps to, or empty for all of it.
    pub root: String,
}

/// Files in an S3 bucket. Seen by every instance of the application.
#[derive(Clone)]
pub struct S3Driver {
    client: Client,
    max_bytes: u64,
    // How much one request reads, and the smallest part of an upload: settable for tests.
    piece: u64,
    part_min: usize,
    settings: S3Settings,
    // scheme://authority, and the path of the bucket on it ("" or "/bucket").
    origin: String,
    authority: String,
    bucket_path: String,
}

fn invalid(what: &str) -> Error {
    Error::boot(format!("an S3 disk: {what}"))
}

impl S3Driver {
    /// Checks the settings; nothing is sent until a file is asked for.
    pub fn new(client: &Client, settings: S3Settings) -> Result<Self> {
        let bucket = &settings.bucket;
        let bucket_ok = (3..=63).contains(&bucket.len())
            && bucket
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'-'))
            && !bucket.starts_with(['.', '-'])
            && !bucket.ends_with(['.', '-']);
        if !bucket_ok {
            return Err(invalid(
                "the bucket is 3 to 63 lowercase letters, digits, dots and hyphens",
            ));
        }
        let region = &settings.region;
        if region.is_empty()
            || !region
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        {
            return Err(invalid("say which region, such as us-east-1 (auto for R2)"));
        }
        if settings.access_key.is_empty() || settings.secret_key.is_empty() {
            return Err(invalid("key and secret are both needed"));
        }
        if !settings.root.is_empty() {
            clean(&settings.root, false).map_err(|e| invalid(&format!("root: {e}")))?;
        }
        let (scheme, host) = if settings.endpoint.is_empty() {
            ("https", format!("s3.{region}.amazonaws.com"))
        } else {
            let endpoint = settings.endpoint.trim_end_matches('/');
            let (scheme, rest) = endpoint
                .split_once("://")
                .filter(|(scheme, _)| matches!(*scheme, "http" | "https"))
                .ok_or_else(|| invalid("the endpoint is an address with http:// or https://"))?;
            if rest.is_empty() || rest.contains(['/', '?', '#', '@']) {
                return Err(invalid(
                    "the endpoint is a scheme and a host, with a port if it needs one, and nothing else",
                ));
            }
            (scheme, rest.to_ascii_lowercase())
        };
        let (authority, bucket_path) = if settings.path_style {
            (host, format!("/{bucket}"))
        } else {
            (format!("{bucket}.{host}"), String::new())
        };
        let origin = format!("{scheme}://{authority}");
        origin
            .parse::<http::Uri>()
            .map_err(|_| invalid("the endpoint is not an address"))?;
        Ok(Self {
            client: client.no_redirects(),
            max_bytes: crate::DEFAULT_MAX_BYTES,
            piece: READ_PIECE,
            part_min: PART_MIN,
            settings,
            origin,
            authority,
            bucket_path,
        })
    }

    /// The largest answer read, so the largest file `get` returns.
    pub fn with_max_bytes(mut self, bytes: u64) -> Self {
        self.max_bytes = bytes;
        self.client = self.client.max_body(usize::try_from(bytes).unwrap_or(usize::MAX));
        self
    }

    /// How long one request may take, an upload or download included.
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.client = self.client.timeout(timeout);
        self
    }

    #[cfg(test)]
    pub(crate) fn with_sizes(mut self, piece: u64, part_min: usize) -> Self {
        self.piece = piece;
        self.part_min = part_min;
        self
    }

    fn key(&self, path: &str) -> String {
        if self.settings.root.is_empty() {
            path.to_owned()
        } else {
            format!("{}/{path}", self.settings.root)
        }
    }

    // The path of an object as it is sent and signed.
    fn object_path(&self, path: &str) -> String {
        let encoded: Vec<String> = self
            .key(path)
            .split('/')
            .map(|segment| utf8_percent_encode(segment, UNRESERVED).to_string())
            .collect();
        format!("{}/{}", self.bucket_path, encoded.join("/"))
    }

    fn signer(&self) -> Signer<'_> {
        Signer {
            access_key: &self.settings.access_key,
            secret_key: &self.settings.secret_key,
            region: &self.settings.region,
            token: self.settings.session_token.as_deref(),
        }
    }

    async fn send(
        &self,
        method: http::Method,
        path: &str,
        query: &[(String, String)],
        body: Bytes,
    ) -> Result<lynx_client::Response> {
        let content_type = media_type(&body);
        self.send_with(method, path, query, body, content_type, &[]).await
    }

    // `extra` are headers sent and signed besides the usual ones, names in lowercase.
    async fn send_with(
        &self,
        method: http::Method,
        path: &str,
        query: &[(String, String)],
        body: Bytes,
        content_type: &'static str,
        extra: &[(&str, &str)],
    ) -> Result<lynx_client::Response> {
        let hash = if body.is_empty() {
            EMPTY_HASH.to_owned()
        } else {
            hex(&Sha256::digest(&body))
        };
        let now = jiff::Timestamp::now().as_second();
        let signed = self
            .signer()
            .headers(method.as_str(), &self.authority, path, query, extra, &hash, now);
        let query = canonical_query(query);
        let url = if query.is_empty() {
            format!("{}{path}", self.origin)
        } else {
            format!("{}{path}?{query}", self.origin)
        };
        let mut request = self.client.request(method, &url);
        for (name, value) in signed
            .iter()
            .map(|(n, v)| (n.as_str(), v.as_str()))
            .chain(extra.iter().copied())
        {
            request = request.header(name, value);
        }
        if !body.is_empty() {
            request = request.body(body, Some(content_type));
        }
        request.send().await
    }

    fn refused(&self, doing: &str, response: &lynx_client::Response) -> Error {
        let body = response.text();
        let code = tag(&body, "Code").map(unescape);
        let message = tag(&body, "Message").map(unescape);
        let said = match (code, message) {
            (Some(code), Some(message)) => format!(": {code}: {}", message.chars().take(200).collect::<String>()),
            (Some(code), None) => format!(": {code}"),
            _ => String::new(),
        };
        Error::internal(format!(
            "the S3 bucket {} answered {} to {doing}{said}",
            self.settings.bucket,
            response.status().as_u16()
        ))
    }

    /// An address that fetches the file without credentials until `lifetime`
    /// has passed. Anyone who has it can use it.
    pub fn presigned_get(&self, path: &str, lifetime: Duration) -> String {
        let object = self.object_path(path);
        let query = self.signer().presign(
            "GET",
            &self.authority,
            &object,
            lifetime.as_secs(),
            jiff::Timestamp::now().as_second(),
        );
        format!("{}{object}?{query}", self.origin)
    }
}

impl Driver for S3Driver {
    fn describe(&self) -> String {
        format!("S3 bucket {} at {}", self.settings.bucket, self.authority)
    }

    fn put<'a>(&'a self, path: &'a str, content: Bytes) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let response = self
                .send(http::Method::PUT, &self.object_path(path), &[], content)
                .await?;
            if response.successful() {
                Ok(())
            } else {
                Err(self.refused("a write", &response))
            }
        })
    }

    fn get<'a>(&'a self, path: &'a str) -> BoxFuture<'a, Result<Option<Bytes>>> {
        Box::pin(async move {
            let response = self
                .send(http::Method::GET, &self.object_path(path), &[], Bytes::new())
                .await?;
            match response.status().as_u16() {
                404 => Ok(None),
                _ if response.successful() => Ok(Some(response.bytes().clone())),
                _ => Err(self.refused("a read", &response)),
            }
        })
    }

    fn size<'a>(&'a self, path: &'a str) -> BoxFuture<'a, Result<Option<u64>>> {
        Box::pin(async move {
            let response = self
                .send(http::Method::HEAD, &self.object_path(path), &[], Bytes::new())
                .await?;
            match response.status().as_u16() {
                404 => Ok(None),
                _ if response.successful() => response
                    .header("content-length")
                    .and_then(|length| length.trim().parse().ok())
                    .map(Some)
                    .ok_or_else(|| Error::internal("the S3 bucket did not say how large the file is")),
                _ => Err(self.refused("a question about a file", &response)),
            }
        })
    }

    fn delete<'a>(&'a self, path: &'a str) -> BoxFuture<'a, Result<bool>> {
        Box::pin(async move {
            // S3 answers a delete the same whether or not there was a file.
            if self.size(path).await?.is_none() {
                return Ok(false);
            }
            let response = self
                .send(http::Method::DELETE, &self.object_path(path), &[], Bytes::new())
                .await?;
            if response.successful() {
                Ok(true)
            } else {
                Err(self.refused("a delete", &response))
            }
        })
    }

    fn list<'a>(&'a self, prefix: &'a str) -> BoxFuture<'a, Result<Vec<String>>> {
        Box::pin(async move {
            let mut asked = match (self.settings.root.as_str(), prefix) {
                ("", "") => String::new(),
                (root, "") => format!("{root}/"),
                (_, prefix) => format!("{}/", self.key(prefix)),
            };
            let strip = if self.settings.root.is_empty() {
                0
            } else {
                self.settings.root.len() + 1
            };
            let mut found = Vec::new();
            let mut token: Option<String> = None;
            loop {
                let mut query = vec![
                    ("encoding-type".to_owned(), "url".to_owned()),
                    ("list-type".to_owned(), "2".to_owned()),
                    ("prefix".to_owned(), std::mem::take(&mut asked)),
                ];
                if let Some(token) = token.take() {
                    query.push(("continuation-token".to_owned(), token));
                }
                let bucket = if self.bucket_path.is_empty() {
                    "/"
                } else {
                    &self.bucket_path
                };
                let response = self.send(http::Method::GET, bucket, &query, Bytes::new()).await?;
                if !response.successful() {
                    return Err(self.refused("a list", &response));
                }
                let body = response.text();
                for key in tags(&body, "Key") {
                    let key = unescape(key).replace('+', " ");
                    let key = percent_decode_str(&key).decode_utf8_lossy().into_owned();
                    // A key that is not a path a disk takes (a "folder/" marker
                    // made by a console, say) is not one of its files.
                    if let Some(path) = key.get(strip..).filter(|path| clean(path, false).is_ok()) {
                        found.push(path.to_owned());
                    }
                    if found.len() > MAX_LISTED {
                        return Err(Error::internal("too many files to list: ask for a longer prefix"));
                    }
                }
                asked = query.swap_remove(2).1;
                match tag(&body, "IsTruncated") {
                    Some("true") => match tag(&body, "NextContinuationToken") {
                        Some(next) => token = Some(unescape(next)),
                        None => {
                            return Err(Error::internal(
                                "the S3 bucket cut a list short without saying where to go on",
                            ));
                        }
                    },
                    _ => break,
                }
            }
            found.sort();
            Ok(found)
        })
    }

    fn shared(&self) -> bool {
        true
    }

    fn streams(&self) -> bool {
        true
    }

    fn open<'a>(&'a self, path: &'a str) -> BoxFuture<'a, Result<Option<Box<dyn Source>>>> {
        Box::pin(async move {
            let response = self
                .send(http::Method::HEAD, &self.object_path(path), &[], Bytes::new())
                .await?;
            if response.status().as_u16() == 404 {
                return Ok(None);
            }
            if !response.successful() {
                return Err(self.refused("a question about a file", &response));
            }
            let size = response
                .header("content-length")
                .and_then(|length| length.trim().parse().ok())
                .ok_or_else(|| Error::internal("the S3 bucket did not say how large the file is"))?;
            let source: Box<dyn Source> = Box::new(ObjectSource {
                driver: self.clone(),
                path: path.to_owned(),
                size,
                etag: response.header("etag").map(str::to_owned),
                offset: 0,
                end: size,
            });
            Ok(Some(source))
        })
    }

    fn create<'a>(&'a self, path: &'a str) -> BoxFuture<'a, Result<Box<dyn Sink>>> {
        Box::pin(async move {
            let sink: Box<dyn Sink> = Box::new(ObjectSink {
                driver: self.clone(),
                path: path.to_owned(),
                buffer: BytesMut::new(),
                upload: None,
                parts: Vec::new(),
                finished: false,
            });
            Ok(sink)
        })
    }

    fn temporary_url(&self, path: &str, lifetime: Duration) -> Result<Option<String>> {
        Ok(Some(self.presigned_get(path, lifetime)))
    }
}

/// How much of an object one request reads, at most.
const READ_PIECE: u64 = 8 * 1024 * 1024;
/// S3 refuses a part below this, except the last.
const PART_MIN: usize = 8 * 1024 * 1024;
/// S3 takes at most this many parts in one upload.
const MAX_PARTS: usize = 10_000;

// An object read with one ranged request after another. Each asks for the
// version first seen (`If-Match` its ETag), so a file replaced meanwhile is an
// error and not a mixture of two.
struct ObjectSource {
    driver: S3Driver,
    path: String,
    size: u64,
    etag: Option<String>,
    offset: u64,
    // Where reading stops: the size, or the end of a range.
    end: u64,
}

impl Source for ObjectSource {
    fn size(&self) -> u64 {
        self.size
    }

    fn next(&mut self) -> BoxFuture<'_, Result<Option<Bytes>>> {
        Box::pin(async move {
            if self.offset >= self.end {
                return Ok(None);
            }
            let piece = self
                .driver
                .piece
                .min(self.end - self.offset)
                .min(self.driver.max_bytes.max(1));
            let range = format!("bytes={}-{}", self.offset, self.offset + piece - 1);
            let mut extra = vec![("range", range.as_str())];
            if let Some(etag) = &self.etag {
                extra.push(("if-match", etag.as_str()));
            }
            let response = self
                .driver
                .send_with(
                    http::Method::GET,
                    &self.driver.object_path(&self.path),
                    &[],
                    Bytes::new(),
                    "application/octet-stream",
                    &extra,
                )
                .await?;
            match response.status().as_u16() {
                404 | 412 => {
                    return Err(Error::internal(
                        "storage: the file was replaced or deleted while it was read",
                    ));
                }
                206 => {}
                _ if !response.successful() => return Err(self.driver.refused("a read", &response)),
                // A service that ignores the range sends it all, which is only what was asked for at the start.
                _ if self.offset == 0 && self.size == piece => {}
                _ => return Err(Error::internal("the S3 bucket does not answer a request for a range")),
            }
            let body = response.bytes().clone();
            if body.len() as u64 != piece {
                return Err(Error::internal(
                    "the S3 bucket sent a different piece than was asked for",
                ));
            }
            self.offset += piece;
            Ok(Some(body))
        })
    }

    fn range(&mut self, start: u64, end: u64) -> BoxFuture<'_, Result<()>> {
        Box::pin(async move {
            self.offset = start;
            self.end = end;
            Ok(())
        })
    }
}

// An object written as a multipart upload, started when more than one part has
// been given: a file that fits in one part is a plain `put`. Part sizes grow as
// the upload does, so that the 10,000 parts S3 allows hold about 430 GiB.
struct ObjectSink {
    driver: S3Driver,
    path: String,
    buffer: BytesMut,
    upload: Option<String>,
    // The ETag of each part, in order.
    parts: Vec<String>,
    finished: bool,
}

impl ObjectSink {
    fn part_size(&self) -> usize {
        self.driver.part_min * (1 + self.parts.len() / 1000)
    }

    fn query(&self, extra: &[(&str, String)]) -> Vec<(String, String)> {
        let mut query: Vec<(String, String)> = extra.iter().map(|(n, v)| ((*n).to_owned(), v.clone())).collect();
        if let Some(upload) = &self.upload {
            query.push(("uploadId".to_owned(), upload.clone()));
        }
        query
    }

    async fn start(&mut self) -> Result<()> {
        let content_type = media_type(&self.buffer);
        let response = self
            .driver
            .send_with(
                http::Method::POST,
                &self.driver.object_path(&self.path),
                &[("uploads".to_owned(), String::new())],
                Bytes::new(),
                content_type,
                &[("content-type", content_type)],
            )
            .await?;
        if !response.successful() {
            return Err(self.driver.refused("the start of an upload", &response));
        }
        let body = response.text();
        let id = tag(&body, "UploadId")
            .map(unescape)
            .filter(|id| !id.is_empty())
            .ok_or_else(|| Error::internal("the S3 bucket did not give an upload id"))?;
        self.upload = Some(id);
        Ok(())
    }

    async fn send_part(&mut self, size: usize) -> Result<()> {
        if self.parts.len() >= MAX_PARTS {
            return Err(Error::internal(
                "storage: a file is at most 10,000 parts in S3; it is too large",
            ));
        }
        if self.upload.is_none() {
            self.start().await?;
        }
        let part = self.buffer.split_to(size).freeze();
        let query = self.query(&[("partNumber", (self.parts.len() + 1).to_string())]);
        let response = self
            .driver
            .send_with(
                http::Method::PUT,
                &self.driver.object_path(&self.path),
                &query,
                part,
                "application/octet-stream",
                &[],
            )
            .await?;
        if !response.successful() {
            return Err(self.driver.refused("a part of an upload", &response));
        }
        let etag = response
            .header("etag")
            .map(str::to_owned)
            .ok_or_else(|| Error::internal("the S3 bucket did not give the ETag of a part"))?;
        self.parts.push(etag);
        Ok(())
    }

    async fn cancel(&mut self) -> Result<()> {
        let Some(upload) = self.upload.take() else {
            return Ok(());
        };
        let response = self
            .driver
            .send(
                http::Method::DELETE,
                &self.driver.object_path(&self.path),
                &[("uploadId".to_owned(), upload)],
                Bytes::new(),
            )
            .await?;
        // 404: it is gone already.
        if response.successful() || response.status().as_u16() == 404 {
            Ok(())
        } else {
            Err(self.driver.refused("the end of an upload", &response))
        }
    }
}

impl Sink for ObjectSink {
    fn write(&mut self, chunk: Bytes) -> BoxFuture<'_, Result<()>> {
        Box::pin(async move {
            self.buffer.extend_from_slice(&chunk);
            // Keep back at least one byte, so that the last part is never empty.
            while self.buffer.len() > self.part_size() {
                let size = self.part_size();
                self.send_part(size).await?;
            }
            Ok(())
        })
    }

    fn finish(mut self: Box<Self>) -> BoxFuture<'static, Result<()>> {
        Box::pin(async move {
            if self.upload.is_none() {
                // One part or less: an ordinary write.
                let content = std::mem::take(&mut self.buffer).freeze();
                self.driver.put(&self.path.clone(), content).await?;
                self.finished = true;
                return Ok(());
            }
            let result = async {
                let rest = self.buffer.len();
                if rest > 0 {
                    self.send_part(rest).await?;
                }
                let mut xml = String::from("<CompleteMultipartUpload>");
                for (number, etag) in self.parts.iter().enumerate() {
                    xml.push_str(&format!(
                        "<Part><PartNumber>{}</PartNumber><ETag>{}</ETag></Part>",
                        number + 1,
                        etag.replace('&', "&amp;").replace('<', "&lt;").replace('"', "&quot;")
                    ));
                }
                xml.push_str("</CompleteMultipartUpload>");
                let query = self.query(&[]);
                let response = self
                    .driver
                    .send_with(
                        http::Method::POST,
                        &self.driver.object_path(&self.path),
                        &query,
                        Bytes::from(xml),
                        "application/xml",
                        &[],
                    )
                    .await?;
                if !response.successful() {
                    return Err(self.driver.refused("the end of an upload", &response));
                }
                // S3 may answer 200 and then say, in the body, that it failed.
                let body = response.text();
                if tag(&body, "Code").is_some() || body.contains("<Error>") {
                    return Err(self.driver.refused("the end of an upload", &response));
                }
                Ok(())
            }
            .await;
            match result {
                Ok(()) => {
                    self.upload = None;
                    self.finished = true;
                    Ok(())
                }
                Err(error) => {
                    let _ = self.cancel().await;
                    self.finished = true;
                    Err(error)
                }
            }
        })
    }

    fn abort(mut self: Box<Self>) -> BoxFuture<'static, Result<()>> {
        Box::pin(async move {
            self.finished = true;
            self.cancel().await
        })
    }
}

impl Drop for ObjectSink {
    // A writer dropped without `finish` or `abort` ends its upload in the
    // background: parts left in a bucket are kept, and billed, until someone does.
    fn drop(&mut self) {
        if self.finished {
            return;
        }
        let Some(upload) = self.upload.take() else {
            return;
        };
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let (driver, path) = (self.driver.clone(), self.path.clone());
        runtime.spawn(async move {
            let _ = driver
                .send(
                    http::Method::DELETE,
                    &driver.object_path(&path),
                    &[("uploadId".to_owned(), upload)],
                    Bytes::new(),
                )
                .await;
        });
    }
}

/// Signs requests with AWS Signature Version 4.
pub(crate) struct Signer<'a> {
    pub access_key: &'a str,
    pub secret_key: &'a str,
    pub region: &'a str,
    pub token: Option<&'a str>,
}

fn stamp(unix: i64) -> (String, String) {
    let time = jiff::Timestamp::from_second(unix).unwrap_or(jiff::Timestamp::UNIX_EPOCH);
    let full = time.strftime("%Y%m%dT%H%M%SZ").to_string();
    let day = full[..8].to_owned();
    (full, day)
}

impl Signer<'_> {
    fn scope(&self, day: &str) -> String {
        format!("{day}/{}/s3/aws4_request", self.region)
    }

    fn signature(&self, day: &str, to_sign: &str) -> String {
        let key = [day, self.region, "s3", "aws4_request"]
            .iter()
            .fold(format!("AWS4{}", self.secret_key).into_bytes(), |key, part| {
                hmac(&key, part.as_bytes())
            });
        hex(&hmac(&key, to_sign.as_bytes()))
    }

    fn string_to_sign(&self, full: &str, day: &str, canonical: &str) -> String {
        format!(
            "{ALGORITHM}\n{full}\n{}\n{}",
            self.scope(day),
            hex(&Sha256::digest(canonical.as_bytes()))
        )
    }

    /// The headers that sign a request: `x-amz-date`, `x-amz-content-sha256`,
    /// the token if there is one, and `authorization`. `extra` are other headers
    /// sent that are signed too, names in lowercase.
    #[allow(clippy::too_many_arguments)]
    pub fn headers(
        &self,
        method: &str,
        host: &str,
        path: &str,
        query: &[(String, String)],
        extra: &[(&str, &str)],
        payload_hash: &str,
        unix: i64,
    ) -> Vec<(String, String)> {
        let (full, day) = stamp(unix);
        let mut headers: Vec<(String, String)> = vec![
            ("host".to_owned(), host.to_owned()),
            ("x-amz-content-sha256".to_owned(), payload_hash.to_owned()),
            ("x-amz-date".to_owned(), full.clone()),
        ];
        if let Some(token) = self.token {
            headers.push(("x-amz-security-token".to_owned(), token.to_owned()));
        }
        headers.extend(extra.iter().map(|(n, v)| ((*n).to_owned(), (*v).trim().to_owned())));
        headers.sort();
        let canonical_headers: String = headers.iter().map(|(n, v)| format!("{n}:{v}\n")).collect();
        let signed: Vec<&str> = headers.iter().map(|(n, _)| n.as_str()).collect();
        let signed = signed.join(";");
        let canonical = format!(
            "{method}\n{path}\n{}\n{canonical_headers}\n{signed}\n{payload_hash}",
            canonical_query(query)
        );
        let signature = self.signature(&day, &self.string_to_sign(&full, &day, &canonical));
        let mut out: Vec<(String, String)> = headers
            .into_iter()
            .filter(|(name, _)| name.starts_with("x-amz-"))
            .collect();
        out.push((
            "authorization".to_owned(),
            format!(
                "{ALGORITHM} Credential={}/{}, SignedHeaders={signed}, Signature={signature}",
                self.access_key,
                self.scope(&day)
            ),
        ));
        out
    }

    /// The query of an address that is its own credentials, signing the host only.
    pub fn presign(&self, method: &str, host: &str, path: &str, seconds: u64, unix: i64) -> String {
        let (full, day) = stamp(unix);
        let mut query = vec![
            ("X-Amz-Algorithm".to_owned(), ALGORITHM.to_owned()),
            (
                "X-Amz-Credential".to_owned(),
                format!("{}/{}", self.access_key, self.scope(&day)),
            ),
            ("X-Amz-Date".to_owned(), full.clone()),
            ("X-Amz-Expires".to_owned(), seconds.to_string()),
            ("X-Amz-SignedHeaders".to_owned(), "host".to_owned()),
        ];
        if let Some(token) = self.token {
            query.push(("X-Amz-Security-Token".to_owned(), token.to_owned()));
        }
        let canonical = format!(
            "{method}\n{path}\n{}\nhost:{host}\n\nhost\nUNSIGNED-PAYLOAD",
            canonical_query(&query)
        );
        let signature = self.signature(&day, &self.string_to_sign(&full, &day, &canonical));
        format!("{}&X-Amz-Signature={signature}", canonical_query(&query))
    }
}

/// The query as SigV4 wants it: encoded, sorted by name then value.
fn canonical_query(query: &[(String, String)]) -> String {
    let mut pairs: Vec<(String, String)> = query
        .iter()
        .map(|(k, v)| {
            (
                utf8_percent_encode(k, UNRESERVED).to_string(),
                utf8_percent_encode(v, UNRESERVED).to_string(),
            )
        })
        .collect();
    pairs.sort();
    pairs
        .iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("&")
}

fn hmac(key: &[u8], data: &[u8]) -> Vec<u8> {
    let mut mac = Hmac::<Sha256>::new_from_slice(key).expect("HMAC takes a key of any length");
    mac.update(data);
    mac.finalize().into_bytes().to_vec()
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

// The text of every <name>...</name> in a document of S3's, in order.
fn tags<'a>(xml: &'a str, name: &str) -> Vec<&'a str> {
    let (open, close) = (format!("<{name}>"), format!("</{name}>"));
    let mut found = Vec::new();
    let mut rest = xml;
    while let Some(start) = rest.find(&open) {
        rest = &rest[start + open.len()..];
        let Some(end) = rest.find(&close) else { break };
        found.push(&rest[..end]);
        rest = &rest[end + close.len()..];
    }
    found
}

fn tag<'a>(xml: &'a str, name: &str) -> Option<&'a str> {
    tags(xml, name).into_iter().next()
}

fn unescape(text: &str) -> String {
    text.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&#39;", "'")
        .replace("&amp;", "&")
}

/// The `Content-Type` an object is stored with, and so served with, worked out
/// from what the file holds and not from what anybody called it. Only a type a
/// browser shows without running anything is kept: images, a PDF, plain text,
/// MP3 and MP4. Everything else, HTML, SVG, XML and script included, is stored
/// as `application/octet-stream`, which browsers download: the bucket serves an
/// object under the type it was stored with, to whoever has its address, on the
/// bucket's origin.
pub fn media_type(body: &[u8]) -> &'static str {
    const DOWNLOAD: &str = "application/octet-stream";
    let starts = |prefix: &[u8]| body.starts_with(prefix);
    if starts(b"\x89PNG\r\n\x1a\n") {
        "image/png"
    } else if starts(&[0xFF, 0xD8, 0xFF]) {
        "image/jpeg"
    } else if starts(b"GIF87a") || starts(b"GIF89a") {
        "image/gif"
    } else if body.len() >= 12 && starts(b"RIFF") && &body[8..12] == b"WEBP" {
        "image/webp"
    } else if starts(b"%PDF-") {
        "application/pdf"
    } else if starts(b"ID3") || (body.len() >= 2 && body[0] == 0xFF && body[1] & 0xE0 == 0xE0) {
        "audio/mpeg"
    } else if body.len() >= 8 && &body[4..8] == b"ftyp" {
        "video/mp4"
    } else if plain_text(body) {
        "text/plain"
    } else {
        DOWNLOAD
    }
}

// Text that is not markup: valid UTF-8 with no control characters but the
// ordinary ones, and not beginning with `<`, as HTML, SVG and XML do.
fn plain_text(body: &[u8]) -> bool {
    let Ok(text) = std::str::from_utf8(body) else {
        return false;
    };
    let ordinary = |c: char| !c.is_control() || matches!(c, '\t' | '\n' | '\r');
    !text.is_empty() && text.chars().all(ordinary) && !text.trim_start().starts_with('<')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_what_a_browser_shows_without_running_anything_keeps_its_type() {
        let cases: [(&[u8], &str); 12] = [
            (b"\x89PNG\r\n\x1a\nrest", "image/png"),
            (&[0xFF, 0xD8, 0xFF, 0xE0], "image/jpeg"),
            (b"GIF89a....", "image/gif"),
            (b"RIFF\x00\x00\x00\x00WEBPVP8 ", "image/webp"),
            (b"%PDF-1.7", "application/pdf"),
            (b"ID3\x04", "audio/mpeg"),
            (b"\x00\x00\x00\x18ftypmp42", "video/mp4"),
            (b"just words\nand more", "text/plain"),
            (b"<html><script>alert(1)</script>", "application/octet-stream"),
            (
                b"  <svg xmlns=\"http://www.w3.org/2000/svg\"></svg>",
                "application/octet-stream",
            ),
            (b"\x00\x01\x02 binary", "application/octet-stream"),
            (b"", "application/octet-stream"),
        ];
        for (body, expected) in cases {
            assert_eq!(media_type(body), expected, "{:?}", String::from_utf8_lossy(body));
        }
        // A file named .png that holds a page is a page.
        assert_eq!(media_type(b"<!doctype html><title>x"), "application/octet-stream");
    }

    // The examples of Amazon's "Signature Calculations for the Authorization
    // Header" and "Query String Authentication" pages.
    const EXAMPLE: Signer<'static> = Signer {
        access_key: "AKIAIOSFODNN7EXAMPLE",
        secret_key: "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY",
        region: "us-east-1",
        token: None,
    };
    const MAY_24_2013: i64 = 1_369_353_600;

    fn authorization(headers: &[(String, String)]) -> &str {
        &headers.iter().find(|(n, _)| n == "authorization").unwrap().1
    }

    #[test]
    fn signs_a_get_as_amazon_does() {
        let headers = EXAMPLE.headers(
            "GET",
            "examplebucket.s3.amazonaws.com",
            "/test.txt",
            &[],
            &[("range", "bytes=0-9")],
            EMPTY_HASH,
            MAY_24_2013,
        );
        assert_eq!(
            authorization(&headers),
            "AWS4-HMAC-SHA256 Credential=AKIAIOSFODNN7EXAMPLE/20130524/us-east-1/s3/aws4_request, \
             SignedHeaders=host;range;x-amz-content-sha256;x-amz-date, \
             Signature=f0e8bdb87c964420e857bd35b5d6ed310bd44f0170aba48dd91039c6036bdb41"
        );
    }

    #[test]
    fn signs_a_list_as_amazon_does() {
        let query = [
            ("max-keys".to_owned(), "2".to_owned()),
            ("prefix".to_owned(), "J".to_owned()),
        ];
        let headers = EXAMPLE.headers(
            "GET",
            "examplebucket.s3.amazonaws.com",
            "/",
            &query,
            &[],
            EMPTY_HASH,
            MAY_24_2013,
        );
        assert!(
            authorization(&headers)
                .ends_with("Signature=34b48302e7b5fa45bde8084f4b7868a86f0a534bc59db6670ed5711ef69dc6f7"),
            "{}",
            authorization(&headers)
        );
    }

    #[test]
    fn presigns_as_amazon_does() {
        let query = EXAMPLE.presign(
            "GET",
            "examplebucket.s3.amazonaws.com",
            "/test.txt",
            86_400,
            MAY_24_2013,
        );
        assert!(
            query.ends_with("X-Amz-Signature=aeeed9bbccd4d02ee5c0109b86d86835f995330da4c265957d157751f604d404"),
            "{query}"
        );
        assert!(query.contains("X-Amz-Credential=AKIAIOSFODNN7EXAMPLE%2F20130524%2Fus-east-1%2Fs3%2Faws4_request"));
    }

    #[test]
    fn reads_the_parts_of_a_list() {
        let xml = "<ListBucketResult><Contents><Key>a%2Bb+c.txt</Key></Contents>\
                   <Contents><Key>x/y&amp;z</Key></Contents><IsTruncated>false</IsTruncated></ListBucketResult>";
        assert_eq!(tags(xml, "Key"), ["a%2Bb+c.txt", "x/y&amp;z"]);
        assert_eq!(tag(xml, "IsTruncated"), Some("false"));
        assert_eq!(unescape("x/y&amp;z&lt;"), "x/y&z<");
    }
}
