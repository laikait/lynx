//! A browser that has logged in before is not shut out by what strangers do.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use lynx::{Booted, Config, Connections, Engine, Method, Migrator, Request, StatusCode, header};
use module_accounts::Accounts;

const PASSWORD: &str = "correct horse battery";
const ADA: &str = "ada@example.test";
const BOB: &str = "bob@example.test";
const DEVICE: &str = "__Host-known-device";

async fn boot(settings: &[(&str, serde_json::Value)]) -> Booted {
    let mut config = Config::default();
    config.set("database.connections.default.url", "sqlite::memory:");
    config.set("security.key", lynx::generate_key().unwrap());
    // Few enough to fill from three strangers.
    config.set("auth.throttle.per_login", "3/1h");
    for (key, value) in settings {
        config.set(key, value.clone());
    }
    let templates = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../templates");
    let booted = app::install(Engine::new(config, templates)).boot().unwrap();
    let database = booted.services.get::<Connections>().unwrap().get(None).unwrap();
    Migrator::new(database, &booted.migrations).migrate().await.unwrap();
    let accounts: Arc<Accounts> = booted.services.get().unwrap();
    for login in [ADA, BOB] {
        accounts.create(login, "", PASSWORD).await.unwrap();
    }
    booted
}

#[derive(Default, Clone)]
struct Browser {
    cookies: BTreeMap<String, String>,
    address: u8,
}

// Where a login attempt ends up.
#[derive(Debug, PartialEq)]
enum Outcome {
    In,
    Wrong,
    Refused,
}

impl Browser {
    fn at(address: u8) -> Self {
        Self {
            address,
            ..Self::default()
        }
    }

    async fn send(&mut self, booted: &Booted, method: Method, path: &str, form: &str) -> lynx::Response {
        let posting = method == Method::POST;
        let mut request = Request::new(method, path).unwrap();
        request.peer = Some(format!("192.0.2.{}", self.address).parse().unwrap());
        if !self.cookies.is_empty() {
            let cookies: Vec<String> = self.cookies.iter().map(|(k, v)| format!("{k}={v}")).collect();
            request
                .headers
                .insert(header::COOKIE, cookies.join("; ").parse().unwrap());
        }
        if posting {
            let kind = "application/x-www-form-urlencoded";
            request.headers.insert(header::CONTENT_TYPE, kind.parse().unwrap());
            let token = &self.cookies["__Host-XSRF-TOKEN"];
            request.headers.insert("x-csrf-token", token.parse().unwrap());
            request.body = form.to_owned().into();
        }
        let response = booted.http.handle(request).await;
        for cookie in response.headers.get_all(header::SET_COOKIE) {
            let cookie = cookie.to_str().unwrap();
            let (name, value) = cookie.split(';').next().unwrap().split_once('=').unwrap();
            if cookie.contains("Max-Age=0") {
                self.cookies.remove(name);
            } else {
                self.cookies.insert(name.to_owned(), value.to_owned());
            }
        }
        response
    }

    async fn log_in(&mut self, booted: &Booted, login: &str, password: &str) -> Outcome {
        self.send(booted, Method::GET, "/login", "").await;
        let form = format!(
            "login={}&password={}",
            login.replace('@', "%40"),
            password.replace(' ', "+")
        );
        let response = self.send(booted, Method::POST, "/login", &form).await;
        match response.status {
            StatusCode::TOO_MANY_REQUESTS => Outcome::Refused,
            StatusCode::SEE_OTHER if response.headers[header::LOCATION] == "/account" => Outcome::In,
            StatusCode::SEE_OTHER => Outcome::Wrong,
            status => panic!("{status}"),
        }
    }

    async fn log_out(&mut self, booted: &Booted) {
        self.send(booted, Method::POST, "/logout", "").await;
    }
}

// Strangers use up the account's own limit.
async fn flood(booted: &Booted, login: &str) {
    for address in 100..103 {
        let outcome = Browser::at(address).log_in(booted, login, "wrong").await;
        assert_eq!(outcome, Outcome::Wrong);
    }
}

