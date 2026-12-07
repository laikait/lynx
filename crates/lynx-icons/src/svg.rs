//! Checks the SVG a module registers, and writes out only the static artwork it
//! allows: no scripts, event attributes, foreign content, CSS or outside links.

use std::collections::BTreeSet;

use lynx_core::{Error, Result};

const NS: &str = "http://www.w3.org/2000/svg";
const XLINK: &str = "http://www.w3.org/1999/xlink";
/// Stands for a render's own prefix in every id and reference of artwork, so
/// that two icons on one page never share an id.
pub(crate) const ID_PREFIX: &str = "__LPHP_ICON_ID__";
const LARGEST: usize = 512 * 1024;

const ELEMENTS: &[&str] = &[
    "g",
    "path",
    "circle",
    "ellipse",
    "line",
    "polyline",
    "polygon",
    "rect",
    "defs",
    "use",
    "clipPath",
    "mask",
    "linearGradient",
    "radialGradient",
    "stop",
    "pattern",
    "marker",
    "symbol",
    "svg",
];
const ATTRIBUTES: &[&str] = &[
    "d",
    "x",
    "x1",
    "x2",
    "y",
    "y1",
    "y2",
    "cx",
    "cy",
    "fx",
    "fy",
    "r",
    "rx",
    "ry",
    "fr",
    "points",
    "width",
    "height",
    "viewBox",
    "preserveAspectRatio",
    "transform",
    "pathLength",
    "id",
    "fill",
    "fill-rule",
    "fill-opacity",
    "stroke",
    "stroke-width",
    "stroke-opacity",
    "stroke-linecap",
    "stroke-linejoin",
    "stroke-miterlimit",
    "stroke-dasharray",
    "stroke-dashoffset",
    "opacity",
    "color",
    "clip-path",
    "clip-rule",
    "clipPathUnits",
    "mask",
    "maskUnits",
    "maskContentUnits",
    "gradientUnits",
    "gradientTransform",
    "spreadMethod",
    "offset",
    "stop-color",
    "stop-opacity",
    "patternUnits",
    "patternContentUnits",
    "patternTransform",
    "href",
    "overflow",
    "marker-start",
    "marker-mid",
    "marker-end",
    "markerHeight",
    "markerWidth",
    "markerUnits",
    "orient",
    "refX",
    "refY",
];
const PAINT: &[&str] = &["fill", "stroke", "color", "stop-color"];
const REFERENCES: &[&str] = &["clip-path", "mask", "marker-start", "marker-mid", "marker-end"];

/// An icon's root attributes, in order, and the markup inside it.
#[derive(Clone, Debug)]
pub(crate) struct Artwork {
    pub attributes: Vec<(String, String)>,
    pub body: String,
}

impl Artwork {
    pub fn get(&self, name: &str) -> Option<&str> {
        self.attributes.iter().find(|(n, _)| n == name).map(|(_, v)| v.as_str())
    }

    pub fn set(&mut self, name: &str, value: impl Into<String>) {
        let value = value.into();
        match self.attributes.iter_mut().find(|(n, _)| n == name) {
            Some(slot) => slot.1 = value,
            None => self.attributes.push((name.to_owned(), value)),
        }
    }

    pub fn remove(&mut self, name: &str) {
        self.attributes.retain(|(n, _)| n != name);
    }

    /// The four numbers of the view box: every artwork has one.
    pub fn view_box(&self) -> [f64; 4] {
        let mut numbers = [0.0, 0.0, 1.0, 1.0];
        for (slot, part) in numbers
            .iter_mut()
            .zip(self.get("viewBox").unwrap_or_default().split_whitespace())
        {
            *slot = part.parse().unwrap_or(*slot);
        }
        numbers
    }
}

fn invalid(message: impl Into<String>) -> Error {
    Error::internal(message.into())
}

