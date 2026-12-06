use std::sync::atomic::{AtomicU32, Ordering};

use http::Method;
use lynx_http::Cookies;

use super::*;

const EN: &str = r#"
updated = "Updated"
greeting = "Hello, :name"
time = "At 12:30 :name"
[cart]
"=0" = "Your cart is empty"
one = ":count item in your cart"
other = ":count items in your cart"
[billing]
paid = "Paid"
"#;

const BN: &str = r#"
updated = "হালনাগাদ"
greeting = "নমস্কার, :name"
"#;

const PT_BR: &str = r#"updated = "Atualizado""#;

const RU: &str = r#"
[files]
one = ":count файл"
few = ":count файла"
many = ":count файлов"
other = ":count файла"
"#;

fn translator(files: &[(&str, &str)], extra: &[(&str, &str)]) -> Translator {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let folder = std::env::temp_dir().join(format!(
        "lynx-i18n-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&folder);
    std::fs::create_dir_all(&folder).unwrap();
    for (name, text) in files {
        std::fs::write(folder.join(format!("{name}.toml")), text).unwrap();
    }
    let mut config = Config::default();
    for (name, value) in extra {
        config.set(name, *value);
    }
    let result = Translator::new(&config, Some(&folder), &[]);
    let _ = std::fs::remove_dir_all(&folder);
    result.unwrap()
}

fn all() -> Translator {
    translator(&[("en", EN), ("bn", BN), ("pt-BR", PT_BR), ("ru", RU)], &[])
}

#[test]
fn the_files_are_the_list_of_languages() {
    let t = all();
    assert_eq!(t.available(), ["bn", "en", "pt-BR", "ru"]);
    assert_eq!(t.default_locale(), "en");
    assert_eq!(t.count("en"), 5);
}

#[test]
fn text_has_its_placeholders_filled_and_a_missing_one_left_alone() {
    let t = all();
    assert_eq!(t.get("en", "greeting", &[("name", "Ada")]), "Hello, Ada");
    assert_eq!(t.get("en", "greeting", &[]), "Hello, :name");
    assert_eq!(t.get("bn", "greeting", &[("name", "আদা")]), "নমস্কার, আদা");
    // A colon that is not a placeholder, and a value that looks like one.
    assert_eq!(t.get("en", "time", &[("name", ":name")]), "At 12:30 :name");
    assert_eq!(t.get("en", "billing.paid", &[]), "Paid");
}

#[test]
fn a_key_that_is_missing_is_shown_and_a_language_falls_back() {
    let t = all();
    assert_eq!(t.get("en", "no.such.key", &[]), "no.such.key");
    // Bengali has no billing.paid: the default's is used.
    assert_eq!(t.get("bn", "billing.paid", &[]), "Paid");
    // pt-BR has it, pt does not exist, and a region falls back to its language.
    assert_eq!(t.get("pt-BR", "updated", &[]), "Atualizado");
    assert_eq!(t.get("bn-BD", "updated", &[]), "হালনাগাদ");
    assert!(t.has("bn", "billing.paid"));
    assert!(!t.has("bn", "nothing"));
}

#[test]
fn a_count_chooses_the_form_by_the_rules_of_the_language() {
    let t = all();
    let cart = |n: &str| t.get("en", "cart", &[("count", n)]);
    assert_eq!(cart("0"), "Your cart is empty");
    assert_eq!(cart("1"), "1 item in your cart");
    assert_eq!(cart("5"), "5 items in your cart");
    // No count at all, or one that is not a whole number, is `other`.
    assert_eq!(t.get("en", "cart", &[]), ":count items in your cart");
    assert_eq!(t.get("en", "cart", &[("count", "1.5")]), "1.5 items in your cart");
    let files = |n: &str| t.get("ru", "files", &[("count", n)]);
    assert_eq!(files("1"), "1 файл");
    assert_eq!(files("3"), "3 файла");
    assert_eq!(files("11"), "11 файлов");
    assert_eq!(files("21"), "21 файл");
}

#[test]
fn a_message_found_in_the_fallback_is_pluralised_by_its_own_language() {
    // Russian has no "cart": English's is used, and with English's rules.
    let t = all();
    assert_eq!(t.get("ru", "cart", &[("count", "2")]), "2 items in your cart");
}

#[test]
fn the_cookie_comes_first_then_the_country_then_the_browser() {
    let t = translator(
        &[("en", EN), ("bn", BN), ("pt-BR", PT_BR)],
        &[("localization.countries.BD", "bn"), ("localization.countries.fr", "fr")],
    );
    let ask = |cookie, country, accept| t.negotiate(cookie, country, accept).to_owned();
    assert_eq!(ask(Some("pt-BR"), Some("BD"), Some("bn")), "pt-BR");
    assert_eq!(ask(None, Some("bd"), Some("pt-BR")), "bn");
    assert_eq!(ask(None, None, Some("fr, pt-BR;q=0.8, en;q=0.5")), "pt-BR");
    assert_eq!(ask(None, None, Some("en;q=0.5, bn;q=0.9")), "bn");
    // A region falls back to its language; a tag with no file, and rubbish, are skipped.
    assert_eq!(ask(Some("bn-BD"), None, None), "bn");
    assert_eq!(ask(Some("../../config"), Some("FR"), Some("de, *;q=0.1")), "en");
    assert_eq!(ask(Some("EN"), None, None), "en");
    assert_eq!(ask(None, None, Some("bn;q=0, en;q=0")), "en");
    let long = "bn,".repeat(2000);
    assert_eq!(ask(None, None, Some(&long)), "en");
    assert_eq!(ask(None, None, None), "en");
}

#[test]
fn a_request_is_given_a_language_and_the_country_header_is_trusted_only_from_a_proxy() {
    let t = translator(
        &[("en", EN), ("bn", BN)],
        &[
            ("localization.country_header", "CF-IPCountry"),
            ("localization.countries.BD", "bn"),
        ],
    );
    let proxies = TrustedProxies::parse(&["10.0.0.0/8".to_owned()]).unwrap();
    let make = |peer: &str, cookie: Option<&str>| {
        let mut request = Request::new(Method::GET, "/").unwrap();
        request.peer = Some(peer.parse().unwrap());
        request.headers.insert("cf-ipcountry", "BD".parse().unwrap());
        if let Some(cookie) = cookie {
            request.headers.insert(http::header::COOKIE, cookie.parse().unwrap());
            request.ctx.insert(Cookies::parse(&request.headers));
        }
        request
    };
    let from_proxy = make("10.1.2.3", None);
    t.choose(&from_proxy, &proxies);
    assert_eq!(t.locale_of(&from_proxy.ctx), "bn");
    // From anybody else the header is whatever the client wrote.
    let from_client = make("203.0.113.9", None);
    t.choose(&from_client, &proxies);
    assert_eq!(t.locale_of(&from_client.ctx), "en");
    let chosen = make("203.0.113.9", Some("language=bn"));
    t.choose(&chosen, &proxies);
    assert_eq!(t.locale_of(&chosen.ctx), "bn");
    // Something that never chose has the default.
    assert_eq!(t.locale_of(&RequestContext::new()), "en");
}

#[test]
fn a_response_made_in_the_visitors_language_says_what_it_depends_on() {
    let t = translator(
        &[("en", EN), ("bn", BN)],
        &[("localization.country_header", "CF-IPCountry")],
    );
    let ctx = RequestContext::new();
    let untouched = t.vary(&ctx, Response::text("x"));
    assert!(untouched.headers.get(header::VARY).is_none());
    t.get_for(&ctx, "updated", &[]);
    let mut response = Response::text("x");
    response
        .headers
        .insert(header::VARY, "Accept-Encoding, cookie".parse().unwrap());
    let response = t.vary(&ctx, response);
    let vary: Vec<_> = response
        .headers
        .get_all(header::VARY)
        .iter()
        .map(|v| v.to_str().unwrap())
        .collect();
    assert_eq!(vary, ["Accept-Encoding, cookie", "accept-language, cf-ipcountry"]);
    // One language: nothing to depend on.
    let only = translator(&[("en", EN)], &[]);
    let ctx = RequestContext::new();
    only.get_for(&ctx, "updated", &[]);
    assert!(only.vary(&ctx, Response::text("x")).headers.get(header::VARY).is_none());
}

#[test]
fn a_visitor_can_choose_only_a_language_there_is() {
    let t = all();
    let cookie = t.remember("PT-br").unwrap();
    assert_eq!((cookie.name.as_str(), cookie.value.as_str()), ("language", "pt-BR"));
    for bad in ["de", "../x", "", "en; Path=/"] {
        assert!(t.remember(bad).is_err(), "{bad:?}");
    }
}

#[test]
fn a_module_has_its_own_keys_and_the_application_may_change_them() {
    let mut config = Config::default();
    config.set("localization.locale", "en");
    let folder = std::env::temp_dir().join(format!("lynx-i18n-module-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&folder);
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(folder.join("en.toml"), "[Notes]\ntitle = \"Our notes\"\n").unwrap();
    let modules = [
        ("Notes", "en", "title = \"Notes\"\nempty = \"Nothing\""),
        ("Notes", "bn", "title = \"নোট\""),
    ];
    let t = Translator::new(&config, Some(&folder), &modules).unwrap();
    let _ = std::fs::remove_dir_all(&folder);
    assert_eq!(t.get("en", "Notes.empty", &[]), "Nothing");
    assert_eq!(t.get("en", "Notes.title", &[]), "Our notes");
    assert_eq!(t.get("bn", "Notes.title", &[]), "নোট");
    // Another module's name is another set of keys.
    assert_eq!(t.get("en", "title", &[]), "title");
}

#[test]
fn what_cannot_be_read_stops_the_boot() {
    let config = Config::default();
    let one = |name: &str, text: &str| {
        let folder = std::env::temp_dir().join(format!("lynx-i18n-bad-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&folder);
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join(format!("{name}.toml")), text).unwrap();
        let result = Translator::new(&config, Some(&folder), &[]);
        let _ = std::fs::remove_dir_all(&folder);
        result.err().map(|e| e.to_string())
    };
    assert!(one("en", "a = ").unwrap().contains("not valid TOML"));
    assert!(one("en", "a = 3").unwrap().contains("not text"));
    assert!(one("en", "[a]\none = \"x\"").unwrap().contains("other"));
    assert!(one("en", "\"a.b\" = \"x\"").unwrap().contains("dot"));
    assert!(one("pt_BR", "a = \"x\"").unwrap().contains("language tag"));
    assert!(one("EN", "a = \"x\"").unwrap().contains("language tag"));
    assert!(one("en", "a = \"x\"").is_none());

    let mut bad = Config::default();
    bad.set("localization.locale", "de");
    assert!(Translator::new(&bad, None, &[("Notes", "en", "a = \"x\"")]).is_err());
    let mut bad = Config::default();
    bad.set("localization.countries.BDX", "bn");
    assert!(Translator::new(&bad, None, &[]).is_err());
    let mut bad = Config::default();
    bad.set("localization.cookie", "a b");
    assert!(Translator::new(&bad, None, &[]).is_err());
}

#[test]
fn a_language_is_compared_with_the_default() {
    let t = translator(
        &[("en", "a = \"x :n\"\nb = \"y\""), ("bn", "a = \"x\"\nc = \"z\"")],
        &[],
    );
    let found = t.compare();
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].missing, ["b"]);
    assert_eq!(found[0].extra, ["c"]);
    assert_eq!(found[0].placeholders, ["a"]);
}

#[test]
fn language_tags_are_written_one_way() {
    for (given, canonical_form) in [
        ("en", "en"),
        ("EN", "en"),
        ("pt-br", "pt-BR"),
        ("zh-hant", "zh-Hant"),
        ("es-419", "es-419"),
    ] {
        assert_eq!(canonical(given).as_deref(), Some(canonical_form), "{given}");
    }
    for bad in ["", "e", "english", "pt_BR", "pt-", "../..", "en-é", "en-x"] {
        assert_eq!(canonical(bad), None, "{bad:?}");
    }
}
