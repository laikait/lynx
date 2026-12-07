//! The bundled artwork: Tabler's interface icons and the flags of countries and
//! territories. Each pack is kept in shards by first letter, read the first time
//! a name in one is asked for.

use std::collections::HashMap;
use std::sync::OnceLock;

use serde::{Deserialize, Serialize};

use crate::svg::Artwork;

pub(crate) const WIDE_FLAG: &str = "4x2";

/// The built-in packs, and their variants with the default first.
pub(crate) const VARIANTS: &[(&str, &[&str])] = &[
    ("ui", &["outline", "filled"]),
    ("brand", &["logo"]),
    ("flag", &["4x3", "1x1", WIDE_FLAG]),
];

pub(crate) fn variants(pack: &str) -> Option<&'static [&'static str]> {
    VARIANTS.iter().find(|(p, _)| *p == pack).map(|(_, v)| *v)
}

/// What the catalog says of one icon.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Entry {
    pub name: String,
    pub title: String,
    pub category: String,
    pub variants: Vec<String>,
    #[serde(deserialize_with = "texts")]
    pub keywords: Vec<String>,
}

// Tabler writes some keywords, such as 911, as numbers.
fn texts<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Vec<String>, D::Error> {
    let values: Vec<serde_json::Value> = Deserialize::deserialize(deserializer)?;
    Ok(values
        .into_iter()
        .map(|value| match value {
            serde_json::Value::String(text) => text,
            other => other.to_string(),
        })
        .collect())
}

#[cfg(feature = "catalog")]
macro_rules! shards {
    ($($set:literal),*) => {
        &[$(
            (concat!($set, "-a"), include_str!(concat!("../catalog/", $set, "-a.json"))),
            (concat!($set, "-b"), include_str!(concat!("../catalog/", $set, "-b.json"))),
            (concat!($set, "-c"), include_str!(concat!("../catalog/", $set, "-c.json"))),
            (concat!($set, "-d"), include_str!(concat!("../catalog/", $set, "-d.json"))),
            (concat!($set, "-e"), include_str!(concat!("../catalog/", $set, "-e.json"))),
            (concat!($set, "-f"), include_str!(concat!("../catalog/", $set, "-f.json"))),
            (concat!($set, "-g"), include_str!(concat!("../catalog/", $set, "-g.json"))),
            (concat!($set, "-h"), include_str!(concat!("../catalog/", $set, "-h.json"))),
            (concat!($set, "-i"), include_str!(concat!("../catalog/", $set, "-i.json"))),
            (concat!($set, "-j"), include_str!(concat!("../catalog/", $set, "-j.json"))),
            (concat!($set, "-k"), include_str!(concat!("../catalog/", $set, "-k.json"))),
            (concat!($set, "-l"), include_str!(concat!("../catalog/", $set, "-l.json"))),
            (concat!($set, "-m"), include_str!(concat!("../catalog/", $set, "-m.json"))),
            (concat!($set, "-n"), include_str!(concat!("../catalog/", $set, "-n.json"))),
            (concat!($set, "-o"), include_str!(concat!("../catalog/", $set, "-o.json"))),
            (concat!($set, "-p"), include_str!(concat!("../catalog/", $set, "-p.json"))),
            (concat!($set, "-q"), include_str!(concat!("../catalog/", $set, "-q.json"))),
            (concat!($set, "-r"), include_str!(concat!("../catalog/", $set, "-r.json"))),
            (concat!($set, "-s"), include_str!(concat!("../catalog/", $set, "-s.json"))),
            (concat!($set, "-t"), include_str!(concat!("../catalog/", $set, "-t.json"))),
            (concat!($set, "-u"), include_str!(concat!("../catalog/", $set, "-u.json"))),
            (concat!($set, "-v"), include_str!(concat!("../catalog/", $set, "-v.json"))),
            (concat!($set, "-w"), include_str!(concat!("../catalog/", $set, "-w.json"))),
            (concat!($set, "-x"), include_str!(concat!("../catalog/", $set, "-x.json"))),
            (concat!($set, "-y"), include_str!(concat!("../catalog/", $set, "-y.json"))),
            (concat!($set, "-z"), include_str!(concat!("../catalog/", $set, "-z.json"))),
        )*]
    };
}

