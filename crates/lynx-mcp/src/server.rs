//! The protocol: JSON-RPC 2.0 messages in, answers out, whatever the transport.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, OnceLock};
use std::time::Instant;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use lynx_auth::{Authorizer, Identity};
use lynx_core::{Bound, Config, Error, RequestContext, Result, Services};
use lynx_schema::Schema;
use regex::Regex;
use serde_json::{Map, Value, json};

use crate::Declared;
use crate::declare::{Content, PromptArgument, PromptCall, PromptReply, ReadCall, ToolCall, ToolReply};

/// The versions this server speaks, newest first.
pub const PROTOCOL_VERSIONS: &[&str] = &["2025-06-18", "2025-03-26", "2024-11-05"];

pub(crate) const LARGEST_MESSAGE: usize = 1024 * 1024;
const LARGEST_ARGUMENTS: usize = 256 * 1024;
const LONGEST_ECHO: usize = 128;
const MOST_PROBLEMS: usize = 10;

const PARSE_ERROR: i64 = -32700;
const INVALID_REQUEST: i64 = -32600;
const METHOD_NOT_FOUND: i64 = -32601;
const INVALID_PARAMS: i64 = -32602;
const INTERNAL_ERROR: i64 = -32603;
const RESOURCE_NOT_FOUND: i64 = -32002;

/// `mcp.*` in the configuration.
#[derive(Debug, Clone)]
pub struct Settings {
    pub enabled: bool,
    pub name: String,
    pub version: String,
    pub stdio: bool,
    pub http: bool,
    pub path: String,
    pub allow_guests: bool,
    /// `scheme://host[:port]` of `app.url`: the only `Origin` a browser may send.
    pub origin: Option<String>,
}

fn origin_of(url: &str) -> Option<String> {
    let (scheme, rest) = url.split_once("://")?;
    let authority = rest.split(['/', '?', '#']).next()?;
    (!authority.is_empty()).then(|| format!("{}://{}", scheme.to_ascii_lowercase(), authority.to_ascii_lowercase()))
}

impl Settings {
    pub fn from_config(config: &Config) -> Result<Self> {
        let name = config.str("mcp.name").unwrap_or("lynx").to_owned();
        if name.is_empty() || name.chars().count() > 100 || name.chars().any(char::is_control) {
            return Err(Error::boot("mcp.name: one line of 1 to 100 characters"));
        }
        let version = config
            .str("mcp.version")
            .unwrap_or(env!("CARGO_PKG_VERSION"))
            .to_owned();
        if version.is_empty() || version.chars().count() > 100 || version.chars().any(char::is_control) {
            return Err(Error::boot("mcp.version: one line of 1 to 100 characters"));
        }
        let path = format!("/{}", config.str("mcp.path").unwrap_or("/mcp").trim_matches('/'));
        if path == "/" || path.contains(['?', '#', '%', '{', '}']) || path.split('/').any(|s| s == "..") {
            return Err(Error::boot(
                "mcp.path: a plain path such as /mcp, with no query, escape, placeholder or ..",
            ));
        }
        Ok(Self {
            enabled: config.bool("mcp.enabled", true),
            name,
            version,
            stdio: config.bool("mcp.stdio", true),
            http: config.bool("mcp.http", false),
            path,
            allow_guests: config.bool("mcp.allow_guests", false),
            origin: config.str("app.url").and_then(origin_of),
        })
    }
}

/// Who is talking, for as long as the transport says. Nothing a client sends
/// changes it.
#[derive(Clone)]
pub struct Session {
    pub identity: Identity,
    pub transport: &'static str,
    pub ctx: RequestContext,
}

impl Session {
    pub fn new(identity: Identity, transport: &'static str) -> Self {
        Self {
            identity,
            transport,
            ctx: RequestContext::new(),
        }
    }
}

struct Meta {
    name: String,
    description: String,
    permission: Option<String>,
    module: &'static str,
}

struct BoundTool {
    meta: Meta,
    schema: Schema,
    run: Bound<ToolCall, Result<ToolReply>>,
}

struct BoundResource {
    meta: Meta,
    // A template's names and its pattern; None for a fixed URI.
    template: Option<(Vec<String>, Regex)>,
    run: Bound<ReadCall, Result<Content>>,
}

struct BoundPrompt {
    meta: Meta,
    arguments: Vec<PromptArgument>,
    run: Bound<PromptCall, Result<PromptReply>>,
}

