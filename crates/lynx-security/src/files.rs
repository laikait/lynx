//! A route that serves a file of a storage disk to whoever holds a signed
//! address for it (`Disk::temporary_url` on a local disk). The signature is
//! checked by the engine, as for any route that asks for `.signed()`.

use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use http::{HeaderValue, StatusCode, header};
use lynx_core::{Binder, BoxFuture, Error, Result, binder};
use lynx_http::{BodyStream, Request, RequestStream, Response};
use lynx_routing::Route;
use lynx_storage::{Disk, Reader, Storage, media_type};
use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};

use crate::SignedUrls;

/// The name of the route, as `route:list` shows it.
pub const ROUTE: &str = "storage.file";

/// The one route, `GET {path}/{disk}?path=...`, which needs a signature.
pub fn routes(path: &str, module: &'static str) -> Vec<Route<Binder<Request, Result<Response>>>> {
    let mut route = Route::new("GET", format!("{path}/{{disk}}"), module, binder(serve));
    route.name = Some(ROUTE.to_owned());
    route.signed = true;
    route.constrain("disk", "[a-z0-9_-]+");
    vec![route]
}

/// Gives each local disk of `storage` signed temporary addresses below
/// `path`, which sit under `base_path` (the application's, maybe empty).
pub fn link_local_disks(storage: Storage, signed: Arc<SignedUrls>, base_path: &str, path: &str) -> Storage {
    let prefix = format!("{base_path}{path}");
    storage.with_local_links(move |disk, file, lifetime: Duration| {
        let file = utf8_percent_encode(file, NON_ALPHANUMERIC);
        signed.sign_for(&format!("{prefix}/{disk}?path={file}"), lifetime)
    })
}

fn gone() -> Error {
    Error::http(404, "There is no such file.")
}

async fn serve(request: Request, storage: Arc<Storage>) -> Result<Response> {
    let path = request.query_value("path").unwrap_or_default();
    // A file has no validator to match `If-Range` against, so a request that
    // carries one is answered with the whole file, which is always allowed.
    let range = request
        .headers
        .get(header::RANGE)
        .filter(|_| !request.headers.contains_key(header::IF_RANGE))
        .and_then(|value| value.to_str().ok());
    file(&storage, request.param("disk").unwrap_or_default(), &path, range).await
}

/// What a `Range` header asks of a file of a known size.
#[derive(Debug, PartialEq, Eq)]
enum Pick {
    /// The whole file: no range, or one this route does not answer (another
    /// unit, several ranges, a malformed one), as RFC 9110 allows.
    Whole,
    /// Bytes `start..end`.
    Part(u64, u64),
    /// A range that starts past the end of the file.
    Outside,
}

fn pick(range: Option<&str>, size: u64) -> Pick {
    let Some(spec) = range.and_then(|range| range.trim().strip_prefix("bytes=")) else {
        return Pick::Whole;
    };
    let Some((first, last)) = spec.split_once('-') else {
        return Pick::Whole;
    };
    let (first, last) = (first.trim(), last.trim());
    let number = |text: &str| -> Option<u64> {
        text.bytes()
            .all(|b| b.is_ascii_digit())
            .then(|| text.parse().unwrap_or(u64::MAX))
    };
    match (first.is_empty(), last.is_empty()) {
        (true, true) => Pick::Whole,
        // `-n`: the last n bytes.
        (true, false) => match number(last) {
            None => Pick::Whole,
            Some(0) => Pick::Outside,
            Some(_) if size == 0 => Pick::Outside,
            Some(n) => Pick::Part(size.saturating_sub(n), size),
        },
        // `a-` and `a-b`.
        (false, _) => {
            let Some(start) = number(first) else { return Pick::Whole };
            let end = if last.is_empty() {
                size.max(1) - 1
            } else {
                match number(last) {
                    Some(end) if end >= start => end,
                    _ => return Pick::Whole,
                }
            };
            if start >= size {
                Pick::Outside
            } else {
                Pick::Part(start, end.saturating_add(1).min(size))
            }
        }
    }
}

