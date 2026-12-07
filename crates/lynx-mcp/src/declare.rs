//! What a module declares, and what its handlers take and give back.

use std::collections::BTreeMap;

use lynx_auth::Identity;
use lynx_core::{Binder, Inject, RequestContext, Result, binder};
use lynx_schema::Schema;
use serde_json::Value;

/// A tool's arguments, already checked against its schema, and who is calling.
pub struct ToolCall {
    pub arguments: Value,
    pub identity: Identity,
    pub ctx: RequestContext,
}

/// What a tool answers.
pub struct ToolReply {
    pub(crate) text: String,
    pub(crate) structured: Option<Value>,
    pub(crate) error: bool,
}

impl ToolReply {
    pub fn text(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            structured: None,
            error: false,
        }
    }

    /// Data for the client to use, with `summary` for a reader. Build the value you
    /// mean to send, never a serialized record with fields you did not choose.
    pub fn structured(data: Value, summary: impl Into<String>) -> Self {
        Self {
            text: summary.into(),
            structured: Some(data),
            error: false,
        }
    }

    /// A failure worth telling the model about, which it may work around.
    pub fn error(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            structured: None,
            error: true,
        }
    }
}

/// Something the client can call.
pub struct Tool {
    pub(crate) name: String,
    pub(crate) description: String,
    pub(crate) schema: Schema,
    pub(crate) permission: Option<String>,
    pub(crate) module: &'static str,
    pub(crate) bind: Binder<ToolCall, Result<ToolReply>>,
}

impl Tool {
    /// The handler takes the call, then any services as `Arc<Service>`. An
    /// `Error::Invalid` it returns is shown to the client as invalid arguments; any
    /// other error is logged and the client is told only that the tool failed.
    pub fn new<Args>(
        name: &str,
        description: &str,
        schema: Schema,
        handler: impl Inject<ToolCall, Result<ToolReply>, Args>,
    ) -> Self {
        Self {
            name: name.to_owned(),
            description: description.to_owned(),
            schema,
            permission: None,
            module: "",
            bind: binder(handler),
        }
    }

    /// The auth capability a caller needs. Anything that reads private data or
    /// changes something should name one.
    pub fn permission(mut self, capability: &str) -> Self {
        self.permission = Some(capability.to_owned());
        self
    }

    #[doc(hidden)]
    pub fn owned_by(mut self, module: &'static str) -> Self {
        self.module = module;
        self
    }
}

/// A resource being read: the URI asked for, its placeholders (decoded, one path
/// segment each, never a `/`), and who is asking.
pub struct ReadCall {
    pub uri: String,
    pub params: BTreeMap<String, String>,
    pub identity: Identity,
    pub ctx: RequestContext,
}

/// What a resource answers.
pub struct Content {
    pub(crate) mime: String,
    pub(crate) text: Option<String>,
    pub(crate) blob: Option<Vec<u8>>,
}

impl Content {
    pub fn text(text: impl Into<String>, mime: &str) -> Self {
        Self {
            mime: mime.to_owned(),
            text: Some(text.into()),
            blob: None,
        }
    }

    pub fn json(data: &Value) -> Self {
        Self::text(data.to_string(), "application/json")
    }

    pub fn blob(bytes: impl Into<Vec<u8>>, mime: &str) -> Self {
        Self {
            mime: mime.to_owned(),
            text: None,
            blob: Some(bytes.into()),
        }
    }
}

/// Something the client can read. `Error::not_found()` from the handler is
/// answered as a resource that does not exist.
pub struct Resource {
    pub(crate) uri: String,
    pub(crate) description: String,
    pub(crate) permission: Option<String>,
    pub(crate) module: &'static str,
    pub(crate) bind: Binder<ReadCall, Result<Content>>,
}

impl Resource {
    /// `uri` is absolute, such as `status://app`, or a template with placeholders
    /// for whole path segments, such as `invoice://{number}`.
    pub fn new<Args>(uri: &str, description: &str, handler: impl Inject<ReadCall, Result<Content>, Args>) -> Self {
        Self {
            uri: uri.to_owned(),
            description: description.to_owned(),
            permission: None,
            module: "",
            bind: binder(handler),
        }
    }

    pub fn permission(mut self, capability: &str) -> Self {
        self.permission = Some(capability.to_owned());
        self
    }

    #[doc(hidden)]
    pub fn owned_by(mut self, module: &'static str) -> Self {
        self.module = module;
        self
    }
}

/// One argument a prompt takes. Arguments are text.
#[derive(Clone)]
pub struct PromptArgument {
    pub name: String,
    pub description: String,
    pub required: bool,
}

impl PromptArgument {
    pub fn new(name: &str, description: &str, required: bool) -> Self {
        Self {
            name: name.to_owned(),
            description: description.to_owned(),
            required,
        }
    }
}

/// A prompt being filled in: only declared arguments, every required one present.
pub struct PromptCall {
    pub arguments: BTreeMap<String, String>,
    pub identity: Identity,
    pub ctx: RequestContext,
}

pub struct PromptMessage {
    pub(crate) role: &'static str,
    pub(crate) text: String,
}

impl PromptMessage {
    pub fn user(text: impl Into<String>) -> Self {
        Self {
            role: "user",
            text: text.into(),
        }
    }

    pub fn assistant(text: impl Into<String>) -> Self {
        Self {
            role: "assistant",
            text: text.into(),
        }
    }
}

pub struct PromptReply {
    pub(crate) description: Option<String>,
    pub(crate) messages: Vec<PromptMessage>,
}

impl PromptReply {
    pub fn new(messages: Vec<PromptMessage>) -> Self {
        Self {
            description: None,
            messages,
        }
    }

    pub fn described(mut self, description: &str) -> Self {
        self.description = Some(description.to_owned());
        self
    }
}

/// A ready-made instruction the client can fill in.
pub struct Prompt {
    pub(crate) name: String,
    pub(crate) description: String,
    pub(crate) arguments: Vec<PromptArgument>,
    pub(crate) permission: Option<String>,
    pub(crate) module: &'static str,
    pub(crate) bind: Binder<PromptCall, Result<PromptReply>>,
}

impl Prompt {
    pub fn new<Args>(
        name: &str,
        description: &str,
        arguments: Vec<PromptArgument>,
        handler: impl Inject<PromptCall, Result<PromptReply>, Args>,
    ) -> Self {
        Self {
            name: name.to_owned(),
            description: description.to_owned(),
            arguments,
            permission: None,
            module: "",
            bind: binder(handler),
        }
    }

    pub fn permission(mut self, capability: &str) -> Self {
        self.permission = Some(capability.to_owned());
        self
    }

    #[doc(hidden)]
    pub fn owned_by(mut self, module: &'static str) -> Self {
        self.module = module;
        self
    }
}