#[derive(Default)]
struct Registry {
    tools: BTreeMap<String, BoundTool>,
    resources: Vec<BoundResource>,
    prompts: BTreeMap<String, BoundPrompt>,
}

/// One line of `mcp:list`.
pub struct Listed {
    pub kind: &'static str,
    pub name: String,
    pub module: &'static str,
    pub permission: Option<String>,
}

pub struct Server {
    settings: Settings,
    authorizer: Arc<Authorizer>,
    registry: OnceLock<Registry>,
}

fn valid_name(name: &str) -> bool {
    let mut chars = name.chars();
    chars.next().is_some_and(|c| c.is_ascii_lowercase())
        && name.len() <= 128
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '.' | '_' | '-'))
}

// `invoice://{number}` is a pattern with a placeholder for one whole segment.
fn template(uri: &str) -> std::result::Result<Option<(Vec<String>, Regex)>, String> {
    let Some((scheme, rest)) = uri.split_once("://") else {
        return Err("is not an absolute URI".into());
    };
    let mut first = scheme.chars();
    let scheme_ok = first.next().is_some_and(|c| c.is_ascii_lowercase())
        && first.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '+' | '.' | '-'));
    if !scheme_ok || rest.is_empty() || uri.chars().any(|c| c.is_control() || c == ' ') {
        return Err("is not an absolute URI".into());
    }
    if !uri.contains(['{', '}']) {
        return Ok(None);
    }
    let mut names = Vec::new();
    let mut pattern = format!("^{}://", regex::escape(scheme));
    for (i, segment) in rest.split('/').enumerate() {
        if i > 0 {
            pattern.push('/');
        }
        match segment.strip_prefix('{').and_then(|s| s.strip_suffix('}')) {
            Some(name) if !name.is_empty() && name.chars().all(|c| c.is_ascii_lowercase() || c == '_') => {
                if names.iter().any(|n| n == name) {
                    return Err(format!("names {{{name}}} twice"));
                }
                names.push(name.to_owned());
                pattern.push_str("([^/]+)");
            }
            _ if segment.contains(['{', '}']) => return Err("has a placeholder that is not a whole segment".into()),
            _ => pattern.push_str(&regex::escape(segment)),
        }
    }
    pattern.push('$');
    let regex = Regex::new(&pattern).map_err(|e| e.to_string())?;
    Ok(Some((names, regex)))
}

// Safe to repeat back: short, and no control characters.
fn echo(text: &str) -> String {
    text.chars().filter(|c| !c.is_control()).take(LONGEST_ECHO).collect()
}

fn failure(id: &Value, code: i64, message: &str, data: Option<Value>) -> Value {
    let mut error = json!({ "code": code, "message": message });
    if let Some(data) = data {
        error["data"] = data;
    }
    json!({ "jsonrpc": "2.0", "id": id, "error": error })
}

/// The answer to a message that could not be read, with a null id.
pub(crate) fn refusal(code: i64, message: &str) -> String {
    failure(&Value::Null, code, message, None).to_string()
}

pub(crate) const REFUSED_REQUEST: i64 = INVALID_REQUEST;

fn problems(invalid: &lynx_core::Invalid) -> Value {
    let list: Vec<Value> = invalid
        .fields()
        .iter()
        .flat_map(|(path, messages)| messages.iter().map(move |m| json!({ "path": path, "message": m })))
        .take(MOST_PROBLEMS)
        .collect();
    json!({ "problems": list })
}

enum Outcome {
    Result(Value),
    Fail(i64, String, Option<Value>),
}

fn invalid(message: &str) -> Outcome {
    Outcome::Fail(INVALID_PARAMS, message.to_owned(), None)
}

impl Server {
    pub fn new(settings: Settings, authorizer: Arc<Authorizer>) -> Self {
        Self {
            settings,
            authorizer,
            registry: OnceLock::new(),
        }
    }

    pub fn settings(&self) -> &Settings {
        &self.settings
    }

