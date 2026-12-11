//! Two-factor login, through the real pipeline: an authenticator app is played by
//! `totp::code` at a chosen time.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use lynx::{
    Booted, Config, Connections, Engine, Method, Migrator, Query, Request, Response, StatusCode, UserProvider, header,
    totp,
};
use module_accounts::{
    AUTH_RECOVERY_CODE_USED, AUTH_TWO_FACTOR_DISABLED, AUTH_TWO_FACTOR_ENABLED, AUTH_TWO_FACTOR_FAILED,
    AUTH_TWO_FACTOR_THROTTLED, Accounts, TwoFactor,
};

const PASSWORD: &str = "correct horse battery";
const TYPED: &str = "correct+horse+battery";
const ADA: &str = "ada@example.test";
const STEP: u64 = totp::PERIOD;

fn config() -> Config {
    let mut config = Config::default();
    config.set("security.key", "base64:MDEyMzQ1Njc4OWFiY2RlZjAxMjM0NTY3ODlhYmNkZWY=");
    config.set("app.url", "https://app.example.test");
    config.set("mail.transport", "memory");
    config.set("mail.from.address", "app@example.test");
    config
}

async fn boot_with(mut config: Config) -> Booted {
    config.set("database.connections.default.url", "sqlite::memory:");
    let templates = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../templates");
    let booted = app::install(Engine::new(config, templates)).boot().unwrap();
    let database = booted.services.get::<Connections>().unwrap().get(None).unwrap();
    Migrator::new(database, &booted.migrations).migrate().await.unwrap();
    accounts(&booted).create(ADA, "Ada", PASSWORD).await.unwrap();
    booted
}

async fn boot() -> Booted {
    boot_with(config()).await
}

fn accounts(booted: &Booted) -> Arc<Accounts> {
    booted.services.get::<Accounts>().unwrap()
}

fn two_factor(booted: &Booted) -> Arc<TwoFactor> {
    booted.services.get::<TwoFactor>().unwrap()
}

// A key as the authenticator app holds it, and when it was scanned. Codes are
// worked out from that moment, not from whenever a test asks: otherwise a step
// that ends between turning it on and asking for "the code that turned it on"
// gives a fresh code, which the app rightly takes.
struct Key {
    secret: String,
    at: u64,
}

impl Key {
    fn new(secret: String) -> Self {
        let at = std::time::UNIX_EPOCH.elapsed().unwrap().as_secs();
        Self { secret, at }
    }

    // What the app shows `steps` periods after the key was scanned.
    fn shown(&self, steps: u64) -> String {
        totp::code(&self.secret, self.at + steps * STEP).unwrap()
    }
}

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

    async fn page(&mut self, booted: &Booted, path: &str) -> String {
        body(&self.send(booted, Method::GET, path, "").await)
    }

    // Where a form that was taken sends the browser.
    async fn submit(&mut self, booted: &Booted, path: &str, form: &str) -> String {
        let response = self.send(booted, Method::POST, path, form).await;
        assert_eq!(response.status, StatusCode::SEE_OTHER, "{}", body(&response));
        response.headers[header::LOCATION].to_str().unwrap().to_owned()
    }

    async fn logged_in(booted: &Booted, email: &str) -> Self {
        let mut browser = Self::default();
        browser.page(booted, "/login").await;
        let form = format!("login={email}&password={TYPED}");
        assert_eq!(browser.submit(booted, "/login", &form).await, "/account", "{email}");
        browser
    }

    async fn signed_in(&mut self, booted: &Booted) -> bool {
        self.send(booted, Method::GET, "/account", "").await.status == StatusCode::OK
    }
}

fn body(response: &Response) -> String {
    String::from_utf8(response.body.to_vec()).unwrap()
}

impl Browser {
    // Where the login form sends the browser after the password.
    async fn password(&mut self, booted: &Booted, form_extra: &str) -> String {
        self.page(booted, "/login").await;
        let form = format!("login={ADA}&password={TYPED}{form_extra}");
        self.submit(booted, "/login", &form).await
    }

    async fn code(&mut self, booted: &Booted, code: &str) -> String {
        self.submit(booted, "/login/code", &format!("code={code}")).await
    }
}

