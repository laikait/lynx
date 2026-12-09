//! Managing roles from the browser, as somebody who may.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use lynx::{
    Booted, Config, Connections, Engine, Method, Migrator, ModuleContext, Request, Response, StatusCode, header,
};
use module_accounts::Accounts;

const PASSWORD: &str = "correct horse battery";
const TYPED: &str = "correct+horse+battery";
const BOSS: &str = "boss@example.test";
const LEAD: &str = "lead@example.test";
const BOB: &str = "bob@example.test";

fn probe(m: &mut ModuleContext) {
    m.capability("report.read", "Read the report.");
    m.capability("report.write", "Change the report.");
    m.role("reader", &["report.read"], &[]);
    m.role("writer", &["report.write"], &[]);
    // May manage roles, and read; nothing else.
    m.role("lead", &["accounts.roles.manage", "report.read"], &[]);
}

async fn boot() -> Booted {
    let mut config = Config::default();
    config.set("database.connections.default.url", "sqlite::memory:");
    let templates = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../templates");
    let booted = app::install(Engine::new(config, templates))
        .module("Probe", probe)
        .boot()
        .unwrap();
    let database = booted.services.get::<Connections>().unwrap().get(None).unwrap();
    Migrator::new(database, &booted.migrations).migrate().await.unwrap();
    let accounts = accounts(&booted);
    for (email, name, role) in [
        (BOSS, "Boss", Some("admin")),
        (LEAD, "Lead", Some("lead")),
        (BOB, "Bob", None),
    ] {
        accounts.create(email, name, PASSWORD).await.unwrap();
        if let Some(role) = role {
            accounts.grant(email, role).await.unwrap();
        }
    }
    booted
}

fn accounts(booted: &Booted) -> Arc<Accounts> {
    booted.services.get::<Accounts>().unwrap()
}

fn body(response: &Response) -> String {
    String::from_utf8(response.body.to_vec()).unwrap()
}

async fn held(booted: &Booted, role: &str) -> Vec<String> {
    accounts(booted).holders(role).await.unwrap()
}

#[derive(Default)]
struct Browser(BTreeMap<String, String>);

impl Browser {
    async fn send(&mut self, booted: &Booted, method: Method, path: &str, form: &str) -> Response {
        let post = method == Method::POST;
        let mut request = Request::new(method, path).unwrap();
        if !self.0.is_empty() {
            let cookies: Vec<String> = self.0.iter().map(|(k, v)| format!("{k}={v}")).collect();
            request
                .headers
                .insert(header::COOKIE, cookies.join("; ").parse().unwrap());
        }
        if post {
            let kind = "application/x-www-form-urlencoded";
            request.headers.insert(header::CONTENT_TYPE, kind.parse().unwrap());
            if let Some(token) = self.0.get("__Host-XSRF-TOKEN") {
                request.headers.insert("x-csrf-token", token.parse().unwrap());
            }
            request.body = form.to_owned().into();
        }
        let response = booted.http.handle(request).await;
        for cookie in response.headers.get_all(header::SET_COOKIE) {
            let cookie = cookie.to_str().unwrap();
            let (name, value) = cookie.split(';').next().unwrap().split_once('=').unwrap();
            if cookie.contains("Max-Age=0") {
                self.0.remove(name);
            } else {
                self.0.insert(name.to_owned(), value.to_owned());
            }
        }
        response
    }

    async fn logged_in(booted: &Booted, email: &str) -> Self {
        let mut browser = Self::default();
        browser.send(booted, Method::GET, "/login", "").await;
        let form = format!("login={email}&password={TYPED}");
        let response = browser.send(booted, Method::POST, "/login", &form).await;
        assert_eq!(response.status, StatusCode::SEE_OTHER);
        browser
    }

    async fn page(&mut self, booted: &Booted) -> String {
        let response = self.send(booted, Method::GET, "/account/roles", "").await;
        assert_eq!(response.status, StatusCode::OK);
        body(&response)
    }