/// Checks a standalone SVG document and keeps what it may.
pub(crate) fn parse(source: &str) -> Result<Artwork> {
    if source.len() > LARGEST || source.contains(ID_PREFIX) {
        return Err(invalid("an icon's SVG is too large or holds reserved text"));
    }
    if source.is_empty() || source.to_ascii_lowercase().contains("<!doctype") {
        return Err(invalid(
            "an icon must be a standalone SVG document with an SVG namespace",
        ));
    }
    let document = roxmltree::Document::parse(source)
        .map_err(|_| invalid("an icon must be a standalone SVG document with an SVG namespace"))?;
    let root = document.root_element();
    if root.tag_name().namespace() != Some(NS) || root.tag_name().name() != "svg" {
        return Err(invalid(
            "an icon must be a standalone SVG document with an SVG namespace",
        ));
    }
    let mut parser = Parser::default();
    let mut attributes = parser.attributes(root)?;
    let view_box: Vec<&str> = attributes
        .iter()
        .find(|(n, _)| n == "viewBox")
        .map(|(_, v)| {
            v.split(|c: char| c.is_whitespace() || c == ',')
                .filter(|p| !p.is_empty())
                .collect()
        })
        .unwrap_or_default();
    if view_box.len() != 4 {
        return Err(invalid("an icon's SVG needs a viewBox of four numbers"));
    }
    let mut numbers = Vec::with_capacity(4);
    for part in &view_box {
        let number: f64 = part
            .parse()
            .ok()
            .filter(|n: &f64| n.is_finite() && is_number(part))
            .ok_or_else(|| invalid("an icon's viewBox holds something that is not a number"))?;
        numbers.push(number);
    }
    if numbers[2] <= 0.0 || numbers[3] <= 0.0 {
        return Err(invalid("an icon's viewBox needs a positive width and height"));
    }
    let view_box = view_box.join(" ");
    let mut artwork = Artwork {
        attributes: std::mem::take(&mut attributes),
        body: String::new(),
    };
    artwork.set("viewBox", view_box);
    artwork.remove("width");
    artwork.remove("height");
    artwork.body = parser.children(root)?;
    if artwork.body.is_empty() || !parser.references.is_subset(&parser.ids) {
        return Err(invalid(
            "an icon must hold artwork, and refer only to ids in its own SVG",
        ));
    }
    Ok(artwork)
}

#[derive(Default)]
struct Parser {
    ids: BTreeSet<String>,
    references: BTreeSet<String>,
}

impl Parser {
    fn children(&mut self, parent: roxmltree::Node<'_, '_>) -> Result<String> {
        let mut markup = String::new();
        for child in parent.children() {
            if child.is_comment() || (child.is_text() && child.text().unwrap_or_default().trim().is_empty()) {
                continue;
            }
            if !child.is_element() || child.tag_name().namespace() != Some(NS) {
                return Err(invalid("an icon's SVG holds content that is not SVG artwork"));
            }
            let name = child.tag_name().name();
            if ["title", "desc", "metadata"].contains(&name) {
                continue;
            }
            if !ELEMENTS.contains(&name) {
                return Err(invalid(format!("an icon's SVG may not hold the element {name}")));
            }
            let attributes = self.attributes(child)?;
            let nested = self.children(child)?;
            markup.push('<');
            markup.push_str(name);
            markup.push_str(&attributes_markup(&attributes));
            if nested.is_empty() {
                markup.push_str("/>");
            } else {
                markup.push('>');
                markup.push_str(&nested);
                markup.push_str("</");
                markup.push_str(name);
                markup.push('>');
            }
        }
        Ok(markup)
    }

    fn attributes(&mut self, element: roxmltree::Node<'_, '_>) -> Result<Vec<(String, String)>> {
        let mut values: Vec<(String, String)> = Vec::new();
        for attribute in element.attributes() {
            let name = match attribute.namespace() {
                None => attribute.name(),
                Some(XLINK) if attribute.name() == "href" => "href",
                Some(_) => return Err(invalid("an icon's SVG has an attribute of another namespace")),
            };
            if !ATTRIBUTES.contains(&name) {
                return Err(invalid(format!("an icon's SVG may not have the attribute {name}")));
            }
            let value = self.value(name, attribute.value().trim())?;
            match values.iter_mut().find(|(n, _)| n == name) {
                Some(slot) => slot.1 = value,
                None => values.push((name.to_owned(), value)),
            }
        }
        Ok(values)
    }

    fn value(&mut self, name: &str, value: &str) -> Result<String> {
        if name == "id" && is_id(value) && !self.ids.contains(value) {
            self.ids.insert(value.to_owned());
            return Ok(format!("{ID_PREFIX}{value}"));
        }
        if name == "href"
            && let Some(id) = value.strip_prefix('#').filter(|id| is_id(id))
        {
            self.references.insert(id.to_owned());
            return Ok(format!("#{ID_PREFIX}{id}"));
        }
        let paint = PAINT.contains(&name);
        let reference = REFERENCES.contains(&name);
        if (paint || reference)
            && let Some(id) = value
                .strip_prefix("url(#")
                .and_then(|v| v.strip_suffix(')'))
                .filter(|id| is_id(id))
        {
            self.references.insert(id.to_owned());
            return Ok(format!("url(#{ID_PREFIX}{id})"));
        }
        if (paint && is_color(value)) || (reference && value == "none") {
            return Ok(value.to_owned());
        }
        let plain = |c: char| c.is_ascii_alphanumeric() || ".,%+()-".contains(c) || c.is_whitespace();
        if !paint && !reference && name != "href" && name != "id" && value.chars().all(plain) {
            return Ok(value.to_owned());
        }
        Err(invalid(format!(
            "an icon's SVG has an invalid or outside value for {name}"
        )))
    }
}

fn is_id(value: &str) -> bool {
    let mut chars = value.chars();
    chars.next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || "_.:-".contains(c))
}

