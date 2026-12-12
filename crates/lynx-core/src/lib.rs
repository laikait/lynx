//! Shared foundation: errors, configuration, services, request context, hooks and filters.

mod cipher;
mod config;
mod context;
mod counters;
mod error;
mod hooks;
mod inject;
mod services;
mod serving;
mod shared_file;
mod trace;

pub use cipher::Cipher;
pub use config::Config;
pub use context::RequestContext;
pub use counters::{Counters, Hit};
pub use error::{Error, Invalid, Result};
pub use futures_util::future::BoxFuture;
pub use hooks::{Filters, HookKey, Hooks, MAX_DEPTH};
pub use inject::{Binder, Bound, Inject, binder};
pub use services::{ServiceBuilder, Services};
pub use serving::{in_web_request, serving};
pub use shared_file::SharedFile;
pub use trace::{CorrelationId, RequestId};
