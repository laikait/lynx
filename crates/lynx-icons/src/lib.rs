//! SVG icons, inline: Tabler's interface icons, the flags of countries and
//! territories, and icons that modules register. Part of the engine: templates
//! have `icon()`, `icon_sprite()` and `icon_styles()`, and a service takes
//! `Arc<Icons>`. Icons take the colour of the text around them; flags keep their
//! own.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::RwLock;
use std::sync::atomic::{AtomicU64, Ordering};

use lynx_core::{Error, Result};
use serde::Deserialize;
use sha2::{Digest, Sha256};

mod catalog;
mod demo;
mod svg;

pub use catalog::{BUNDLED, Entry};
pub use demo::{DEMO_TEMPLATE, demo};

use catalog::{Catalog, VARIANTS, WIDE_FLAG, is_slug, variants};
use svg::{Artwork, ID_PREFIX, attributes_markup, escape, is_color, namespaced};

/// The engine's own files: the stylesheet `icon_styles()` links to, and the
/// demo page's.
pub const ASSETS: &[(&str, &[u8])] = &[
    ("icons.css", include_bytes!("../assets/icons.css")),
    ("icons-demo.css", include_bytes!("../assets/icons-demo.css")),
    ("icons-demo.js", include_bytes!("../assets/icons-demo.js")),
];