#[tokio::test]
async fn the_owner_gets_in_while_strangers_are_refused() {
    let booted = boot(&[]).await;
    let mut owner = Browser::at(1);
    assert_eq!(owner.log_in(&booted, ADA, PASSWORD).await, Outcome::In);
    owner.log_out(&booted).await;
    assert!(owner.cookies.contains_key(DEVICE), "kept across a logout");

    flood(&booted, ADA).await;

    let mut stranger = Browser::at(2);
    assert_eq!(stranger.log_in(&booted, ADA, PASSWORD).await, Outcome::Refused);
    assert!(!stranger.cookies.contains_key(DEVICE));
    assert_eq!(owner.log_in(&booted, " ADA@Example.test", PASSWORD).await, Outcome::In);
    // From somewhere else too: it is the browser that is known.
    owner.log_out(&booted).await;
    owner.address = 3;
    assert_eq!(owner.log_in(&booted, ADA, PASSWORD).await, Outcome::In);
}

#[tokio::test]
async fn a_known_browser_is_good_for_its_own_account_only() {
    let booted = boot(&[]).await;
    let mut browser = Browser::at(1);
    assert_eq!(browser.log_in(&booted, ADA, PASSWORD).await, Outcome::In);
    browser.log_out(&booted).await;
    flood(&booted, BOB).await;
    flood(&booted, ADA).await;

    assert_eq!(browser.log_in(&booted, BOB, PASSWORD).await, Outcome::Refused);

    let mut forged = browser.clone();
    let token = forged.cookies[DEVICE].clone();
    let last = if token.ends_with('0') { "1" } else { "0" };
    forged
        .cookies
        .insert(DEVICE.to_owned(), format!("{}{last}", &token[..token.len() - 1]));
    assert_eq!(forged.log_in(&booted, ADA, PASSWORD).await, Outcome::Refused);
    assert_eq!(browser.log_in(&booted, ADA, PASSWORD).await, Outcome::In);
}

#[tokio::test]
async fn a_copied_token_does_not_buy_endless_guesses() {
    let booted = boot(&[("auth.throttle.per_device", "4/15m".into())]).await;
    let mut owner = Browser::at(1);
    assert_eq!(owner.log_in(&booted, ADA, PASSWORD).await, Outcome::In);
    owner.log_out(&booted).await;

    // Copies of the cookie, guessing from a new address each time.
    for address in 10..14 {
        let mut copy = owner.clone();
        copy.address = address;
        assert_eq!(copy.log_in(&booted, ADA, "wrong").await, Outcome::Wrong);
    }
    owner.address = 20;
    assert_eq!(owner.log_in(&booted, ADA, PASSWORD).await, Outcome::Refused);
    // Those failures are the device's, not the account's.
    assert_eq!(Browser::at(21).log_in(&booted, ADA, PASSWORD).await, Outcome::In);
}

#[tokio::test]
async fn a_known_browser_is_still_limited_by_its_address() {
    let booted = boot(&[("auth.throttle.per_device", "100/15m".into())]).await;
    let mut owner = Browser::at(1);
    assert_eq!(owner.log_in(&booted, ADA, PASSWORD).await, Outcome::In);
    owner.log_out(&booted).await;
    for _ in 0..5 {
        assert_eq!(owner.log_in(&booted, ADA, "wrong").await, Outcome::Wrong);
    }

    assert_eq!(owner.log_in(&booted, ADA, PASSWORD).await, Outcome::Refused);
}

#[tokio::test]
async fn it_can_be_turned_off() {
    let booted = boot(&[("auth.throttle.known_devices", false.into())]).await;
    let mut owner = Browser::at(1);
    assert_eq!(owner.log_in(&booted, ADA, PASSWORD).await, Outcome::In);
    assert!(!owner.cookies.contains_key(DEVICE));
    owner.log_out(&booted).await;

    flood(&booted, ADA).await;

    assert_eq!(owner.log_in(&booted, ADA, PASSWORD).await, Outcome::Refused);
}
