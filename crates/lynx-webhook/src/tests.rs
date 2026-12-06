use std::sync::Arc;

use lynx_cache::{MemoryStore, NullStore};
use serde_json::json;

use super::*;

const NOW: u64 = 1_614_265_330;

fn cache() -> Cache {
    Cache::new(Arc::new(MemoryStore::new(1000)))
}

fn webhooks(sources: serde_json::Value) -> Webhooks {
    let mut config = Config::default();
    config.set("webhooks.sources", sources);
    Webhooks::from_config_with(&config, cache(), |_| None)
        .unwrap()
        .with_clock(|| NOW)
}

fn post(body: &str, headers: &[(&str, &str)]) -> Request {
    let mut request = Request::new(http::Method::POST, "/hook").unwrap();
    request.body = Bytes::copy_from_slice(body.as_bytes());
    for (name, value) in headers {
        request.headers.insert(
            http::HeaderName::from_bytes(name.as_bytes()).unwrap(),
            http::HeaderValue::from_str(value).unwrap(),
        );
    }
    request
}

fn status(result: Result<Delivery>) -> u16 {
    match result {
        Err(Error::Http { status, .. }) => status,
        other => panic!("expected an HTTP error, got {other:?}"),
    }
}

fn stripe_header(secret: &str, timestamp: u64, body: &str) -> String {
    let signed = hex(&mac(
        Algorithm::Sha256,
        secret.as_bytes(),
        &[timestamp.to_string().as_bytes(), b".", body.as_bytes()],
    ));
    format!("t={timestamp},v1={signed}")
}

#[test]
fn hmac_sha256_is_what_rfc_4231_says() {
    let mac = mac(Algorithm::Sha256, b"Jefe", &[b"what do ya want ", b"for nothing?"]);
    assert_eq!(
        hex(&mac),
        "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
    );
}

#[tokio::test]
async fn the_standard_webhooks_example_checks_out() {
    let hooks = webhooks(json!({"resend": {"format": "standard", "secret": "whsec_MfKQ9r8GKYqrTwjUPD8ILPZIo2LaLaSw"}}));
    let body = r#"{"test": 2432232314}"#;
    let request = post(
        body,
        &[
            ("webhook-id", "msg_p5jXN8AQM9LWM0D4loKWxJek"),
            ("webhook-timestamp", "1614265330"),
            (
                "webhook-signature",
                "v1,bm9ldHUzMDA= v1,g0hM9SsE+OTPJTGt/tmIKtSyZlE3uFJELVlNIOLJ1OE=",
            ),
        ],
    );
    let delivery = hooks.receive("resend", &request).await.unwrap();
    assert_eq!(delivery.id.as_deref(), Some("msg_p5jXN8AQM9LWM0D4loKWxJek"));
    assert_eq!(delivery.payload, json!({"test": 2432232314u64}));
    assert!(!delivery.duplicate);
    assert_eq!(
        standard_signature(
            "whsec_MfKQ9r8GKYqrTwjUPD8ILPZIo2LaLaSw",
            "msg_p5jXN8AQM9LWM0D4loKWxJek",
            NOW,
            body.as_bytes()
        ),
        "v1,g0hM9SsE+OTPJTGt/tmIKtSyZlE3uFJELVlNIOLJ1OE="
    );
}

#[tokio::test]
async fn stripe_signs_the_time_and_the_body() {
    let hooks = webhooks(json!({"stripe": {"secret": ["whsec_old", "whsec_new"]}}));
    let body = r#"{"id":"evt_1","type":"invoice.paid"}"#;
    // Either secret will do, while one is being replaced.
    for secret in ["whsec_old", "whsec_new"] {
        let request = post(body, &[("stripe-signature", &stripe_header(secret, NOW - 10, body))]);
        let delivery = hooks.verify("stripe", &request).unwrap();
        assert_eq!(
            (delivery.id.as_deref(), delivery.kind.as_deref()),
            (Some("evt_1"), Some("invoice.paid"))
        );
    }
    let request = post(body, &[("stripe-signature", &stripe_header("whsec_other", NOW, body))]);
    assert_eq!(status(hooks.verify("stripe", &request)), 400);
    let request = post(
        r#"{"id":"evt_1","type":"invoice.paid","x":1}"#,
        &[("stripe-signature", &stripe_header("whsec_new", NOW, body))],
    );
    assert_eq!(status(hooks.verify("stripe", &request)), 400);
    // Right signature, wrong age: a captured delivery sent again later.
    for timestamp in [NOW - 301, NOW + 301] {
        let request = post(
            body,
            &[("stripe-signature", &stripe_header("whsec_new", timestamp, body))],
        );
        assert_eq!(status(hooks.verify("stripe", &request)), 400);
    }
    for header in ["", "t=abc,v1=00", "v1=00", "t=,v1="] {
        assert_eq!(
            status(hooks.verify("stripe", &post(body, &[("stripe-signature", header)]))),
            400,
            "{header}"
        );
    }
}