const BADGES: &[(&str, &str, &str)] = &[
    ("check", "#167047", r#"<path d="m7.5 12 3 3 6-6"/>"#),
    ("warning", "#92400e", r#"<path d="M12 7.4v5.1m0 3.9h.01"/>"#),
    (
        "lock",
        "#334155",
        r#"<rect x="8" y="11" width="8" height="6.3" rx="1.3"/><path d="M9.5 11V9a2.5 2.5 0 1 1 5 0v2"/>"#,
    ),
    ("dot", "#2563eb", ""),
];
const POSITIONS: &[&str] = &["top-left", "top-right", "bottom-left", "bottom-right"];
const LONGEST_ALIAS_CHAIN: usize = 64;

/// How one icon is drawn. Every field may be left out.
#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IconOptions {
    /// One of the icon's styles: `outline` (the default) or `filled`; for a flag
    /// `4x3` (the default), `4x2` (wide) or `1x1`.
    pub variant: Option<String>,
    /// The longest side in pixels, from 1 to 512; 24 by default.
    pub size: Option<i64>,
    /// CSS classes added to the `<svg>`.
    pub class: Option<String>,
    /// A named or hexadecimal colour for artwork drawn in `currentColor`.
    pub color: Option<String>,
    /// `thin`, `normal` or `bold`: an outline's stroke.
    pub weight: Option<String>,
    /// An outline's exact stroke width, from 0 to 8; over `weight`.
    pub stroke_width: Option<f64>,
    /// A corner marker: `check`, `warning`, `lock` or `dot`.
    pub badge: Option<String>,
    /// `top-left`, `top-right`, `bottom-left` or `bottom-right` (the default).
    pub badge_position: Option<String>,
    /// `rtl` mirrors the artwork inside an element with `dir="rtl"`.
    pub flip: Option<String>,
    /// A sprite of this page, from `icon_sprite()`, to draw from.
    pub sprite: Option<String>,
    /// The accessible name of an icon that stands alone. Without one the icon is
    /// hidden from assistive technology.
    pub label: Option<String>,
}

impl IconOptions {
    pub fn new() -> Self {
        Self::default()
    }

    /// From a template's or a request's values. Unknown keys are refused.
    pub fn from_json(values: serde_json::Map<String, serde_json::Value>) -> Result<Self> {
        serde_json::from_value(serde_json::Value::Object(values))
            .map_err(|e| Error::internal(format!("icon options: {e}")))
    }

    pub fn variant(mut self, variant: &str) -> Self {
        self.variant = Some(variant.to_owned());
        self
    }

    pub fn size(mut self, size: i64) -> Self {
        self.size = Some(size);
        self
    }

    pub fn class(mut self, class: &str) -> Self {
        self.class = Some(class.to_owned());
        self
    }

    pub fn color(mut self, color: &str) -> Self {
        self.color = Some(color.to_owned());
        self
    }

    pub fn weight(mut self, weight: &str) -> Self {
        self.weight = Some(weight.to_owned());
        self
    }

    pub fn stroke_width(mut self, width: f64) -> Self {
        self.stroke_width = Some(width);
        self
    }

    pub fn badge(mut self, badge: &str) -> Self {
        self.badge = Some(badge.to_owned());
        self
    }

    pub fn badge_position(mut self, position: &str) -> Self {
        self.badge_position = Some(position.to_owned());
        self
    }

    pub fn flip(mut self, flip: &str) -> Self {
        self.flip = Some(flip.to_owned());
        self
    }

    pub fn sprite(mut self, sprite: &str) -> Self {
        self.sprite = Some(sprite.to_owned());
        self
    }

    pub fn label(mut self, label: &str) -> Self {
        self.label = Some(label.to_owned());
        self
    }
}

type Defaults = Box<dyn Fn(&str, &mut IconOptions) + Send + Sync>;

// A pack and a name in it: `("ui", "search")`, `("flag", "bd")`.
type Parts = (String, String);

/// Every icon this application has. Modules register theirs, and aliases, when
/// they boot: `services.get::<Icons>()?.register("billing:invoice-paid", svg, "outline")`.
pub struct Icons {
    catalog: Catalog,
    custom: RwLock<BTreeMap<String, Vec<(String, Artwork)>>>,
    aliases: RwLock<BTreeMap<String, Parts>>,
    defaults: RwLock<Vec<Defaults>>,
    // Each render with ids of its own takes a prefix no other render has.
    scope: String,
    sequence: AtomicU64,
}

impl Icons {
    pub fn new() -> Result<Self> {
        let mut bytes = [0u8; 8];
        getrandom::fill(&mut bytes).map_err(Error::internal)?;
        Ok(Self {
            catalog: Catalog::default(),
            custom: RwLock::default(),
            aliases: RwLock::default(),
            defaults: RwLock::default(),
            scope: hex(&bytes),
            sequence: AtomicU64::new(0),
        })
    }

    /// Adds a module's own icon, such as `billing:invoice-paid`, in the variant
    /// `outline` or `filled`. The SVG must be static artwork: see the docs.
    pub fn register(&self, name: &str, svg: &str, variant: &str) -> Result<()> {
        let parts = split(name).filter(|(pack, _)| variants(pack).is_none());
        if parts.is_none() || !["outline", "filled"].contains(&variant) {
            return Err(Error::internal(
                "a module's icon has a namespace of its own and an outline or filled variant",
            ));
        }
        let artwork = svg::parse(svg)?;
        let aliases = read(&self.aliases);
        let mut custom = write(&self.custom);
        let taken = custom
            .get(name)
            .is_some_and(|styles| styles.iter().any(|(v, _)| v == variant));
        if aliases.contains_key(name) || taken {
            return Err(Error::internal(format!(
                "{name} already has that variant, or is an alias"
            )));
        }
        custom
            .entry(name.to_owned())
            .or_default()
            .push((variant.to_owned(), artwork));
        Ok(())
    }

    /// Gives an icon, a module's icon or another alias a name of the module's own,
    /// such as `action:save`. The target need not be registered yet.
    pub fn alias(&self, name: &str, target: &str) -> Result<()> {
        let parts = split(name).filter(|(pack, _)| variants(pack).is_none());
        let (Some(parts), Some(destination)) = (parts, split(target)) else {
            return Err(Error::internal(
                "an icon alias has a namespace of its own and names a valid icon",
            ));
        };
        let custom = read(&self.custom);
        let mut aliases = write(&self.aliases);
        if custom.contains_key(name) || aliases.contains_key(name) {
            return Err(Error::internal(format!("{name} is already an icon or an alias")));
        }
        if resolve(&aliases, destination.clone()) == parts {
            return Err(Error::internal("an icon alias cannot lead back to itself"));
        }
        aliases.insert(name.to_owned(), destination);
        Ok(())
    }

    /// Changes the options of every icon drawn, before it is drawn: told the name
    /// asked for, such as `search` or `action:save`. Set only what is unset to let
    /// the caller's options win.
    pub fn defaults(&self, change: impl Fn(&str, &mut IconOptions) + Send + Sync + 'static) {
        write(&self.defaults).push(Box::new(change));
    }

    /// Whether the icon is there in the variant, or its default one. For a name
    /// that comes from data, before drawing it.
    pub fn has(&self, name: &str, variant: Option<&str>) -> bool {
        let Some(parts) = split(name) else { return false };
        let parts = resolve(&read(&self.aliases), parts);
        let variant = variant.unwrap_or_else(|| default_variant(&parts.0));
        self.lookup(&parts, variant).is_some()
    }

    /// The `<svg>` of an icon. An unknown name or variant, or a bad option, is an
    /// error.
    pub fn render(&self, name: &str, options: &IconOptions) -> Result<String> {
        let (parts, variant, mut artwork, options) = self.select(name, options)?;
        let (pack, _) = &parts;
        let size = options.size.unwrap_or(24);
        if !(1..=512).contains(&size) {
            return Err(Error::internal("an icon's size is a whole number from 1 to 512"));
        }
        let [x, y, width, height] = artwork.view_box();
        if pack == "flag" && variant == WIDE_FLAG {
            artwork.set("preserveAspectRatio", "xMidYMid meet");
            artwork.set("width", size.to_string());
            artwork.set("height", number(size as f64 / 2.0));
        } else {
            let longest = width.max(height);
            let side = |length: f64| ((length / longest * size as f64).round() as i64).max(1).to_string();
            artwork.set("width", side(width));
            artwork.set("height", side(height));
        }
        if pack != "flag" && artwork.get("fill").is_none() {
            artwork.set("fill", "currentColor");
        }
        let class = options.class.as_deref().unwrap_or_default();
        artwork.set("class", format!("lynx-icon {class}").trim().to_owned());
        artwork.set("focusable", "false");
        match options.label.as_deref().map(str::trim).filter(|l| !l.is_empty()) {
            None => artwork.set("aria-hidden", "true"),
            Some(_) => {
                artwork.set("role", "img");
                artwork.set("aria-label", options.label.clone().unwrap_or_default());
            }
        }
        if let Some(color) = &options.color {
            // No logo pack is bundled, so no icon has a brand colour.
            if color == "brand" {
                return Err(Error::internal("this icon has no brand colour"));
            }
            if !is_color(color) {
                return Err(Error::internal("an icon's colour is a named or hexadecimal colour"));
            }
            artwork.set("color", color.clone());
        }
        let weight = match options.weight.as_deref().unwrap_or("normal") {
            "thin" => Some(1.0),
            "normal" => None,
            "bold" => Some(3.0),
            _ => return Err(Error::internal("an icon's weight is thin, normal or bold")),
        };
        if let Some(stroke) = options.stroke_width.or(weight)
            && variant == "outline"
        {
            if !stroke.is_finite() || !(0.0..=8.0).contains(&stroke) {
                return Err(Error::internal("an icon's stroke width is from 0 to 8"));
            }
            artwork.set("stroke-width", number(stroke));
        }

        let view_box = artwork.get("viewBox").unwrap_or_default().to_owned();
        let mut body = std::mem::take(&mut artwork.body);
        let mut scope = None;
        if let Some(sprite) = &options.sprite {
            let chosen = sprite_scope(sprite_name(sprite)?, &canonical(&parts), &variant);
            body = reference(&chosen, [x, y, width, height]);
            artwork.remove("id");
            scope = Some(chosen);
        }
        if let Some(flip) = &options.flip {
            if flip != "rtl" {
                return Err(Error::internal("an icon's flip is rtl"));
            }
            body = format!("<g class=\"lynx-icon-mirror\">{body}</g>");
        }
        body.push_str(&badge(
            &view_box,
            options.badge.as_deref(),
            options.badge_position.as_deref().unwrap_or("bottom-right"),
        )?);
        let svg = format!(
            "<svg xmlns=\"http://www.w3.org/2000/svg\"{}>{body}</svg>",
            attributes_markup(&artwork.attributes)
        );
        if !svg.contains(ID_PREFIX) {
            return Ok(svg);
        }
        let scope = scope.unwrap_or_else(|| {
            let number = self.sequence.fetch_add(1, Ordering::Relaxed) + 1;
            format!("{}-{number}", self.scope)
        });
        Ok(namespaced(&svg, &scope))
    }

    /// One hidden `<svg>` of symbols for the icons listed, each a name and
    /// optionally a variant, for `sprite` options of the same page to draw from.
    pub fn sprite(&self, name: &str, icons: &[(&str, Option<&str>)]) -> Result<String> {
        let name = sprite_name(name)?;
        let mut seen = BTreeSet::new();
        let mut symbols = String::new();
        for (icon, variant) in icons {
            let options = IconOptions {
                variant: variant.map(str::to_owned),
                ..IconOptions::default()
            };
            let (parts, variant, artwork, _) = self.select(icon, &options)?;
            let scope = sprite_scope(name, &canonical(&parts), &variant);
            if seen.insert(scope.clone()) {
                symbols.push_str(&symbol(&scope, &artwork));
            }
        }
        if symbols.is_empty() {
            return Ok(String::new());
        }
        Ok(format!(
            "<svg xmlns=\"http://www.w3.org/2000/svg\" class=\"lynx-icon-sprite\" width=\"0\" height=\"0\" aria-hidden=\"true\" focusable=\"false\">{symbols}</svg>"
        ))
    }

    /// What there is, by pack: `ui`, `brand`, `flag`, then each module's.
    pub fn catalog(&self) -> Vec<(String, Vec<Entry>)> {
        let mut packs: Vec<(String, Vec<Entry>)> = VARIANTS
            .iter()
            .map(|(pack, _)| ((*pack).to_owned(), self.catalog.entries(pack).to_vec()))
            .collect();
        let mut add = |pack: &str, entry: Entry| match packs.iter_mut().find(|(p, _)| p == pack) {
            Some((_, entries)) => entries.push(entry),
            None => packs.push((pack.to_owned(), vec![entry])),
        };
        let custom = read(&self.custom);
        for (name, styles) in custom.iter() {
            let (pack, slug) = name.split_once(':').unwrap_or_default();
            add(
                pack,
                Entry {
                    name: name.clone(),
                    title: title(slug),
                    category: pack.to_owned(),
                    variants: styles.iter().map(|(v, _)| v.clone()).collect(),
                    keywords: Vec::new(),
                },
            );
        }
        drop(custom);
        let aliases = read(&self.aliases);
        if !aliases.is_empty() {
            let mut known: BTreeMap<String, Entry> = BTreeMap::new();
            for (_, entries) in &packs {
                for entry in entries {
                    known.insert(entry.name.clone(), entry.clone());
                }
            }
            for (name, target) in aliases.iter() {
                let Some(entry) = known.get(&canonical(&resolve(&aliases, target.clone()))) else {
                    continue;
                };
                let (pack, slug) = name.split_once(':').unwrap_or_default();
                let mut keywords = vec![entry.name.clone()];
                keywords.extend(entry.keywords.iter().cloned());
                let alias = Entry {
                    name: name.clone(),
                    title: title(slug),
                    category: pack.to_owned(),
                    variants: entry.variants.clone(),
                    keywords,
                };
                match packs.iter_mut().find(|(p, _)| p == pack) {
                    Some((_, entries)) => entries.push(alias),
                    None => packs.push((pack.to_owned(), vec![alias])),
                }
            }
        }
        packs
    }

    fn select(&self, name: &str, options: &IconOptions) -> Result<(Parts, String, Artwork, IconOptions)> {
        let requested = split(name).ok_or_else(|| Error::internal(format!("\"{name}\" is not an icon name")))?;
        let asked = canonical(&requested);
        let mut options = options.clone();
        for change in read(&self.defaults).iter() {
            change(&asked, &mut options);
        }
        let parts = resolve(&read(&self.aliases), requested);
        let variant = options
            .variant
            .clone()
            .unwrap_or_else(|| default_variant(&parts.0).to_owned());
        let artwork = self
            .lookup(&parts, &variant)
            .ok_or_else(|| Error::internal(format!("there is no icon {asked} in the variant {variant}")))?;
        Ok((parts, variant, artwork, options))
    }

    fn lookup(&self, (pack, slug): &Parts, variant: &str) -> Option<Artwork> {
        if variants(pack).is_some() {
            return self.catalog.find(pack, slug, variant);
        }
        read(&self.custom)
            .get(&format!("{pack}:{slug}"))?
            .iter()
            .find(|(v, _)| v == variant)
            .map(|(_, artwork)| artwork.clone())
    }
}

impl lynx_template::IconSource for Icons {
    fn icon(&self, name: &str, options: serde_json::Map<String, serde_json::Value>) -> Result<String> {
        self.render(name, &IconOptions::from_json(options)?)
    }

    fn sprite(&self, name: &str, icons: Vec<serde_json::Value>) -> Result<String> {
        let mut listed = Vec::with_capacity(icons.len());
        for icon in &icons {
            let entry = match icon {
                serde_json::Value::String(name) => Some((name.as_str(), None)),
                serde_json::Value::Object(map) => map
                    .get("name")
                    .and_then(|n| n.as_str())
                    .map(|name| (name, map.get("variant").and_then(|v| v.as_str()))),
                _ => None,
            };
            listed.push(entry.ok_or_else(|| Error::internal("a sprite entry is an icon's name, or a map with one"))?);
        }
        Icons::sprite(self, name, &listed)
    }
}

// A poisoned lock only means a panic elsewhere: what it guards is still whole.
fn read<T>(lock: &RwLock<T>) -> std::sync::RwLockReadGuard<'_, T> {
    lock.read().unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn write<T>(lock: &RwLock<T>) -> std::sync::RwLockWriteGuard<'_, T> {
    lock.write().unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn resolve(aliases: &BTreeMap<String, Parts>, mut parts: Parts) -> Parts {
    for _ in 0..LONGEST_ALIAS_CHAIN {
        match aliases.get(&canonical(&parts)) {
            Some(target) => parts = target.clone(),
            None => break,
        }
    }
    parts
}

// `search` is `ui:search`; any other pack keeps its name.
fn split(name: &str) -> Option<Parts> {
    let (pack, slug) = match name.split_once(':') {
        Some((pack, slug)) => {
            let bytes = pack.as_bytes();
            let valid = !bytes.is_empty()
                && bytes.len() <= 64
                && bytes[0].is_ascii_lowercase()
                && bytes
                    .iter()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'_' || *b == b'-');
            if !valid {
                return None;
            }
            (pack, slug)
        }
        None => ("ui", name),
    };
    is_slug(slug).then(|| (pack.to_owned(), slug.to_owned()))
}

