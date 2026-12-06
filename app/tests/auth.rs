//! Logging in and out, and protected routes, through the real pipeline.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use lynx::{
    Auth, Booted, Config, Connections, Engine, Mailer, Method, Migrator, ModuleContext, Outcome, Query, Queue, Request,
    Response, Result, Sessions, StatusCode, UserProvider, header,
};
use module_accounts::{Accounts, PasswordReset};

const PASSWORD: &str = "correct horse battery";

fn probe(m: &mut ModuleContext) {
    m.routes(|r| {
        r.get("/who", who);
        r.post("/open", who).without_csrf();
        r.post("/open/closed", who).without_csrf().auth();
        r.post("/plant", |request: Request, sessions: Arc<Sessions>| async move {
            let session = sessions.open(&request.ctx).await?;
            let refused = session.set("_auth.id", "1").is_err();
            Ok(Response::text(refused.to_string()))
        });
    });
}

async fn who(request: Request, auth: Arc<Auth>) -> Result<Response> {
    Ok(Response::text(auth.identity(&request.ctx).await?.name))
}

async fn boot() -> Booted {
    boot_with(&[]).await
}

async fn boot_with(settings: &[(&str, &str)]) -> Booted {
    let mut config = Config::default();
    for (key, value) in settings {
        config.set(key, *value);
    }
    start(config).await
}

async fn start(mut config: Config) -> Booted {
    config.set("database.connections.default.url", "sqlite::memory:");
    let templates = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../templates");
    let booted = app::install(Engine::new(config, templates))
        .module("Probe", probe)
        .boot()
        .unwrap();
    let database = booted.services.get::<Connections>().unwrap().get(None).unwrap();
    Migrator::new(database, &booted.migrations).migrate().await.unwrap();
    accounts(&booted)
        .create("Ada@Example.test", "Ada", PASSWORD)
        .await
        .unwrap();
    booted
}

fn accounts(booted: &Booted) -> Arc<Accounts> {
    booted.services.get::<Accounts>().unwrap()
}

// Keeps cookies between requests and sends the CSRF token back, as a page's
// form would.
#[derive(Default, Clone)]
struct Browser(BTreeMap<String, String>);