    // Posts a form and gives what the page then says.
    async fn act(&mut self, booted: &Booted, path: &str, form: &str) -> String {
        let response = self.send(booted, Method::POST, path, form).await;
        assert_eq!(response.status, StatusCode::SEE_OTHER, "{}", body(&response));
        assert_eq!(response.headers[header::LOCATION], "/account/roles");
        let page = self.page(booted).await;
        let start = page.find("role=\"status\">").expect("a status") + 14;
        page[start..page[start..].find('<').unwrap() + start].to_owned()
    }
}

fn with_password(form: &str) -> String {
    format!("{form}&current_password={TYPED}")
}

#[tokio::test]
async fn a_manager_makes_gives_takes_away_and_deletes_a_role() {
    let booted = boot().await;
    let mut boss = Browser::logged_in(&booted, BOSS).await;
    let page = boss.page(&booted).await;
    assert!(page.contains("admin") && page.contains("reader") && page.contains("Make a role"));

    let said = boss
        .act(
            &booted,
            "/account/roles",
            &with_password("role=auditor&capability:report.read=on"),
        )
        .await;
    assert_eq!(said, "The role auditor is saved.");
    assert!(boss.page(&booted).await.contains("auditor"));

    let said = boss
        .act(
            &booted,
            "/account/roles/auditor/grant",
            &with_password("email=bob%40example.test"),
        )
        .await;
    assert_eq!(said, "bob@example.test now has the role auditor.");
    assert_eq!(held(&booted, "auditor").await, [BOB]);
    // A declared role too.
    boss.act(
        &booted,
        "/account/roles/reader/grant",
        &with_password("email=bob%40example.test"),
    )
    .await;
    assert_eq!(held(&booted, "reader").await, [BOB]);

    // Replacing what it holds.
    boss.act(
        &booted,
        "/account/roles",
        &with_password("role=auditor&capability:report.read=on&capability:report.write=on"),
    )
    .await;
    let kept = accounts(&booted).stored_roles().await.unwrap();
    assert_eq!(kept[0].capabilities, ["report.read", "report.write"]);

    let said = boss
        .act(
            &booted,
            "/account/roles/auditor/revoke",
            &with_password("email=bob%40example.test"),
        )
        .await;
    assert_eq!(said, "bob@example.test no longer has the role auditor.");
    assert!(held(&booted, "auditor").await.is_empty());

    boss.act(
        &booted,
        "/account/roles/auditor/grant",
        &with_password("email=bob%40example.test"),
    )
    .await;
    let said = boss
        .act(&booted, "/account/roles/auditor/delete", &with_password(""))
        .await;
    assert!(said.starts_with("The role is deleted"));
    assert!(accounts(&booted).stored_roles().await.unwrap().is_empty());
    assert!(held(&booted, "auditor").await.is_empty());
}

#[tokio::test]
async fn nothing_changes_without_the_password_or_for_what_is_not_there() {
    let booted = boot().await;
    let mut boss = Browser::logged_in(&booted, BOSS).await;
    let form = "role=auditor&capability:report.read=on&current_password=wrong";
    assert_eq!(
        boss.act(&booted, "/account/roles", form).await,
        "The current password is not right."
    );
    assert!(accounts(&booted).stored_roles().await.unwrap().is_empty());

    for (path, form, said) in [
        ("/account/roles", "role=auditor", "Tick at least one capability."),
        (
            "/account/roles",
            "role=reader&capability:report.read=on",
            "A module declares that role; it cannot be changed here.",
        ),
        (
            "/account/roles",
            "role=Bad+Name&capability:report.read=on",
            "That is not a name for a role: lowercase letters and digits, joined by dots, underscores or hyphens.",
        ),
        (
            "/account/roles/reader/delete",
            "",
            "A module declares that role; it cannot be deleted here.",
        ),
        ("/account/roles/ghost/delete", "", "There is no such role."),
        (
            "/account/roles/ghost/grant",
            "email=bob%40example.test",
            "There is no such role.",
        ),
        (
            "/account/roles/reader/grant",
            "email=nobody%40example.test",
            "There is no account with that address.",
        ),
        (
            "/account/roles/reader/revoke",
            "email=bob%40example.test",
            "There is no such account, or it does not have that role.",
        ),
        (
            "/account/roles/reader/grant",
            "email=boss%40example.test",
            "Somebody else changes your roles.",
        ),
    ] {
        assert_eq!(
            boss.act(&booted, path, &with_password(form)).await,
            said,
            "{path} {form}"
        );
    }
}