async fn file(storage: &Storage, disk: &str, path: &str, range: Option<&str>) -> Result<Response> {
    let disk = storage.disk(disk).map_err(|_| gone())?;
    // A path no disk takes is the same answer as one with no file.
    let mut reader = disk.reader(path).await.map_err(|_| gone())?.ok_or_else(gone)?;
    let size = reader.size();
    // The start of the file decides the type, worked out from the bytes and
    // not the name, whichever part is asked for.
    let kind = if size == 0 {
        media_type(b"")
    } else {
        reader.range(0, size.min(SNIFF)).await?;
        let first = reader.next().await?.unwrap_or_default();
        media_type(text_prefix(&first))
    };
    let (status, start, end) = match pick(range, size) {
        Pick::Whole => (StatusCode::OK, 0, size),
        Pick::Part(start, end) => (StatusCode::PARTIAL_CONTENT, start, end),
        Pick::Outside => {
            return Ok(Response::new(StatusCode::RANGE_NOT_SATISFIABLE, "")
                .with_header(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"))
                .with_header(
                    header::CONTENT_RANGE,
                    HeaderValue::from_str(&format!("bytes */{size}")).expect("digits"),
                ));
        }
    };
    if size > 0 {
        reader.range(start, end).await?;
    }
    // What a browser would run is never shown: a type it does not show is a download.
    let shown = kind != "application/octet-stream";
    let mut response = Response::streamed(status, end - start, Box::new(FileStream { reader }))
        .with_header(header::CONTENT_TYPE, HeaderValue::from_static(kind))
        .with_header(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"))
        .with_header(header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"))
        .with_header(
            header::CONTENT_SECURITY_POLICY,
            HeaderValue::from_static("default-src 'none'; sandbox"),
        )
        .with_header(header::CACHE_CONTROL, HeaderValue::from_static("private, no-store"));
    if status == StatusCode::PARTIAL_CONTENT {
        response = response.with_header(
            header::CONTENT_RANGE,
            HeaderValue::from_str(&format!("bytes {start}-{}/{size}", end - 1)).expect("digits"),
        );
    }
    if !shown {
        response = response.with_header(header::CONTENT_DISPOSITION, HeaderValue::from_static("attachment"));
    }
    Ok(response)
}

/// How much of the start of a file decides its type.
const SNIFF: u64 = 4096;

// A piece of text can end in the middle of a character, which is not a reason
// to call the file binary.
fn text_prefix(piece: &[u8]) -> &[u8] {
    match std::str::from_utf8(piece) {
        Err(error) if error.error_len().is_none() => &piece[..error.valid_up_to()],
        _ => piece,
    }
}

struct FileStream {
    reader: Reader,
}

impl BodyStream for FileStream {
    fn next(&mut self) -> BoxFuture<'_, Result<Option<Bytes>>> {
        Box::pin(async move { self.reader.next().await })
    }
}

/// Writes a request body to `path` on `disk` as it arrives, never holding
/// more than a piece, and returns how many bytes it was. The file shows only
/// when the body has arrived whole: a body that breaks off, or is over the
/// route's limit, leaves what was at `path` as it was. For a route made with
/// `stream_body`.
pub async fn store_stream(disk: &Disk, path: &str, mut body: RequestStream) -> Result<u64> {
    let mut writer = disk.writer(path).await?;
    loop {
        match body.next().await {
            Ok(Some(piece)) => {
                if let Err(error) = writer.write(piece).await {
                    let _ = writer.abort().await;
                    return Err(error);
                }
            }
            Ok(None) => return writer.finish().await,
            Err(error) => {
                let _ = writer.abort().await;
                return Err(error);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use http::Method;
    use lynx_core::Config;
    use lynx_storage::{Disk, LocalDriver};

    use super::*;

    fn setup() -> (Arc<SignedUrls>, Storage, std::path::PathBuf) {
        let mut config = Config::default();
        config.set("security.key", crate::generate_key().unwrap());
        let signed = Arc::new(SignedUrls::from_config(&config).unwrap());
        static FOLDERS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let n = FOLDERS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let folder = std::env::temp_dir().join(format!("lynx-files-{}-{n}", std::process::id()));
        let disk = Disk::new(Arc::new(LocalDriver::new(&folder).unwrap()));
        let storage = link_local_disks(Storage::of([("docs".to_owned(), disk)]), signed.clone(), "", "/files");
        (signed, storage, folder)
    }

    #[tokio::test]
    async fn a_signed_address_serves_the_file_and_a_changed_one_does_not() {
        let (signed, storage, folder) = setup();
        let disk = storage.disk("docs").unwrap();
        disk.put("a/my report.txt", "hello").await.unwrap();
        let url = disk
            .temporary_url("a/my report.txt", Duration::from_secs(60))
            .unwrap()
            .unwrap();
        assert!(url.starts_with("/files/docs?path=a%2Fmy+report.txt&expires="), "{url}");

        let asked = Request::new(Method::GET, &url).unwrap();
        signed.verify(&asked).unwrap();
        assert_eq!(asked.query_value("path").as_deref(), Some("a/my report.txt"));
        let response = file(&storage, "docs", "a/my report.txt", None).await.unwrap();
        assert_eq!(response.status, StatusCode::OK);
        assert!(response.is_streamed());
        assert_eq!(response.headers[header::CONTENT_TYPE], "text/plain");

        // Another file under the same signature is refused before the handler runs.
        let other = Request::new(Method::GET, &url.replace("a%2Fmy", "b%2Fmy")).unwrap();
        assert!(signed.verify(&other).is_err());

        // A missing file, a path no disk takes and a missing disk answer alike.
        for (disk, path) in [
            ("docs", "nope.txt"),
            ("docs", "../x"),
            ("docs", ""),
            ("other", "a/my report.txt"),
        ] {
            assert!(matches!(
                file(&storage, disk, path, None).await,
                Err(Error::Http { status: 404, .. })
            ));
        }
        let _ = std::fs::remove_dir_all(folder);
    }

    #[test]
    fn a_range_header_is_read_as_the_rfc_says() {
        assert_eq!(pick(None, 10), Pick::Whole);
        assert_eq!(pick(Some("bytes=0-3"), 10), Pick::Part(0, 4));
        assert_eq!(pick(Some("bytes=4-"), 10), Pick::Part(4, 10));
        assert_eq!(pick(Some("bytes=-3"), 10), Pick::Part(7, 10));
        assert_eq!(pick(Some("bytes=-30"), 10), Pick::Part(0, 10));
        assert_eq!(pick(Some("bytes=8-99"), 10), Pick::Part(8, 10));
        assert_eq!(pick(Some("bytes=10-"), 10), Pick::Outside);
        assert_eq!(pick(Some("bytes=-0"), 10), Pick::Outside);
        assert_eq!(pick(Some("bytes=0-"), 0), Pick::Outside);
        // Not understood: the whole file.
        for odd in [
            "items=0-1",
            "bytes=0-1,4-5",
            "bytes=5-2",
            "bytes=a-b",
            "bytes=-",
            "bytes=3",
            "",
        ] {
            assert_eq!(pick(Some(odd), 10), Pick::Whole, "{odd}");
        }
    }

    #[tokio::test]
    async fn a_part_of_a_file_is_a_206_with_its_place() {
        let (_signed, storage, folder) = setup();
        let disk = storage.disk("docs").unwrap();
        disk.put("n.txt", "0123456789").await.unwrap();
        let response = file(&storage, "docs", "n.txt", Some("bytes=2-5")).await.unwrap();
        assert_eq!(response.status, StatusCode::PARTIAL_CONTENT);
        assert_eq!(response.headers[header::CONTENT_RANGE], "bytes 2-5/10");
        assert!(response.is_streamed());
        assert_eq!(response.headers[header::ACCEPT_RANGES], "bytes");
        assert_eq!(response.headers[header::CONTENT_TYPE], "text/plain");
        let response = file(&storage, "docs", "n.txt", Some("bytes=-3")).await.unwrap();
        assert_eq!(response.headers[header::CONTENT_RANGE], "bytes 7-9/10");
        let response = file(&storage, "docs", "n.txt", None).await.unwrap();
        assert_eq!(response.status, StatusCode::OK);
        let response = file(&storage, "docs", "n.txt", Some("bytes=10-")).await.unwrap();
        assert_eq!(response.status, StatusCode::RANGE_NOT_SATISFIABLE);
        assert_eq!(response.headers[header::CONTENT_RANGE], "bytes */10");
        let _ = std::fs::remove_dir_all(folder);
    }
}