// A number as SVG writes one: no `inf`, `NaN` or hexadecimal.
fn is_number(text: &str) -> bool {
    let unsigned = text.strip_prefix(['+', '-']).unwrap_or(text);
    let (mantissa, exponent) = match unsigned.split_once(['e', 'E']) {
        Some((m, e)) => (m, Some(e)),
        None => (unsigned, None),
    };
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    let mantissa_ok = match mantissa.split_once('.') {
        Some((whole, fraction)) => {
            (digits(whole) && (fraction.is_empty() || digits(fraction))) || (whole.is_empty() && digits(fraction))
        }
        None => digits(mantissa),
    };
    let exponent_ok = exponent.is_none_or(|e| digits(e.strip_prefix(['+', '-']).unwrap_or(e)));
    mantissa_ok && exponent_ok
}

/// A named colour such as `red`, or a hexadecimal one such as `#0a0`.
pub(crate) fn is_color(value: &str) -> bool {
    match value.strip_prefix('#') {
        Some(hex) => (3..=8).contains(&hex.len()) && hex.bytes().all(|b| b.is_ascii_hexdigit()),
        None => {
            let mut bytes = value.bytes();
            bytes.next().is_some_and(|b| b.is_ascii_alphabetic()) && bytes.all(|b| b.is_ascii_alphabetic() || b == b'-')
        }
    }
}

pub(crate) fn escape(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for c in value.chars() {
        match c {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&#039;"),
            c => escaped.push(c),
        }
    }
    escaped
}

pub(crate) fn attributes_markup(values: &[(String, String)]) -> String {
    let mut markup = String::new();
    for (name, value) in values {
        markup.push(' ');
        markup.push_str(name);
        markup.push_str("=\"");
        markup.push_str(&escape(value));
        markup.push('"');
    }
    markup
}

/// Gives the ids of one render their own prefix.
pub(crate) fn namespaced(markup: &str, scope: &str) -> String {
    markup.replace(ID_PREFIX, &format!("lynx-icon-{scope}-"))
}

#[cfg(test)]
mod tests {
    use super::*;

    const GOOD: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" xmlns:xlink="http://www.w3.org/1999/xlink" viewBox="0,0 24 24" width="99"><title>Paid</title><!-- note --><defs><linearGradient id="g"><stop offset="0" stop-color="#0a0"/></linearGradient></defs><path d="M1 1h22" fill="url(#g)"/><use xlink:href="#g"/></svg>"##;

    #[test]
    fn static_artwork_is_kept_with_its_ids_reserved() {
        let artwork = parse(GOOD).unwrap();
        assert_eq!(artwork.get("viewBox"), Some("0 0 24 24"));
        assert_eq!(artwork.get("width"), None);
        assert_eq!(
            artwork.body,
            format!(
                "<defs><linearGradient id=\"{p}g\"><stop offset=\"0\" stop-color=\"#0a0\"/></linearGradient></defs><path d=\"M1 1h22\" fill=\"url(#{p}g)\"/><use href=\"#{p}g\"/>",
                p = ID_PREFIX
            )
        );
    }

    #[test]
    fn anything_active_or_outside_is_refused() {
        let wrap =
            |inner: &str| format!(r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24">{inner}</svg>"#);
        for bad in [
            wrap("<script>alert(1)</script>"),
            wrap(r#"<path d="M0 0" onclick="x()"/>"#),
            wrap(r#"<path d="M0 0" style="fill:red"/>"#),
            wrap(r#"<use href="https://example.com/a.svg#x"/>"#),
            wrap(r#"<path d="M0 0" fill="url(https://example.com/x)"/>"#),
            wrap(r#"<path d="M0 0" fill="url(#missing)"/>"#),
            wrap(r#"<foreignObject><div xmlns="http://www.w3.org/1999/xhtml"/></foreignObject>"#),
            wrap("text"),
            wrap("<?php echo 1 ?>"),
            wrap(r#"<path d="M0 0" id="a"/><path d="M0 0" id="a"/>"#),
            wrap(""),
            r#"<svg viewBox="0 0 24 24"><path d="M0 0"/></svg>"#.to_owned(),
            r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 0 24"><path d="M0 0"/></svg>"#.to_owned(),
            r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 inf 24"><path d="M0 0"/></svg>"#.to_owned(),
            r#"<!DOCTYPE svg [<!ENTITY x "y">]><svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24"><path d="M0 0"/></svg>"#.to_owned(),
            format!(r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24"><path id="{ID_PREFIX}x" d="M0 0"/></svg>"#),
        ] {
            assert!(parse(&bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn colours_and_numbers() {
        assert!(is_color("#fff") && is_color("rebeccapurple") && is_color("dark-red"));
        assert!(!is_color("#ff") && !is_color("rgb(0,0,0)") && !is_color("red;x"));
        assert!(is_number("1") && is_number("-.5") && is_number("2.") && is_number("1e-3"));
        assert!(!is_number("inf") && !is_number("0x10") && !is_number(".") && !is_number(""));
    }
}
