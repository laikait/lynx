//! The Model Context Protocol: how an AI client (a desktop assistant, an editor,
//! an agent) asks the application to do something, as in LPHP.
//!
//! Modules declare what they offer, as they declare routes:
//!
//! - a **tool** the client can call, with a [`Schema`] for its arguments;
//! - a **resource** the client can read, at a URI such as `invoice://{number}`;
//! - a **prompt**, a ready-made instruction the client fills in.
//!
//! MCP is an interface to what modules already do: it offers nothing a module did
//! not name. Each capability may name a permission (an auth capability); a caller
//! without it cannot tell the capability exists. Guests get nothing unless
//! `mcp.allow_guests`, and then only what names no permission.
//!
//! It is served over STDIO (`mcp:stdio --user=ada`) and over HTTP (`POST
//! mcp.path`, bearer tokens only), both through [`Server::handle`].

mod declare;
mod http;
mod server;

pub use declare::{
    Content, Prompt, PromptArgument, PromptCall, PromptMessage, PromptReply, ReadCall, Resource, Tool, ToolCall,
    ToolReply,
};
pub use http::serve_http;
pub use server::{Listed, PROTOCOL_VERSIONS, Server, Session, Settings};

/// Every capability a module offers, gathered at boot.
#[derive(Default)]
pub struct Declared {
    pub tools: Vec<Tool>,
    pub resources: Vec<Resource>,
    pub prompts: Vec<Prompt>,
}

use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// Serves one client over a pipe: a message per line in, an answer per line out,
/// until the input ends. A line over 1 MiB is skipped whole and answered as an
/// invalid request. Nothing but answers is written to `output`.
pub async fn serve_stdio<R, W>(server: &Server, session: &Session, input: R, mut output: W) -> lynx_core::Result<()>
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let largest = server::LARGEST_MESSAGE as u64;
    let mut input = input;
    loop {
        let mut line = Vec::new();
        let read = (&mut input)
            .take(largest + 1)
            .read_until(b'\n', &mut line)
            .await
            .map_err(lynx_core::Error::internal)?;
        if read == 0 {
            return Ok(());
        }
        let answer = if line.len() as u64 > largest && line.last() != Some(&b'\n') {
            // Throw the rest of the line away without keeping it.
            loop {
                let buffer = input.fill_buf().await.map_err(lynx_core::Error::internal)?;
                if buffer.is_empty() {
                    break;
                }
                match buffer.iter().position(|b| *b == b'\n') {
                    Some(end) => {
                        input.consume(end + 1);
                        break;
                    }
                    None => {
                        let all = buffer.len();
                        input.consume(all);
                    }
                }
            }
            Some(server::refusal(server::REFUSED_REQUEST, "The message is too large."))
        } else {
            let text = String::from_utf8_lossy(&line);
            let text = text.trim();
            if text.is_empty() {
                continue;
            }
            server.handle(text, session).await
        };
        if let Some(answer) = answer {
            output
                .write_all(answer.as_bytes())
                .await
                .map_err(lynx_core::Error::internal)?;
            output.write_all(b"\n").await.map_err(lynx_core::Error::internal)?;
            output.flush().await.map_err(lynx_core::Error::internal)?;
        }
    }
}
