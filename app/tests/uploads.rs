//! A form with a file, through the real pipeline and CSRF check.

use std::path::PathBuf;
use std::sync::Arc;

use lynx::{
    Booted, Config, Engine, Field, Method, ModuleContext, Request, Response, Result, Schema, UploadPolicy, header,
};

const KEY: &str = "base64:MDEyMzQ1Njc4OWFiY2RlZjAxMjM0NTY3ODlhYmNkZWY=";

#[derive(serde::Deserialize)]
struct Caption {
    title: String,
}

fn folder() -> PathBuf {
    std::env::temp_dir().join(format!("lynx-uploads-{}", std::process::id()))
}

async fn upload(request: Request) -> Result<Response> {
    let caption: Caption = request.read(&Schema::new().field(Field::string("title")))?;
    let Some(file) = request.file("photo")? else {
        return Ok(Response::text("no file"));
    };
    let name = UploadPolicy::images().store(&file, folder()).await?;
    Ok(Response::text(format!("{} {name}", caption.title)))
}

fn probe(m: &mut ModuleContext) {
    m.routes(|r| {
        r.get("/form", |_: Request| async { Ok(Response::html("<p>form</p>")) });
        r.post("/photos", upload);
    });
}

async fn boot() -> Arc<Booted> {
    let mut config = Config::default();
    config.set("database.connections.default.url", "sqlite::memory:");
    config.set("security.key", KEY);
    let templates = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../templates");
    let booted = app::install(Engine::new(config, templates))
        .module("Probe", probe)
        .boot()
        .unwrap();
    Arc::new(booted)
}

// The CSRF cookie and the token it holds, as a browser gets them with a page.
async fn cookie(booted: &Booted) -> (String, String) {
    let request = Request::new(Method::GET, "/form").unwrap();
    let response = booted.http.handle(request).await;
    let set = response.headers.get(header::SET_COOKIE).unwrap().to_str().unwrap();
    let cookie = set.split(';').next().unwrap().to_owned();
    let token = cookie.split_once('=').unwrap().1.to_owned();
    (cookie, token)
}

// What a browser sends: fields as (name, file name, contents).
async fn send(booted: &Booted, cookie: &str, fields: &[(&str, Option<&str>, &[u8])]) -> Response {
    let mut body = Vec::new();
    for (name, file, content) in fields {
        let file = file.map(|f| format!("; filename=\"{f}\"")).unwrap_or_default();
        let head = format!("--edge\r\nContent-Disposition: form-data; name=\"{name}\"{file}\r\n\r\n");
        body.extend_from_slice(head.as_bytes());
        body.extend_from_slice(content);
        body.extend_from_slice(b"\r\n");
    }
    body.extend_from_slice(b"--edge--\r\n");
    let mut request = Request::new(Method::POST, "/photos").unwrap();
    let kind = "multipart/form-data; boundary=edge".parse().unwrap();
    request.headers.insert(header::CONTENT_TYPE, kind);
    request.headers.insert(header::COOKIE, cookie.parse().unwrap());
    request.body = body.into();
    booted.http.handle(request).await
}

#[tokio::test]
async fn a_file_arrives_whole_and_is_stored_under_a_new_name() {
    let booted = boot().await;
    let (cookie, token) = cookie(&booted).await;
    let token = ("_token", None, token.as_bytes());
    let title = ("title", None, &b"Sea"[..]);
    // A one by one GIF, with the zero bytes a real file has.
    let gif: &[u8] = b"GIF89a\x01\x00\x01\x00\x00\x00\x00;";

    let refused = send(&booted, &cookie, &[title, ("photo", Some("a.gif"), gif)]).await;
    assert_eq!(refused.status, 403);

    let sent = send(&booted, &cookie, &[token, title, ("photo", Some("../a.gif"), gif)]).await;
    assert_eq!(sent.status, 200);
    let answer = String::from_utf8(sent.body.to_vec()).unwrap();
    let name = answer.strip_prefix("Sea ").unwrap();
    assert!(name.len() == 36 && name.ends_with(".gif"), "{name}");
    assert_eq!(std::fs::read(folder().join(name)).unwrap(), gif);

    let wrong = send(&booted, &cookie, &[token, title, ("photo", Some("a.gif"), b"<?php")]).await;
    assert_eq!(wrong.status, 400);
    let untitled = send(&booted, &cookie, &[token, ("photo", Some("a.gif"), gif)]).await;
    assert_eq!(untitled.status, 400);
    let none = send(&booted, &cookie, &[token, title, ("photo", Some(""), b"")]).await;
    assert_eq!(&none.body[..], b"no file");

    // Only the one accepted file is there, and no partial one.
    assert_eq!(std::fs::read_dir(folder()).unwrap().count(), 1);
    std::fs::remove_dir_all(folder()).unwrap();
}
