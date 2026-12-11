//! Signing in with another site, through the real pipeline. The site is played by
//! a fake client, and signs its `id_token` with a key made for the test.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;
use lynx::{
    Booted, Client, Config, Connections, Engine, Fake, Method, Migrator, ModuleContext, Query, Reply, Request,
    Response, StatusCode, UserProvider, header, totp,
};
use module_accounts::{AUTH_SOCIAL_USER, Accounts, SOCIAL_ACCOUNT, TwoFactor};
use ring::rand::SystemRandom;
use ring::signature::{ECDSA_P256_SHA256_FIXED_SIGNING, EcdsaKeyPair, KeyPair};
use serde_json::{Value, json};

const ADA: &str = "ada@example.test";
const PASSWORD: &str = "correct horse battery";
const IDP: &str = "https://idp.test";

// Each application finds its own fake by the name its configuration gives: a
// module is a plain function, so it cannot hold one.
static FAKES: LazyLock<Mutex<BTreeMap<String, Fake>>> = LazyLock::new(Mutex::default);

fn fake_client(m: &mut ModuleContext) {
    m.services(|s| {
        s.singleton(|b| {
            let name = b.get::<Config>()?.str("test.site").unwrap_or_default().to_owned();
            let fake = FAKES
                .lock()
                .unwrap()
                .get(&name)
                .cloned()
                .expect("a fake for this application");
            Ok(Client::new().faked(&fake))
        })
    });
}

fn now() -> i64 {
    i64::try_from(SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs()).unwrap()
}

fn enc(bytes: &[u8]) -> String {
    B64.encode(bytes)
}

/// The other site: its keys, and what it answers.
struct Site {
    pair: EcdsaKeyPair,
    fake: Fake,
}

impl Site {
    fn new() -> Self {
        let rng = SystemRandom::new();
        let pkcs8 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &rng).unwrap();
        let pair = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, pkcs8.as_ref(), &rng).unwrap();
        let point = pair.public_key().as_ref().to_vec();
        let jwk = json!({
            "kty": "EC", "crv": "P-256", "kid": "k1", "use": "sig", "alg": "ES256",
            "x": enc(&point[1..33]), "y": enc(&point[33..65]),
        });
        let fake = Fake::new()
            .reply(
                &format!("GET {IDP}/.well-known/openid-configuration"),
                Reply::new(200).json(&json!({
                    "issuer": IDP,
                    "authorization_endpoint": format!("{IDP}/authorize"),
                    "token_endpoint": format!("{IDP}/token"),
                    "jwks_uri": format!("{IDP}/jwks"),
                })),
            )
            .reply(
                &format!("GET {IDP}/jwks"),
                Reply::new(200).json(&json!({ "keys": [jwk] })),
            );
        Self { pair, fake }
    }

    fn token(&self, claims: &Value) -> String {
        let signed = format!(
            "{}.{}",
            enc(json!({ "alg": "ES256", "kid": "k1" }).to_string().as_bytes()),
            enc(claims.to_string().as_bytes())
        );
        let signature = self.pair.sign(&SystemRandom::new(), signed.as_bytes()).unwrap();
        format!("{signed}.{}", enc(signature.as_ref()))
    }

    /// What the next code exchange answers.
    fn will_give(&self, id_token: &str) {
        let _ = self.fake.clone().replace(
            &format!("POST {IDP}/token"),
            Reply::new(200).json(&json!({ "id_token": id_token, "access_token": "unused" })),
        );
    }

    fn token_requests(&self) -> Vec<String> {
        let sent = self.fake.requests();
        sent.iter()
            .filter(|r| r.url.starts_with(&format!("{IDP}/token")))
            .map(|r| r.text())
            .collect()
    }
}

fn claims(nonce: &str, sub: &str, email: &str, verified: bool) -> Value {
    json!({
        "iss": IDP, "aud": "cid", "sub": sub, "exp": now() + 300, "iat": now(), "nonce": nonce,
        "email": email, "email_verified": verified, "name": "Ada L",
    })
}