// Turns it on for the account, and gives the key and the recovery codes.
async fn turn_on(booted: &Booted) -> (Key, Vec<String>) {
    let mut browser = Browser::logged_in(booted, ADA).await;
    enrol(&mut browser, booted).await
}

async fn enrol(browser: &mut Browser, booted: &Booted) -> (Key, Vec<String>) {
    let form = format!("current_password={TYPED}");
    assert_eq!(
        browser.submit(booted, "/account/two-factor/begin", &form).await,
        "/account/two-factor"
    );
    let page = browser.page(booted, "/account/two-factor").await;
    let secret = Key::new(
        page.split("<code>")
            .nth(1)
            .unwrap()
            .split("</code>")
            .next()
            .unwrap()
            .to_owned(),
    );
    let response = browser
        .send(
            booted,
            Method::POST,
            "/account/two-factor/confirm",
            &format!("code={}", secret.shown(0)),
        )
        .await;
    assert_eq!(response.status, StatusCode::OK, "{}", body(&response));
    assert_eq!(response.headers[header::CACHE_CONTROL], "no-store");
    let codes: Vec<String> = body(&response)
        .split("<li><code>")
        .skip(1)
        .map(|part| part.split("</code>").next().unwrap().to_owned())
        .collect();
    (secret, codes)
}

#[tokio::test]
async fn it_is_turned_on_in_two_steps_and_shows_the_recovery_codes_once() {
    let booted = boot().await;
    let mut browser = Browser::logged_in(&booted, ADA).await;
    let page = browser.page(&booted, "/account").await;
    assert!(page.contains("href=\"/account/two-factor\""), "{page}");
    assert!(browser.page(&booted, "/account/two-factor").await.contains("It is off"));

    let form = "current_password=wrong";
    assert_eq!(
        browser.submit(&booted, "/account/two-factor/begin", form).await,
        "/account/two-factor"
    );
    let page = browser.page(&booted, "/account/two-factor").await;
    assert!(
        page.contains("The current password is not right.") && !page.contains("<svg"),
        "{page}"
    );

    let form = format!("current_password={TYPED}");
    browser.submit(&booted, "/account/two-factor/begin", &form).await;
    let page = browser.page(&booted, "/account/two-factor").await;
    assert!(page.contains("<svg") && page.contains("Key: <code>"), "{page}");
    let secret = Key::new(
        page.split("<code>")
            .nth(1)
            .unwrap()
            .split("</code>")
            .next()
            .unwrap()
            .to_owned(),
    );
    // The page can be opened again, and shows the same key.
    assert!(
        browser
            .page(&booted, "/account/two-factor")
            .await
            .contains(&secret.secret)
    );

    // A secret nobody has proved to have scanned turns nothing on.
    for wrong in ["", "000000", "abc"] {
        let back = browser
            .submit(&booted, "/account/two-factor/confirm", &format!("code={wrong}"))
            .await;
        assert_eq!(back, "/account/two-factor");
    }
    let id = accounts(&booted)
        .by_login(ADA)
        .await
        .unwrap()
        .unwrap()
        .identity
        .id
        .parse()
        .unwrap();
    assert!(!two_factor(&booted).enabled(id).await.unwrap());
    assert!(Browser::default().log_in_directly(&booted).await);

    let right = browser
        .send(
            &booted,
            Method::POST,
            "/account/two-factor/confirm",
            &format!("code={}", secret.shown(0)),
        )
        .await;
    let page = body(&right);
    assert!(page.contains("Two-factor login is on."), "{page}");
    let codes: Vec<&str> = page
        .split("<li><code>")
        .skip(1)
        .map(|p| p.split("</code>").next().unwrap())
        .collect();
    assert_eq!(codes.len(), 10);
    assert!(
        codes.iter().all(|c| c.len() == 11 && c.as_bytes()[5] == b'-'),
        "{codes:?}"
    );
    assert!(two_factor(&booted).enabled(id).await.unwrap());
    assert!(accounts(&booted).list().await.unwrap()[0].two_factor);

    // They are not on the page again, and on is on: nothing begins twice.
    let page = browser.page(&booted, "/account/two-factor").await;
    assert!(
        page.contains("10 recovery codes left") && !page.contains(codes[0]),
        "{page}"
    );
    browser.submit(&booted, "/account/two-factor/begin", &form).await;
    let page = browser.page(&booted, "/account/two-factor").await;
    assert!(page.contains("is on already"), "{page}");
    let again = browser
        .send(
            &booted,
            Method::POST,
            "/account/two-factor/confirm",
            &format!("code={}", secret.shown(1)),
        )
        .await;
    assert_eq!(again.status, StatusCode::SEE_OTHER);
}

