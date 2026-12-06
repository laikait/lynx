//! Translations, as in LPHP: a file for each language, the language chosen for
//! each request, plural forms by the language's own rules.
//!
//! The application's files are `lang/<tag>.toml` and each module's are
//! `Lang/<tag>.toml`, whose keys begin with the module's name (`Notes.title`), so
//! that no two modules collide and a module that is removed takes its keys with it.
//! The files are read once, at boot. **The files are the list of languages**:
//! `lang/de.toml` is what makes `de` available.
//!
//! A message is text, or a table of plural forms:
//!
//! ```toml
//! updated = "Updated"
//! greeting = "Hello, :name"
//! [cart]
//! "=0" = "Your cart is empty"
//! one = ":count item in your cart"
//! other = ":count items in your cart"
//! [billing]            # a table that is not plural names a group: billing.paid
//! paid = "Paid"
//! ```
//!
//! The language is the first of these that names one that is available: the
//! `language` cookie, the visitor's country (a header from a trusted proxy,
//! through `localization.countries`), the browser's `Accept-Language`, and the
//! default. A key that is missing everywhere is shown as itself.

mod catalog;

use std::collections::HashMap;
use std::path::Path;

use catalog::{Catalog, chain, fill};
use http::{HeaderName, HeaderValue, header};
use lynx_core::{Config, Error, RequestContext, Result};
use lynx_http::{Cookie, Cookies, Request, Response, TrustedProxies};

/// The language chosen for a request, in its context.
pub struct Locale(pub String);

/// In the context of a request whose page was made in its language, so that the
/// response says it depends on what chose it.
pub struct Localized;

const MAX_ACCEPT: usize = 1024;
const MAX_ACCEPTED: usize = 20;

/// The translation service. Settings are `localization.*`.
pub struct Translator {
    catalog: Catalog,
    default: String,
    cookie: Cookie,
    country_header: Option<HeaderName>,
    countries: HashMap<String, String>,
    // More than one language is what makes choosing one worth doing.
    choosing: bool,
}

/// `tag` as it is written in a file name (`pt-BR`), or nothing if it is not a
/// language tag: two or three letters, then parts of two letters (a region), three
/// digits, four letters (a script) or five to eight letters and digits.
pub fn canonical(tag: &str) -> Option<String> {
    if tag.is_empty() || tag.len() > 35 {
        return None;
    }
    let mut parts = tag.split('-');
    let language = parts.next()?;
    if !(2..=3).contains(&language.len()) || !language.bytes().all(|b| b.is_ascii_alphabetic()) {
        return None;
    }
    let mut out = language.to_ascii_lowercase();
    for part in parts {
        let letters = part.bytes().all(|b| b.is_ascii_alphabetic());
        let fixed = match part.len() {
            2 if letters => part.to_ascii_uppercase(),
            3 if part.bytes().all(|b| b.is_ascii_digit()) => part.to_owned(),
            4 if letters => format!("{}{}", part[..1].to_ascii_uppercase(), part[1..].to_ascii_lowercase()),
            5..=8 if part.bytes().all(|b| b.is_ascii_alphanumeric()) => part.to_ascii_lowercase(),
            _ => return None,
        };
        out.push('-');
        out.push_str(&fixed);
    }
    Some(out)
}

impl Translator {
    /// `lang` is the application's folder of files, if it has one; `modules` is
    /// `(module, language, text)` for each file a module embeds.
    pub fn new(config: &Config, lang: Option<&Path>, modules: &[(&str, &str, &str)]) -> Result<Self> {
        let mut catalog = Catalog::default();
        // The modules first, so that the application's file can change a module's text.
        for (module, tag, text) in modules {
            let locale = named(tag, &format!("{module}/Lang/{tag}.toml"))?;
            catalog.add(&locale, module, text, &format!("{module}/Lang/{tag}.toml"))?;
        }
        if let Some(folder) = lang {
            load(&mut catalog, folder)?;
        }

        let available: Vec<&str> = catalog.locales().collect();
        let default = match config.str("localization.locale").filter(|l| !l.is_empty()) {
            Some(tag) => {
                let locale = canonical(tag).filter(|l| available.is_empty() || catalog.has_locale(l));
                locale.ok_or_else(|| {
                    Error::boot(format!(
                        "localization.locale is \"{tag}\", and there is no file for it in lang/"
                    ))
                })?
            }
            None if available.is_empty() || available.contains(&"en") => "en".to_owned(),
            None => available[0].to_owned(),
        };

        let name = config.str("localization.cookie").unwrap_or("language");
        let mut cookie = Cookie::new(name, "");
        cookie.secure = config.bool("localization.cookie_secure", config.bool("session.cookie.secure", true));
        cookie.max_age = Some(config.u64("localization.cookie_lifetime", 31_536_000)).filter(|n| *n > 0);
        if name.is_empty()
            || !name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        {
            return Err(Error::boot("localization.cookie is not a cookie name"));
        }

        let country_header = match config.str("localization.country_header").filter(|h| !h.is_empty()) {
            Some(name) => Some(
                HeaderName::from_bytes(name.as_bytes())
                    .map_err(|_| Error::boot("localization.country_header is not a header name"))?,
            ),
            None => None,
        };
        let mut countries = HashMap::new();
        if let Some(map) = config.get("localization.countries") {
            let map = map
                .as_object()
                .ok_or_else(|| Error::boot("localization.countries is a table of country codes and languages"))?;
            for (code, language) in map {
                let (code, language) = (code.to_ascii_uppercase(), language.as_str().and_then(canonical));
                match language {
                    Some(language) if code.len() == 2 && code.bytes().all(|b| b.is_ascii_alphabetic()) => {
                        countries.insert(code, language);
                    }
                    _ => {
                        return Err(Error::boot(
                            "localization.countries maps two-letter country codes to language tags, \"BD\" = \"bn\"",
                        ));
                    }
                }
            }
        }
        let choosing = catalog.locales().count() > 1;
        Ok(Self {
            catalog,
            default,
            cookie,
            country_header,
            countries,
            choosing,
        })
    }

