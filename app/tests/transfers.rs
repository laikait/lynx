//! The Transfers starter: CSV imports and exports of a workspace's records, each
//! checked when asked for, again when the job runs and again on download, and
//! cleaned up once they expire.

use std::collections::BTreeMap;
use std::path::PathBuf;

use lynx::{
    Booted, Config, Connections, Engine, Error, Identity, Method, Migrator, Query, Queue, Request, RequestContext,
    Response, StatusCode, Storage, header,
};
use module_accounts::Accounts;
use module_transfers::Transfers;
use module_workspaces::{EDITOR, MEMBERS, VIEWER, Workspaces};
use serde_json::{Value, json};

const PASSWORD: &str = "correct horse battery";
const ADA: &str = "ada@example.test";
const BOB: &str = "bob@example.test";
const CAROL: &str = "carol@example.test";
const DAVE: &str = "dave@example.test";

const UPLOAD: &str = "id,value\r\nalpha,one\r\nBad Id,two\r\nformula,=1+1\r\nempty,\r\n";

fn config(queue: &str) -> Config {
    let mut config = Config::default();
    config.set("database.connections.default.url", "sqlite::memory:");
    config.set("storage.disks.local.driver", "memory");
    config.set("queue.store", queue);
    config.set("Workspaces.enabled", true);
    config.set("Transfers.enabled", true);
    config
}

async fn boot(queue: &str) -> Booted {
    let templates = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../templates");
    let booted = app::install(Engine::new(config(queue), templates)).boot().unwrap();
    let database = booted.services.get::<Connections>().unwrap().get(None).unwrap();
    Migrator::new(database, &booted.migrations).migrate().await.unwrap();
    let accounts = booted.services.get::<Accounts>().unwrap();
    for (email, name) in [(ADA, "Ada"), (BOB, "Bob"), (CAROL, "Carol"), (DAVE, "Dave")] {
        accounts.create(email, name, PASSWORD).await.unwrap();
    }
    booted
}

async fn person(booted: &Booted, email: &str) -> Identity {
    let auth = booted.services.get::<lynx::Auth>().unwrap();
    auth.find(email).await.unwrap().unwrap()
}

// Ada's workspace, with Bob an editor and Carol a viewer.
async fn workspace(booted: &Booted) -> String {
    let workspaces = booted.services.get::<Workspaces>().unwrap();
    let id = workspaces.create(&person(booted, ADA).await, "Books").await.unwrap();
    let mut db = booted.services.get::<Connections>().unwrap().get(None).unwrap();
    for (email, role) in [(BOB, EDITOR), (CAROL, VIEWER)] {
        let user = person(booted, email).await.id;
        let row = vec![
            ("workspace_id", id.as_str().into()),
            ("user_id", user.as_str().into()),
            ("role", role.into()),
        ];
        Query::table(MEMBERS).insert(&mut db, row).await.unwrap();
    }
    id
}

fn status(error: Error) -> u16 {
    match error {
        Error::Http { status, .. } => status,
        other => panic!("{other}"),
    }
}