fn canonical((pack, slug): &Parts) -> String {
    if pack == "ui" {
        slug.clone()
    } else {
        format!("{pack}:{slug}")
    }
}

fn default_variant(pack: &str) -> &'static str {
    variants(pack).and_then(|v| v.first().copied()).unwrap_or("outline")
}

fn title(slug: &str) -> String {
    slug.split(['-', '_'])
        .map(|word| {
            let mut chars = word.chars();
            chars
                .next()
                .map(|first| first.to_uppercase().chain(chars).collect::<String>())
                .unwrap_or_default()
        })
        .collect::<Vec<_>>()
        .join(" ")
}

// As a number is written in SVG: `12`, `12.5`.
fn number(value: f64) -> String {
    format!("{value}")
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn sprite_name(name: &str) -> Result<&str> {
    let bytes = name.as_bytes();
    let valid = !bytes.is_empty()
        && bytes.len() <= 64
        && bytes[0].is_ascii_lowercase()
        && bytes
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'_' || *b == b'-');
    valid
        .then_some(name)
        .ok_or_else(|| Error::internal("a sprite's name is a lowercase identifier"))
}

fn sprite_scope(name: &str, icon: &str, variant: &str) -> String {
    let digest = hex(&Sha256::digest(format!("{name}\0{icon}\0{variant}")));
    format!("sprite-{}", &digest[..24])
}

