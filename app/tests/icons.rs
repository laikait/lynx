//! Icons, part of the engine: drawn from Rust and from templates, registered and
//! aliased by modules, and browsed on the demo page when it is on.

use lynx::{
    Booted, Config, Embedded, Engine, IconOptions, Icons, Method, ModuleContext, Request, RequestContext, Views, header,
};
use serde_json::{Value, json};

const PAID: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24"><defs><clipPath id="c"><rect width="24" height="24"/></clipPath></defs><path d="M4 4h16v16H4z" clip-path="url(#c)"/></svg>"##;

fn probe(m: &mut ModuleContext) {
    m.embedded(Embedded {
        templates: vec![(
            "page",
            "{{ icon('search', size=20) }}|{{ icon('search', {'size': 20, 'label': 'Find <it>'}) }}|{{ icon_styles() }}|{{ icon_sprite('s', ['search', {'name': 'heart', 'variant': 'filled'}]) }}",
        )],
        ..Embedded::default()
    });
}

fn boot(settings: &[(&str, Value)]) -> Booted {
    let mut config = Config::default();
    config.set("database.connections.default.url", "sqlite::memory:");
    for (key, value) in settings {
        config.set(key, value.clone());
    }
    Engine::new(config, "no-such-directory")
        .module("Probe", probe)
        .boot()
        .unwrap()
}

// An attribute of the outer `<svg>`.
fn attribute<'a>(svg: &'a str, name: &str) -> Option<&'a str> {
    inner(&svg[..svg.find('>')?], name)
}

// An attribute of the first element that has it.
fn inner<'a>(svg: &'a str, name: &str) -> Option<&'a str> {
    let start = svg.find(&format!(" {name}=\""))? + name.len() + 3;
    Some(&svg[start..start + svg[start..].find('"')?])
}

#[test]
fn an_icon_is_drawn_as_asked() {
    let booted = boot(&[]);
    let icons = booted.services.get::<Icons>().unwrap();

    let svg = icons.render("search", &IconOptions::new()).unwrap();
    assert!(svg.starts_with("<svg xmlns=\"http://www.w3.org/2000/svg\""), "{svg}");
    assert_eq!(
        (attribute(&svg, "width"), attribute(&svg, "height")),
        (Some("24"), Some("24"))
    );
    assert_eq!(attribute(&svg, "class"), Some("lynx-icon"));
    assert_eq!(attribute(&svg, "aria-hidden"), Some("true"));
    assert_eq!(attribute(&svg, "stroke-width"), Some("2"));
    assert_eq!(icons.render("ui:search", &IconOptions::new()).unwrap(), svg);

    let svg = icons
        .render(
            "search",
            &IconOptions::new()
                .size(40)
                .weight("thin")
                .class("big")
                .label("Find <it>")
                .color("#0a0"),
        )
        .unwrap();
    assert_eq!(attribute(&svg, "width"), Some("40"));
    assert_eq!(attribute(&svg, "stroke-width"), Some("1"));
    assert_eq!(attribute(&svg, "class"), Some("lynx-icon big"));
    assert_eq!(attribute(&svg, "role"), Some("img"));
    assert_eq!(attribute(&svg, "aria-label"), Some("Find &lt;it&gt;"));
    assert_eq!(attribute(&svg, "color"), Some("#0a0"));
    assert_eq!(attribute(&svg, "aria-hidden"), None);
    // An exact stroke wins over a weight, and a filled icon has none to change.
    let svg = icons
        .render("search", &IconOptions::new().weight("bold").stroke_width(1.5))
        .unwrap();
    assert_eq!(attribute(&svg, "stroke-width"), Some("1.5"));
    let svg = icons
        .render("heart", &IconOptions::new().variant("filled").weight("bold"))
        .unwrap();
    assert_eq!(attribute(&svg, "stroke-width"), None);
    assert_eq!(attribute(&svg, "fill"), Some("currentColor"));

    for wrong in [
        IconOptions::new().size(0),
        IconOptions::new().size(513),
        IconOptions::new().variant("logo"),
        IconOptions::new().color("red;background:url(x)"),
        IconOptions::new().color("brand"),
        IconOptions::new().weight("heavy"),
        IconOptions::new().stroke_width(9.0),
        IconOptions::new().badge("star"),
        IconOptions::new().badge("dot").badge_position("middle"),
        IconOptions::new().flip("ltr"),
        IconOptions::new().sprite("Not A Name"),
    ] {
        assert!(icons.render("search", &wrong).is_err(), "{wrong:?}");
    }
    for name in ["no-such-icon", "Search", "../search", "brand:github", ":search", "x:"] {
        assert!(icons.render(name, &IconOptions::new()).is_err(), "{name}");
        assert!(!icons.has(name, None), "{name}");
    }
    assert!(icons.has("heart", Some("filled")) && !icons.has("search", Some("1x1")));
}