async fn boot_with(site: &Site, settings: &[(&str, Value)], extra: Option<fn(&mut ModuleContext)>) -> Booted {
    let mut config = Config::default();
    static COUNT: AtomicUsize = AtomicUsize::new(0);
    let name = format!("site-{}", COUNT.fetch_add(1, Ordering::Relaxed));
    FAKES.lock().unwrap().insert(name.clone(), site.fake.clone());
    config.set("test.site", name);
    config.set("database.connections.default.url", "sqlite::memory:");
    config.set("security.key", "base64:MDEyMzQ1Njc4OWFiY2RlZjAxMjM0NTY3ODlhYmNkZWY=");
    config.set("app.url", "https://app.test");
    config.set(
        "auth.social.providers.idp",
        json!({ "driver": "oidc", "issuer": IDP, "client_id": "cid", "client_secret": "sec" }),
    );
    for (key, value) in settings {
        config.set(key, value.clone());
    }
    let templates = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../templates");
    let mut engine = app::install(Engine::new(config, templates)).module("Fake", fake_client);
    if let Some(extra) = extra {
        engine = engine.module("Extra", extra);
    }
    let booted = engine.boot().unwrap();
    let database = booted.services.get::<Connections>().unwrap().get(None).unwrap();
    Migrator::new(database, &booted.migrations).migrate().await.unwrap();
    booted
}

async fn boot(site: &Site) -> Booted {
    boot_with(site, &[], None).await
}

fn accounts(booted: &Booted) -> Arc<Accounts> {
    booted.services.get::<Accounts>().unwrap()
}

async fn account(booted: &Booted, email: &str, proven: bool) {
    accounts(booted).create(email, "Ada", PASSWORD).await.unwrap();
    if proven {
        let connections = booted.services.get::<Connections>().unwrap();
        let query = Query::table("accounts").filter("email", "=", email);
        query
            .update(&mut connections.get(None).unwrap(), vec![("verified_at", now().into())])
            .await
            .unwrap();
    }
}

fn body(response: &Response) -> String {
    String::from_utf8(response.body.to_vec()).unwrap()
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

    async fn get(&mut self, booted: &Booted, path: &str) -> Response {
        self.send(booted, Method::GET, path, "").await
    }

    async fn signed_in(&mut self, booted: &Booted) -> bool {
        self.get(booted, "/account").await.status == StatusCode::OK
    }

    // Starts a sign-in, and gives the state and nonce the site is sent.
    async fn begin(&mut self, booted: &Booted, extra: &str) -> Sent {
        let response = self.get(booted, &format!("/auth/idp{extra}")).await;
        assert_eq!(response.status, StatusCode::SEE_OTHER, "{}", body(&response));
        let location = response.headers[header::LOCATION].to_str().unwrap().to_owned();
        assert!(location.starts_with(&format!("{IDP}/authorize?")), "{location}");
        let query = location.split_once('?').unwrap().1.to_owned();
        let pairs: BTreeMap<String, String> = lynx_pairs(&query);
        Sent { pairs }
    }

    // Comes back from the site with a code.
    async fn arrive(&mut self, booted: &Booted, state: &str) -> Response {
        self.get(booted, &format!("/auth/idp/callback?code=the-code&state={state}"))
            .await
    }
}

fn lynx_pairs(query: &str) -> BTreeMap<String, String> {
    query
        .split('&')
        .filter_map(|pair| pair.split_once('='))
        .map(|(k, v)| (k.to_owned(), percent_decode(v)))
        .collect()
}

fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' if i + 2 < bytes.len() => {
                out.push(u8::from_str_radix(&text[i + 1..i + 3], 16).unwrap());
                i += 3;
            }
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            other => {
                out.push(other);
                i += 1;
            }
        }
    }
    String::from_utf8(out).unwrap()
}

#[derive(Debug)]
struct Sent {
    pairs: BTreeMap<String, String>,
}

impl Sent {
    fn get(&self, name: &str) -> &str {
        &self.pairs[name]
    }
}

// A full sign-in as `claims` say, and the answer to the callback.
async fn sign_in(
    booted: &Booted,
    site: &Site,
    browser: &mut Browser,
    sub: &str,
    email: &str,
    verified: bool,
) -> Response {
    let sent = browser.begin(booted, "").await;
    site.will_give(&site.token(&claims(sent.get("nonce"), sub, email, verified)));
    browser.arrive(booted, sent.get("state")).await
}