#[cfg(feature = "catalog")]
const FILES: &[(&str, &str)] = shards!("ui-outline", "ui-filled", "flag-4x3", "flag-1x1");
#[cfg(not(feature = "catalog"))]
const FILES: &[(&str, &str)] = &[];

#[cfg(feature = "catalog")]
const INDEXES: &[(&str, &str)] = &[
    ("ui", include_str!("../catalog/ui-index.json")),
    ("flag", include_str!("../catalog/flag-index.json")),
];
#[cfg(not(feature = "catalog"))]
const INDEXES: &[(&str, &str)] = &[];

/// Whether this build carries the bundled artwork.
pub const BUNDLED: bool = cfg!(feature = "catalog");

pub(crate) struct Catalog {
    shards: Vec<OnceLock<HashMap<String, Artwork>>>,
    entries: Vec<OnceLock<Vec<Entry>>>,
}

impl Default for Catalog {
    fn default() -> Self {
        Self {
            shards: FILES.iter().map(|_| OnceLock::new()).collect(),
            entries: INDEXES.iter().map(|_| OnceLock::new()).collect(),
        }
    }
}

impl Catalog {
    pub fn find(&self, pack: &str, name: &str, variant: &str) -> Option<Artwork> {
        if !is_slug(name) || !variants(pack)?.contains(&variant) || pack == "brand" {
            return None;
        }
        let artwork = if pack == "flag" && variant == WIDE_FLAG {
            "4x3"
        } else {
            variant
        };
        let first = name.as_bytes()[0];
        let shard = if first.is_ascii_digit() { '0' } else { first as char };
        let file = format!("{pack}-{artwork}-{shard}");
        let index = FILES.iter().position(|(f, _)| *f == file)?;
        let shard = self.shards[index].get_or_init(|| read_shard(FILES[index].1));
        shard.get(name).cloned()
    }

    pub fn entries(&self, pack: &str) -> &[Entry] {
        let Some(index) = INDEXES.iter().position(|(p, _)| *p == pack) else {
            return &[];
        };
        self.entries[index].get_or_init(|| {
            let mut entries: Vec<Entry> = serde_json::from_str(INDEXES[index].1).unwrap_or_default();
            if pack == "flag" {
                for entry in &mut entries {
                    if entry.variants.iter().any(|v| v == "4x3") {
                        entry.variants.push(WIDE_FLAG.to_owned());
                    }
                }
            }
            entries
        })
    }
}

// Each name maps to its root attributes and the markup inside. The bundled files
// were checked when they were imported.
fn read_shard(source: &str) -> HashMap<String, Artwork> {
    let parsed: HashMap<String, (serde_json::Map<String, serde_json::Value>, String)> =
        serde_json::from_str(source).unwrap_or_default();
    parsed
        .into_iter()
        .map(|(name, (attributes, body))| {
            let attributes = attributes
                .into_iter()
                .filter_map(|(k, v)| v.as_str().map(|v| (k, v.to_owned())))
                .collect();
            (name, Artwork { attributes, body })
        })
        .collect()
}

pub(crate) fn is_slug(name: &str) -> bool {
    let bytes = name.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= 100
        && (bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit())
        && bytes
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'_' || *b == b'-')
}

#[cfg(all(test, feature = "catalog"))]
mod tests {
    use super::*;

    #[test]
    fn every_bundled_file_reads() {
        for (file, source) in FILES {
            assert!(!read_shard(source).is_empty(), "{file}");
        }
        let catalog = Catalog::default();
        assert!(catalog.entries("ui").len() > 5000);
        assert!(catalog.entries("flag").iter().any(|e| e.name == "flag:bd"));
        assert!(catalog.find("ui", "search", "outline").is_some());
        assert!(catalog.find("flag", "bd", WIDE_FLAG).is_some());
        assert!(catalog.find("flag", "bd", "outline").is_none());
        assert!(catalog.find("ui", "../x", "outline").is_none());
    }
}
