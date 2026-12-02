//! Raw Axum, for comparison with an established framework.

use axum::extract::Path;
use axum::http::header::CONTENT_TYPE;
use axum::response::IntoResponse;
use axum::routing::get;
use axum::serve::ListenerExt;
use axum::{Json, Router};
use bench_raw_http::{Message, PLAINTEXT, TEXT_TYPE, User, address};

async fn plaintext() -> impl IntoResponse {
    ([(CONTENT_TYPE, TEXT_TYPE)], PLAINTEXT)
}

async fn json() -> impl IntoResponse {
    Json(Message { message: PLAINTEXT })
}

async fn user(Path(id): Path<String>) -> impl IntoResponse {
    Json(User { id: &id }).into_response()
}

#[tokio::main]
async fn main() -> std::io::Result<()> {
    let app = Router::new()
        .route("/plaintext", get(plaintext))
        .route("/json", get(json))
        .route("/users/{id}", get(user));
    let listener = tokio::net::TcpListener::bind(address()).await?.tap_io(|stream| {
        let _ = stream.set_nodelay(true);
    });
    axum::serve(listener, app).await
}
