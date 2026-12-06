use http::Method;

use super::*;

fn service(extra: &[(&str, &str)]) -> SignedUrls {
    let mut config = Config::default();
    config.set("security.key", crate::generate_key().unwrap());
    for (name, value) in extra {
        config.set(name, *value);
    }
    SignedUrls::from_config(&config).unwrap()
}

fn request(target: &str) -> Request {
    Request::new(Method::GET, target).unwrap()
}

fn status(result: Result<()>) -> Option<u16> {
    match result {
        Ok(()) => None,
        Err(Error::Http { status, .. }) => Some(status),
        Err(other) => panic!("{other}"),
    }
}

#[test]
fn a_link_signed_here_is_accepted_and_one_changed_is_not() {
    let signed = service(&[]);
    let url = signed.sign("/unsubscribe/7?list=news", None).unwrap();
    assert!(url.starts_with("/unsubscribe/7?list=news&signature="), "{url}");
    assert_eq!(status(signed.verify(&request(&url))), None);

    // Another path, another value, an added parameter, one taken away.
    for changed in [
        url.replace("/7", "/8"),
        url.replace("news", "spam"),
        format!("{url}&admin=1"),
        url.replace("list=news&", ""),
        format!(
            "{}&signature={}",
            url.split("&signature=").next().unwrap(),
            "A".repeat(43)
        ),
    ] {
        assert_eq!(status(signed.verify(&request(&changed))), Some(403), "{changed}");
    }
    // No signature, an empty one, two.
    for bad in [
        "/unsubscribe/7",
        "/unsubscribe/7?signature=",
        &format!("{url}&signature=x"),
    ] {
        assert_eq!(status(signed.verify(&request(bad))), Some(403), "{bad}");
    }
}

#[test]
fn the_order_and_spelling_of_the_query_do_not_matter() {
    let signed = service(&[]);
    let url = signed.sign("/go?b=2&a=hello%20there", None).unwrap();
    let signature = url.split("signature=").nth(1).unwrap();
    for target in [
        format!("/go?a=hello+there&b=2&signature={signature}"),
        format!("/go?signature={signature}&a=hello%20there&b=2"),
        format!("/%67o?b=2&a=hello%20there&signature={signature}"),
    ] {
        assert_eq!(status(signed.verify(&request(&target))), None, "{target}");
    }
}

#[test]
fn a_question_mark_in_the_path_is_not_a_query() {
    let signed = service(&[]);
    let url = signed.sign("/a%3Fx=1", None).unwrap();
    let signature = url.split("signature=").nth(1).unwrap();
    // The signature of the path "/a?x=1" is not that of "/a" with a query.
    let other = format!("/a?x=1&signature={signature}");
    assert_eq!(status(signed.verify(&request(&other))), Some(403));
    assert_eq!(status(signed.verify(&request(&url))), None);
}

#[test]
fn a_link_stops_working_when_it_expires() {
    let signed = service(&[]);
    let url = signed.sign("/download/3", Some(1_000)).unwrap();
    assert!(url.contains("expires=1000"), "{url}");
    assert_eq!(status(signed.verify_at(&request(&url), 1_000)), None);
    assert_eq!(status(signed.verify_at(&request(&url), 1_001)), Some(410));
    // Stretching the expiry breaks the signature, not the clock.
    let stretched = url.replace("expires=1000", "expires=9999999999");
    assert_eq!(status(signed.verify_at(&request(&stretched), 1_001)), Some(403));
    // One for a lifetime is read against the real clock.
    let url = signed.sign_for("/x", Duration::from_secs(60)).unwrap();
    assert_eq!(status(signed.verify(&request(&url))), None);
    let url = signed.sign_for("/x", Duration::ZERO).unwrap();
    assert_eq!(status(signed.verify_at(&request(&url), now() + 5)), Some(410));
}

#[test]
fn signing_again_replaces_what_was_there() {
    let signed = service(&[]);
    let once = signed.sign("/x?a=1", Some(10)).unwrap();
    let twice = signed.sign(&once, Some(20)).unwrap();
    assert_eq!(twice.matches("signature=").count(), 1, "{twice}");
    assert_eq!(twice.matches("expires=").count(), 1, "{twice}");
    assert_eq!(status(signed.verify_at(&request(&twice), 15)), None);
}

#[test]
fn another_key_or_no_key_signs_and_accepts_nothing() {
    let (one, two) = (service(&[]), service(&[]));
    let url = one.sign("/x", None).unwrap();
    assert_eq!(status(two.verify(&request(&url))), Some(403));

    let none = SignedUrls::from_config(&Config::default()).unwrap();
    assert!(!none.is_configured());
    assert!(none.sign("/x", None).is_err());
    assert_eq!(status(none.verify(&request(&url))), Some(403));
}

#[test]
fn a_key_that_was_replaced_still_checks_the_links_it_signed() {
    let old = crate::generate_key().unwrap();
    let mut config = Config::default();
    config.set("security.key", old.clone());
    let url = SignedUrls::from_config(&config).unwrap().sign("/x", None).unwrap();

    let mut config = Config::default();
    config.set("security.key", crate::generate_key().unwrap());
    config.set("security.previous_keys", vec![old]);
    let rotated = SignedUrls::from_config(&config).unwrap();
    assert_eq!(status(rotated.verify(&request(&url))), None);
    // New links are signed with the new key, which the old one does not know.
    let fresh = rotated.sign("/x", None).unwrap();
    assert_ne!(url, fresh);
}

#[test]
fn the_base_path_is_not_signed() {
    let signed = service(&[("app.base_path", "/shop")]);
    let url = signed.sign("/shop/unsubscribe/7?a=1", None).unwrap();
    assert!(url.starts_with("/shop/unsubscribe/7?a=1&signature="), "{url}");
    // The engine takes the base off the path before the check.
    let inside = url.replacen("/shop", "", 1);
    assert_eq!(status(signed.verify(&request(&inside))), None);
    // A proxy that leaves the prefix on is handled by the engine before the check.
    // And the root of the base is the root.
    let root = signed.sign("/shop", None).unwrap();
    assert_eq!(status(signed.verify(&request(&root.replacen("/shop", "/", 1)))), None);
}

#[test]
fn only_a_path_can_be_signed() {
    let signed = service(&[]);
    for bad in ["", "x", "https://example.com/x"] {
        assert!(signed.sign(bad, None).is_err(), "{bad:?}");
    }
}

#[test]
fn a_link_to_a_route_comes_from_its_name() {
    use lynx_routing::Route;
    let routes = vec![{
        let mut route = Route::new("GET", "/unsubscribe/{id}", "test", ());
        route.name("unsubscribe");
        route
    }];
    let urls = Urls::new(&routes).under("/shop").at("https://example.com").unwrap();
    let signed = service(&[("app.base_path", "/shop")]);
    let link = signed.to(&urls, "unsubscribe", &[("id", "7")], None).unwrap();
    assert!(link.starts_with("/shop/unsubscribe/7?signature="), "{link}");
    let full = signed
        .full(&urls, "unsubscribe", &[("id", "7")], Some(Duration::from_secs(60)))
        .unwrap();
    assert!(
        full.starts_with("https://example.com/shop/unsubscribe/7?expires="),
        "{full}"
    );
    assert!(
        signed
            .full(&Urls::new(&routes), "unsubscribe", &[("id", "7")], None)
            .is_err()
    );
}