impl Browser {
    // Whether the password alone gets in.
    async fn log_in_directly(&mut self, booted: &Booted) -> bool {
        self.password(booted, "").await == "/account" && self.signed_in(booted).await
    }
}

#[tokio::test]
async fn the_password_alone_logs_nobody_in_once_it_is_on() {
    let booted = boot().await;
    let (secret, _) = turn_on(&booted).await;

    let mut browser = Browser::default();
    assert_eq!(browser.password(&booted, "").await, "/login/code");
    assert!(!browser.signed_in(&booted).await);
    let page = browser.page(&booted, "/login/code").await;
    assert!(page.contains("Enter your code"), "{page}");

    // Not the code that turned it on, which is over; the next one.
    assert_eq!(browser.code(&booted, &secret.shown(0)).await, "/login/code");
    assert!(
        browser
            .page(&booted, "/login/code")
            .await
            .contains("That code is not right.")
    );
    assert!(!browser.signed_in(&booted).await);
    assert_eq!(browser.code(&booted, &secret.shown(1)).await, "/account");
    assert!(browser.signed_in(&booted).await);
    // Nothing is left waiting.
    let again = browser.send(&booted, Method::GET, "/login/code", "").await;
    assert_eq!(again.status, StatusCode::SEE_OTHER);
}

#[tokio::test]
async fn a_code_works_once_wherever_it_is_used() {
    let booted = boot().await;
    let (secret, _) = turn_on(&booted).await;
    let code = secret.shown(1);

    let mut first = Browser::default();
    first.password(&booted, "").await;
    assert_eq!(first.code(&booted, &code).await, "/account");
    // The same code in another browser, at once, and later.
    for _ in 0..2 {
        let mut other = Browser::default();
        assert_eq!(other.password(&booted, "").await, "/login/code");
        assert_eq!(other.code(&booted, &code).await, "/login/code");
        assert!(!other.signed_in(&booted).await);
    }
    // An earlier code is no better.
    let mut other = Browser::default();
    other.password(&booted, "").await;
    assert_eq!(other.code(&booted, &secret.shown(0)).await, "/login/code");
}

#[tokio::test]
async fn a_recovery_code_works_once_however_it_is_typed() {
    let booted = boot().await;
    let (_, codes) = turn_on(&booted).await;
    let id = accounts(&booted)
        .by_login(ADA)
        .await
        .unwrap()
        .unwrap()
        .identity
        .id
        .parse()
        .unwrap();

    let variants = [
        codes[0].to_uppercase(),
        codes[1].replace('-', ""),
        format!(" {} ", codes[2]),
    ];
    for typed in &variants {
        let mut browser = Browser::default();
        browser.password(&booted, "").await;
        let typed = typed.replace(' ', "+");
        assert_eq!(browser.code(&booted, &typed).await, "/account", "{typed}");
        assert!(browser.signed_in(&booted).await);
    }
    assert_eq!(two_factor(&booted).codes_left(id).await.unwrap(), 7);
    for used in &codes[..3] {
        let mut browser = Browser::default();
        browser.password(&booted, "").await;
        assert_eq!(browser.code(&booted, used).await, "/login/code", "{used}");
    }
    // Made up, malformed, and another account's.
    for bad in ["abcde-23456", "abcde", "x", &"a".repeat(200)] {
        let mut browser = Browser::default();
        browser.password(&booted, "").await;
        assert_eq!(browser.code(&booted, bad).await, "/login/code", "{bad}");
    }
    assert_eq!(two_factor(&booted).codes_left(id).await.unwrap(), 7);
}