    /// Every language there is a file for.
    pub fn available(&self) -> Vec<&str> {
        self.catalog.locales().collect()
    }

    /// The language used when nothing says another, and for what a language lacks.
    pub fn default_locale(&self) -> &str {
        &self.default
    }

    /// The header the country is read from, if any. A response that depends on it
    /// says so.
    pub fn country_header(&self) -> Option<&HeaderName> {
        self.country_header.as_ref()
    }

    /// The language of a request, from what it carries: the `language` cookie, the
    /// country, then `Accept-Language`. Each is tried from the most to the least
    /// specific form, so `bn-BD` is satisfied by `bn`; one that is not a language
    /// tag, or has no file, is skipped.
    pub fn negotiate(&self, cookie: Option<&str>, country: Option<&str>, accept: Option<&str>) -> &str {
        let available = |tag: &str| {
            let locale = canonical(tag)?;
            chain(&locale)
                .find(|candidate| self.catalog.has_locale(candidate))
                .and_then(|found| self.catalog.locales().find(|l| *l == found))
        };
        if let Some(found) = cookie.and_then(available) {
            return found;
        }
        let country = country.map(str::to_ascii_uppercase);
        if let Some(found) = country.and_then(|c| self.countries.get(&c)).and_then(|l| available(l)) {
            return found;
        }
        if let Some(header) = accept.filter(|h| h.len() <= MAX_ACCEPT) {
            let mut wanted: Vec<(&str, f32)> = header
                .split(',')
                .take(MAX_ACCEPTED)
                .filter_map(|entry| {
                    let (tag, rest) = entry.split_once(';').unwrap_or((entry, ""));
                    let quality = match rest.trim().strip_prefix("q=") {
                        Some(q) => q.trim().parse::<f32>().ok().filter(|q| (0.0..=1.0).contains(q))?,
                        None if rest.trim().is_empty() => 1.0,
                        None => return None,
                    };
                    (quality > 0.0).then_some((tag.trim(), quality))
                })
                .collect();
            // Stable, so that what was listed first wins among equals.
            wanted.sort_by(|a, b| b.1.total_cmp(&a.1));
            if let Some(found) = wanted.into_iter().find_map(|(tag, _)| available(tag)) {
                return found;
            }
        }
        &self.default
    }

    /// Chooses the language of `request` and keeps it in its context, for
    /// `locale_of` and the templates. The country header counts only from a
    /// trusted proxy: from anybody else a client could pick its own.
    pub fn choose(&self, request: &Request, proxies: &TrustedProxies) {
        if !self.choosing {
            return;
        }
        let cookie = request
            .ctx
            .get::<Cookies>()
            .and_then(|cookies| cookies.get(&self.cookie.name).map(str::to_owned));
        let country = match (&self.country_header, request.peer) {
            (Some(name), Some(peer)) if proxies.trusts(peer) => request
                .headers
                .get(name)
                .and_then(|v| v.to_str().ok())
                .filter(|c| c.len() == 2 && c.bytes().all(|b| b.is_ascii_alphabetic())),
            _ => None,
        };
        let accept = request
            .headers
            .get(header::ACCEPT_LANGUAGE)
            .and_then(|v| v.to_str().ok());
        let locale = self.negotiate(cookie.as_deref(), country, accept).to_owned();
        request.ctx.insert(Locale(locale));
    }

    /// The language of the request `ctx` belongs to: the default for one that did not
    /// choose, such as a command or a job.
    pub fn locale_of(&self, ctx: &RequestContext) -> String {
        ctx.get::<Locale>()
            .map_or_else(|| self.default.clone(), |l| l.0.clone())
    }

    /// Notes that a page was made in the language of its request, so that
    /// [`Translator::vary`] says so.
    pub fn used(&self, ctx: &RequestContext) {
        if self.choosing {
            ctx.insert(Localized);
        }
    }

