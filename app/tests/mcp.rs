//! MCP through the real pipeline: a module's tool, resource and prompt, what each
//! caller may see, input checks, and the HTTP and STDIO transports.

use std::path::PathBuf;
use std::sync::Arc;

use lynx::{
    Booted, Config, Connections, Engine, Field, McpContent, McpPrompt, McpResource, McpServer, McpSession, McpTool,
    Method, Migrator, ModuleContext, PromptArgument, PromptCall, PromptMessage, PromptReply, ReadCall, Request, Schema,
    StatusCode, ToolCall, ToolReply, header,
};
use module_accounts::Accounts;
use serde_json::{Value, json};

const ADA: &str = "ada@example.test";

fn probe(m: &mut ModuleContext) {
    m.capability("invoice.read", "See invoices.")
        .role("accountant", &["invoice.read"], &[]);
    let number = Schema::new().field(Field::string("number").pattern("INV-[0-9]{1,6}", "an invoice number"));
    m.mcp_tool(
        McpTool::new(
            "invoice.find",
            "Find an invoice by its number.",
            number,
            |call: ToolCall| async move {
                let number = call.arguments["number"].as_str().unwrap_or_default().to_owned();
                if number == "INV-0" {
                    return Ok(ToolReply::error("No invoice has that number."));
                }
                if number == "INV-666" {
                    return Err(lynx::Error::internal("SELECT secret FROM invoices"));
                }
                Ok(ToolReply::structured(
                    json!({ "number": number, "by": call.identity.id }),
                    "Found it.",
                ))
            },
        )
        .permission("invoice.read"),
    );
    m.mcp_tool(McpTool::new(
        "hello",
        "Say hello.",
        Schema::new(),
        |_: ToolCall| async { Ok(ToolReply::text("hello")) },
    ));
    m.mcp_resource(
        McpResource::new("invoice://{number}", "One invoice.", |read: ReadCall| async move {
            match read.params["number"].as_str() {
                "INV-1" => Ok(McpContent::json(&json!({ "number": "INV-1", "total": 10 }))),
                _ => Err(lynx::Error::not_found()),
            }
        })
        .permission("invoice.read"),
    );
    m.mcp_resource(McpResource::new("status://app", "Is it up.", |_: ReadCall| async {
        Ok(McpContent::text("up", "text/plain"))
    }));
    m.mcp_prompt(McpPrompt::new(
        "invoice.chase",
        "Draft a reminder.",
        vec![PromptArgument::new("number", "The invoice number.", true)],
        |call: PromptCall| async move {
            let text = format!("Draft a polite reminder for invoice {}.", call.arguments["number"]);
            Ok(PromptReply::new(vec![PromptMessage::user(text)]).described("A reminder"))
        },
    ));
}

async fn boot(extra: &[(&str, Value)]) -> (Booted, String, String) {
    let mut config = Config::default();
    config.set("database.connections.default.url", "sqlite::memory:");
    config.set("app.url", "https://erp.test");
    config.set("mcp.http", true);
    for (name, value) in extra {
        config.set(name, value.clone());
    }
    let templates = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../templates");
    let booted = app::install(Engine::new(config, templates))
        .module("Probe", probe)
        .boot()
        .unwrap();
    let database = booted.services.get::<Connections>().unwrap().get(None).unwrap();
    Migrator::new(database, &booted.migrations).migrate().await.unwrap();
    let accounts = booted.services.get::<Accounts>().unwrap();
    accounts.create(ADA, "Ada", "correct horse battery").await.unwrap();
    accounts
        .create("bob@example.test", "Bob", "correct horse battery")
        .await
        .unwrap();
    accounts.grant(ADA, "accountant").await.unwrap();
    let ada = accounts.create_token(ADA, "mcp", None).await.unwrap();
    let bob = accounts.create_token("bob@example.test", "mcp", None).await.unwrap();
    (booted, ada, bob)
}

fn message(id: u64, method: &str, params: Value) -> String {
    json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }).to_string()
}

async fn post(booted: &Booted, token: Option<&str>, body: &str) -> (StatusCode, Value) {
    let mut request = Request::new(Method::POST, "/mcp").unwrap();
    request
        .headers
        .insert(header::CONTENT_TYPE, "application/json".parse().unwrap());
    if let Some(token) = token {
        request
            .headers
            .insert(header::AUTHORIZATION, format!("Bearer {token}").parse().unwrap());
    }
    request.body = body.to_owned().into();
    let response = booted.http.handle(request).await;
    let value = serde_json::from_slice(&response.body).unwrap_or(Value::Null);
    (response.status, value)
}

fn names(list: &Value, key: &str) -> Vec<String> {
    list.as_array()
        .unwrap()
        .iter()
        .map(|t| t[key].as_str().unwrap().to_owned())
        .collect()
}

