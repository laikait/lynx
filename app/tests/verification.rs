//! Confirming an email address, and changing it, through the real pipeline.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use lynx::{
    Booted, Config, Connections, Engine, Mailer, Method, Migrator, Outcome, Outgoing, Queue, Request, RequestContext,
    Response, StatusCode, UserProvider, header,
};
use module_accounts::{Accounts, EmailVerification, PasswordReset};

const PASSWORD: &str = "correct horse battery";
const TYPED: &str = "correct+horse+battery";
const ADA: &str = "ada@example.test";
const NEW: &str = "countess@example.test";
const SITE: &str = "https://app.example.test";

fn config() -> Config {
    let mut config = Config::default();
    config.set("security.key", "base64:MDEyMzQ1Njc4OWFiY2RlZjAxMjM0NTY3ODlhYmNkZWY=");
    config.set("app.url", SITE);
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

fn verification(booted: &Booted) -> Arc<EmailVerification> {
    booted.services.get::<EmailVerification>().unwrap()
}

fn mailed(booted: &Booted) -> Vec<Outgoing> {
    booted.services.get::<Mailer>().unwrap().kept()
}

// The path and query of the link in the last mail that has one.
fn link(booted: &Booted) -> String {
    let texts = mailed(booted).into_iter().rev().filter_map(|mail| mail.text);
    let link = texts
        .flat_map(|text| text.lines().map(str::to_owned).collect::<Vec<_>>())
        .find(|line| line.starts_with(SITE))
        .unwrap();
    link[SITE.len()..].to_owned()
}

fn token(link: &str) -> &str {
    link.strip_prefix("/email/verify?token=").unwrap()
}

async fn verified(booted: &Booted, email: &str) -> bool {
    let account = accounts(booted).by_login(email).await.unwrap().unwrap();
    accounts(booted).email_verified(&account.identity.id).await.unwrap()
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

    // Asks to change the address, and returns what the account page says next.
    async fn change(&mut self, booted: &Booted, email: &str, password: &str) -> String {
        let form = format!("email={email}&current_password={password}");
        assert_eq!(self.submit(booted, "/account/email", &form).await, "/account");
        self.page(booted, "/account").await
    }

    // Opens a mailed link and presses its button.
    async fn confirm(&mut self, booted: &Booted, link: &str) -> String {
        self.page(booted, link).await;
        let form = format!("token={}", token(link));
        self.submit(booted, "/email/verify", &form).await
    }
}

fn body(response: &Response) -> String {
    String::from_utf8(response.body.to_vec()).unwrap()
}

#[tokio::test]
async fn an_address_is_confirmed_by_the_button_behind_the_link() {
    let booted = boot().await;
    let mut browser = Browser::logged_in(&booted, ADA).await;
    let page = browser.page(&booted, "/account").await;
    assert!(page.contains("ada@example.test (not confirmed)"), "{page}");

    assert_eq!(browser.submit(&booted, "/account/email/verify", "").await, "/account");
    let mail = mailed(&booted).pop().unwrap();
    assert_eq!(mail.recipients, [ADA]);
    assert!(mail.text.unwrap().contains("works for 24 hours"));
    let link = link(&booted);
    // Escaped as HTML, which a mail program undoes.
    let html = mail.html.unwrap().replace("&#x2f;", "/");
    assert!(html.contains(&format!("href=\"{SITE}{link}\"")), "{html}");

    // Whoever opens it, as a mail scanner does, confirms nothing.
    let opened = Browser::default().send(&booted, Method::GET, &link, "").await;
    assert_eq!(opened.status, StatusCode::OK);
    assert_eq!(opened.headers[header::CACHE_CONTROL], "no-store");
    assert_eq!(opened.headers[header::REFERRER_POLICY], "strict-origin");
    assert!(body(&opened).contains("Is ada@example.test your email address?"));
    assert!(!verified(&booted, ADA).await);

    assert_eq!(browser.confirm(&booted, &link).await, "/account");
    assert!(verified(&booted, ADA).await);
    let page = browser.page(&booted, "/account").await;
    assert!(page.contains("Your email address is confirmed."), "{page}");
    assert!(!page.contains("not confirmed") && !page.contains("/account/email/verify"));
    assert!(accounts(&booted).list().await.unwrap()[0].verified);

    // Again does no harm, from anywhere; and there is nothing more to send.
    let mut elsewhere = Browser::default();
    assert_eq!(elsewhere.confirm(&booted, &link).await, "/login");
    assert!(!elsewhere.signed_in(&booted).await);
    let before = mailed(&booted).len();
    assert_eq!(browser.submit(&booted, "/account/email/verify", "").await, "/account");
    assert!(browser.page(&booted, "/account").await.contains("confirmed already"));
    assert_eq!(mailed(&booted).len(), before);
}

#[tokio::test]
async fn an_address_changes_only_once_the_new_one_confirms() {
    let booted = boot().await;
    let mut browser = Browser::logged_in(&booted, ADA).await;
    let mut other = Browser::logged_in(&booted, ADA).await;
    let resets = booted.services.get::<PasswordReset>().unwrap();
    assert!(resets.send(ADA).await.unwrap());
    let reset = mailed(&booted).pop().unwrap().text.unwrap();
    let reset = reset.lines().find_map(|l| l.split_once("/password/reset?token="));
    let reset = reset.unwrap().1.to_owned();

    for (email, password, answer) in [
        (NEW, "wrong", "The current password is not right."),
        ("nonsense", TYPED, "Enter a new email address."),
        ("ADA@example.test", TYPED, "That is your email address already."),
    ] {
        let page = browser.change(&booted, email, password).await;
        assert!(page.contains(answer), "{email}: {page}");
    }
    assert_eq!(mailed(&booted).len(), 1, "only the reset");

    let page = browser.change(&booted, "Countess@Example.test", TYPED).await;
    assert!(
        page.contains("A link is on its way to countess@example.test."),
        "{page}"
    );
    assert_eq!(mailed(&booted).pop().unwrap().recipients, [NEW]);
    let link = link(&booted);
    // Nothing has changed yet.
    assert!(accounts(&booted).by_login(NEW).await.unwrap().is_none());
    assert!(other.signed_in(&booted).await);
    assert!(browser.page(&booted, &link).await.contains(&format!("Make {NEW}")));

    assert_eq!(browser.confirm(&booted, &link).await, "/login");
    assert!(browser.page(&booted, "/login").await.contains("has been changed"));
    assert!(!browser.signed_in(&booted).await && !other.signed_in(&booted).await);
    assert!(accounts(&booted).by_login(ADA).await.unwrap().is_none());
    assert!(verified(&booted, NEW).await);
    Browser::logged_in(&booted, NEW).await;

    // The old address is told, and a reset link it was sent is dead.
    let notice = mailed(&booted).pop().unwrap();
    assert_eq!(notice.recipients, [ADA]);
    assert!(notice.text.unwrap().contains(NEW));
    assert!(resets.check(&reset).await.unwrap().is_none());

    // The link works once.
    assert!(
        browser
            .page(&booted, &link)
            .await
            .contains("This link no longer works.")
    );
    let ctx = RequestContext::new();
    let again = verification(&booted).confirm(&ctx, token(&link)).await.unwrap();
    assert!(again.is_none());
}

#[tokio::test]
async fn a_link_stops_working_when_what_it_depends_on_changes() {
    let booted = boot().await;
    let (accounts, verification) = (accounts(&booted), verification(&booted));
    let ctx = RequestContext::new();
    let good = async |link: &str| verification.check(token(link)).await.unwrap().is_some();
    let ask = async |email: &str| {
        let account = accounts.by_login(ADA).await.unwrap().unwrap();
        verification.request_change(&ctx, &account, email).await.unwrap();
        link(&booted)
    };

    assert!(verification.send(&ctx, ADA).await.unwrap());
    let confirm = link(&booted);
    let change = ask(NEW).await;
    assert!(good(&confirm).await && good(&change).await);

    accounts.set_active(ADA, false).await.unwrap();
    assert!(!good(&confirm).await && !good(&change).await, "suspended");
    assert!(
        !verification.send(&ctx, ADA).await.unwrap(),
        "nothing for a suspended account"
    );
    accounts.set_active(ADA, true).await.unwrap();

    // A new password ends a change that was asked for; the address is the same.
    accounts.set_password(ADA, "another long password").await.unwrap();
    assert!(good(&confirm).await && !good(&change).await);

    // A link verifies the address it was sent to and no other.
    let change = ask(NEW).await;
    verification.confirm(&ctx, token(&change)).await.unwrap().unwrap();
    assert!(!good(&confirm).await, "the old address");
    assert!(!verification.send(&ctx, ADA).await.unwrap(), "no such account now");

    for bad in ["", "nonsense", &format!("{}x", token(&change))] {
        assert!(verification.check(bad).await.unwrap().is_none(), "{bad}");
    }

    let mut config = config();
    config.set("Accounts.verification_minutes", 0);
    let booted = boot_with(config).await;
    let verification = self::verification(&booted);
    assert!(verification.send(&ctx, ADA).await.unwrap());
    assert!(
        verification.check(token(&link(&booted))).await.unwrap().is_none(),
        "expired"
    );
}

#[tokio::test]
async fn an_address_in_use_cannot_be_taken_and_asking_does_not_say_so() {
    let booted = boot().await;
    accounts(&booted).create(NEW, "Other", PASSWORD).await.unwrap();
    let mut browser = Browser::logged_in(&booted, ADA).await;

    let page = browser.change(&booted, NEW, TYPED).await;
    assert!(
        page.contains("A link is on its way to countess@example.test."),
        "{page}"
    );
    let taken = link(&booted);
    assert!(
        browser
            .page(&booted, &taken)
            .await
            .contains("This link no longer works.")
    );
    let back = browser.confirm(&booted, &taken).await;
    assert_eq!(back, taken);
    assert!(browser.signed_in(&booted).await);

    // Nor one that was taken after the link was sent.
    browser.change(&booted, "late@example.test", TYPED).await;
    let late = link(&booted);
    accounts(&booted)
        .create("late@example.test", "Late", PASSWORD)
        .await
        .unwrap();
    assert_eq!(browser.confirm(&booted, &late).await, late);
    assert!(accounts(&booted).by_login(ADA).await.unwrap().is_some());
}

#[tokio::test]
async fn an_account_gets_only_so_many_links() {
    let booted = boot().await;
    let mut browser = Browser::logged_in(&booted, ADA).await;
    for _ in 0..2 {
        assert_eq!(browser.submit(&booted, "/account/email/verify", "").await, "/account");
    }
    browser.change(&booted, NEW, TYPED).await;
    let form = format!("email={NEW}&current_password={TYPED}");
    for (path, form) in [("/account/email/verify", ""), ("/account/email", form.as_str())] {
        let refused = browser.send(&booted, Method::POST, path, form).await;
        assert_eq!(refused.status, StatusCode::TOO_MANY_REQUESTS, "{path}");
    }
    assert_eq!(mailed(&booted).len(), 3);
}

#[tokio::test]
async fn with_a_queue_the_links_are_sent_by_a_worker() {
    let mut config = config();
    config.set("queue.store", "database");
    let booted = boot_with(config).await;
    let queue = booted.services.get::<Queue>().unwrap();
    let work = async || assert_eq!(queue.run_next("default").await.unwrap(), Some(Outcome::Done));

    let mut browser = Browser::logged_in(&booted, ADA).await;
    browser.change(&booted, NEW, TYPED).await;
    assert!(mailed(&booted).is_empty());
    work().await;
    assert_eq!(browser.confirm(&booted, &link(&booted)).await, "/login");
    assert_eq!(mailed(&booted).len(), 1);
    work().await;
    assert_eq!(mailed(&booted).pop().unwrap().recipients, [ADA]);
}

#[tokio::test]
async fn the_forms_need_a_login_and_a_key_and_an_address_of_the_sites_own() {
    let booted = boot().await;
    let mut guest = Browser::default();
    guest.page(&booted, "/login").await;
    for path in ["/account/email", "/account/email/verify"] {
        let refused = guest.send(&booted, Method::POST, path, "").await;
        assert_eq!(refused.status, StatusCode::UNAUTHORIZED, "{path}");
    }

    for missing in ["app.url", "security.key"] {
        let mut config = config();
        config.set(missing, "");
        let booted = boot_with(config).await;
        let mut browser = Browser::logged_in(&booted, ADA).await;
        let page = browser.page(&booted, "/account").await;
        assert!(page.contains("(not confirmed)"), "{missing}: {page}");
        assert!(!page.contains("/account/email"), "{missing}: {page}");
        let gone = browser.send(&booted, Method::GET, "/email/verify?token=x", "").await;
        assert_eq!(gone.status, StatusCode::NOT_FOUND, "{missing}");
        let gone = browser.send(&booted, Method::POST, "/account/email/verify", "").await;
        assert_eq!(gone.status, StatusCode::NOT_FOUND, "{missing}");
        let refused = verification(&booted).send(&RequestContext::new(), ADA).await;
        assert!(refused.is_err(), "{missing}");
    }
}