#[test]
fn flags_keep_their_colours_and_ids_of_their_own() {
    let booted = boot(&[]);
    let icons = booted.services.get::<Icons>().unwrap();

    let flag = icons.render("flag:bd", &IconOptions::new()).unwrap();
    assert_eq!(
        (attribute(&flag, "width"), attribute(&flag, "height")),
        (Some("24"), Some("18"))
    );
    assert_eq!(attribute(&flag, "fill"), None);
    let square = icons.render("flag:bd", &IconOptions::new().variant("1x1")).unwrap();
    assert_eq!(attribute(&square, "height"), Some("24"));
    let wide = icons
        .render("flag:bd", &IconOptions::new().variant("4x2").size(33))
        .unwrap();
    assert_eq!(
        (attribute(&wide, "width"), attribute(&wide, "height")),
        (Some("33"), Some("16.5"))
    );
    assert_eq!(attribute(&wide, "preserveAspectRatio"), Some("xMidYMid meet"));

    // Bosnia's flag clips by id: each drawing has ids no other one has.
    let first = icons.render("flag:ba", &IconOptions::new()).unwrap();
    let second = icons.render("flag:ba", &IconOptions::new()).unwrap();
    assert!(!first.contains("__LPHP_ICON_ID__") && first.contains("lynx-icon-"));
    assert_ne!(inner(&first, "id"), inner(&second, "id"));
}

