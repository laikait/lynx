//! Bodies that are never held whole, through the real server: a request read
//! piece by piece into a disk, and a file sent from a disk as a response.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::Arc;
use std::time::Duration;

use lynx::{
    BodyStream, Config, Disk, Engine, LocalDriver, ModuleContext, Request, Response, ServerOptions, serve, store_stream,
};
use lynx::{Error, Result};

const MIB: usize = 1024 * 1024;

fn disk(name: &str) -> (Disk, std::path::PathBuf) {
    let folder = std::env::temp_dir().join(format!("lynx-streaming-{}-{name}", std::process::id()));
    (Disk::new(Arc::new(LocalDriver::new(&folder).unwrap())), folder)
}

// 4 MiB of a pattern, as it would come from a generator: nothing holds it whole.
struct Pattern {
    left: usize,
}

impl BodyStream for Pattern {
    fn next(&mut self) -> lynx::BoxFuture<'_, Result<Option<bytes::Bytes>>> {
        Box::pin(async move {
            if self.left == 0 {
                return Ok(None);
            }
            let size = self.left.min(MIB / 2);
            self.left -= size;
            Ok(Some(bytes::Bytes::from(vec![b'z'; size])))
        })
    }
}

fn routes(m: &mut ModuleContext) {
    declare(m, "pieces");
}

fn routes_for_idle(m: &mut ModuleContext) {
    declare(m, "idle");
}

fn declare(m: &mut ModuleContext, name: &str) {
    let (disk, _) = disk(name);
    let stored = disk.clone();
    m.routes(move |r| {
        let disk = stored.clone();
        r.put("/store", move |mut request: Request| {
            let disk = disk.clone();
            async move {
                let stream = request
                    .take_stream()
                    .ok_or_else(|| Error::internal("not a streamed route"))?;
                let bytes = store_stream(&disk, "upload.bin", stream).await?;
                Ok(Response::text(bytes.to_string()))
            }
        })
        .without_csrf()
        .stream_body(8 * MIB);
        r.get("/big", |_request: Request| async move {
            Ok(Response::streamed(
                lynx::StatusCode::OK,
                (4 * MIB) as u64,
                Box::new(Pattern { left: 4 * MIB }),
            ))
        });
        r.get("/short", |_request: Request| async move {
            Ok(Response::streamed(
                lynx::StatusCode::OK,
                100,
                Box::new(Pattern { left: 10 }),
            ))
        });
    });
}