fn symbol(scope: &str, artwork: &Artwork) -> String {
    let mut attributes = vec![
        ("id".to_owned(), format!("lynx-{scope}")),
        (
            "viewBox".to_owned(),
            artwork.get("viewBox").unwrap_or_default().to_owned(),
        ),
    ];
    if let Some(overflow) = artwork.get("overflow") {
        attributes.push(("overflow".to_owned(), overflow.to_owned()));
    }
    let body = match artwork.get("id") {
        Some(id) => format!("<g id=\"{}\">{}</g>", escape(id), artwork.body),
        None => artwork.body.clone(),
    };
    namespaced(
        &format!("<symbol{}>{body}</symbol>", attributes_markup(&attributes)),
        scope,
    )
}

fn reference(scope: &str, [x, y, width, height]: [f64; 4]) -> String {
    let attributes = [
        ("href", format!("#lynx-{scope}")),
        ("x", number(x)),
        ("y", number(y)),
        ("width", number(width)),
        ("height", number(height)),
    ]
    .map(|(k, v)| (k.to_owned(), v));
    format!("<use{}/>", attributes_markup(&attributes))
}

// A status marker in a corner of the icon's own view box.
fn badge(view_box: &str, badge: Option<&str>, position: &str) -> Result<String> {
    let Some(badge) = badge else {
        return Ok(String::new());
    };
    let (_, color, glyph) = BADGES
        .iter()
        .find(|(name, _, _)| *name == badge)
        .ok_or_else(|| Error::internal("an icon's badge is check, warning, lock or dot"))?;
    if !POSITIONS.contains(&position) {
        return Err(Error::internal(
            "an icon's badge position is a corner, such as bottom-right",
        ));
    }
    let mut bounds = [0.0f64; 4];
    for (slot, part) in bounds.iter_mut().zip(view_box.split_whitespace()) {
        *slot = part.parse().unwrap_or_default();
    }
    let [mut x, mut y, width, height] = bounds;
    let size = width.min(height) * 0.5;
    if position.ends_with("right") {
        x += width - size;
    }
    if position.starts_with("bottom") {
        y += height - size;
    }
    let attributes = [
        ("class", "lynx-icon-badge".to_owned()),
        ("aria-hidden", "true".to_owned()),
        ("viewBox", "0 0 24 24".to_owned()),
        ("x", number(x)),
        ("y", number(y)),
        ("width", number(size)),
        ("height", number(size)),
    ]
    .map(|(k, v)| (k.to_owned(), v));
    Ok(format!(
        "<svg{}><circle cx=\"12\" cy=\"12\" r=\"10\" fill=\"{color}\" stroke=\"#fff\" stroke-width=\"2\"/><g fill=\"none\" stroke=\"#fff\" stroke-width=\"2.25\" stroke-linecap=\"round\" stroke-linejoin=\"round\">{glyph}</g></svg>",
        attributes_markup(&attributes)
    ))
}