#[test]
fn badges_mirrors_and_sprites() {
    let booted = boot(&[]);
    let icons = booted.services.get::<Icons>().unwrap();

    let badged = icons.render("user", &IconOptions::new().badge("check")).unwrap();
    assert!(
        badged.contains(r#"<svg class="lynx-icon-badge" aria-hidden="true" viewBox="0 0 24 24" x="12" y="12" width="12" height="12">"#),
        "{badged}"
    );
    let corner = icons
        .render("user", &IconOptions::new().badge("dot").badge_position("top-left"))
        .unwrap();
    assert!(corner.contains(r#"x="0" y="0""#));
    let mirrored = icons.render("arrow-right", &IconOptions::new().flip("rtl")).unwrap();
    assert!(mirrored.contains("<g class=\"lynx-icon-mirror\">"));

    let sprite = icons
        .sprite(
            "orders",
            &[("search", None), ("heart", Some("filled")), ("search", None)],
        )
        .unwrap();
    assert_eq!(sprite.matches("<symbol").count(), 2);
    assert!(sprite.contains("class=\"lynx-icon-sprite\""));
    let drawn = icons
        .render("search", &IconOptions::new().sprite("orders").weight("bold"))
        .unwrap();
    let href = inner(&drawn, "href").unwrap();
    assert!(sprite.contains(&format!("<symbol id=\"{}\"", &href[1..])), "{drawn}");
    assert_eq!(attribute(&drawn, "stroke-width"), Some("3"));
    assert_eq!(icons.sprite("empty", &[]).unwrap(), "");
    assert!(icons.sprite("orders", &[("no-such-icon", None)]).is_err());
}

#[test]
fn modules_register_icons_aliases_and_defaults() {
    let booted = boot(&[]);
    let icons = booted.services.get::<Icons>().unwrap();

    icons.register("billing:invoice-paid", PAID, "outline").unwrap();
    let paid = icons.render("billing:invoice-paid", &IconOptions::new()).unwrap();
    assert!(paid.contains("clip-path=\"url(#lynx-icon-"), "{paid}");
    assert!(icons.register("billing:invoice-paid", PAID, "outline").is_err());
    icons.register("billing:invoice-paid", PAID, "filled").unwrap();
    for (name, variant) in [
        ("invoice", "outline"),
        ("ui:invoice", "outline"),
        ("flag:xx", "outline"),
        ("billing:other", "logo"),
    ] {
        assert!(icons.register(name, PAID, variant).is_err(), "{name}");
    }
    let script = r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24"><script>alert(1)</script></svg>"#;
    assert!(icons.register("billing:bad", script, "outline").is_err());
    assert!(!icons.has("billing:bad", None));

    // An alias may come before its target, and never leads back to itself.
    icons.alias("action:archive", "billing:archive").unwrap();
    assert!(!icons.has("action:archive", None));
    icons.register("billing:archive", PAID, "outline").unwrap();
    assert!(icons.has("action:archive", None));
    icons.alias("action:save", "device-floppy").unwrap();
    icons.alias("action:keep", "action:save").unwrap();
    assert_eq!(
        icons.render("action:keep", &IconOptions::new()).unwrap(),
        icons.render("device-floppy", &IconOptions::new()).unwrap()
    );
    assert!(icons.alias("action:loop", "action:loop").is_err());
    icons.alias("action:one", "action:two").unwrap();
    assert!(icons.alias("action:two", "action:one").is_err());
    assert!(icons.alias("action:save", "search").is_err());
    assert!(icons.alias("billing:invoice-paid", "search").is_err());
    assert!(icons.alias("save", "search").is_err());

    let catalog = icons.catalog();
    let pack = |name: &str| catalog.iter().find(|(p, _)| p == name).map(|(_, e)| e).unwrap();
    let paid = pack("billing")
        .iter()
        .find(|e| e.name == "billing:invoice-paid")
        .unwrap();
    assert_eq!(
        (paid.title.as_str(), paid.variants.clone()),
        ("Invoice Paid", vec!["outline".to_owned(), "filled".to_owned()])
    );
    let save = pack("action").iter().find(|e| e.name == "action:save").unwrap();
    assert_eq!(save.keywords[0], "device-floppy");
    assert!(pack("ui").len() > 5000 && pack("brand").is_empty());

    // Defaults are told the name asked for; an option the caller set can win.
    icons.defaults(|name, options| {
        if name == "search" && options.size.is_none() {
            options.size = Some(20);
        }
    });
    let svg = icons.render("search", &IconOptions::new()).unwrap();
    assert_eq!(attribute(&svg, "width"), Some("20"));
    let svg = icons.render("search", &IconOptions::new().size(30)).unwrap();
    assert_eq!(attribute(&svg, "width"), Some("30"));
}

#[tokio::test]
async fn templates_draw_icons() {
    let booted = boot(&[]);
    let views = booted.services.get::<Views>().unwrap();
    let page = views
        .render(&RequestContext::new(), "@Probe/page", json!({}))
        .await
        .unwrap();
    let parts: Vec<&str> = page.split('|').collect();
    assert_eq!(attribute(parts[0], "width"), Some("20"));
    assert_eq!(attribute(parts[1], "aria-label"), Some("Find &lt;it&gt;"));
    assert!(
        parts[2].starts_with("<link rel=\"stylesheet\" href=\"/assets/module/Engine/icons.css"),
        "{}",
        parts[2]
    );
    assert_eq!(parts[3].matches("<symbol").count(), 2);

    let icons = booted.services.get::<lynx::Icons>().unwrap();
    assert!(icons.render("search", &IconOptions::new()).is_ok());
}

#[tokio::test]
async fn the_demo_page_is_there_only_when_asked_for() {
    let booted = boot(&[]);
    let response = booted
        .http
        .handle(Request::new(Method::GET, "/icons-demo").unwrap())
        .await;
    assert_eq!(response.status, 404);

    let booted = boot(&[("icons.demo", json!("/icons-demo"))]);
    let response = booted
        .http
        .handle(Request::new(Method::GET, "/icons-demo?q=bangladesh&variant=1x1").unwrap())
        .await;
    assert_eq!(response.status, 200);
    assert_eq!(response.headers[header::CACHE_CONTROL], "no-store");
    let page = String::from_utf8(response.body.to_vec()).unwrap();
    assert!(page.contains("Showing 1–1 of 1 icons"), "{page}");
    assert!(page.contains("<code>flag:bd</code>"));
    assert!(
        page.contains("icon(&#x27;flag:bd&#x27;, variant=&#x27;1x1&#x27;, size=24)"),
        "{page}"
    );

    let response = booted
        .http
        .handle(Request::new(Method::GET, "/icons-demo?page=2").unwrap())
        .await;
    let page = String::from_utf8(response.body.to_vec()).unwrap();
    assert!(page.contains("Page 2 of") && page.contains("rel=\"prev\""), "{page}");
    for asset in ["icons.css", "icons-demo.css", "icons-demo.js"] {
        let path = format!("/assets/module/Engine/{asset}");
        let response = booted.http.handle(Request::new(Method::GET, &path).unwrap()).await;
        assert_eq!(response.status, 200, "{asset}");
    }

    for wrong in ["icons-demo", "/icons-demo/", "/{x}"] {
        let mut config = Config::default();
        config.set("database.connections.default.url", "sqlite::memory:");
        config.set("icons.demo", wrong);
        assert!(Engine::new(config, "no-such-directory").boot().is_err(), "{wrong}");
    }
}
