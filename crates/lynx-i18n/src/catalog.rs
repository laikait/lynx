//! What the files say: messages by key, for each language.

use std::collections::{BTreeMap, HashMap};

use intl_pluralrules::{PluralCategory, PluralRuleType, PluralRules};
use lynx_core::{Error, Result};
use unic_langid::LanguageIdentifier;

// CLDR's categories, in the order `Plural::forms` keeps them.
pub(crate) const CATEGORIES: [&str; 6] = ["zero", "one", "two", "few", "many", "other"];
const ONE: usize = 1;
const OTHER: usize = 5;

/// A message: text, or one text for each form of a count.
pub(crate) enum Message {
    Text(String),
    Plural(Plural),
}

pub(crate) struct Plural {
    // `=0`, `=1`: tried before any category.
    exact: Vec<(i64, String)>,
    forms: [Option<String>; 6],
}

impl Plural {
    fn pick(&self, count: Option<i64>, rules: &Rules) -> &str {
        let other = self.forms[OTHER].as_deref().unwrap_or_default();
        let Some(count) = count else {
            return other;
        };
        if let Some((_, text)) = self.exact.iter().find(|(n, _)| *n == count) {
            return text;
        }
        self.forms[rules.category(count.unsigned_abs())]
            .as_deref()
            .unwrap_or(other)
    }
}

/// The plural rules of one language.
pub(crate) struct Rules(Option<PluralRules>);

impl Rules {
    fn new(locale: &str) -> Self {
        let id: Option<LanguageIdentifier> = locale.parse().ok();
        Self(id.and_then(|id| PluralRules::create(id, PluralRuleType::CARDINAL).ok()))
    }

    fn category(&self, count: u64) -> usize {
        let count = i64::try_from(count).unwrap_or(i64::MAX);
        // A language the rules do not know reads as English does.
        let Some(rules) = &self.0 else {
            return if count == 1 { ONE } else { OTHER };
        };
        match rules.select(count) {
            Ok(PluralCategory::ZERO) => 0,
            Ok(PluralCategory::ONE) => 1,
            Ok(PluralCategory::TWO) => 2,
            Ok(PluralCategory::FEW) => 3,
            Ok(PluralCategory::MANY) => 4,
            _ => OTHER,
        }
    }
}

#[derive(Default)]
pub(crate) struct Catalog {
    locales: BTreeMap<String, BTreeMap<String, Message>>,
    rules: HashMap<String, Rules>,
}

impl Catalog {
    /// Adds a file's messages. A key that is already there is replaced, so what is
    /// added last wins.
    pub fn add(&mut self, locale: &str, prefix: &str, text: &str, origin: &str) -> Result<()> {
        let found = parse(text, prefix, origin)?;
        self.rules
            .entry(locale.to_owned())
            .or_insert_with(|| Rules::new(locale));
        self.locales.entry(locale.to_owned()).or_default().extend(found);
        Ok(())
    }

    pub fn locales(&self) -> impl Iterator<Item = &str> {
        self.locales.keys().map(String::as_str)
    }

    pub fn has_locale(&self, locale: &str) -> bool {
        self.locales.contains_key(locale)
    }

    pub fn keys(&self, locale: &str) -> impl Iterator<Item = &str> {
        self.locales
            .get(locale)
            .into_iter()
            .flat_map(|m| m.keys().map(String::as_str))
    }

    /// The text of `key` for `locale`: in it, then in each less specific form of it,
    /// then in the same of `fallback`. The rules of the language it was found in
    /// choose the plural form.
    pub fn text(&self, locale: &str, fallback: &str, key: &str, count: Option<i64>) -> Option<&str> {
        for tag in chain(locale).chain(chain(fallback)) {
            let Some(message) = self.locales.get(tag).and_then(|m| m.get(key)) else {
                continue;
            };
            return Some(match message {
                Message::Text(text) => text,
                Message::Plural(plural) => plural.pick(count, self.rules.get(tag)?),
            });
        }
        None
    }

    /// The placeholders of a message, for comparing two languages'.
    pub fn placeholders(&self, locale: &str, key: &str) -> Vec<String> {
        let mut found = Vec::new();
        match self.locales.get(locale).and_then(|m| m.get(key)) {
            Some(Message::Text(text)) => names(text, &mut found),
            Some(Message::Plural(plural)) => {
                for text in plural.forms.iter().flatten().chain(plural.exact.iter().map(|(_, t)| t)) {
                    names(text, &mut found);
                }
            }
            None => {}
        }
        found.sort();
        found.dedup();
        found
    }
}

