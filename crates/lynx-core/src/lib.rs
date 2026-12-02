//! Shared foundation: errors, configuration, services, request context, hooks and filters.

mod config;
mod context;
mod error;
mod hooks;
mod services;

pub use config::Config;
pub use context::RequestContext;
pub use error::{Error, Result};
pub use futures_util::future::BoxFuture;
pub use hooks::{Filters, HookKey, Hooks, MAX_DEPTH};
pub use services::{ServiceBuilder, Services};