    /// Adds to a response made in the language of its request what a cache needs
    /// to know: that another cookie, `Accept-Language` or country is another page.
    pub fn vary(&self, ctx: &RequestContext, mut response: Response) -> Response {
        if ctx.get::<Localized>().is_none() {
            return response;
        }
        let mut names = vec!["cookie".to_owned(), "accept-language".to_owned()];
        names.extend(self.country_header.iter().map(|h| h.as_str().to_owned()));
        let present = response
            .headers
            .get_all(header::VARY)
            .iter()
            .filter_map(|v| v.to_str().ok())
            .flat_map(|v| v.split(','))
            .map(|name| name.trim().to_ascii_lowercase())
            .collect::<Vec<_>>();
        if present.iter().any(|name| name == "*") {
            return response;
        }
        names.retain(|name| !present.contains(name));
        if !names.is_empty()
            && let Ok(value) = HeaderValue::from_str(&names.join(", "))
        {
            response.headers.append(header::VARY, value);
        }
        response
    }

    /// The text of `key` in `locale`, with `:name` replaced by each parameter. A
    /// parameter `count` chooses the plural form of a message that has them. A key
    /// that no language has is returned as it is, so that it shows on the page.
    pub fn get(&self, locale: &str, key: &str, params: &[(&str, &str)]) -> String {
        let count = params
            .iter()
            .find(|(name, _)| *name == "count")
            .and_then(|(_, value)| value.trim().parse::<i64>().ok());
        match self.catalog.text(locale, &self.default, key, count) {
            Some(text) => fill(text, params),
            None => {
                tracing::debug!(target: "i18n", key, locale, "no translation");
                key.to_owned()
            }
        }
    }

    /// [`Translator::get`] in the language of the request `ctx` belongs to.
    pub fn get_for(&self, ctx: &RequestContext, key: &str, params: &[(&str, &str)]) -> String {
        self.used(ctx);
        self.get(&self.locale_of(ctx), key, params)
    }

    /// Whether `key` has a text in `locale` or a language it falls back to.
    pub fn has(&self, locale: &str, key: &str) -> bool {
        self.catalog.text(locale, &self.default, key, None).is_some()
    }

    /// The cookie that makes a visitor's choice stick. A 400 for a language there is
    /// no file for. Check what a form sent before using it, as this does.
    pub fn remember(&self, locale: &str) -> Result<Cookie> {
        let known = canonical(locale)
            .filter(|l| self.catalog.has_locale(l))
            .ok_or_else(|| Error::http(400, "That language is not available."))?;
        let mut cookie = self.cookie.clone();
        cookie.value = known;
        Ok(cookie)
    }

    /// What each language lacks that the default has, and the reverse, for
    /// `lang:check`: `(language, missing, extra, placeholders that differ)`.
    pub fn compare(&self) -> Vec<Comparison> {
        let reference: Vec<&str> = self.catalog.keys(&self.default).collect();
        let mut found = Vec::new();
        for locale in self.catalog.locales().filter(|l| *l != self.default) {
            let have: Vec<&str> = self.catalog.keys(locale).collect();
            found.push(Comparison {
                locale: locale.to_owned(),
                missing: reference
                    .iter()
                    .filter(|k| !have.contains(k))
                    .map(|k| (*k).to_owned())
                    .collect(),
                extra: have
                    .iter()
                    .filter(|k| !reference.contains(k))
                    .map(|k| (*k).to_owned())
                    .collect(),
                placeholders: reference
                    .iter()
                    .filter(|k| have.contains(k))
                    .filter(|k| self.catalog.placeholders(&self.default, k) != self.catalog.placeholders(locale, k))
                    .map(|k| (*k).to_owned())
                    .collect(),
            });
        }
        found
    }

    /// How many messages a language has.
    pub fn count(&self, locale: &str) -> usize {
        self.catalog.keys(locale).count()
    }
}

/// How one language differs from the default, by key.
pub struct Comparison {
    pub locale: String,
    pub missing: Vec<String>,
    pub extra: Vec<String>,
    pub placeholders: Vec<String>,
}

// A file is named by its canonical tag: `pt_BR.toml` and `PT-br.toml` are not read.
fn named(tag: &str, origin: &str) -> Result<String> {
    match canonical(tag) {
        Some(locale) if locale == tag => Ok(locale),
        _ => Err(Error::boot(format!(
            "{origin} is not named by a language tag such as en or pt-BR"
        ))),
    }
}

fn load(catalog: &mut Catalog, folder: &Path) -> Result<()> {
    let Ok(entries) = std::fs::read_dir(folder) else {
        return Ok(());
    };
    let mut files = Vec::new();
    for entry in entries {
        let path = entry.map_err(Error::internal)?.path();
        if path.extension().and_then(|e| e.to_str()) == Some("toml") && path.is_file() {
            files.push(path);
        }
    }
    files.sort();
    for path in files {
        let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or_default();
        let origin = format!("lang/{stem}.toml");
        let locale = named(stem, &origin)?;
        let text = std::fs::read_to_string(&path).map_err(|_| Error::boot(format!("{origin} cannot be read")))?;
        catalog.add(&locale, "", &text, &origin)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests;