#[tokio::test]
async fn a_caller_sees_and_uses_only_what_its_permissions_allow() {
    let (booted, ada, bob) = boot(&[]).await;
    let (status, init) = post(
        &booted,
        Some(&ada),
        &message(1, "initialize", json!({ "protocolVersion": "2025-06-18" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(init["result"]["protocolVersion"], "2025-06-18");

    let (_, tools) = post(&booted, Some(&ada), &message(2, "tools/list", json!({}))).await;
    // Notes offers notes.latest to anyone signed in; notes.add takes notes.write.
    assert_eq!(
        names(&tools["result"]["tools"], "name"),
        ["hello", "invoice.find", "notes.latest"]
    );
    let schema = &tools["result"]["tools"][1]["inputSchema"];
    assert_eq!(schema["additionalProperties"], false);
    assert_eq!(schema["properties"]["number"]["pattern"], "^(?:INV-[0-9]{1,6})$");
    // Bob lacks the permission: he cannot tell the tool exists.
    let (_, tools) = post(&booted, Some(&bob), &message(3, "tools/list", json!({}))).await;
    assert_eq!(names(&tools["result"]["tools"], "name"), ["hello", "notes.latest"]);
    let call = |n: &str| {
        message(
            4,
            "tools/call",
            json!({ "name": "invoice.find", "arguments": { "number": n } }),
        )
    };
    let (_, refused) = post(&booted, Some(&bob), &call("INV-1")).await;
    let (_, nothing) = post(
        &booted,
        Some(&bob),
        &message(4, "tools/call", json!({ "name": "no.such" })),
    )
    .await;
    assert_eq!(refused["error"]["code"], nothing["error"]["code"]);
    assert_eq!(refused["error"]["message"], "Unknown tool: invoice.find");

    let (_, found) = post(&booted, Some(&ada), &call("INV-1")).await;
    assert_eq!(found["result"]["structuredContent"]["number"], "INV-1");
    assert_eq!(found["result"]["isError"], false);
    let (_, missing) = post(&booted, Some(&ada), &call("INV-0")).await;
    assert_eq!(missing["result"]["isError"], true);
    // What a handler's error says never reaches the client.
    let (_, failed) = post(&booted, Some(&ada), &call("INV-666")).await;
    assert_eq!(failed["error"]["message"], "The tool failed.");
    assert!(!failed.to_string().contains("SELECT"));
    // Input the schema refuses, or did not ask for, is refused without echoing it.
    let (_, wrong) = post(&booted, Some(&ada), &call("<script>")).await;
    assert_eq!(wrong["error"]["code"], -32602);
    assert!(!wrong.to_string().contains("<script>"));
    let extra = message(
        5,
        "tools/call",
        json!({ "name": "invoice.find", "arguments": { "number": "INV-1", "admin": true } }),
    );
    let (_, extra) = post(&booted, Some(&ada), &extra).await;
    assert_eq!(extra["error"]["data"]["problems"][0]["path"], "admin");

    let (_, templates) = post(&booted, Some(&ada), &message(6, "resources/templates/list", json!({}))).await;
    assert_eq!(
        names(&templates["result"]["resourceTemplates"], "uriTemplate"),
        ["invoice://{number}", "note://{id}"]
    );
    let (_, fixed) = post(&booted, Some(&bob), &message(7, "resources/list", json!({}))).await;
    assert_eq!(names(&fixed["result"]["resources"], "uri"), ["status://app"]);
    let read = |uri: &str| message(8, "resources/read", json!({ "uri": uri }));
    let (_, invoice) = post(&booted, Some(&ada), &read("invoice://INV-1")).await;
    assert_eq!(invoice["result"]["contents"][0]["mimeType"], "application/json");
    let (_, hidden) = post(&booted, Some(&bob), &read("invoice://INV-1")).await;
    assert_eq!(hidden["error"]["code"], -32002);
    for uri in ["invoice://..%2F..%2Fetc", "invoice://INV-9", "invoice://a/b"] {
        let (_, gone) = post(&booted, Some(&ada), &read(uri)).await;
        assert_eq!(gone["error"]["code"], -32002, "{uri}");
    }

    let (_, prompt) = post(
        &booted,
        Some(&bob),
        &message(
            9,
            "prompts/get",
            json!({ "name": "invoice.chase", "arguments": { "number": "INV-1" } }),
        ),
    )
    .await;
    assert_eq!(
        prompt["result"]["messages"][0]["content"]["text"],
        "Draft a polite reminder for invoice INV-1."
    );
    let (_, short) = post(
        &booted,
        Some(&bob),
        &message(9, "prompts/get", json!({ "name": "invoice.chase" })),
    )
    .await;
    assert_eq!(short["error"]["data"]["problems"][0]["path"], "number");
}

#[tokio::test]
async fn the_http_transport_refuses_what_it_should() {
    let (booted, ada, _) = boot(&[]).await;
    let ping = message(1, "ping", json!({}));
    // No token, and a token that is refused: never served as a guest.
    let (status, body) = post(&booted, None, &ping).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(body["error"]["code"], -32600);
    assert_eq!(
        post(&booted, Some("lynx_wrong"), &ping).await.0,
        StatusCode::UNAUTHORIZED
    );
    // A notification is accepted with no body.
    let note = json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }).to_string();
    assert_eq!(post(&booted, Some(&ada), &note).await.0, StatusCode::ACCEPTED);
    // Not JSON-RPC, and not JSON.
    assert_eq!(post(&booted, Some(&ada), "[1]").await.1["error"]["code"], -32600);
    assert_eq!(post(&booted, Some(&ada), "{").await.1["error"]["code"], -32700);

    let send = |edit: &dyn Fn(&mut Request)| {
        let mut request = Request::new(Method::POST, "/mcp").unwrap();
        request
            .headers
            .insert(header::CONTENT_TYPE, "application/json".parse().unwrap());
        request
            .headers
            .insert(header::AUTHORIZATION, format!("Bearer {ada}").parse().unwrap());
        request.body = ping.clone().into();
        edit(&mut request);
        let http = booted.http.clone();
        async move { http.handle(request).await.status }
    };
    let other_site = send(&|r| {
        r.headers.insert(header::ORIGIN, "https://evil.test".parse().unwrap());
    });
    assert_eq!(other_site.await, StatusCode::FORBIDDEN);
    let same_site = send(&|r| {
        r.headers.insert(header::ORIGIN, "https://erp.test".parse().unwrap());
    });
    assert_eq!(same_site.await, StatusCode::OK);
    let text = send(&|r| {
        r.headers.insert(header::CONTENT_TYPE, "text/plain".parse().unwrap());
    });
    assert_eq!(text.await, StatusCode::UNSUPPORTED_MEDIA_TYPE);
    let html_only = send(&|r| {
        r.headers.insert(header::ACCEPT, "text/html".parse().unwrap());
    });
    assert_eq!(html_only.await, StatusCode::NOT_ACCEPTABLE);
    let old = send(&|r| {
        r.headers.insert("mcp-protocol-version", "2020-01-01".parse().unwrap());
    });
    assert_eq!(old.await, StatusCode::BAD_REQUEST);
    let get = booted.http.handle(Request::new(Method::GET, "/mcp").unwrap()).await;
    assert_eq!(get.status, StatusCode::METHOD_NOT_ALLOWED);

    // Off unless asked for.
    let (off, ada, _) = boot(&[("mcp.http", json!(false))]).await;
    assert_eq!(post(&off, Some(&ada), &ping).await.0, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn guests_get_only_what_names_no_permission_and_only_when_allowed() {
    let (booted, _, _) = boot(&[("mcp.allow_guests", json!(true))]).await;
    let (status, tools) = post(&booted, None, &message(1, "tools/list", json!({}))).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(names(&tools["result"]["tools"], "name"), ["hello", "notes.latest"]);
}

#[tokio::test]
async fn stdio_answers_a_line_for_each_request_and_skips_what_is_too_large() {
    let (booted, _, _) = boot(&[]).await;
    let server = booted.services.get::<McpServer>().unwrap();
    let auth = booted.services.get::<lynx::Auth>().unwrap();
    let ada = auth.find(ADA).await.unwrap().unwrap();
    assert!(auth.find("nobody@example.test").await.unwrap().is_none());
    let session = McpSession::new(ada, "stdio");
    let huge = format!("{{\"x\":\"{}\"}}", "a".repeat(1024 * 1024 + 10));
    let input = format!(
        "{}\n{}\n{huge}\n\n{}\n",
        message(1, "tools/list", json!({})),
        json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
        message(2, "ping", json!({}))
    );
    let mut output = Vec::new();
    lynx_mcp_serve(&server, &session, input.as_bytes(), &mut output).await;
    let lines: Vec<Value> = String::from_utf8(output)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(lines.len(), 3);
    assert_eq!(
        names(&lines[0]["result"]["tools"], "name"),
        ["hello", "invoice.find", "notes.latest"]
    );
    assert_eq!(lines[1]["error"]["code"], -32600);
    assert_eq!(lines[2]["id"], 2);
}

async fn lynx_mcp_serve(server: &Arc<McpServer>, session: &McpSession, input: &[u8], output: &mut Vec<u8>) {
    lynx::serve_stdio(server, session, input, output).await.unwrap();
}