#[tokio::test]
async fn github_shopify_and_a_custom_hmac_check_the_body() {
    let hooks = webhooks(json!({
        "github": {"secret": "gh"},
        "shopify": {"secret": "sh"},
        "acme": {"format": "hmac", "secret": "ac", "header": "X-Acme", "prefix": "sig=", "encoding": "base64",
                 "algorithm": "sha512", "id_header": "X-Acme-Id", "kind_header": "X-Acme-Kind"},
        "plain": {"format": "hmac", "secret": "pl"},
    }));
    let body = r#"{"zen":"Keep it logically awesome."}"#;

    let sig = format!("sha256={}", hex(&mac(Algorithm::Sha256, b"gh", &[body.as_bytes()])));
    let request = post(
        body,
        &[
            ("x-hub-signature-256", &sig),
            ("x-github-delivery", "d1"),
            ("x-github-event", "push"),
        ],
    );
    let delivery = hooks.verify("github", &request).unwrap();
    assert_eq!(
        (delivery.id.as_deref(), delivery.kind.as_deref()),
        (Some("d1"), Some("push"))
    );
    // Uppercase hex is the same signature.
    let upper = format!(
        "sha256={}",
        hex(&mac(Algorithm::Sha256, b"gh", &[body.as_bytes()])).to_uppercase()
    );
    hooks
        .verify("github", &post(body, &[("x-hub-signature-256", &upper)]))
        .unwrap();
    assert_eq!(
        status(hooks.verify("github", &post(body, &[("x-hub-signature-256", "sha256=00")]))),
        400
    );
    assert_eq!(status(hooks.verify("github", &post(body, &[]))), 400);

    let sig = BASE64.encode(mac(Algorithm::Sha256, b"sh", &[body.as_bytes()]));
    let request = post(
        body,
        &[
            ("x-shopify-hmac-sha256", &sig),
            ("x-shopify-webhook-id", "w9"),
            ("x-shopify-topic", "orders/create"),
        ],
    );
    let delivery = hooks.verify("shopify", &request).unwrap();
    assert_eq!(
        (delivery.id.as_deref(), delivery.kind.as_deref()),
        (Some("w9"), Some("orders/create"))
    );
    // Base64 is case sensitive.
    let lower = sig.to_lowercase();
    if lower != sig {
        assert_eq!(
            status(hooks.verify("shopify", &post(body, &[("x-shopify-hmac-sha256", &lower)]))),
            400
        );
    }

    let sig = format!(
        "sig={}",
        BASE64.encode(mac(Algorithm::Sha512, b"ac", &[body.as_bytes()]))
    );
    let request = post(body, &[("x-acme", &sig), ("x-acme-id", "a1"), ("x-acme-kind", "ping")]);
    let delivery = hooks.verify("acme", &request).unwrap();
    assert_eq!(
        (delivery.id.as_deref(), delivery.kind.as_deref()),
        (Some("a1"), Some("ping"))
    );

    let sig = hex(&mac(Algorithm::Sha256, b"pl", &[body.as_bytes()]));
    let delivery = hooks.verify("plain", &post(body, &[("x-signature", &sig)])).unwrap();
    assert_eq!(delivery.id, None);
    assert_eq!(delivery.payload["zen"], "Keep it logically awesome.");
}

#[tokio::test]
async fn a_delivery_seen_before_is_a_duplicate_even_under_another_id() {
    let hooks = webhooks(json!({"github": {"secret": "gh"}, "resend": {"format": "standard", "secret": "c2VjcmV0"}}));
    let github = |body: &str, id: &str| {
        let sig = format!("sha256={}", hex(&mac(Algorithm::Sha256, b"gh", &[body.as_bytes()])));
        post(body, &[("x-hub-signature-256", &sig), ("x-github-delivery", id)])
    };
    assert!(
        !hooks
            .receive("github", &github("{\"a\":1}", "one"))
            .await
            .unwrap()
            .duplicate
    );
    assert!(
        hooks
            .receive("github", &github("{\"a\":1}", "one"))
            .await
            .unwrap()
            .duplicate
    );
    // The id is not signed: whoever captured the body sends it under a new one.
    assert!(
        hooks
            .receive("github", &github("{\"a\":1}", "two"))
            .await
            .unwrap()
            .duplicate
    );
    assert!(
        !hooks
            .receive("github", &github("{\"a\":2}", "one"))
            .await
            .unwrap()
            .duplicate
    );

    // Where the id is signed, it is the identity.
    let standard = |body: &str, id: &str| {
        let sig = standard_signature("c2VjcmV0", id, NOW, body.as_bytes());
        post(
            body,
            &[
                ("webhook-id", id),
                ("webhook-timestamp", &NOW.to_string()),
                ("webhook-signature", &sig),
            ],
        )
    };
    assert!(!hooks.receive("resend", &standard("{}", "m1")).await.unwrap().duplicate);
    assert!(hooks.receive("resend", &standard("{}", "m1")).await.unwrap().duplicate);
    assert!(!hooks.receive("resend", &standard("{}", "m2")).await.unwrap().duplicate);
}