fn request(address: SocketAddr, head: &str, body: &[u8]) -> (String, Vec<u8>) {
    let mut stream = TcpStream::connect(address).unwrap();
    stream.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    stream.write_all(head.as_bytes()).unwrap();
    let _ = stream.write_all(body);
    let mut response = Vec::new();
    let _ = stream.read_to_end(&mut response);
    let split = response
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .map_or(response.len(), |p| p + 4);
    (
        String::from_utf8_lossy(&response[..split]).into_owned(),
        response[split..].to_vec(),
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn bodies_go_to_and_from_a_disk_piece_by_piece() {
    let booted = Engine::new(Config::default(), "templates")
        .module("Probe", routes)
        .boot()
        .unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    // A buffered body may be 100 bytes; a streamed one far more, and none of it counts against the budget.
    let options = ServerOptions {
        max_body_bytes: 100,
        max_buffered_bytes: 150,
        ..ServerOptions::default()
    };
    tokio::spawn(serve(booted.http.clone(), listener, options, std::future::pending()));
    let (disk, folder) = disk("pieces");

    tokio::task::spawn_blocking(move || {
        let put = |length: usize, body: &[u8]| {
            let head =
                format!("PUT /store HTTP/1.1\r\nHost: x\r\nConnection: close\r\nContent-Length: {length}\r\n\r\n");
            request(address, &head, body)
        };
        // 6 MiB, far past max_body_bytes and max_buffered_bytes.
        let (head, body) = put(6 * MIB, &vec![b'q'; 6 * MIB]);
        assert!(head.starts_with("HTTP/1.1 200"), "{head}");
        assert_eq!(body, (6 * MIB).to_string().as_bytes());
        assert_eq!(
            std::fs::metadata(folder.join("upload.bin")).unwrap().len(),
            (6 * MIB) as u64
        );

        // Declared past the route's limit: refused before any of it is read.
        let (head, _) = put(9 * MIB, b"");
        assert!(head.starts_with("HTTP/1.1 413"), "{head}");
        assert_eq!(
            std::fs::metadata(folder.join("upload.bin")).unwrap().len(),
            (6 * MIB) as u64
        );

        // Chunked, so the size is not declared: counted as it arrives, and the
        // file already there is left alone.
        let mut chunked = Vec::new();
        for _ in 0..9 {
            chunked.extend_from_slice(format!("{:x}\r\n", MIB).as_bytes());
            chunked.extend_from_slice(&vec![b'c'; MIB]);
            chunked.extend_from_slice(b"\r\n");
        }
        chunked.extend_from_slice(b"0\r\n\r\n");
        let (head, _) = request(
            address,
            "PUT /store HTTP/1.1\r\nHost: x\r\nConnection: close\r\nTransfer-Encoding: chunked\r\n\r\n",
            &chunked,
        );
        assert!(head.starts_with("HTTP/1.1 413"), "{head}");
        assert_eq!(std::fs::read(folder.join("upload.bin")).unwrap()[0], b'q');
        let leftovers: Vec<_> = std::fs::read_dir(&folder).unwrap().collect();
        assert_eq!(leftovers.len(), 1, "{leftovers:?}");

        // A streamed response has its length and arrives whole.
        let (head, body) = request(
            address,
            "GET /big HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n",
            b"",
        );
        assert!(head.starts_with("HTTP/1.1 200"), "{head}");
        assert!(
            head.to_ascii_lowercase()
                .contains(&format!("content-length: {}", 4 * MIB)),
            "{head}"
        );
        assert_eq!(body.len(), 4 * MIB);
        assert!(body.iter().all(|b| *b == b'z'));

        // HEAD says how long it is and sends nothing.
        let (head, body) = request(
            address,
            "HEAD /big HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n",
            b"",
        );
        assert!(
            head.to_ascii_lowercase()
                .contains(&format!("content-length: {}", 4 * MIB)),
            "{head}"
        );
        assert!(body.is_empty());

        // A stream that ends before its length breaks the connection: the client
        // is never given a short body that looks complete.
        let (_, body) = request(
            address,
            "GET /short HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n",
            b"",
        );
        assert!(body.len() < 100, "{}", body.len());
    })
    .await
    .unwrap();
    let _ = std::fs::remove_dir_all(folder_of("pieces"));
    drop(disk);
}

fn folder_of(name: &str) -> std::path::PathBuf {
    disk(name).1
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_streamed_body_that_stops_arriving_is_a_408_and_leaves_no_file() {
    let booted = Engine::new(Config::default(), "templates")
        .module("Probe", routes_for_idle)
        .boot()
        .unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let options = ServerOptions {
        stream_idle_timeout: Duration::from_secs(1),
        ..ServerOptions::default()
    };
    tokio::spawn(serve(booted.http.clone(), listener, options, std::future::pending()));
    let folder = folder_of("idle");
    let _ = std::fs::remove_dir_all(&folder);

    tokio::task::spawn_blocking(move || {
        let mut stream = TcpStream::connect(address).unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        // Promises 1000 bytes, sends 10, and waits.
        stream
            .write_all(b"PUT /store HTTP/1.1\r\nHost: x\r\nContent-Length: 1000\r\n\r\n0123456789")
            .unwrap();
        let mut response = [0; 12];
        stream.read_exact(&mut response).unwrap();
        assert_eq!(&response, b"HTTP/1.1 408");
        let leftovers = std::fs::read_dir(&folder).map(|d| d.count()).unwrap_or(0);
        assert_eq!(leftovers, 0);
    })
    .await
    .unwrap();
    let _ = std::fs::remove_dir_all(folder_of("idle"));
}