    /// For the engine, once: checks every name and permission and binds the
    /// handlers to their services. A mistake stops the boot and names the module.
    pub fn register(&self, declared: Declared, services: &Services) -> Result<()> {
        let mut registry = Registry::default();
        let mut owners: HashMap<String, &'static str> = HashMap::new();
        let mut claim = |kind: &str, name: &str, module: &'static str| -> Result<()> {
            if let Some(other) = owners.insert(format!("{kind} {name}"), module) {
                return Err(Error::boot(format!(
                    "the MCP {kind} \"{name}\" is declared by modules {other} and {module}"
                )));
            }
            Ok(())
        };
        let check = |kind: &str, name: &str, module: &str, permission: &Option<String>| -> Result<()> {
            if let Some(permission) = permission
                && !self.authorizer.has_capability(permission)
            {
                return Err(Error::boot(format!(
                    "the MCP {kind} \"{name}\" (module {module}) needs \"{permission}\", which no module declares"
                )));
            }
            Ok(())
        };
        for tool in declared.tools {
            if !valid_name(&tool.name) {
                return Err(Error::boot(format!(
                    "the MCP tool \"{}\" (module {}): a name is a-z, digits, . _ -, starting with a letter",
                    tool.name, tool.module
                )));
            }
            claim("tool", &tool.name, tool.module)?;
            check("tool", &tool.name, tool.module, &tool.permission)?;
            let run = (tool.bind)(services)
                .map_err(|e| Error::boot(format!("the MCP tool \"{}\" (module {}): {e}", tool.name, tool.module)))?;
            let meta = Meta {
                name: tool.name.clone(),
                description: tool.description,
                permission: tool.permission,
                module: tool.module,
            };
            registry.tools.insert(
                tool.name,
                BoundTool {
                    meta,
                    schema: tool.schema,
                    run,
                },
            );
        }
        for resource in declared.resources {
            let template = template(&resource.uri).map_err(|why| {
                Error::boot(format!(
                    "the MCP resource \"{}\" (module {}) {why}",
                    resource.uri, resource.module
                ))
            })?;
            claim("resource", &resource.uri, resource.module)?;
            check("resource", &resource.uri, resource.module, &resource.permission)?;
            let run = (resource.bind)(services).map_err(|e| {
                Error::boot(format!(
                    "the MCP resource \"{}\" (module {}): {e}",
                    resource.uri, resource.module
                ))
            })?;
            let meta = Meta {
                name: resource.uri,
                description: resource.description,
                permission: resource.permission,
                module: resource.module,
            };
            registry.resources.push(BoundResource { meta, template, run });
        }
        registry.resources.sort_by(|a, b| a.meta.name.cmp(&b.meta.name));
        for prompt in declared.prompts {
            if !valid_name(&prompt.name) {
                return Err(Error::boot(format!(
                    "the MCP prompt \"{}\" (module {}): a name is a-z, digits, . _ -, starting with a letter",
                    prompt.name, prompt.module
                )));
            }
            claim("prompt", &prompt.name, prompt.module)?;
            check("prompt", &prompt.name, prompt.module, &prompt.permission)?;
            let run = (prompt.bind)(services).map_err(|e| {
                Error::boot(format!(
                    "the MCP prompt \"{}\" (module {}): {e}",
                    prompt.name, prompt.module
                ))
            })?;
            let meta = Meta {
                name: prompt.name.clone(),
                description: prompt.description,
                permission: prompt.permission,
                module: prompt.module,
            };
            registry.prompts.insert(
                prompt.name,
                BoundPrompt {
                    meta,
                    arguments: prompt.arguments,
                    run,
                },
            );
        }
        self.registry
            .set(registry)
            .map_err(|_| Error::boot("MCP capabilities were registered twice"))
    }

    fn registry(&self) -> &Registry {
        static EMPTY: OnceLock<Registry> = OnceLock::new();
        self.registry
            .get()
            .unwrap_or_else(|| EMPTY.get_or_init(Registry::default))
    }

    /// Every capability, its module and what a caller needs.
    pub fn list(&self) -> Vec<Listed> {
        let registry = self.registry();
        let line = |kind, meta: &Meta| Listed {
            kind,
            name: meta.name.clone(),
            module: meta.module,
            permission: meta.permission.clone(),
        };
        let mut all: Vec<Listed> = registry.tools.values().map(|t| line("tool", &t.meta)).collect();
        all.extend(registry.resources.iter().map(|r| line("resource", &r.meta)));
        all.extend(registry.prompts.values().map(|p| line("prompt", &p.meta)));
        all
    }

    async fn allowed(&self, session: &Session, meta: &Meta) -> bool {
        let allowed = match (&meta.permission, session.identity.is_guest()) {
            (None, false) => true,
            (None, true) => self.settings.allow_guests,
            (Some(_), true) => false,
            (Some(permission), false) => self
                .authorizer
                .allows(&session.ctx, &session.identity, permission)
                .await
                .unwrap_or(false),
        };
        if !allowed {
            // The client is told it does not exist; the log tells the truth.
            tracing::warn!(
                target: "mcp",
                transport = session.transport,
                principal = %session.identity.id,
                capability = %meta.name,
                module = meta.module,
                "access denied"
            );
        }
        allowed
    }

    /// Answers one JSON-RPC message. `None` for a notification, which gets no answer.
    pub async fn handle(&self, message: &str, session: &Session) -> Option<String> {
        if message.len() > LARGEST_MESSAGE {
            return Some(refusal(INVALID_REQUEST, "The message is too large."));
        }
        let Ok(parsed) = serde_json::from_str::<Value>(message) else {
            return Some(refusal(PARSE_ERROR, "The message is not JSON."));
        };
        let Some(object) = parsed.as_object() else {
            return Some(refusal(INVALID_REQUEST, "A message is one JSON object."));
        };
        let id = object.get("id").cloned();
        let id_ok = matches!(&id, None | Some(Value::String(_)) | Some(Value::Number(_)));
        let method = object.get("method").and_then(Value::as_str);
        let (true, Some(method), true) = (object.get("jsonrpc") == Some(&json!("2.0")), method, id_ok) else {
            // An answer from the client, or something that is not a request.
            if object.contains_key("result") || object.contains_key("error") {
                return None;
            }
            return Some(refusal(INVALID_REQUEST, "The message is not a JSON-RPC 2.0 request."));
        };
        let params = object.get("params").cloned().unwrap_or_else(|| json!({}));
        let Some(id) = id else {
            // A notification: nothing to answer, whatever it says.
            tracing::debug!(target: "mcp", transport = session.transport, method = %echo(method), "notification");
            return None;
        };
        tracing::debug!(target: "mcp", transport = session.transport, method = %echo(method), "request");
        if !params.is_object() {
            return Some(failure(&id, INVALID_PARAMS, "params must be an object.", None).to_string());
        }
        let outcome = match method {
            "initialize" => Outcome::Result(self.initialize(&params)),
            "ping" => Outcome::Result(json!({})),
            "tools/list" => Outcome::Result(self.tools(session).await),
            "tools/call" => self.call(&params, session).await,
            "resources/list" => Outcome::Result(self.resources(session, false).await),
            "resources/templates/list" => Outcome::Result(self.resources(session, true).await),
            "resources/read" => self.read(&params, session).await,
            "prompts/list" => Outcome::Result(self.prompts(session).await),
            "prompts/get" => self.prompt(&params, session).await,
            other => Outcome::Fail(METHOD_NOT_FOUND, format!("Unknown method: {}", echo(other)), None),
        };
        let answer = match outcome {
            Outcome::Result(result) => json!({ "jsonrpc": "2.0", "id": id, "result": result }),
            Outcome::Fail(code, message, data) => {
                tracing::info!(target: "mcp", transport = session.transport, code, "a request failed");
                failure(&id, code, &message, data)
            }
        };
        Some(answer.to_string())
    }

    fn initialize(&self, params: &Value) -> Value {
        let asked = params.get("protocolVersion").and_then(Value::as_str);
        let version = asked
            .filter(|v| PROTOCOL_VERSIONS.contains(v))
            .unwrap_or(PROTOCOL_VERSIONS[0]);
        json!({
            "protocolVersion": version,
            "capabilities": {
                "tools": { "listChanged": false },
                "resources": { "subscribe": false, "listChanged": false },
                "prompts": { "listChanged": false }
            },
            "serverInfo": { "name": self.settings.name, "version": self.settings.version }
        })
    }

    async fn tools(&self, session: &Session) -> Value {
        let mut tools = Vec::new();
        for tool in self.registry().tools.values() {
            if self.allowed(session, &tool.meta).await {
                tools.push(json!({
                    "name": tool.meta.name,
                    "description": tool.meta.description,
                    "inputSchema": closed(tool.schema.json_schema()),
                }));
            }
        }
        json!({ "tools": tools })
    }

    async fn call(&self, params: &Value, session: &Session) -> Outcome {
        let Some(name) = params.get("name").and_then(Value::as_str) else {
            return invalid("A tool call needs a name.");
        };
        let unknown = || Outcome::Fail(INVALID_PARAMS, format!("Unknown tool: {}", echo(name)), None);
        let Some(tool) = self.registry().tools.get(name) else {
            return unknown();
        };
        if !self.allowed(session, &tool.meta).await {
            return unknown();
        }
        let arguments = params.get("arguments").cloned().unwrap_or_else(|| json!({}));
        let Some(given) = arguments.as_object() else {
            return invalid("arguments must be an object.");
        };
        if arguments.to_string().len() > LARGEST_ARGUMENTS {
            return invalid("The arguments are too large.");
        }
        let names = tool.schema.names();
        let mut wrong = lynx_core::Invalid::default();
        for key in given.keys().filter(|k| !names.contains(&k.as_str())) {
            wrong.add(&echo(key), "is not expected");
        }
        let checked = if wrong.is_empty() {
            tool.schema.validate(&arguments)
        } else {
            Err(wrong)
        };
        let arguments = match checked {
            Ok(arguments) => arguments,
            Err(problems_found) => {
                return Outcome::Fail(
                    INVALID_PARAMS,
                    "Invalid arguments.".into(),
                    Some(problems(&problems_found)),
                );
            }
        };
        let started = Instant::now();
        let call = ToolCall {
            arguments,
            identity: session.identity.clone(),
            ctx: session.ctx.clone(),
        };
        let outcome = (tool.run)(call).await;
        let ms = started.elapsed().as_millis();
        let (transport, principal, module) = (session.transport, &session.identity.id, tool.meta.module);
        match outcome {
            Ok(reply) => {
                tracing::info!(target: "mcp", transport, %principal, capability = %tool.meta.name, module, ms, "tool called");
                let mut result = json!({
                    "content": [{ "type": "text", "text": reply.text }],
                    "isError": reply.error,
                });
                if let Some(data) = reply.structured {
                    result["structuredContent"] = data;
                }
                Outcome::Result(result)
            }
            Err(Error::Invalid(problems_found)) => Outcome::Fail(
                INVALID_PARAMS,
                "Invalid arguments.".into(),
                Some(problems(&problems_found)),
            ),
            Err(error) => {
                tracing::warn!(target: "mcp", transport, %principal, capability = %tool.meta.name, module, "tool failed");
                tracing::error!(%error, capability = %tool.meta.name, "an MCP tool failed");
                Outcome::Fail(INTERNAL_ERROR, "The tool failed.".into(), None)
            }
        }
    }

    async fn resources(&self, session: &Session, templates: bool) -> Value {
        let mut out = Vec::new();
        for resource in &self.registry().resources {
            if resource.template.is_some() != templates || !self.allowed(session, &resource.meta).await {
                continue;
            }
            let key = if templates { "uriTemplate" } else { "uri" };
            out.push(json!({
                key: resource.meta.name,
                "name": resource.meta.name,
                "description": resource.meta.description,
            }));
        }
        if templates {
            json!({ "resourceTemplates": out })
        } else {
            json!({ "resources": out })
        }
    }

    async fn read(&self, params: &Value, session: &Session) -> Outcome {
        let Some(uri) = params.get("uri").and_then(Value::as_str) else {
            return invalid("A read needs a uri.");
        };
        let missing = || Outcome::Fail(RESOURCE_NOT_FOUND, "Resource not found.".into(), None);
        let mut found = None;
        for resource in &self.registry().resources {
            match &resource.template {
                None if resource.meta.name == uri => {
                    found = Some((resource, BTreeMap::new()));
                    break;
                }
                Some((names, pattern)) => {
                    let Some(captures) = pattern.captures(uri) else {
                        continue;
                    };
                    let mut values = BTreeMap::new();
                    for (i, name) in names.iter().enumerate() {
                        let raw = captures.get(i + 1).map_or("", |m| m.as_str());
                        let Ok(decoded) = percent_encoding::percent_decode_str(raw).decode_utf8() else {
                            return missing();
                        };
                        // Still the client's text: one segment, printable.
                        if decoded.is_empty() || decoded.contains('/') || decoded.chars().any(char::is_control) {
                            return missing();
                        }
                        values.insert(name.clone(), decoded.into_owned());
                    }
                    found = Some((resource, values));
                    break;
                }
                None => {}
            }
        }
        let Some((resource, values)) = found else {
            return missing();
        };
        if !self.allowed(session, &resource.meta).await {
            return missing();
        }
        let call = ReadCall {
            uri: uri.to_owned(),
            params: values,
            identity: session.identity.clone(),
            ctx: session.ctx.clone(),
        };
        let (transport, principal, module) = (session.transport, &session.identity.id, resource.meta.module);
        match (resource.run)(call).await {
            Ok(content) => {
                tracing::info!(target: "mcp", transport, %principal, capability = %resource.meta.name, module, uri = %echo(uri), "resource read");
                let mut item = json!({ "uri": uri, "mimeType": content.mime });
                match (content.text, content.blob) {
                    (Some(text), _) => item["text"] = text.into(),
                    (None, Some(bytes)) => item["blob"] = BASE64.encode(bytes).into(),
                    (None, None) => item["text"] = "".into(),
                }
                Outcome::Result(json!({ "contents": [item] }))
            }
            Err(Error::Http { status: 404, .. }) => missing(),
            Err(error) => {
                tracing::warn!(target: "mcp", transport, %principal, capability = %resource.meta.name, module, "resource failed");
                tracing::error!(%error, capability = %resource.meta.name, "an MCP resource failed");
                Outcome::Fail(INTERNAL_ERROR, "The resource could not be read.".into(), None)
            }
        }
    }

    async fn prompts(&self, session: &Session) -> Value {
        let mut out = Vec::new();
        for prompt in self.registry().prompts.values() {
            if !self.allowed(session, &prompt.meta).await {
                continue;
            }
            let arguments: Vec<Value> = prompt
                .arguments
                .iter()
                .map(|a| json!({ "name": a.name, "description": a.description, "required": a.required }))
                .collect();
            out.push(
                json!({ "name": prompt.meta.name, "description": prompt.meta.description, "arguments": arguments }),
            );
        }
        json!({ "prompts": out })
    }

    async fn prompt(&self, params: &Value, session: &Session) -> Outcome {
        let Some(name) = params.get("name").and_then(Value::as_str) else {
            return invalid("A prompt needs a name.");
        };
        let unknown = || Outcome::Fail(INVALID_PARAMS, format!("Unknown prompt: {}", echo(name)), None);
        let Some(prompt) = self.registry().prompts.get(name) else {
            return unknown();
        };
        if !self.allowed(session, &prompt.meta).await {
            return unknown();
        }
        let given = params.get("arguments").cloned().unwrap_or_else(|| json!({}));
        let Some(given) = given.as_object() else {
            return invalid("arguments must be an object.");
        };
        let mut arguments = BTreeMap::new();
        let mut wrong = lynx_core::Invalid::default();
        for (key, value) in given {
            match (prompt.arguments.iter().any(|a| &a.name == key), value.as_str()) {
                (false, _) => wrong.add(&echo(key), "is not expected"),
                (true, None) => wrong.add(key, "must be a string"),
                (true, Some(text)) => {
                    arguments.insert(key.clone(), text.to_owned());
                }
            }
        }
        for argument in prompt.arguments.iter().filter(|a| a.required) {
            if !arguments.contains_key(&argument.name) {
                wrong.add(&argument.name, "is required");
            }
        }
        if !wrong.is_empty() {
            return Outcome::Fail(INVALID_PARAMS, "Invalid arguments.".into(), Some(problems(&wrong)));
        }
        let call = PromptCall {
            arguments,
            identity: session.identity.clone(),
            ctx: session.ctx.clone(),
        };
        let (transport, principal, module) = (session.transport, &session.identity.id, prompt.meta.module);
        match (prompt.run)(call).await {
            Ok(reply) => {
                tracing::info!(target: "mcp", transport, %principal, capability = %prompt.meta.name, module, "prompt loaded");
                let messages: Vec<Value> = reply
                    .messages
                    .iter()
                    .map(|m| json!({ "role": m.role, "content": { "type": "text", "text": m.text } }))
                    .collect();
                let mut result = Map::new();
                if let Some(description) = reply.description {
                    result.insert("description".into(), description.into());
                }
                result.insert("messages".into(), messages.into());
                Outcome::Result(Value::Object(result))
            }
            Err(error) => {
                tracing::error!(%error, capability = %prompt.meta.name, "an MCP prompt failed");
                Outcome::Fail(INTERNAL_ERROR, "The prompt failed.".into(), None)
            }
        }
    }
}

// What a client sends beyond the schema is refused, and the schema says so.
fn closed(mut schema: Value) -> Value {
    schema["additionalProperties"] = false.into();
    schema
}