impl Browser {
    async fn send(&mut self, booted: &Booted, method: Method, path: &str, form: &str) -> Response {
        let unsafe_method = method == Method::POST;
        let mut request = Request::new(method, path).unwrap();
        if !self.0.is_empty() {
            let cookies: Vec<String> = self.0.iter().map(|(k, v)| format!("{k}={v}")).collect();
            request
                .headers
                .insert(header::COOKIE, cookies.join("; ").parse().unwrap());
        }
        if unsafe_method {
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

    async fn get(&mut self, booted: &Booted, path: &str) -> Response {
        self.send(booted, Method::GET, path, "").await
    }

    async fn post(&mut self, booted: &Booted, path: &str, form: &str) -> Response {
        self.send(booted, Method::POST, path, form).await
    }

    // Where the login form sends the browser.
    async fn log_in(&mut self, booted: &Booted, login: &str, password: &str) -> String {
        self.get(booted, "/login").await;
        let form = format!("login={login}&password={}", password.replace(' ', "+"));
        let response = self.post(booted, "/login", &form).await;
        assert_eq!(response.status, StatusCode::SEE_OTHER, "{}", body(&response));
        response.headers[header::LOCATION].to_str().unwrap().to_owned()
    }

    async fn signed_in(&mut self, booted: &Booted) -> bool {
        self.get(booted, "/account").await.status == StatusCode::OK
    }
}

fn body(response: &Response) -> String {
    String::from_utf8(response.body.to_vec()).unwrap()
}

#[tokio::test]
async fn a_protected_route_needs_a_login_and_logging_out_ends_it() {
    let booted = boot().await;
    let mut browser = Browser::default();

    let refused = browser.get(&booted, "/account").await;
    assert_eq!(refused.status, StatusCode::UNAUTHORIZED);
    assert_eq!(refused.headers[header::WWW_AUTHENTICATE], "Bearer");

    assert_eq!(
        browser.log_in(&booted, " ADA@example.test ", PASSWORD).await,
        "/account"
    );
    let page = browser.get(&booted, "/account").await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(body(&page).contains("Signed in as Ada."), "{}", body(&page));
    assert!(body(&page).contains("href=\"/account\""), "the sidebar knows");
    assert_eq!(page.headers[header::CACHE_CONTROL], "no-store");

    let before = browser.clone();
    let out = browser.post(&booted, "/logout", "").await;
    assert_eq!(out.status, StatusCode::SEE_OTHER);
    assert!(!browser.signed_in(&booted).await);
    assert!(!before.clone().signed_in(&booted).await, "a kept cookie is dead too");
}

#[tokio::test]
async fn logging_in_replaces_the_session_id_and_the_csrf_token() {
    let booted = boot().await;
    let mut browser = Browser::default();
    // A failed login is what gives an anonymous browser a session.
    browser.log_in(&booted, "ada@example.test", "wrong").await;
    let before = browser.clone();

    browser.log_in(&booted, "ada@example.test", PASSWORD).await;

    assert_ne!(browser.0["__Host-session"], before.0["__Host-session"]);
    assert_ne!(browser.0["__Host-XSRF-TOKEN"], before.0["__Host-XSRF-TOKEN"]);
    assert!(browser.signed_in(&booted).await);
    assert!(!before.clone().signed_in(&booted).await);
}

#[tokio::test]
async fn every_failed_login_gets_the_same_answer() {
    let booted = boot().await;
    accounts(&booted)
        .create("gone@example.test", "", PASSWORD)
        .await
        .unwrap();
    accounts(&booted).set_active("gone@example.test", false).await.unwrap();

    for (login, password) in [
        ("ada@example.test", "wrong"),
        ("nobody@example.test", PASSWORD),
        ("gone@example.test", PASSWORD),
        ("", ""),
    ] {
        let mut browser = Browser::default();
        assert_eq!(browser.log_in(&booted, login, password).await, "/login", "{login}");
        let page = body(&browser.get(&booted, "/login").await);
        assert!(page.contains("Those details are not right."), "{login}: {page}");
        assert!(!browser.signed_in(&booted).await, "{login}");
    }
}

#[tokio::test]
async fn suspending_or_changing_the_password_ends_sessions_at_once() {
    let booted = boot().await;
    let mut browser = Browser::default();
    browser.log_in(&booted, "ada@example.test", PASSWORD).await;

    accounts(&booted).set_active("ada@example.test", false).await.unwrap();
    assert!(!browser.signed_in(&booted).await);
    accounts(&booted).set_active("ada@example.test", true).await.unwrap();
    assert!(browser.signed_in(&booted).await);

    let new = "another long password";
    accounts(&booted).set_password("ada@example.test", new).await.unwrap();
    assert!(!browser.signed_in(&booted).await);
    assert_eq!(browser.log_in(&booted, "ada@example.test", PASSWORD).await, "/login");
    assert_eq!(browser.log_in(&booted, "ada@example.test", new).await, "/account");
}

#[tokio::test]
async fn a_route_without_the_csrf_check_takes_nobody_from_the_cookie() {
    let booted = boot().await;
    let mut browser = Browser::default();
    browser.log_in(&booted, "ada@example.test", PASSWORD).await;

    assert_eq!(body(&browser.get(&booted, "/who").await), "Ada");
    assert_eq!(body(&browser.post(&booted, "/open", "").await), "guest");
    let closed = browser.post(&booted, "/open/closed", "").await;
    assert_eq!(closed.status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn application_code_cannot_write_who_is_logged_in() {
    let booted = boot().await;
    let mut browser = Browser::default();
    browser.get(&booted, "/login").await;

    assert_eq!(body(&browser.post(&booted, "/plant", "").await), "true");
    assert!(!browser.signed_in(&booted).await);
}

#[tokio::test]
async fn accounts_need_a_fresh_login_name_and_a_long_enough_password() {
    let booted = boot().await;
    let accounts = accounts(&booted);

    assert!(accounts.create("ADA@example.test", "", PASSWORD).await.is_err());
    assert!(accounts.create("new@example.test", "", "short").await.is_err());
    assert!(accounts.create("  ", "", PASSWORD).await.is_err());
    assert!(accounts.set_password("nobody@example.test", PASSWORD).await.is_err());
}

#[tokio::test]
async fn an_account_is_stored_under_its_email_with_when_it_was_made() {
    let booted = boot().await;
    let mut db = booted.services.get::<Connections>().unwrap().get(None).unwrap();

    let row = Query::table("accounts").first(&mut db).await.unwrap().unwrap();
    assert_eq!(row.text("email").unwrap(), "ada@example.test");
    let now = std::time::UNIX_EPOCH.elapsed().unwrap().as_secs() as i64;
    assert!((now - 60..=now).contains(&row.int("created_at").unwrap()));
}

// A browser asking for a page, as opposed to a script.
async fn visit(booted: &Booted, method: Method, target: &str) -> Response {
    let mut request = Request::new(method, target).unwrap();
    let accept = "text/html,application/xhtml+xml,*/*;q=0.8";
    request.headers.insert(header::ACCEPT, accept.parse().unwrap());
    booted.http.handle(request).await
}

#[tokio::test]
async fn a_browser_is_sent_to_log_in_and_then_back() {
    let booted = boot().await;
    let refused = visit(&booted, Method::GET, "/account?tab=a%20b&x=1").await;
    assert_eq!(refused.status, StatusCode::SEE_OTHER);
    let location = refused.headers[header::LOCATION].to_str().unwrap().to_owned();
    assert_eq!(location, "/login?next=%2Faccount%3Ftab%3Da%2520b%26x%3D1");

    let mut browser = Browser::default();
    let page = body(&browser.get(&booted, &location).await);
    let hidden = r#"name="next" value="&#x2f;account?tab=a%20b&amp;x=1""#;
    assert!(page.contains(hidden), "{page}");

    // A wrong password keeps where it was going.
    let form = "login=ada@example.test&password=wrong&next=%2Faccount%3Fx%3D1";
    let failed = browser.post(&booted, "/login", form).await;
    assert_eq!(failed.headers[header::LOCATION], "/login?next=%2Faccount%3Fx%3D1");

    let form = format!(
        "login=ada@example.test&password={}&next=%2Faccount%3Fx%3D1",
        PASSWORD.replace(' ', "+")
    );
    let entered = browser.post(&booted, "/login", &form).await;
    assert_eq!(entered.headers[header::LOCATION], "/account?x=1");
}

#[tokio::test]
async fn logging_in_never_leads_to_another_site() {
    let booted = boot().await;
    for next in [
        "https%3A%2F%2Fevil.test",
        "%2F%2Fevil.test",
        "%2F%5Cevil.test",
        "%2F%09%2Fevil.test",
    ] {
        let mut browser = Browser::default();
        let page = body(&browser.get(&booted, &format!("/login?next={next}")).await);
        assert!(!page.contains("name=\"next\""), "{next}: {page}");
        let form = format!(
            "login=ada@example.test&password={}&next={next}",
            PASSWORD.replace(' ', "+")
        );
        let entered = browser.post(&booted, "/login", &form).await;
        assert_eq!(entered.headers[header::LOCATION], "/account", "{next}");
    }
}

#[tokio::test]
async fn only_a_browser_asking_for_a_page_is_redirected() {
    let booted = boot().await;
    let script = Request::new(Method::GET, "/account").unwrap();
    assert_eq!(booted.http.handle(script).await.status, StatusCode::UNAUTHORIZED);
    // Nothing to come back to after a POST.
    let posted = visit(&booted, Method::POST, "/open/closed").await;
    assert_eq!(posted.status, StatusCode::UNAUTHORIZED);
    assert_eq!(
        visit(&booted, Method::GET, "/nowhere").await.status,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn accounts_are_listed_and_an_email_has_to_be_one() {
    let booted = boot().await;
    let accounts = accounts(&booted);
    for bad in [
        "ada",
        "a b@example.test",
        "ada@",
        "@example.test",
        "a@b@c.test",
        "ada@-x.test",
    ] {
        let refused = accounts.create(bad, "", PASSWORD).await;
        assert!(matches!(refused, Err(lynx::Error::Invalid(_))), "{bad}");
    }
    let (one, two) = tokio::join!(
        accounts.create("bob@example.test", "Bob", PASSWORD),
        accounts.create("BOB@example.test", "Bob", PASSWORD),
    );
    let taken = [one, two].into_iter().filter_map(|r| r.err()).collect::<Vec<_>>();
    assert!(matches!(taken[..], [lynx::Error::Duplicate(_)]), "{taken:?}");

    accounts.grant("ada@example.test", "admin").await.unwrap();
    accounts.set_active("bob@example.test", false).await.unwrap();
    let listed: Vec<_> = accounts.list().await.unwrap();
    let seen: Vec<_> = listed
        .iter()
        .map(|a| (a.email.as_str(), a.active, a.roles.join(",")))
        .collect();
    assert_eq!(
        seen,
        [
            ("ada@example.test", true, "admin".to_owned()),
            ("bob@example.test", false, String::new())
        ]
    );
}

#[tokio::test]
async fn without_a_provider_every_request_is_a_guest() {
    let mut config = Config::default();
    config.set("modules.disabled", serde_json::json!(["Accounts"]));
    let booted = app::install(Engine::new(config, "templates"))
        .module("Probe", probe)
        .boot()
        .unwrap();

    let mut browser = Browser::default();
    assert_eq!(body(&browser.get(&booted, "/who").await), "guest");
}

fn second_provider(m: &mut ModuleContext) {
    m.user_provider::<Accounts>();
}

#[test]
fn two_user_providers_stop_the_boot() {
    let engine = app::install(Engine::new(Config::default(), "templates")).module("Other", second_provider);

    let Err(error) = engine.boot() else {
        panic!("booted with two providers");
    };

    assert!(error.to_string().contains("user provider"), "{error}");
}

#[tokio::test]
async fn notes_are_read_by_anyone_and_added_only_after_logging_in() {
    let booted = boot().await;
    let mut browser = Browser::default();

    let page = browser.get(&booted, "/notes").await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(!body(&page).contains("<form"), "{}", body(&page));
    assert!(body(&page).contains("href=\"/login?next=%2Fnotes\""));
    // With a good CSRF token, so that it is the login that is missing.
    browser.get(&booted, "/login").await;
    let refused = browser.post(&booted, "/notes", "title=Uninvited").await;
    assert_eq!(refused.status, StatusCode::UNAUTHORIZED);

    browser.log_in(&booted, "ada@example.test", PASSWORD).await;
    let page = browser.get(&booted, "/notes").await;
    assert!(body(&page).contains("action=\"/notes\""), "{}", body(&page));
    assert!(!body(&page).contains("Uninvited"));
    let added = browser.post(&booted, "/notes", "title=Invited").await;
    assert_eq!(added.status, StatusCode::SEE_OTHER);
    assert!(body(&browser.get(&booted, "/notes").await).contains("Invited"));
}

// The change form as sent, and the page it leads to with what that page says.
async fn change(browser: &mut Browser, booted: &Booted, current: &str, new: &str, again: &str) -> (String, String) {
    let encoded = |text: &str| text.replace(' ', "+");
    let form = format!(
        "current_password={}&password={}&password_confirmation={}",
        encoded(current),
        encoded(new),
        encoded(again)
    );
    let response = browser.post(booted, "/account/password", &form).await;
    assert_eq!(response.status, StatusCode::SEE_OTHER, "{}", body(&response));
    let to = response.headers[header::LOCATION].to_str().unwrap().to_owned();
    let page = body(&browser.get(booted, &to).await);
    (to, page)
}

#[tokio::test]
async fn a_password_is_changed_only_with_the_current_one_and_ends_every_session() {
    const NEW: &str = "staple battery horse";
    let booted = boot().await;
    let (mut here, mut elsewhere) = (Browser::default(), Browser::default());
    here.log_in(&booted, "ada@example.test", PASSWORD).await;
    elsewhere.log_in(&booted, "ada@example.test", PASSWORD).await;

    for (current, new, again, said) in [
        ("not the password", NEW, NEW, "current password is not right"),
        (PASSWORD, "short", "short", "at least 8 characters"),
        (PASSWORD, NEW, "something else", "not the same"),
    ] {
        let (to, page) = change(&mut here, &booted, current, new, again).await;
        assert_eq!(to, "/account");
        assert!(page.contains(said), "{page}");
    }
    assert!(elsewhere.signed_in(&booted).await, "nothing has changed yet");

    let (to, page) = change(&mut here, &booted, PASSWORD, NEW, NEW).await;
    assert_eq!(to, "/login");
    assert!(page.contains("has been changed"), "{page}");
    assert!(!here.signed_in(&booted).await);
    assert!(!elsewhere.signed_in(&booted).await);
    let old = Browser::default().log_in(&booted, "ada@example.test", PASSWORD).await;
    assert_eq!(old, "/login");
    let new = Browser::default().log_in(&booted, "ada@example.test", NEW).await;
    assert_eq!(new, "/account");

    // Somebody not logged in has no password to change.
    let mut stranger = Browser::default();
    stranger.get(&booted, "/login").await;
    let refused = stranger.post(&booted, "/account/password", "password=x").await;
    assert_eq!(refused.status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn guessing_the_current_password_is_limited_like_a_login() {
    let booted = boot_with(&[("auth.throttle.per_login", "2/1h")]).await;
    let mut browser = Browser::default();
    browser.log_in(&booted, "ada@example.test", PASSWORD).await;
    for _ in 0..2 {
        change(
            &mut browser,
            &booted,
            "a guess at it",
            "another password",
            "another password",
        )
        .await;
    }
    let form = "current_password=one+more&password=another+password&password_confirmation=another+password";
    let refused = browser.post(&booted, "/account/password", form).await;
    assert_eq!(refused.status, StatusCode::TOO_MANY_REQUESTS);
}

#[tokio::test]
async fn a_change_does_not_undo_a_reset_made_meanwhile() {
    let booted = boot().await;
    let accounts = accounts(&booted);
    let read = accounts.by_login("ada@example.test").await.unwrap().unwrap();
    accounts
        .set_password("ada@example.test", "set by an administrator")
        .await
        .unwrap();

    assert!(!accounts.change_password(&read, "chosen too late").await.unwrap());
    let after = Browser::default()
        .log_in(&booted, "ada@example.test", "set by an administrator")
        .await;
    assert_eq!(after, "/account");
}

const SITE: &str = "https://app.example.test";
const SENT: &str = "If that address has an account, a link to reset its password is on its way.";

fn reset_config() -> Config {
    let mut config = Config::default();
    config.set("security.key", "base64:MDEyMzQ1Njc4OWFiY2RlZjAxMjM0NTY3ODlhYmNkZWY=");
    config.set("app.url", SITE);
    config.set("mail.transport", "memory");
    config.set("mail.from.address", "app@example.test");
    config
}

async fn boot_for_reset() -> Booted {
    start(reset_config()).await
}

fn resets(booted: &Booted) -> Arc<PasswordReset> {
    booted.services.get::<PasswordReset>().unwrap()
}

// Asks for a link and waits for whatever is mailed.
async fn forgot(browser: &mut Browser, booted: &Booted, email: &str) -> Response {
    browser.get(booted, "/password/forgot").await;
    let response = browser
        .post(booted, "/password/forgot", &format!("email={email}"))
        .await;
    resets(booted).settled().await;
    response
}

fn mailed(booted: &Booted) -> Vec<lynx::Outgoing> {
    booted.services.get::<Mailer>().unwrap().kept()
}

// The path and query of the link in the last mail.
fn link(booted: &Booted) -> String {
    let text = mailed(booted).pop().unwrap().text.unwrap();
    let link = text.lines().find(|line| line.starts_with(SITE)).unwrap();
    link[SITE.len()..].to_owned()
}

fn token(link: &str) -> &str {
    link.strip_prefix("/password/reset?token=").unwrap()
}

async fn choose(browser: &mut Browser, booted: &Booted, token: &str, new: &str, again: &str) -> String {
    let encode = |text: &str| text.replace(' ', "+");
    let form = format!(
        "token={token}&password={}&password_confirmation={}",
        encode(new),
        encode(again)
    );
    let response = browser.post(booted, "/password/reset", &form).await;
    assert_eq!(response.status, StatusCode::SEE_OTHER, "{}", body(&response));
    response.headers[header::LOCATION].to_str().unwrap().to_owned()
}

#[tokio::test]
async fn a_forgotten_password_is_reset_once_by_the_link_in_the_mail() {
    let booted = boot_for_reset().await;
    let mut logged_in = Browser::default();
    logged_in.log_in(&booted, "ada@example.test", PASSWORD).await;
    let mut browser = Browser::default();
    let login = body(&browser.get(&booted, "/login").await);
    assert!(login.contains("href=\"/password/forgot\""), "{login}");

    let asked = forgot(&mut browser, &booted, "+ADA@Example.TEST+").await;

    assert_eq!(asked.headers[header::LOCATION], "/login");
    assert!(body(&browser.get(&booted, "/login").await).contains(SENT));
    let mail = mailed(&booted).pop().unwrap();
    assert_eq!(mail.recipients, ["ada@example.test"]);
    // Escaped as HTML, which a mail program undoes.
    let html = mail.html.unwrap().replace("&#x2f;", "/");
    assert!(html.contains(&format!("href=\"{SITE}/password/reset?token=")), "{html}");

    let link = link(&booted);
    let page = browser.get(&booted, &link).await;
    assert!(body(&page).contains(token(&link)), "{}", body(&page));
    // The address holds the token.
    assert_eq!(page.headers[header::REFERRER_POLICY], "strict-origin");
    assert_eq!(page.headers[header::CACHE_CONTROL], "no-store");

    let new = "a brand new password";
    let back = choose(&mut browser, &booted, token(&link), new, "something else").await;
    assert_eq!(back, link);
    let page = body(&browser.get(&booted, &back).await);
    assert!(page.contains("The two new passwords are not the same."), "{page}");
    assert!(logged_in.signed_in(&booted).await, "nothing has changed yet");

    assert_eq!(choose(&mut browser, &booted, token(&link), new, new).await, "/login");

    let page = body(&browser.get(&booted, "/login").await);
    assert!(page.contains("Your password has been changed."), "{page}");
    assert!(!logged_in.signed_in(&booted).await);
    assert_eq!(
        Browser::default().log_in(&booted, "ada@example.test", PASSWORD).await,
        "/login"
    );
    assert_eq!(
        Browser::default().log_in(&booted, "ada@example.test", new).await,
        "/account"
    );

    // The link is spent.
    let page = body(&browser.get(&booted, &link).await);
    assert!(page.contains("This link no longer works."), "{page}");
    assert!(!page.contains("name=\"token\""), "{page}");
    let other = "yet another password";
    assert_eq!(choose(&mut browser, &booted, token(&link), other, other).await, link);
    assert_eq!(
        Browser::default().log_in(&booted, "ada@example.test", new).await,
        "/account"
    );
}

#[tokio::test]
async fn asking_for_a_link_says_nothing_about_who_has_an_account() {
    let booted = boot_for_reset().await;
    accounts(&booted)
        .create("gone@example.test", "", PASSWORD)
        .await
        .unwrap();
    accounts(&booted).set_active("gone@example.test", false).await.unwrap();

    for email in ["nobody@example.test", "gone@example.test", "not+an+address"] {
        let mut browser = Browser::default();
        let asked = forgot(&mut browser, &booted, email).await;
        assert_eq!(asked.headers[header::LOCATION], "/login", "{email}");
        assert!(body(&browser.get(&booted, "/login").await).contains(SENT), "{email}");
    }
    assert!(mailed(&booted).is_empty());

    // Three for an address in a quarter of an hour, whether or not it is known.
    for email in ["ada@example.test", "someone@example.test"] {
        let mut browser = Browser::default();
        for _ in 0..3 {
            assert_eq!(forgot(&mut browser, &booted, email).await.status, StatusCode::SEE_OTHER);
        }
        let refused = forgot(&mut browser, &booted, email).await;
        assert_eq!(refused.status, StatusCode::TOO_MANY_REQUESTS, "{email}");
    }
    assert_eq!(mailed(&booted).len(), 3);
}

#[tokio::test]
async fn a_link_stops_working_when_the_account_changes_or_its_time_is_up() {
    let booted = boot_for_reset().await;
    let resets = resets(&booted);
    let accounts = accounts(&booted);
    let send = async || {
        assert!(resets.send("ada@example.test").await.unwrap());
        token(&link(&booted)).to_owned()
    };

    let first = send().await;
    assert!(resets.check(&first).await.unwrap().is_some());
    accounts.set_active("ada@example.test", false).await.unwrap();
    assert!(resets.check(&first).await.unwrap().is_none(), "suspended");
    accounts.set_active("ada@example.test", true).await.unwrap();

    let second = send().await;
    accounts
        .set_password("ada@example.test", "set by an administrator")
        .await
        .unwrap();
    for stale in [&first, &second] {
        assert!(resets.reset(stale, "chosen too late").await.unwrap().is_none());
    }

    let good = send().await;
    // A token of this application for another purpose, and one changed.
    let encrypter = booted.services.get::<lynx::Encrypter>().unwrap();
    let account = accounts.by_login("ada@example.test").await.unwrap().unwrap();
    let claims = format!("{}:9999999999:{}", account.identity.id, account.revision.unwrap());
    let other = encrypter.encrypt(&claims, "something.else").unwrap();
    for bad in [other.as_str(), &good[..good.len() - 2], "", "v1.AAAA"] {
        assert!(resets.check(bad).await.unwrap().is_none(), "{bad}");
    }

    let mut config = reset_config();
    config.set("Accounts.reset_minutes", 0);
    let booted = start(config).await;
    let resets = self::resets(&booted);
    assert!(resets.send("ada@example.test").await.unwrap());
    assert!(resets.check(token(&link(&booted))).await.unwrap().is_none(), "expired");
}

#[tokio::test]
async fn with_a_queue_the_link_is_sent_by_a_worker() {
    let mut config = reset_config();
    config.set("queue.store", "database");
    let booted = start(config).await;
    let queue = booted.services.get::<Queue>().unwrap();

    // The same is queued for an address nobody has.
    for email in ["ada@example.test", "nobody@example.test"] {
        let asked = forgot(&mut Browser::default(), &booted, email).await;
        assert_eq!(asked.headers[header::LOCATION], "/login", "{email}");
    }
    assert!(mailed(&booted).is_empty());
    assert_eq!(queue.counts().await.unwrap()[0].waiting, 2);

    for _ in 0..2 {
        assert_eq!(queue.run_next("default").await.unwrap(), Some(Outcome::Done));
    }

    assert_eq!(mailed(&booted).len(), 1);
    let resets = resets(&booted);
    assert!(resets.check(token(&link(&booted))).await.unwrap().is_some());
}

#[tokio::test]
async fn without_a_key_or_an_address_of_its_own_there_is_no_reset() {
    for missing in ["app.url", "security.key"] {
        let mut config = reset_config();
        config.set(missing, "");
        let booted = start(config).await;
        let mut browser = Browser::default();
        let login = body(&browser.get(&booted, "/login").await);
        assert!(!login.contains("/password/forgot"), "{missing}: {login}");
        for path in ["/password/forgot", "/password/reset?token=x"] {
            let refused = browser.get(&booted, path).await;
            assert_eq!(refused.status, StatusCode::NOT_FOUND, "{missing} {path}");
        }
        assert!(resets(&booted).send("ada@example.test").await.is_err(), "{missing}");
    }
}