#[tokio::test]
async fn a_manager_never_hands_out_more_than_they_hold() {
    let booted = boot().await;
    let mut boss = Browser::logged_in(&booted, BOSS).await;
    boss.act(
        &booted,
        "/account/roles",
        &with_password("role=bigger&capability:report.write=on"),
    )
    .await;

    let mut lead = Browser::logged_in(&booted, LEAD).await;
    let page = lead.page(&booted).await;
    // Offered what the lead holds, and nothing else.
    assert!(page.contains("capability:report.read") && !page.contains("capability:report.write"));
    assert!(page.contains("holds more than you do"));

    // A tick for what they lack is not taken, so nothing is left to save.
    let said = lead
        .act(
            &booted,
            "/account/roles",
            &with_password("role=mine&capability:report.write=on"),
        )
        .await;
    assert_eq!(said, "Tick at least one capability.");
    let said = lead
        .act(
            &booted,
            "/account/roles",
            &with_password("role=mine&capability:report.read=on&capability:report.write=on"),
        )
        .await;
    assert_eq!(said, "The role mine is saved.");
    let kept = accounts(&booted).stored_roles().await.unwrap();
    let mine = kept.iter().find(|r| r.name == "mine").unwrap();
    assert_eq!(mine.capabilities, ["report.read"]);

    for (path, form) in [
        ("/account/roles/bigger/grant", "email=bob%40example.test"),
        ("/account/roles/bigger/delete", ""),
        ("/account/roles/writer/grant", "email=bob%40example.test"),
        ("/account/roles/admin/grant", "email=bob%40example.test"),
    ] {
        let said = lead.act(&booted, path, &with_password(form)).await;
        assert_eq!(said, "That role holds more than you do.", "{path}");
    }
    // Nor a role that exists with more than they hold, by saving over it.
    let said = lead
        .act(
            &booted,
            "/account/roles",
            &with_password("role=bigger&capability:report.read=on"),
        )
        .await;
    assert_eq!(said, "That role holds more than you do.");
    assert!(held(&booted, "bigger").await.is_empty() && held(&booted, "admin").await == [BOSS]);

    // What they hold they may give.
    lead.act(
        &booted,
        "/account/roles/reader/grant",
        &with_password("email=bob%40example.test"),
    )
    .await;
    assert_eq!(held(&booted, "reader").await, [BOB]);
}

#[tokio::test]
async fn only_a_manager_with_a_session_comes_in() {
    let booted = boot().await;
    let mut guest = Browser::default();
    let seen = guest.send(&booted, Method::GET, "/account/roles", "").await;
    assert_eq!(seen.status, StatusCode::UNAUTHORIZED);

    let mut bob = Browser::logged_in(&booted, BOB).await;
    let seen = bob.send(&booted, Method::GET, "/account/roles", "").await;
    assert_eq!(seen.status, StatusCode::FORBIDDEN);
    let seen = bob
        .send(
            &booted,
            Method::POST,
            "/account/roles/reader/grant",
            &with_password("email=bob%40example.test"),
        )
        .await;
    assert_eq!(seen.status, StatusCode::FORBIDDEN);
    assert!(held(&booted, "reader").await.is_empty());

    // The link is on the account page of a manager only.
    let account = |page: Response| body(&page).contains("/account/roles");
    assert!(!account(bob.send(&booted, Method::GET, "/account", "").await));
    let mut boss = Browser::logged_in(&booted, BOSS).await;
    assert!(account(boss.send(&booted, Method::GET, "/account", "").await));

    // A token limited to some scopes is turned away, even from a manager's account.
    let token = accounts(&booted)
        .create_scoped_token(BOSS, "limited", Some(30), &["accounts.roles.manage"])
        .await
        .unwrap();
    let mut request = Request::new(Method::GET, "/account/roles").unwrap();
    request
        .headers
        .insert(header::AUTHORIZATION, format!("Bearer {token}").parse().unwrap());
    assert_eq!(booted.http.handle(request).await.status, StatusCode::FORBIDDEN);
}