#[tokio::test]
async fn an_account_signs_in_with_the_other_site_and_is_linked_to_it() {
    let site = Site::new();
    let booted = boot(&site).await;
    account(&booted, ADA, true).await;
    let mut browser = Browser::default();

    let sent = browser.begin(&booted, "?return=/account").await;
    assert_eq!(sent.get("client_id"), "cid");
    assert_eq!(sent.get("redirect_uri"), "https://app.test/auth/idp/callback");
    assert_eq!(sent.get("response_type"), "code");
    assert_eq!(sent.get("code_challenge_method"), "S256");
    assert_eq!(sent.get("scope"), "openid email profile");
    assert!(browser.0.contains_key("lynx_social"));

    site.will_give(&site.token(&claims(sent.get("nonce"), "g-1", "Ada@Example.test", true)));
    let back = browser.arrive(&booted, sent.get("state")).await;
    assert_eq!(back.status, StatusCode::SEE_OTHER, "{}", body(&back));
    assert_eq!(back.headers[header::LOCATION], "/account");
    assert!(browser.signed_in(&booted).await);
    // The flow is spent.
    assert!(!browser.0.contains_key("lynx_social"));

    // The code was exchanged with the verifier that the challenge came from.
    let sent_to_token = site.token_requests();
    assert_eq!(sent_to_token.len(), 1);
    let form = lynx_pairs(&sent_to_token[0]);
    assert_eq!(form["code"], "the-code");
    assert_eq!(form["redirect_uri"], "https://app.test/auth/idp/callback");
    let challenge = enc(ring::digest::digest(&ring::digest::SHA256, form["code_verifier"].as_bytes()).as_ref());
    assert_eq!(challenge, sent.get("code_challenge"));

    assert_eq!(accounts(&booted).social_providers(ADA).await.unwrap(), ["idp"]);

    // Linked by the other site's id: its address may change.
    let mut again = Browser::default();
    sign_in(&booted, &site, &mut again, "g-1", "changed@elsewhere.test", false).await;
    assert!(again.signed_in(&booted).await);
}

#[tokio::test]
async fn a_callback_that_is_not_this_browsers_is_refused() {
    let site = Site::new();
    let booted = boot(&site).await;
    account(&booted, ADA, true).await;

    // No flow at all, and then a wrong state.
    let mut stranger = Browser::default();
    assert_eq!(stranger.arrive(&booted, "guess").await.status, StatusCode::BAD_REQUEST);
    let mut browser = Browser::default();
    let sent = browser.begin(&booted, "").await;
    assert_eq!(
        browser.arrive(&booted, "not-the-state").await.status,
        StatusCode::BAD_REQUEST
    );

    // Somebody else's state with this browser's cookie, or this state without the
    // cookie: an attacker's link opened by a victim does not sign them in.
    let mut victim = Browser::default();
    victim.begin(&booted, "").await;
    assert_eq!(
        victim.arrive(&booted, sent.get("state")).await.status,
        StatusCode::BAD_REQUEST
    );
    let mut cookieless = Browser::default();
    assert_eq!(
        cookieless.arrive(&booted, sent.get("state")).await.status,
        StatusCode::BAD_REQUEST
    );

    // The site said no.
    let denied = browser
        .get(&booted, "/auth/idp/callback?error=access_denied&state=x")
        .await;
    assert_eq!(denied.status, StatusCode::BAD_REQUEST);
    assert!(body(&denied).contains("access_denied"));

    for browser in [&mut stranger, &mut browser, &mut victim, &mut cookieless] {
        assert!(!browser.signed_in(&booted).await);
    }
    assert!(site.token_requests().is_empty(), "no code was exchanged");
}