#[tokio::test]
async fn five_wrong_codes_end_the_wait_and_the_way_back_goes_where_it_was_going() {
    let booted = boot().await;
    let (secret, codes) = turn_on(&booted).await;
    let mut browser = Browser::default();
    browser.password(&booted, "&next=%2Faccount%3Fx%3D1").await;
    for _ in 0..4 {
        assert_eq!(browser.code(&booted, "000000").await, "/login/code");
    }
    assert_eq!(browser.code(&booted, "000000").await, "/login");
    assert!(browser.page(&booted, "/login").await.contains("Too many wrong codes."));
    // The right one is of no use now: the password has to be typed again.
    assert_eq!(browser.code(&booted, &secret.shown(1)).await, "/login");
    assert!(!browser.signed_in(&booted).await);

    browser.password(&booted, "&next=%2Faccount%3Fx%3D1").await;
    assert_eq!(browser.code(&booted, &secret.shown(1)).await, "/account?x=1");
    // Nowhere but this site.
    let mut elsewhere = Browser::default();
    elsewhere.password(&booted, "&next=%2F%2Fevil.test").await;
    assert_eq!(elsewhere.code(&booted, &codes[0]).await, "/account");
}

#[tokio::test]
async fn a_wait_ends_when_the_account_changes_and_belongs_to_the_browser_that_has_it() {
    let booted = boot().await;
    let (secret, _) = turn_on(&booted).await;
    let accounts = accounts(&booted);

    for change in 0..2 {
        let mut browser = Browser::default();
        browser.password(&booted, "").await;
        match change {
            0 => accounts.set_password(ADA, "another long password").await.unwrap(),
            _ => accounts.set_active(ADA, false).await.unwrap(),
        }
        assert_eq!(
            browser.code(&booted, &secret.shown(1 + change)).await,
            "/login",
            "{change}"
        );
        assert!(!browser.signed_in(&booted).await);
    }
    // Nobody who was never asked for a password gets a form, or a login.
    let mut stranger = Browser::default();
    stranger.page(&booted, "/login").await;
    assert_eq!(
        stranger.send(&booted, Method::GET, "/login/code", "").await.status,
        StatusCode::SEE_OTHER
    );
    assert_eq!(stranger.code(&booted, &secret.shown(2)).await, "/login");
}

#[tokio::test]
async fn an_account_takes_only_so_many_codes_however_many_browsers_it_comes_from() {
    let booted = boot().await;
    let (secret, _) = turn_on(&booted).await;
    for _ in 0..10 {
        let mut browser = Browser::default();
        browser.password(&booted, "").await;
        assert_eq!(browser.code(&booted, "000000").await, "/login/code");
    }
    let mut browser = Browser::default();
    browser.password(&booted, "").await;
    let form = format!("code={}", secret.shown(1));
    let refused = browser.send(&booted, Method::POST, "/login/code", &form).await;
    assert_eq!(refused.status, StatusCode::TOO_MANY_REQUESTS, "a right code too");
    assert!(refused.headers.contains_key(header::RETRY_AFTER));
}

