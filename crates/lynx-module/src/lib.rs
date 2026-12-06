//! The module contract and the engine lifecycle: load, resolve, register, boot.
//! Declarations are recorded first and applied afterwards, one category at a
//! time across all modules.

mod context;
mod engine;
mod openapi;
mod resolve;

pub use context::{
    CommandCollector, Embedded, FilterCollector, HandlerBinder, HookCollector, ModuleContext, RouteCollector,
};
pub use engine::{Booted, Engine, ModuleInfo};
pub use openapi::ApiDescription;
