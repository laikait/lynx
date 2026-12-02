//! Raw Hyper: the floor everything else is measured against.

use std::convert::Infallible;

use bench_raw_http::{JSON_TYPE, Message, PLAINTEXT, TEXT_TYPE, User, address};
use http_body_util::Full;
use hyper::body::{Bytes, Incoming};
use hyper::header::{CONTENT_TYPE, HeaderValue};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use tokio::net::TcpListener;

fn reply(content_type: &'static str, body: impl Into<Bytes>) -> Response<Full<Bytes>> {
    let mut response = Response::new(Full::new(body.into()));
    response
        .headers_mut()
        .insert(CONTENT_TYPE, HeaderValue::from_static(content_type));
    response
}

async fn handle(request: Request<Incoming>) -> Result<Response<Full<Bytes>>, Infallible> {
    let json = |value: Vec<u8>| reply(JSON_TYPE, value);
    Ok(match request.uri().path() {
        "/plaintext" => reply(TEXT_TYPE, PLAINTEXT),
        "/json" => json(serde_json::to_vec(&Message { message: PLAINTEXT }).expect("serializable")),
        path => match path.strip_prefix("/users/") {
            Some(id) => json(serde_json::to_vec(&User { id }).expect("serializable")),
            None => {
                let mut response = reply(TEXT_TYPE, "Not Found");
                *response.status_mut() = StatusCode::NOT_FOUND;
                response
            }
        },
    })
}

#[tokio::main]
async fn main() -> std::io::Result<()> {
    let listener = TcpListener::bind(address()).await?;
    loop {
        let (stream, _) = listener.accept().await?;
        stream.set_nodelay(true)?;
        tokio::spawn(async move {
            let _ = http1::Builder::new()
                .serve_connection(TokioIo::new(stream), service_fn(handle))
                .await;
        });
    }
}
