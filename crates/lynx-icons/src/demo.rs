//! A page to search the icons and copy how to draw one, served at `icons.demo`
//! when that is set.

use std::sync::Arc;

use http::{HeaderValue, header};
use lynx_core::Result;
use lynx_http::{Request, Response};
use lynx_routing::Urls;
use lynx_template::Views;
use serde_json::json;

use crate::{Icons, title};

/// The page's template, which the engine serves as `@Engine/icons-demo`.
pub const DEMO_TEMPLATE: &str = include_str!("../templates/icons-demo.html");

const PAGE_SIZE: usize = 36;
const PACKS: &[(&str, &str)] = &[("ui", "Interface"), ("brand", "Brands"), ("flag", "Flags")];
const VARIANTS: &[(&str, &str)] = &[
    ("outline", "Outline"),
    ("filled", "Filled"),
    ("logo", "Logo"),
    ("4x3", "Rectangular"),
    ("4x2", "Wide (4×2)"),
    ("1x1", "Square"),
];
const WEIGHTS: &[(&str, &str)] = &[("normal", "Normal"), ("thin", "Thin"), ("bold", "Bold")];

pub async fn demo(request: Request, icons: Arc<Icons>, views: Arc<Views>, urls: Arc<Urls>) -> Result<Response> {
    let catalog = icons.catalog();
    let mut packs: Vec<(String, String)> = PACKS.iter().map(|(p, l)| ((*p).to_owned(), (*l).to_owned())).collect();
    for (pack, _) in &catalog {
        if !packs.iter().any(|(p, _)| p == pack) {
            packs.push((pack.clone(), title(pack)));
        }
    }
    let asked = |name: &str| request.query_value(name).unwrap_or_default();
    let query: String = asked("q")
        .trim()
        .chars()
        .take(100)
        .collect::<String>()
        .trim()
        .to_owned();
    let pack = Some(asked("pack"))
        .filter(|p| packs.iter().any(|(k, _)| k == p))
        .unwrap_or_default();
    let variant = Some(asked("variant"))
        .filter(|v| VARIANTS.iter().any(|(k, _)| k == v))
        .unwrap_or_default();
    let weight = Some(asked("weight"))
        .filter(|w| WEIGHTS.iter().any(|(k, _)| k == w))
        .unwrap_or_else(|| "normal".to_owned());
    let words: Vec<String> = query.to_lowercase().split_whitespace().map(str::to_owned).collect();

    let mut matches = Vec::new();
    for (name, entries) in &catalog {
        if !pack.is_empty() && *name != pack {
            continue;
        }
        for entry in entries {
            let text = format!(
                "{} {} {} {}",
                entry.name,
                entry.title,
                entry.category,
                entry.keywords.join(" ")
            )
            .to_lowercase();
            if !words.iter().all(|word| text.contains(word.as_str())) {
                continue;
            }
            for style in &entry.variants {
                if variant.is_empty() || *style == variant {
                    matches.push((entry, style));
                }
            }
        }
    }

    let count = matches.len();
    let pages = count.div_ceil(PAGE_SIZE).max(1);
    let page = asked("page").parse::<usize>().unwrap_or(1).clamp(1, pages);
    let offset = (page - 1) * PAGE_SIZE;
    let results: Vec<_> = matches
        .iter()
        .skip(offset)
        .take(PAGE_SIZE)
        .map(|(entry, style)| {
            let mut preview = json!({ "size": 36, "variant": style });
            let (mut template, mut rust) = (String::new(), String::new());
            if *style == "outline" && weight != "normal" {
                preview["weight"] = json!(weight);
                template = format!(", weight='{weight}'");
                rust = format!(".weight(\"{weight}\")");
            }
            let label = VARIANTS
                .iter()
                .find(|(k, _)| k == style)
                .map_or(style.as_str(), |(_, l)| l);
            json!({
                "name": entry.name,
                "title": entry.title,
                "category": entry.category,
                "preview": preview,
                "style": label,
                "template": format!("{{{{ icon('{}', variant='{style}', size=24{template}) }}}}", entry.name),
                "rust": format!(
                    "icons.render(\"{}\", &IconOptions::new().variant(\"{style}\").size(24){rust})?",
                    entry.name
                ),
            })
        })
        .collect();

    let path = urls.to("icons.demo", &[])?;
    let link = |number: usize| {
        let query = [
            ("q", query.as_str()),
            ("pack", pack.as_str()),
            ("variant", variant.as_str()),
            ("weight", weight.as_str()),
            ("page", &number.to_string()),
        ]
        .iter()
        .fold(form_urlencoded::Serializer::new(String::new()), |mut s, (k, v)| {
            s.append_pair(k, v);
            s
        })
        .finish();
        format!("{path}?{query}")
    };
    let data = json!({
        "home": urls.path("/"),
        "path": path,
        "packs": packs,
        "variants": VARIANTS,
        "weights": WEIGHTS,
        "filters": { "q": query, "pack": pack, "variant": variant, "weight": weight },
        "results": results,
        "count": count,
        "page": page,
        "pages": pages,
        "first": offset + 1,
        "last": (offset + PAGE_SIZE).min(count),
        "previous": (page > 1).then(|| link(page - 1)),
        "next": (page < pages).then(|| link(page + 1)),
    });
    let html = views.render(&request.ctx, "@Engine/icons-demo", data).await?;
    Ok(Response::html(html).with_header(header::CACHE_CONTROL, HeaderValue::from_static("no-store")))
}