#[tokio::test]
async fn it_is_turned_off_and_the_recovery_codes_replaced_only_with_password_and_code() {
    let booted = boot().await;
    let (secret, old) = turn_on(&booted).await;
    // Logged in with a recovery code, which the old ones lose below.
    let mut browser = Browser::default();
    browser.password(&booted, "").await;
    assert_eq!(browser.code(&booted, &old[9]).await, "/account");
    let before = browser.page(&booted, "/account/two-factor").await;
    assert!(before.contains("It is on"), "{before}");

    // Neither without the other.
    for (path, form) in [
        (
            "/account/two-factor/recovery",
            format!("current_password=wrong&code={}", secret.shown(1)),
        ),
        (
            "/account/two-factor/recovery",
            format!("current_password={TYPED}&code=000000"),
        ),
        (
            "/account/two-factor/disable",
            format!("current_password=wrong&code={}", secret.shown(1)),
        ),
        ("/account/two-factor/disable", format!("current_password={TYPED}&code=")),
    ] {
        assert_eq!(
            browser.submit(&booted, path, &form).await,
            "/account/two-factor",
            "{path}"
        );
    }
    assert!(browser.page(&booted, "/account/two-factor").await.contains("It is on"));

    let form = format!("current_password={TYPED}&code={}", secret.shown(1));
    let response = browser
        .send(&booted, Method::POST, "/account/two-factor/recovery", &form)
        .await;
    let page = body(&response);
    assert!(page.contains("These replace the old ones."), "{page}");
    let new: Vec<&str> = page
        .split("<li><code>")
        .skip(1)
        .map(|p| p.split("</code>").next().unwrap())
        .collect();
    assert_eq!(new.len(), 10);
    let mut other = Browser::default();
    other.password(&booted, "").await;
    assert_eq!(other.code(&booted, &old[0]).await, "/login/code", "an old one");
    assert_eq!(other.code(&booted, new[0]).await, "/account");

    // A recovery code turns it off as well as an app code does.
    let form = format!("current_password={TYPED}&code={}", new[1]);
    assert_eq!(
        browser.submit(&booted, "/account/two-factor/disable", &form).await,
        "/account/two-factor"
    );
    assert!(browser.page(&booted, "/account/two-factor").await.contains("It is off"));
    assert!(Browser::default().log_in_directly(&booted).await);
    let rows = Query::table("account_recovery_codes");
    let mut db = booted.services.get::<Connections>().unwrap().get(None).unwrap();
    assert_eq!(rows.count(&mut db).await.unwrap(), 0);
}

#[tokio::test]
async fn whoever_lost_the_phone_and_the_codes_is_helped_on_the_command_line() {
    let booted = boot().await;
    turn_on(&booted).await;
    let run = async |line: &str| {
        let args: Vec<String> = line.split(' ').map(str::to_owned).collect();
        booted.commands.dispatch(&args, booted.services.clone()).await
    };
    assert_ne!(run("accounts:two-factor:off nobody@example.test").await, 0);
    assert_eq!(run(&format!("accounts:two-factor:off {ADA}")).await, 0);
    assert!(Browser::default().log_in_directly(&booted).await);
    assert_eq!(run(&format!("accounts:two-factor:off {ADA}")).await, 0);
    assert_eq!(run("accounts:list").await, 0);
}

#[tokio::test]
async fn an_api_token_needs_no_code_and_the_secret_is_kept_encrypted() {
    let booted = boot().await;
    let (secret, codes) = turn_on(&booted).await;
    let token = accounts(&booted).create_token(ADA, "script", None).await.unwrap();
    let mut request = Request::new(Method::GET, "/account").unwrap();
    request
        .headers
        .insert(header::AUTHORIZATION, format!("Bearer {token}").parse().unwrap());
    assert_eq!(booted.http.handle(request).await.status, StatusCode::OK);

    let mut db = booted.services.get::<Connections>().unwrap().get(None).unwrap();
    let row = Query::table("account_two_factor")
        .first(&mut db)
        .await
        .unwrap()
        .unwrap();
    let stored = row.text("secret").unwrap();
    assert!(
        !stored.contains(&secret.secret) && stored.starts_with("v1."),
        "{stored}"
    );
    let hashes = Query::table("account_recovery_codes").get(&mut db).await.unwrap();
    assert_eq!(hashes.len(), 10);
    for hash in &hashes {
        let hash = hash.text("code_hash").unwrap();
        assert!(
            hash.len() == 64 && codes.iter().all(|c| !hash.contains(c.as_str())),
            "{hash}"
        );
    }
    // Another account's secret is no use here: it is sealed to the one it was made for.
    let id = 1;
    let sealed = two_factor(&booted).begin(id).unwrap();
    assert!(two_factor(&booted).show(id, &sealed, "x").unwrap().is_some());
    assert!(two_factor(&booted).show(2, &sealed, "x").unwrap().is_none());
}