/// `pt-BR-x`, `pt-BR`, `pt`: a tag, then each less specific form of it.
pub(crate) fn chain(tag: &str) -> impl Iterator<Item = &str> {
    let mut next = Some(tag);
    std::iter::from_fn(move || {
        let current = next?;
        next = current.rfind('-').map(|at| &current[..at]);
        Some(current)
    })
}

fn exact(name: &str) -> Option<i64> {
    let digits = name.strip_prefix('=')?;
    (!digits.is_empty() && digits.len() <= 15 && digits.bytes().all(|b| b.is_ascii_digit()))
        .then(|| digits.parse().ok())
        .flatten()
}

fn is_plural(table: &toml::Table) -> bool {
    !table.is_empty()
        && table
            .keys()
            .all(|k| CATEGORIES.contains(&k.as_str()) || exact(k).is_some())
}

fn parse(text: &str, prefix: &str, origin: &str) -> Result<BTreeMap<String, Message>> {
    // Only which file: the parser's message can quote a line of it.
    let table: toml::Table = text
        .parse()
        .map_err(|_| Error::boot(format!("{origin} is not valid TOML")))?;
    let mut found = BTreeMap::new();
    let path = if prefix.is_empty() {
        String::new()
    } else {
        format!("{prefix}.")
    };
    walk(&table, &path, origin, &mut found)?;
    Ok(found)
}

fn walk(table: &toml::Table, path: &str, origin: &str, found: &mut BTreeMap<String, Message>) -> Result<()> {
    for (name, value) in table {
        if name.is_empty() || name.contains('.') {
            return Err(Error::boot(format!(
                "{origin}: \"{path}{name}\" is not a key: a name has no dot in it, nest a table instead"
            )));
        }
        let key = format!("{path}{name}");
        match value {
            toml::Value::String(text) => {
                found.insert(key, Message::Text(text.clone()));
            }
            toml::Value::Table(inner) if is_plural(inner) => {
                found.insert(key.clone(), Message::Plural(plural(inner, &key, origin)?));
            }
            toml::Value::Table(inner) => walk(inner, &format!("{key}."), origin, found)?,
            _ => {
                return Err(Error::boot(format!(
                    "{origin}: \"{key}\" is not text, a plural message or a table of them"
                )));
            }
        }
    }
    Ok(())
}

fn plural(table: &toml::Table, key: &str, origin: &str) -> Result<Plural> {
    let mut plural = Plural {
        exact: Vec::new(),
        forms: Default::default(),
    };
    for (name, value) in table {
        let toml::Value::String(text) = value else {
            return Err(Error::boot(format!("{origin}: \"{key}.{name}\" is not text")));
        };
        match CATEGORIES.iter().position(|c| c == name) {
            Some(at) => plural.forms[at] = Some(text.clone()),
            None => plural.exact.push((exact(name).unwrap_or_default(), text.clone())),
        }
    }
    if plural.forms[OTHER].is_none() {
        return Err(Error::boot(format!(
            "{origin}: \"{key}\" is a plural message and needs an \"other\" form"
        )));
    }
    Ok(plural)
}

// A placeholder is a colon and a name that starts with a letter or an underscore.
fn name_at(text: &str) -> Option<&str> {
    let rest = text.strip_prefix(':')?;
    let length = rest
        .bytes()
        .take_while(|b| b.is_ascii_alphanumeric() || *b == b'_')
        .count();
    (length > 0 && !rest.as_bytes()[0].is_ascii_digit()).then(|| &rest[..length])
}

fn names(text: &str, found: &mut Vec<String>) {
    for (at, _) in text.match_indices(':') {
        if let Some(name) = name_at(&text[at..]) {
            found.push(name.to_owned());
        }
    }
}

/// `text` with each `:name` for which there is a parameter replaced by it. One
/// pass, so a value is never read for placeholders; a `:name` without a parameter
/// stays as it is.
pub(crate) fn fill(text: &str, params: &[(&str, &str)]) -> String {
    if params.is_empty() || !text.contains(':') {
        return text.to_owned();
    }
    let mut out = String::with_capacity(text.len());
    let mut at = 0;
    while at < text.len() {
        let rest = &text[at..];
        if let Some(name) = name_at(rest)
            && let Some((_, value)) = params.iter().find(|(k, _)| *k == name)
        {
            out.push_str(value);
            at += 1 + name.len();
            continue;
        }
        let ch = rest.chars().next().expect("not at the end");
        out.push(ch);
        at += ch.len_utf8();
    }
    out
}