async fn stored_state(booted: &Booted, id: &str) -> String {
    let mut db = booted.services.get::<Connections>().unwrap().get(None).unwrap();
    let state = Query::table("transfers")
        .filter("id", "=", id)
        .value(&mut db, "state")
        .await
        .unwrap();
    match state {
        Some(lynx::Value::Text(state)) => state,
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn a_workspace_import_and_export_run_for_its_members_and_reach_no_one_else() {
    let booted = boot("sync").await;
    let transfers = booted.services.get::<Transfers>().unwrap();
    let ctx = RequestContext::default();
    let ws = workspace(&booted).await;
    let (ada, bob, carol, dave) = (
        person(&booted, ADA).await,
        person(&booted, BOB).await,
        person(&booted, CAROL).await,
        person(&booted, DAVE).await,
    );

    let (imports, exports) = transfers.types(&ctx, &ada, Some(&ws)).await.unwrap();
    assert_eq!(
        (imports, exports),
        (
            vec!["workspace-records".to_owned()],
            vec!["workspace-records".to_owned()]
        )
    );

    // Under the sync queue the job has run by the time the call returns.
    let import = transfers
        .start_import(&ctx, &ada, Some(&ws), "workspace-records", UPLOAD.into())
        .await
        .unwrap();
    let progress = transfers.status(&ctx, &ada, &import).await.unwrap();
    assert_eq!(progress["state"], "ready", "{progress}");
    assert_eq!(progress["kind"], "import");
    assert_eq!(
        (&progress["progress"]["accepted"], &progress["progress"]["rejected"]),
        (&json!(2), &json!(2))
    );
    let report = transfers.rejections(&ctx, &ada, &import).await.unwrap();
    assert!(report.starts_with("line,problem,id,value\r\n"), "{report}");
    assert!(
        report.contains("3,") && report.contains("Bad Id") && report.contains("5,"),
        "{report}"
    );

    let workspaces = booted.services.get::<Workspaces>().unwrap();
    let scope = workspaces.within(&ctx, &ada, &ws, "workspace.read").await.unwrap();
    assert_eq!(
        workspaces.record(&ctx, &scope, "alpha").await.unwrap().as_deref(),
        Some("one")
    );

    // An editor exports; the formula comes back as text.
    let export = transfers
        .start_export(&ctx, &bob, Some(&ws), "workspace-records")
        .await
        .unwrap();
    let file = transfers.download(&ctx, &bob, &export).await.unwrap();
    assert_eq!(
        String::from_utf8(file).unwrap(),
        "id,value\r\nalpha,one\r\nformula,'=1+1\r\n"
    );
    // An import has no file to download, and an export no rejections.
    assert_eq!(status(transfers.download(&ctx, &ada, &import).await.unwrap_err()), 404);
    assert_eq!(
        status(transfers.rejections(&ctx, &bob, &export).await.unwrap_err()),
        404
    );

    // A transfer is its owner's alone, even for the workspace's owner.
    assert_eq!(status(transfers.status(&ctx, &ada, &export).await.unwrap_err()), 404);
    assert_eq!(status(transfers.download(&ctx, &ada, &export).await.unwrap_err()), 404);
    assert_eq!(transfers.listing(&ctx, &ada, Some(&ws), 0).await.unwrap().len(), 1);
    assert_eq!(transfers.listing(&ctx, &bob, Some(&ws), 0).await.unwrap().len(), 1);

    // A viewer cannot transfer; someone outside does not see the workspace.
    let refused = transfers
        .start_import(&ctx, &carol, Some(&ws), "workspace-records", UPLOAD.into())
        .await;
    assert_eq!(status(refused.unwrap_err()), 403);
    let refused = transfers
        .start_export(&ctx, &carol, Some(&ws), "workspace-records")
        .await;
    assert_eq!(status(refused.unwrap_err()), 403);
    let refused = transfers
        .start_export(&ctx, &dave, Some(&ws), "workspace-records")
        .await;
    assert_eq!(status(refused.unwrap_err()), 404);
    let refused = transfers.types(&ctx, &Identity::guest(), Some(&ws)).await;
    assert_eq!(status(refused.unwrap_err()), 401);
    let refused = transfers.start_export(&ctx, &ada, Some(&ws), "no-such-type").await;
    assert_eq!(status(refused.unwrap_err()), 404);

    // A file that is no CSV of the type is refused at once, and nothing runs.
    let refused = transfers
        .start_import(&ctx, &ada, Some(&ws), "workspace-records", b"name\r\nx\r\n".to_vec())
        .await;
    assert_eq!(status(refused.unwrap_err()), 422);
    let listed = transfers.listing(&ctx, &ada, Some(&ws), 0).await.unwrap();
    let failed: Vec<&Value> = listed.iter().filter(|t| t["state"] == "expired").collect();
    assert_eq!((listed.len(), failed.len()), (2, 1), "{listed:?}");
    assert!(
        failed[0]["last_error"].as_str().unwrap().contains("column id"),
        "{listed:?}"
    );
}

#[tokio::test]
async fn account_transfers_need_transfers_use() {
    let booted = boot("sync").await;
    let transfers = booted.services.get::<Transfers>().unwrap();
    let ctx = RequestContext::default();
    let ada = person(&booted, ADA).await;
    assert_eq!(status(transfers.types(&ctx, &ada, None).await.unwrap_err()), 403);
    assert_eq!(status(transfers.listing(&ctx, &ada, None, 0).await.unwrap_err()), 403);

    let accounts = booted.services.get::<Accounts>().unwrap();
    accounts.grant(ADA, "transfers.user").await.unwrap();
    let ada = person(&booted, ADA).await;
    // Only workspace types are built in.
    assert_eq!(
        transfers.types(&ctx, &ada, None).await.unwrap(),
        (Vec::new(), Vec::new())
    );
    let refused = transfers.start_export(&ctx, &ada, None, "workspace-records").await;
    assert_eq!(status(refused.unwrap_err()), 404);
}

#[tokio::test]
async fn a_queued_transfer_is_checked_again_when_its_job_runs() {
    let booted = boot("database").await;
    let transfers = booted.services.get::<Transfers>().unwrap();
    let queue = booted.services.get::<Queue>().unwrap();
    let ctx = RequestContext::default();
    let ws = workspace(&booted).await;
    let (ada, bob) = (person(&booted, ADA).await, person(&booted, BOB).await);

    let kept = transfers
        .start_export(&ctx, &ada, Some(&ws), "workspace-records")
        .await
        .unwrap();
    let dropped = transfers
        .start_export(&ctx, &bob, Some(&ws), "workspace-records")
        .await
        .unwrap();
    assert_eq!(transfers.status(&ctx, &bob, &dropped).await.unwrap()["state"], "queued");

    // Bob leaves before the worker gets to his export.
    let workspaces = booted.services.get::<Workspaces>().unwrap();
    let owner = workspaces.within(&ctx, &ada, &ws, "workspace.members").await.unwrap();
    workspaces.remove(&ctx, &owner, &bob.id).await.unwrap();
    while queue.run_next("default").await.unwrap().is_some() {}

    assert_eq!(stored_state(&booted, &kept).await, "ready");
    assert_eq!(stored_state(&booted, &dropped).await, "blocked");
    assert_eq!(status(transfers.download(&ctx, &bob, &dropped).await.unwrap_err()), 404);
    let file = transfers.download(&ctx, &ada, &kept).await.unwrap();
    assert_eq!(file, b"id,value\r\n");
}

#[tokio::test]
async fn expired_transfers_lose_their_files_but_keep_their_summary() {
    let booted = boot("sync").await;
    let transfers = booted.services.get::<Transfers>().unwrap();
    let ctx = RequestContext::default();
    let ws = workspace(&booted).await;
    let ada = person(&booted, ADA).await;
    let import = transfers
        .start_import(&ctx, &ada, Some(&ws), "workspace-records", UPLOAD.into())
        .await
        .unwrap();
    let export = transfers
        .start_export(&ctx, &ada, Some(&ws), "workspace-records")
        .await
        .unwrap();
    let disk = booted.services.get::<Storage>().unwrap().disk("local").unwrap();
    let folder = format!("workspaces/{ws}/transfers");
    assert_eq!(disk.list(&folder).await.unwrap().len(), 2);
    assert_eq!(transfers.prune(100).await.unwrap(), 0);

    let mut db = booted.services.get::<Connections>().unwrap().get(None).unwrap();
    Query::table("transfers")
        .filter_in("id", [import.as_str(), export.as_str()])
        .update(&mut db, vec![("expires_at", 1_i64.into())])
        .await
        .unwrap();
    assert_eq!(transfers.prune(100).await.unwrap(), 2);
    assert!(disk.list(&folder).await.unwrap().is_empty());
    assert_eq!(Query::table("csv_imports").count(&mut db).await.unwrap(), 0);
    let summary = transfers.status(&ctx, &ada, &import).await.unwrap();
    assert_eq!(summary["state"], "expired");
    assert!(summary.get("progress").is_none());
    assert_eq!(status(transfers.download(&ctx, &ada, &export).await.unwrap_err()), 404);
    assert_eq!(transfers.prune(100).await.unwrap(), 0);
}

#[test]
fn transfers_need_workspaces_on() {
    let mut config = config("sync");
    config.set("Workspaces.enabled", false);
    let templates = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../templates");
    let refused = app::install(Engine::new(config, templates)).boot().err().unwrap();
    assert!(refused.to_string().contains("Workspaces"), "{refused}");
}

#[tokio::test]
async fn the_routes_take_an_upload_and_send_the_file_back_to_its_owner_alone() {
    let booted = boot("sync").await;
    let ws = workspace(&booted).await;
    let (mut ada, mut bob) = (Browser::default(), Browser::default());
    ada.log_in(&booted, ADA).await;
    bob.log_in(&booted, BOB).await;

    let (code, catalog) = ada
        .send(
            &booted,
            Method::GET,
            &format!("/transfers/catalog?workspace={ws}"),
            None,
        )
        .await;
    assert_eq!(code, StatusCode::OK, "{catalog}");
    assert_eq!(catalog["imports"], json!(["workspace-records"]));

    let boundary = "lynx-boundary";
    let body = format!(
        "--{boundary}\r\nContent-Disposition: form-data; name=\"workspace\"\r\n\r\n{ws}\r\n\
         --{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"r.csv\"\r\n\
         Content-Type: text/csv\r\n\r\n{UPLOAD}\r\n--{boundary}--\r\n"
    );
    let kind = format!("multipart/form-data; boundary={boundary}");
    let response = ada
        .raw(
            &booted,
            Method::POST,
            "/transfers/imports/workspace-records",
            Some((&kind, body.into_bytes())),
        )
        .await;
    assert_eq!(response.status, StatusCode::ACCEPTED);
    let started: Value = serde_json::from_slice(&response.body).unwrap();
    let id = started["id"].as_str().unwrap();
    let (_, progress) = ada.send(&booted, Method::GET, &format!("/transfers/{id}"), None).await;
    assert_eq!(progress["progress"]["accepted"], 2, "{progress}");
    let report = ada
        .raw(&booted, Method::GET, &format!("/transfers/{id}/rejections"), None)
        .await;
    assert_eq!(report.status, StatusCode::OK);
    assert_eq!(report.headers[header::CONTENT_TYPE], "text/csv; charset=utf-8");

    let (code, started) = ada
        .send(
            &booted,
            Method::POST,
            "/transfers/exports/workspace-records",
            Some(json!({ "workspace": ws })),
        )
        .await;
    assert_eq!(code, StatusCode::ACCEPTED, "{started}");
    let path = format!("/transfers/{}/download", started["id"].as_str().unwrap());
    let file = ada.raw(&booted, Method::GET, &path, None).await;
    assert_eq!(file.status, StatusCode::OK);
    assert_eq!(file.headers[header::CACHE_CONTROL], "private, no-store");
    assert_eq!(
        file.headers[header::CONTENT_DISPOSITION],
        "attachment; filename=\"export.csv\""
    );
    assert!(file.body.starts_with(b"id,value\r\nalpha,one\r\n"));
    assert_eq!(
        bob.raw(&booted, Method::GET, &path, None).await.status,
        StatusCode::NOT_FOUND
    );

    let (code, listed) = ada
        .send(&booted, Method::GET, &format!("/transfers?workspace={ws}"), None)
        .await;
    assert_eq!(code, StatusCode::OK);
    assert_eq!(listed["transfers"].as_array().unwrap().len(), 2);
    let (code, _) = ada.send(&booted, Method::GET, "/transfers/not-an-id", None).await;
    assert_eq!(code, StatusCode::NOT_FOUND);
    let (code, _) = Browser::default().send(&booted, Method::GET, "/transfers", None).await;
    assert_ne!(code, StatusCode::OK);
}

#[derive(Default)]
struct Browser(BTreeMap<String, String>);

impl Browser {
    async fn send(&mut self, booted: &Booted, method: Method, path: &str, body: Option<Value>) -> (StatusCode, Value) {
        let body = body.map(|json| ("application/json".to_owned(), json.to_string().into_bytes()));
        let response = self
            .raw(
                booted,
                method,
                path,
                body.as_ref().map(|(k, b)| (k.as_str(), b.clone())),
            )
            .await;
        let value = serde_json::from_slice(&response.body).unwrap_or(Value::Null);
        (response.status, value)
    }

    async fn raw(&mut self, booted: &Booted, method: Method, path: &str, body: Option<(&str, Vec<u8>)>) -> Response {
        let mut request = Request::new(method, path).unwrap();
        request
            .headers
            .insert(header::ACCEPT, "application/json".parse().unwrap());
        if !self.0.is_empty() {
            let cookies: Vec<String> = self.0.iter().map(|(k, v)| format!("{k}={v}")).collect();
            request
                .headers
                .insert(header::COOKIE, cookies.join("; ").parse().unwrap());
        }
        if let Some(token) = self.0.get("__Host-XSRF-TOKEN") {
            request.headers.insert("x-csrf-token", token.parse().unwrap());
        }
        if let Some((kind, bytes)) = body {
            request.headers.insert(header::CONTENT_TYPE, kind.parse().unwrap());
            request.body = bytes.into();
        }
        let response = booted.http.handle(request).await;
        for cookie in response.headers.get_all(header::SET_COOKIE) {
            let cookie = cookie.to_str().unwrap();
            let (name, value) = cookie.split(';').next().unwrap().split_once('=').unwrap();
            self.0.insert(name.to_owned(), value.to_owned());
        }
        response
    }

    async fn log_in(&mut self, booted: &Booted, email: &str) {
        self.raw(booted, Method::GET, "/login", None).await;
        let form = format!("login={email}&password={}", PASSWORD.replace(' ', "+"));
        let body = Some(("application/x-www-form-urlencoded", form.into_bytes()));
        let response = self.raw(booted, Method::POST, "/login", body).await;
        assert_eq!(response.status, StatusCode::SEE_OTHER);
    }
}
