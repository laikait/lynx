//! Feature flags through the real pipeline: routes behind a flag, `feature()` in a
//! template, rules by role, account and percentage, and the filter.

use std::path::PathBuf;
use std::sync::Arc;

use lynx::{
    Booted, Config, Connections, Embedded, Engine, FEATURE_ACTIVE, Feature, Features, Method, Migrator, ModuleContext,
    Request, Response, StatusCode, Views, header,
};
use module_accounts::Accounts;
use serde_json::json;

const ADA: &str = "ada@example.test";

fn probe(m: &mut ModuleContext) {
    m.embedded(Embedded {
        templates: vec![(
            "page",
            r#"{% if feature("beta") %}BETA{% endif %}|{% if feature("everyone") %}ALL{% endif %}|{% if feature("nope") %}NOPE{% endif %}|{% if feature("signed") %}SIGNED{% endif %}"#,
        )],
        ..Embedded::default()
    })
    .role("staff", &[], &[]);
    m.routes(|r| {
        let ok = |_: Request| async { Ok(Response::text("ok")) };
        r.get("/beta", ok).feature("beta");
        r.get("/off", ok).feature("off");
        r.get("/forced", ok).feature("forced");
        r.get("/beta-and-login", ok).feature("beta").auth();
        r.get("/page", |request: Request, views: Arc<Views>| async move {
            Ok(Response::html(views.render(&request.ctx, "@Probe/page", ()).await?))
        });
        r.get("/mine", |request: Request, features: Arc<Features>| async move {
            let all = features.all(&request.ctx).await?;
            Response::json(&all)
        });
    });
    // The last word: an override kept somewhere else.
    m.filters(|f| {
        f.add(FEATURE_ACTIVE, 10, |_, mut feature: Feature| {
            if feature.name == "forced" {
                feature.active = true;
            }
            Ok(feature)
        })
    });
}

fn config(extra: &[(&str, serde_json::Value)]) -> Config {
    let mut config = Config::default();
    config.set("database.connections.default.url", "sqlite::memory:");
    config.set("features.beta", json!({ "roles": ["staff"] }));
    config.set("features.everyone", true);
    config.set("features.off", false);
    config.set("features.forced", false);
    config.set("features.signed", json!({ "percent": 100 }));
    for (name, value) in extra {
        config.set(name, value.clone());
    }
    config
}

async fn boot() -> (Booted, Arc<Accounts>, String) {
    let templates = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../templates");
    let booted = app::install(Engine::new(config(&[]), templates))
        .module("Probe", probe)
        .boot()
        .unwrap();
    let database = booted.services.get::<Connections>().unwrap().get(None).unwrap();
    Migrator::new(database, &booted.migrations).migrate().await.unwrap();
    let accounts = booted.services.get::<Accounts>().unwrap();
    accounts.create(ADA, "Ada", "correct horse battery").await.unwrap();
    let token = accounts.create_token(ADA, "tests", None).await.unwrap();
    (booted, accounts, token)
}

async fn get(booted: &Booted, path: &str, token: Option<&str>) -> (StatusCode, String) {
    let mut request = Request::new(Method::GET, path).unwrap();
    if let Some(token) = token {
        request
            .headers
            .insert(header::AUTHORIZATION, format!("Bearer {token}").parse().unwrap());
    }
    let response = booted.http.handle(request).await;
    (response.status, String::from_utf8_lossy(&response.body).into_owned())
}

#[tokio::test]
async fn a_route_behind_a_flag_is_a_404_until_the_flag_is_on_for_the_caller() {
    let (booted, accounts, token) = boot().await;
    // Off for everybody, and for a guest and for Ada while she is not staff. Behind a
    // flag and a login, a guest finds no page rather than being asked to log in.
    for who in [None, Some(token.as_str())] {
        assert_eq!(get(&booted, "/beta", who).await.0, StatusCode::NOT_FOUND);
        assert_eq!(get(&booted, "/off", who).await.0, StatusCode::NOT_FOUND);
    }
    assert_eq!(get(&booted, "/beta-and-login", None).await.0, StatusCode::NOT_FOUND);

    accounts.grant(ADA, "staff").await.unwrap();
    assert_eq!(get(&booted, "/beta", Some(&token)).await.0, StatusCode::OK);
    assert_eq!(get(&booted, "/beta-and-login", Some(&token)).await.0, StatusCode::OK);
    // Still not for a guest, and a flag that is false stays off for staff.
    assert_eq!(get(&booted, "/beta", None).await.0, StatusCode::NOT_FOUND);
    assert_eq!(get(&booted, "/off", Some(&token)).await.0, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn the_filter_has_the_last_word() {
    let (booted, _, _) = boot().await;
    assert_eq!(get(&booted, "/forced", None).await.0, StatusCode::OK);
}

#[tokio::test]
async fn a_template_asks_about_flags_for_whoever_it_is_made_for() {
    let (booted, accounts, token) = boot().await;
    let page = |who: Option<&str>| {
        let booted = &booted;
        let who = who.map(str::to_owned);
        async move { get(booted, "/page", who.as_deref()).await }
    };
    // A guest: the flag for everybody, none that is for roles or the signed in, and one
    // nobody wrote is off.
    assert_eq!(page(None).await, (StatusCode::OK, "|ALL||".to_owned()));
    assert_eq!(page(Some(&token)).await.1, "|ALL||SIGNED");
    accounts.grant(ADA, "staff").await.unwrap();
    assert_eq!(page(Some(&token)).await.1, "BETA|ALL||SIGNED");
}

#[tokio::test]
async fn code_can_ask_for_every_flag_at_once() {
    let (booted, accounts, token) = boot().await;
    accounts.grant(ADA, "staff").await.unwrap();
    let (status, body) = get(&booted, "/mine", Some(&token)).await;
    assert_eq!(status, StatusCode::OK);
    let all: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(
        all,
        json!({ "beta": true, "everyone": true, "forced": true, "off": false, "signed": true })
    );
}

#[test]
fn a_route_behind_a_flag_nobody_wrote_stops_the_boot() {
    let templates = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../templates");
    let mut config = config(&[]);
    config.set("features", json!({ "beta": true }));
    let error = app::install(Engine::new(config, templates))
        .module("Probe", probe)
        .boot()
        .err()
        .expect("the boot should stop");
    assert!(error.to_string().contains("feature flag"), "{error}");
}

#[test]
fn rules_that_do_not_parse_stop_the_boot() {
    let templates = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../templates");
    let config = config(&[("features.beta", json!({ "percent": 120 }))]);
    let error = app::install(Engine::new(config, templates))
        .module("Probe", probe)
        .boot()
        .err()
        .expect("the boot should stop");
    assert!(error.to_string().contains("percent"), "{error}");
}
