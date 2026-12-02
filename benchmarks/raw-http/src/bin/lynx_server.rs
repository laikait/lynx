//! LYNX with one module and no listeners: the engine's own overhead, including
//! its request limits and timeouts.

use std::sync::Arc;

use bench_raw_http::{Message, PLAINTEXT, User, address};
use lynx::{Config, Engine, ModuleContext, Request, Response, ServerOptions};

fn module(m: &mut ModuleContext) {
    m.routes(|r| {
        r.get("/plaintext", |_: Request| async { Ok(Response::text(PLAINTEXT)) });
        r.get("/json", |_: Request| async {
            Response::json(&Message { message: PLAINTEXT })
        });
        r.get("/users/{id}", |request: Request| async move {
            Response::json(&User {
                id: request.param("id").unwrap_or_default(),
            })
        });
    });
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let booted = Engine::new(Config::default(), "templates")
        .module("Bench", module)
        .boot()?;
    let listener = tokio::net::TcpListener::bind(address()).await?;
    lynx::serve(
        Arc::clone(&booted.http),
        listener,
        ServerOptions::default(),
        std::future::pending(),
    )
    .await?;
    Ok(())
}