#[tokio::test]
async fn a_released_delivery_is_new_again_and_a_verified_one_is_not_remembered() {
    let hooks = webhooks(json!({"github": {"secret": "gh", "remember": 60}}));
    let body = "{}";
    let sig = format!("sha256={}", hex(&mac(Algorithm::Sha256, b"gh", &[body.as_bytes()])));
    let request = post(body, &[("x-hub-signature-256", &sig)]);

    hooks.verify("github", &request).unwrap();
    hooks.verify("github", &request).unwrap();
    let first = hooks.receive("github", &request).await.unwrap();
    assert!(hooks.receive("github", &request).await.unwrap().duplicate);
    hooks.release(&first).await.unwrap();
    assert!(!hooks.receive("github", &request).await.unwrap().duplicate);
}

#[tokio::test]
async fn sources_are_checked_at_boot_and_secrets_come_from_the_environment() {
    let build = |sources: serde_json::Value, cache: Cache, env: &'static [(&'static str, &'static str)]| {
        let mut config = Config::default();
        config.set("webhooks.sources", sources);
        Webhooks::from_config_with(&config, cache, move |name| {
            env.iter().find(|(n, _)| *n == name).map(|(_, v)| (*v).to_owned())
        })
    };
    let boot = |result: Result<Webhooks>| match result {
        Err(Error::Boot(message)) => message,
        Ok(_) => panic!("booted"),
        Err(other) => panic!("{other:?}"),
    };

    let message = boot(build(json!({"stripe": {}}), cache(), &[]));
    assert!(message.contains("WEBHOOK_STRIPE_SECRET"), "{message}");
    assert!(boot(build(json!({"stripe": {"secret": ""}}), cache(), &[])).contains("no secret"));
    assert!(boot(build(json!({"mine": {"secret": "s"}}), cache(), &[])).contains("stripe, github"));
    assert!(
        boot(build(
            json!({"a": {"format": "hmac", "secret": "s", "algorithm": "md5"}}),
            cache(),
            &[]
        ))
        .contains("sha256 or sha512")
    );
    assert!(
        boot(build(
            json!({"a": {"format": "hmac", "secret": "s", "encoding": "rot13"}}),
            cache(),
            &[]
        ))
        .contains("hex or base64")
    );
    assert!(
        boot(build(
            json!({"Bad Name": {"format": "stripe", "secret": "s"}}),
            cache(),
            &[]
        ))
        .contains("lowercase")
    );
    // Nothing remembers a delivery: every one would be new.
    let null = Cache::new(Arc::new(NullStore));
    assert!(boot(build(json!({"stripe": {"secret": "s"}}), null, &[])).contains("\"null\""));

    // Several secrets in the variable, and the variable wins over the file.
    let hooks = build(
        json!({"my-shop": {"format": "shopify", "secret": "ignored"}}),
        cache(),
        &[("WEBHOOK_MY_SHOP_SECRET", " one , two ")],
    )
    .unwrap();
    for secret in ["one", "two"] {
        let sig = BASE64.encode(mac(Algorithm::Sha256, secret.as_bytes(), &[b"{}"]));
        hooks
            .verify("my-shop", &post("{}", &[("x-shopify-hmac-sha256", &sig)]))
            .unwrap();
    }
    let sig = BASE64.encode(mac(Algorithm::Sha256, b"ignored", &[b"{}"]));
    assert_eq!(
        status(hooks.verify("my-shop", &post("{}", &[("x-shopify-hmac-sha256", &sig)]))),
        400
    );

    // No sources at all is fine, and an unknown one is the programmer's mistake.
    let none = Webhooks::from_config_with(&Config::default(), Cache::new(Arc::new(NullStore)), |_| None).unwrap();
    assert!(matches!(
        none.verify("stripe", &post("{}", &[])),
        Err(Error::Internal(_))
    ));
}