#[tokio::test]
async fn an_id_token_that_is_not_right_signs_nobody_in() {
    let site = Site::new();
    let booted = boot(&site).await;
    account(&booted, ADA, true).await;

    let right = |nonce: &str| claims(nonce, "g-1", ADA, true);
    type Change = Box<dyn Fn(Value) -> Value>;
    let cases: Vec<(&str, Change)> = vec![
        (
            "a nonce of another sign-in",
            Box::new(|mut c| {
                c["nonce"] = json!("other");
                c
            }),
        ),
        (
            "another audience",
            Box::new(|mut c| {
                c["aud"] = json!("someone-else");
                c
            }),
        ),
        (
            "another issuer",
            Box::new(|mut c| {
                c["iss"] = json!("https://evil.test");
                c
            }),
        ),
        (
            "an expiry that has passed",
            Box::new(|mut c| {
                c["exp"] = json!(now() - 3600);
                c
            }),
        ),
        (
            "no subject",
            Box::new(|mut c| {
                c.as_object_mut().unwrap().remove("sub");
                c
            }),
        ),
    ];
    for (what, change) in cases {
        let mut browser = Browser::default();
        let sent = browser.begin(&booted, "").await;
        site.will_give(&site.token(&change(right(sent.get("nonce")))));
        let back = browser.arrive(&booted, sent.get("state")).await;
        assert_eq!(back.status, StatusCode::INTERNAL_SERVER_ERROR, "{what}");
        assert!(!browser.signed_in(&booted).await, "{what}");
    }

    // A token signed by a key the site does not publish.
    let other = Site::new();
    let mut browser = Browser::default();
    let sent = browser.begin(&booted, "").await;
    site.will_give(&other.token(&right(sent.get("nonce"))));
    let back = browser.arrive(&booted, sent.get("state")).await;
    assert_eq!(back.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert!(!browser.signed_in(&booted).await);
    assert_eq!(
        accounts(&booted).social_providers(ADA).await.unwrap(),
        Vec::<String>::new()
    );
}

#[tokio::test]
async fn an_address_is_taken_as_proof_only_when_both_sides_have_proved_it() {
    let site = Site::new();
    let booted = boot(&site).await;
    account(&booted, ADA, false).await;

    // The site vouches for it, but here nobody has proved it is Ada's.
    let mut browser = Browser::default();
    let back = sign_in(&booted, &site, &mut browser, "g-1", ADA, true).await;
    assert_eq!(back.status, StatusCode::FORBIDDEN);
    assert!(!browser.signed_in(&booted).await);

    // Proved here, but the site does not vouch for it.
    account(&booted, "bob@example.test", true).await;
    let back = sign_in(&booted, &site, &mut browser, "g-2", "bob@example.test", false).await;
    assert_eq!(back.status, StatusCode::FORBIDDEN);
    assert!(!browser.signed_in(&booted).await);
    for email in [ADA, "bob@example.test"] {
        assert!(accounts(&booted).social_providers(email).await.unwrap().is_empty());
    }
}

#[tokio::test]
async fn an_account_has_one_person_at_each_site() {
    let site = Site::new();
    let booted = boot(&site).await;
    account(&booted, ADA, true).await;
    let mut first = Browser::default();
    sign_in(&booted, &site, &mut first, "g-1", ADA, true).await;
    assert!(first.signed_in(&booted).await);

    // Somebody else at the same site, with the same verified address, is not Ada.
    let mut second = Browser::default();
    let back = sign_in(&booted, &site, &mut second, "g-2", ADA, true).await;
    assert_eq!(back.status, StatusCode::FORBIDDEN);
    assert!(!second.signed_in(&booted).await);
}

#[tokio::test]
async fn a_first_sign_in_makes_an_account_only_when_registering_is_on() {
    let site = Site::new();
    let booted = boot(&site).await;
    let mut browser = Browser::default();
    let back = sign_in(&booted, &site, &mut browser, "g-9", "new@example.test", true).await;
    assert_eq!(back.status, StatusCode::FORBIDDEN);
    assert!(accounts(&booted).list().await.unwrap().is_empty());

    let site = Site::new();
    let booted = boot_with(&site, &[("auth.social.register", json!(true))], None).await;
    let mut browser = Browser::default();
    // The site does not vouch for the address: no account.
    let back = sign_in(&booted, &site, &mut browser, "g-9", "new@example.test", false).await;
    assert_eq!(back.status, StatusCode::FORBIDDEN);
    assert!(accounts(&booted).list().await.unwrap().is_empty());

    let back = sign_in(&booted, &site, &mut browser, "g-9", "new@example.test", true).await;
    assert_eq!(back.status, StatusCode::SEE_OTHER);
    assert!(browser.signed_in(&booted).await);
    let listed = accounts(&booted).list().await.unwrap();
    assert_eq!(listed.len(), 1);
    assert!(listed[0].verified && listed[0].email == "new@example.test");
    assert_eq!(
        accounts(&booted).social_providers("new@example.test").await.unwrap(),
        ["idp"]
    );

    // It has no password, so the password page lets nobody in.
    let mut password = Browser::default();
    password.get(&booted, "/login").await;
    let form = "login=new%40example.test&password=";
    let response = password.send(&booted, Method::POST, "/login", form).await;
    assert_eq!(response.headers[header::LOCATION], "/login");
}

#[tokio::test]
async fn two_factor_still_asks_for_its_code_and_a_suspended_account_is_refused() {
    let site = Site::new();
    let booted = boot(&site).await;
    account(&booted, ADA, true).await;
    let factor = booted.services.get::<TwoFactor>().unwrap();
    let found = UserProvider::by_login(&*accounts(&booted), ADA).await.unwrap().unwrap();
    let id: i64 = found.identity.id.parse().unwrap();
    let sealed = factor.begin(id).unwrap();
    let secret = factor.show(id, &sealed, "ada").unwrap().unwrap().secret;
    let code = totp::code(&secret, u64::try_from(now()).unwrap()).unwrap();
    assert!(
        factor
            .confirm(&lynx::RequestContext::new(), id, &sealed, &code)
            .await
            .unwrap()
            .is_some()
    );

    let mut browser = Browser::default();
    let back = sign_in(&booted, &site, &mut browser, "g-1", ADA, true).await;
    assert_eq!(back.status, StatusCode::SEE_OTHER);
    assert_eq!(back.headers[header::LOCATION], "/login/code");
    assert!(!browser.signed_in(&booted).await, "the other site is not enough");

    accounts(&booted).set_active(ADA, false).await.unwrap();
    let mut suspended = Browser::default();
    let back = sign_in(&booted, &site, &mut suspended, "g-1", ADA, true).await;
    assert_eq!(back.status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn the_application_can_refuse_what_the_rule_allowed() {
    fn only_company(m: &mut ModuleContext) {
        m.filters(|f| {
            f.add(
                SOCIAL_ACCOUNT,
                10,
                |_, mut decision: module_accounts::SocialDecision| {
                    if !decision
                        .user()
                        .email
                        .as_deref()
                        .is_some_and(|e| e.ends_with("@example.test"))
                    {
                        decision.refuse();
                    }
                    Ok(decision)
                },
            )
        });
    }
    let site = Site::new();
    let booted = boot_with(&site, &[("auth.social.register", json!(true))], Some(only_company)).await;
    let mut outsider = Browser::default();
    let back = sign_in(&booted, &site, &mut outsider, "g-1", "who@elsewhere.test", true).await;
    assert_eq!(back.status, StatusCode::FORBIDDEN);
    let mut insider = Browser::default();
    let back = sign_in(&booted, &site, &mut insider, "g-2", "me@example.test", true).await;
    assert_eq!(back.status, StatusCode::SEE_OTHER);
    assert_eq!(accounts(&booted).list().await.unwrap().len(), 1);
}

static SEEN: Mutex<Vec<String>> = Mutex::new(Vec::new());

#[tokio::test]
async fn the_application_hears_who_the_site_says_somebody_is() {
    fn listen(m: &mut ModuleContext) {
        m.hooks(|h| {
            h.on(AUTH_SOCIAL_USER, 10, |_, user: &lynx::SocialUser| {
                if user.id == "g-blocked" {
                    return Err(lynx::Error::http(403, "not here"));
                }
                SEEN.lock()
                    .unwrap()
                    .push(format!("{}:{}:{}", user.provider, user.id, user.verified_email));
                Ok(())
            })
        });
    }
    let site = Site::new();
    let booted = boot_with(&site, &[("auth.social.register", json!(true))], Some(listen)).await;
    let mut browser = Browser::default();
    let back = sign_in(&booted, &site, &mut browser, "g-heard", "heard@example.test", true).await;
    assert_eq!(back.status, StatusCode::SEE_OTHER);
    assert!(SEEN.lock().unwrap().contains(&"idp:g-heard:true".to_owned()));
    // Heard even when nobody here is theirs.
    let mut stranger = Browser::default();
    let back = sign_in(
        &booted,
        &site,
        &mut stranger,
        "g-unproved",
        "unproved@example.test",
        false,
    )
    .await;
    assert_eq!(back.status, StatusCode::FORBIDDEN);
    assert!(SEEN.lock().unwrap().contains(&"idp:g-unproved:false".to_owned()));
    // A listener that fails stops the sign-in before an account is made.
    let mut blocked = Browser::default();
    let back = sign_in(&booted, &site, &mut blocked, "g-blocked", "blocked@example.test", true).await;
    assert_eq!(back.status, StatusCode::FORBIDDEN);
    assert!(!blocked.signed_in(&booted).await);
    assert_eq!(accounts(&booted).list().await.unwrap().len(), 1);
}

#[tokio::test]
async fn the_login_page_offers_the_sites_and_others_are_not_found() {
    let site = Site::new();
    let booted = boot(&site).await;
    let mut browser = Browser::default();
    let page = body(&browser.get(&booted, "/login?next=/notes").await);
    assert!(
        page.contains("href=\"&#x2f;auth&#x2f;idp?return=%2Fnotes\"") && page.contains("Log in with Idp"),
        "{page}"
    );
    assert_eq!(
        browser.get(&booted, "/auth/nowhere").await.status,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        browser
            .get(&booted, "/auth/nowhere/callback?code=a&state=b")
            .await
            .status,
        StatusCode::NOT_FOUND
    );
    // A way back that leaves the site is dropped.
    browser.begin(&booted, "?return=https://evil.test").await;
}

#[tokio::test]
async fn a_provider_that_is_set_up_wrongly_stops_the_boot() {
    let site = Site::new();
    for (settings, why) in [
        (
            json!({ "driver": "oidc", "issuer": "idp.test", "client_id": "a" }),
            "issuer",
        ),
        (json!({ "driver": "oidc", "issuer": IDP, "client_id": "" }), "client_id"),
        (json!({ "driver": "myspace", "client_id": "a" }), "driver"),
        (
            json!({ "driver": "github", "client_id": "a", "scopes": "user" }),
            "scopes",
        ),
    ] {
        let mut config = Config::default();
        config.set("database.connections.default.url", "sqlite::memory:");
        config.set("auth.social.providers.idp", settings);
        let templates = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../templates");
        FAKES.lock().unwrap().insert("wrong".to_owned(), site.fake.clone());
        config.set("test.site", "wrong");
        let refused = app::install(Engine::new(config, templates))
            .module("Fake", fake_client)
            .boot();
        let message = refused.err().expect("the boot should stop").to_string();
        assert!(message.contains("idp") && message.contains(why), "{why}: {message}");
    }
}

const BOB: &str = "bob@example.test";

impl Browser {
    async fn logged_in(booted: &Booted, email: &str) -> Self {
        let mut browser = Self::default();
        browser.get(booted, "/login").await;
        let form = format!("login={}&password=correct+horse+battery", email.replace('@', "%40"));
        let response = browser.send(booted, Method::POST, "/login", &form).await;
        assert_eq!(response.status, StatusCode::SEE_OTHER);
        assert!(browser.signed_in(booted).await);
        browser
    }

    async fn sites(&mut self, booted: &Booted) -> String {
        let response = self.get(booted, "/account/sites").await;
        assert_eq!(response.status, StatusCode::OK, "{}", body(&response));
        body(&response)
    }

    // The status the sites page shows after a redirect to it.
    async fn status(&mut self, booted: &Booted, response: &Response) -> String {
        assert_eq!(response.status, StatusCode::SEE_OTHER, "{}", body(response));
        assert_eq!(response.headers[header::LOCATION], "/account/sites");
        let page = self.sites(booted).await;
        let start = page.find("role=\"status\">").expect("a status") + 14;
        page[start..page[start..].find('<').unwrap() + start].to_owned()
    }

    // Starts linking the site, and gives the nonce and state it is sent.
    async fn link(&mut self, booted: &Booted, password: &str) -> Result<Sent, Response> {
        let form = format!("current_password={password}");
        let response = self.send(booted, Method::POST, "/account/sites/idp/link", &form).await;
        let location = response.headers[header::LOCATION].to_str().unwrap().to_owned();
        match location.strip_prefix(&format!("{IDP}/authorize?")) {
            Some(query) => Ok(Sent {
                pairs: lynx_pairs(query),
            }),
            None => Err(response),
        }
    }
}

#[tokio::test]
async fn a_logged_in_account_links_a_site_and_unlinks_it() {
    let site = Site::new();
    let booted = boot(&site).await;
    account(&booted, ADA, false).await;
    let mut browser = Browser::logged_in(&booted, ADA).await;
    let page = browser.sites(&booted).await;
    assert!(
        page.contains("<strong>Idp</strong>") && page.contains("not linked"),
        "{page}"
    );

    let wrong = browser.link(&booted, "guess").await.expect_err("not sent on");
    assert_eq!(
        browser.status(&booted, &wrong).await,
        "The current password is not right."
    );

    let sent = browser
        .link(&booted, "correct+horse+battery")
        .await
        .ok()
        .expect("sent to the site");
    // Linked by the other site's id, whatever address it has there.
    site.will_give(&site.token(&claims(sent.get("nonce"), "g-9", "ada@elsewhere.test", false)));
    let back = browser.arrive(&booted, sent.get("state")).await;
    assert_eq!(
        browser.status(&booted, &back).await,
        "Idp is linked: you can sign in with it."
    );
    assert!(!browser.0.contains_key("lynx_social"));
    assert_eq!(accounts(&booted).social_providers(ADA).await.unwrap(), ["idp"]);

    let mut elsewhere = Browser::default();
    sign_in(&booted, &site, &mut elsewhere, "g-9", "ada@elsewhere.test", false).await;
    assert!(elsewhere.signed_in(&booted).await);

    let again = browser
        .link(&booted, "correct+horse+battery")
        .await
        .expect_err("not sent on");
    assert!(browser.status(&booted, &again).await.contains("already linked"));

    let form = "current_password=guess";
    let refused = browser
        .send(&booted, Method::POST, "/account/sites/idp/unlink", form)
        .await;
    assert_eq!(
        browser.status(&booted, &refused).await,
        "The current password is not right."
    );
    let form = "current_password=correct+horse+battery";
    let gone = browser
        .send(&booted, Method::POST, "/account/sites/idp/unlink", form)
        .await;
    assert_eq!(browser.status(&booted, &gone).await, "Idp is no longer linked.");
    assert!(accounts(&booted).social_providers(ADA).await.unwrap().is_empty());
}

#[tokio::test]
async fn a_site_account_that_is_somebody_elses_is_not_linked_and_only_its_starter_finishes_a_link() {
    let site = Site::new();
    let booted = boot(&site).await;
    account(&booted, ADA, false).await;
    account(&booted, BOB, true).await;
    // Bob signs in with the site, and so is linked to g-1.
    let mut bob = Browser::default();
    sign_in(&booted, &site, &mut bob, "g-1", BOB, true).await;
    assert!(bob.signed_in(&booted).await);

    let mut ada = Browser::logged_in(&booted, ADA).await;
    let sent = ada
        .link(&booted, "correct+horse+battery")
        .await
        .ok()
        .expect("sent to the site");
    site.will_give(&site.token(&claims(sent.get("nonce"), "g-1", BOB, true)));
    let back = ada.arrive(&booted, sent.get("state")).await;
    assert_eq!(
        ada.status(&booted, &back).await,
        "That Idp account belongs to another account here."
    );
    assert!(accounts(&booted).social_providers(ADA).await.unwrap().is_empty());

    // Begun as Ada, finished by nobody: refused, and not a sign-in either.
    let sent = ada
        .link(&booted, "correct+horse+battery")
        .await
        .ok()
        .expect("sent to the site");
    ada.send(&booted, Method::POST, "/logout", "").await;
    site.will_give(&site.token(&claims(sent.get("nonce"), "g-2", ADA, true)));
    let back = ada.arrive(&booted, sent.get("state")).await;
    assert_eq!(back.status, StatusCode::FORBIDDEN, "{}", body(&back));
    assert!(!ada.signed_in(&booted).await);
    assert!(accounts(&booted).social_providers(ADA).await.unwrap().is_empty());
}

#[tokio::test]
async fn the_last_way_into_an_account_without_a_password_is_kept() {
    let site = Site::new();
    let booted = boot_with(&site, &[("auth.social.register", json!(true))], None).await;
    let mut browser = Browser::default();
    sign_in(&booted, &site, &mut browser, "g-5", "new@example.test", true).await;
    let page = browser.sites(&booted).await;
    assert!(page.contains("your only way in"), "{page}");
    assert!(!page.contains("current_password"), "no password to ask for");
    let response = browser
        .send(&booted, Method::POST, "/account/sites/idp/unlink", "")
        .await;
    assert!(
        browser
            .status(&booted, &response)
            .await
            .starts_with("This is the only way you sign in.")
    );
    assert_eq!(
        accounts(&booted).social_providers("new@example.test").await.unwrap(),
        ["idp"]
    );
}

const APPLE: &str = "https://appleid.apple.com";

fn apple_key() -> (String, Value) {
    let rng = SystemRandom::new();
    let pkcs8 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &rng).unwrap();
    let pair = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, pkcs8.as_ref(), &rng).unwrap();
    let point = pair.public_key().as_ref().to_vec();
    let jwk = json!({ "kty": "EC", "crv": "P-256", "x": enc(&point[1..33]), "y": enc(&point[33..65]) });
    let body = base64::engine::general_purpose::STANDARD.encode(pkcs8.as_ref());
    (
        format!("-----BEGIN PRIVATE KEY-----\n{body}\n-----END PRIVATE KEY-----\n"),
        jwk,
    )
}

#[tokio::test]
async fn apple_posts_its_answer_which_is_sent_on_as_a_get_and_gets_a_signed_client_secret() {
    let site = Site::new();
    let point = site.pair.public_key().as_ref().to_vec();
    let jwk = json!({
        "kty": "EC", "crv": "P-256", "kid": "k1", "use": "sig", "alg": "ES256",
        "x": enc(&point[1..33]), "y": enc(&point[33..65]),
    });
    let fake = site
        .fake
        .clone()
        .reply(
            &format!("GET {APPLE}/.well-known/openid-configuration"),
            Reply::new(200).json(&json!({
                "issuer": APPLE,
                "authorization_endpoint": format!("{APPLE}/auth/authorize"),
                "token_endpoint": format!("{APPLE}/auth/token"),
                "jwks_uri": format!("{APPLE}/auth/keys"),
            })),
        )
        .reply(
            &format!("GET {APPLE}/auth/keys"),
            Reply::new(200).json(&json!({ "keys": [jwk] })),
        );
    let (pem, team_key) = apple_key();
    let settings = [
        ("auth.social.register", json!(true)),
        (
            "auth.social.providers.apple",
            json!({ "client_id": "com.example.web", "team_id": "TEAM123456", "key_id": "KEY123", "private_key": pem }),
        ),
    ];
    let booted = boot_with(&site, &settings, None).await;
    let mut browser = Browser::default();

    let response = browser.get(&booted, "/auth/apple").await;
    let location = response.headers[header::LOCATION].to_str().unwrap().to_owned();
    let query = location
        .strip_prefix(&format!("{APPLE}/auth/authorize?"))
        .expect(&location);
    let sent = lynx_pairs(query);
    assert_eq!(
        (sent["scope"].as_str(), sent["response_mode"].as_str()),
        ("name email", "form_post")
    );

    // Apple's answer: a POST from its site, with no cookie of this one and no CSRF token.
    let claims = json!({
        "iss": APPLE, "aud": "com.example.web", "sub": "001234.abcd", "exp": now() + 300, "iat": now(),
        "nonce": sent["nonce"], "email": "ada@privaterelay.appleid.com", "email_verified": "true",
    });
    let _ = fake.clone().replace(
        &format!("POST {APPLE}/auth/token"),
        Reply::new(200).json(&json!({ "id_token": site.token(&claims), "access_token": "unused" })),
    );
    let mut posted = Request::new(Method::POST, "/auth/apple/callback").unwrap();
    posted.headers.insert(
        header::CONTENT_TYPE,
        "application/x-www-form-urlencoded".parse().unwrap(),
    );
    let user = r#"{"name":{"firstName":"Ada","lastName":"Apple"},"email":"ada@privaterelay.appleid.com"}"#;
    let encode = |text: &str| -> String {
        text.bytes()
            .map(|b| match b {
                b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'-' | b'_' | b'.' => (b as char).to_string(),
                _ => format!("%{b:02X}"),
            })
            .collect()
    };
    let form = format!("code=the-code&state={}&user={}", encode(&sent["state"]), encode(user));
    posted.body = form.into();
    let bounced = booted.http.handle(posted).await;
    assert_eq!(bounced.status, StatusCode::SEE_OTHER, "{}", body(&bounced));
    let onward = bounced.headers[header::LOCATION].to_str().unwrap().to_owned();
    let path = onward.strip_prefix("https://app.test").expect(&onward);
    assert!(path.starts_with("/auth/apple/callback?code=the-code&state="), "{path}");
    assert!(
        path.ends_with("&name=Ada+Apple") && !path.contains("privaterelay"),
        "{path}"
    );

    // The browser follows it with a GET, which carries this site's cookies.
    let back = browser.get(&booted, path).await;
    assert_eq!(back.status, StatusCode::SEE_OTHER, "{}", body(&back));
    assert!(browser.signed_in(&booted).await);
    let listed = accounts(&booted).list().await.unwrap();
    assert_eq!(
        (listed[0].email.as_str(), listed[0].name.as_str()),
        ("ada@privaterelay.appleid.com", "Ada Apple")
    );

    // The code was exchanged with a client secret the team's key signed.
    let exchange = fake
        .requests()
        .into_iter()
        .find(|r| r.url == format!("{APPLE}/auth/token"))
        .unwrap();
    let form = lynx_pairs(&exchange.text());
    let secret = &form["client_secret"];
    let (signed, signature) = secret.rsplit_once('.').unwrap();
    let public = [
        &[4u8][..],
        &B64.decode(team_key["x"].as_str().unwrap()).unwrap(),
        &B64.decode(team_key["y"].as_str().unwrap()).unwrap(),
    ]
    .concat();
    ring::signature::UnparsedPublicKey::new(&ring::signature::ECDSA_P256_SHA256_FIXED, public)
        .verify(signed.as_bytes(), &B64.decode(signature).unwrap())
        .unwrap();
    let claims: Value = serde_json::from_slice(&B64.decode(signed.split('.').nth(1).unwrap()).unwrap()).unwrap();
    assert_eq!(
        (claims["iss"].as_str(), claims["sub"].as_str()),
        (Some("TEAM123456"), Some("com.example.web"))
    );
    assert_eq!(claims["aud"], APPLE);
}

#[test]
fn an_apple_key_that_cannot_be_read_stops_the_boot() {
    let mut config = Config::default();
    config.set("database.connections.default.url", "sqlite::memory:");
    config.set("security.key", "base64:MDEyMzQ1Njc4OWFiY2RlZjAxMjM0NTY3ODlhYmNkZWY=");
    config.set(
        "auth.social.providers.apple",
        json!({ "client_id": "com.example.web", "team_id": "T", "key_id": "K", "private_key": "nonsense" }),
    );
    let templates = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../templates");
    let Err(error) = app::install(Engine::new(config, templates)).boot() else {
        panic!("it booted");
    };
    assert!(error.to_string().contains("private_key"), "{error}");
}