#[tokio::test]
async fn without_a_key_there_is_no_two_factor() {
    let mut config = config();
    config.set("security.key", "");
    let booted = boot_with(config).await;
    let mut browser = Browser::logged_in(&booted, ADA).await;
    assert!(!browser.page(&booted, "/account").await.contains("/account/two-factor"));
    let page = browser.send(&booted, Method::GET, "/account/two-factor", "").await;
    assert_eq!(page.status, StatusCode::NOT_FOUND);
    let begun = browser
        .send(
            &booted,
            Method::POST,
            "/account/two-factor/begin",
            &format!("current_password={TYPED}"),
        )
        .await;
    assert_eq!(begun.status, StatusCode::NOT_FOUND);
    assert!(!two_factor(&booted).available());
}

static HEARD: Mutex<Vec<String>> = Mutex::new(Vec::new());

fn listen(m: &mut lynx::ModuleContext) {
    fn note(what: &'static str) -> impl Fn(&lynx::RequestContext, &lynx::Identity) -> lynx::Result<()> {
        move |_, identity| {
            HEARD.lock().unwrap().push(format!("{what}:{}", identity.name));
            Ok(())
        }
    }
    m.hooks(|h| {
        h.on(AUTH_TWO_FACTOR_ENABLED, 10, note("enabled"))?;
        h.on(AUTH_TWO_FACTOR_DISABLED, 10, note("disabled"))?;
        h.on(AUTH_TWO_FACTOR_FAILED, 10, note("failed"))?;
        h.on(AUTH_TWO_FACTOR_THROTTLED, 10, note("throttled"))?;
        h.on(
            AUTH_RECOVERY_CODE_USED,
            10,
            |_, used: &module_accounts::RecoveryCodeUsed| {
                HEARD
                    .lock()
                    .unwrap()
                    .push(format!("recovery:{}:{}", used.identity.name, used.left));
                Ok(())
            },
        )
    });
}

#[tokio::test]
async fn the_application_hears_of_two_factor_being_switched_on_and_off_and_of_codes() {
    let mut config = config();
    config.set("database.connections.default.url", "sqlite::memory:");
    let templates = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../templates");
    let booted = app::install(Engine::new(config, templates))
        .module("Extra", listen)
        .boot()
        .unwrap();
    let database = booted.services.get::<Connections>().unwrap().get(None).unwrap();
    Migrator::new(database, &booted.migrations).migrate().await.unwrap();
    accounts(&booted).create(ADA, "Ada", PASSWORD).await.unwrap();
    let id: i64 = UserProvider::by_login(&*accounts(&booted), ADA)
        .await
        .unwrap()
        .unwrap()
        .identity
        .id
        .parse()
        .unwrap();
    let ctx = lynx::RequestContext::new();
    let factor = two_factor(&booted);

    // A wrong code to switch it on is not heard of.
    let sealed = factor.begin(id).unwrap();
    let key = Key::new(factor.show(id, &sealed, "ada").unwrap().unwrap().secret);
    assert!(factor.confirm(&ctx, id, &sealed, "000000").await.unwrap().is_none());
    let codes = factor.confirm(&ctx, id, &sealed, &key.shown(0)).await.unwrap().unwrap();

    assert!(!factor.challenge(&ctx, id, "123456").await.unwrap());
    assert!(factor.challenge(&ctx, id, &codes[0]).await.unwrap());
    assert!(
        factor.challenge(&ctx, id, &key.shown(1)).await.unwrap(),
        "an app code is not a recovery"
    );

    // A right code clears the count; of ten wrong ones the eleventh is not looked at.
    for _ in 0..10 {
        assert!(!factor.challenge(&ctx, id, "123456").await.unwrap());
    }
    assert!(factor.challenge(&ctx, id, "123456").await.is_err());

    assert!(factor.disable(&ctx, id).await.unwrap());
    assert!(!factor.disable(&ctx, id).await.unwrap(), "off already: nothing to hear");

    let mut heard = HEARD.lock().unwrap().clone();
    let throttled = heard.iter().filter(|h| *h == "throttled:Ada").count();
    heard.retain(|h| h != "failed:Ada");
    assert_eq!(throttled, 1);
    assert_eq!(
        heard,
        ["enabled:Ada", "recovery:Ada:9", "throttled:Ada", "disabled:Ada"],
    );
}
