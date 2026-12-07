//! A three-way merge of the workspace `Cargo.toml`: the application's, the
//! installed release's and the new release's.
//!
//! Key by key, at every depth:
//!
//! - the application left it as the installed release had it: the new
//!   release's is taken (a bumped dependency arrives; one the framework
//!   dropped goes);
//! - the release left it as it was: the application's stays (its own
//!   dependencies, members and profiles);
//! - both changed it: in `workspace.dependencies`, and for the workspace's
//!   `rust-version` and `edition`, the release wins, because the framework's
//!   code needs them, unless the release dropped the key, which the
//!   application then keeps; anywhere else the application's stays. Either
//!   way it is noted.
//!
//! Arrays (`members`, a feature list) are values, compared whole. The
//! application's file is edited in place, so its comments, order and layout
//! stay.

use toml_edit::{DocumentMut, TableLike};

/// The merged file, or `None` when it would not change, and a note per conflict.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CargoMerge {
    pub merged: Option<String>,
    pub notes: Vec<String>,
}

/// Where the release's value wins a conflict.
const RELEASE_WINS: &[&str] = &[
    "workspace.dependencies.",
    "workspace.package.rust-version",
    "workspace.package.edition",
];

/// # Errors
/// When one of the three is not TOML, naming which.
pub fn merge_cargo(local: &str, old: &str, new: &str) -> Result<CargoMerge, String> {
    let parse = |text: &str, which: &str| {
        text.parse::<toml::Table>()
            .map_err(|_| format!("{which} Cargo.toml is not valid TOML"))
    };
    let (l, o, n) = (
        parse(local, "this application's")?,
        parse(old, "the installed release's")?,
        parse(new, "the new release's")?,
    );
    let mut document = local
        .parse::<DocumentMut>()
        .map_err(|_| "this application's Cargo.toml is not valid TOML".to_owned())?;
    let release = new
        .parse::<DocumentMut>()
        .map_err(|_| "the new release's Cargo.toml is not valid TOML".to_owned())?;
    let mut notes = Vec::new();
    merge_tables(
        document.as_table_mut(),
        Some(release.as_table()),
        &l,
        &o,
        &n,
        "",
        &mut notes,
    );
    let merged = document.to_string();
    Ok(CargoMerge {
        merged: (merged != local).then_some(merged),
        notes,
    })
}

fn merge_tables(
    edit: &mut dyn TableLike,
    release: Option<&dyn TableLike>,
    l: &toml::Table,
    o: &toml::Table,
    n: &toml::Table,
    path: &str,
    notes: &mut Vec<String>,
) {
    let empty = toml::Table::new();
    let mut keys: Vec<&String> = l.keys().collect();
    keys.extend(n.keys().filter(|k| !l.contains_key(*k)));
    keys.extend(o.keys().filter(|k| !l.contains_key(*k) && !n.contains_key(*k)));
    for key in keys {
        let here = match path {
            "" => key.clone(),
            _ => format!("{path}.{key}"),
        };
        let (lv, ov, nv) = (l.get(key), o.get(key), n.get(key));
        if lv == ov {
            // Unchanged by both stays as the application wrote it.
            if nv != lv {
                take(edit, release, key);
            }
            continue;
        }
        if nv == ov || lv == nv {
            continue;
        }
        if let (Some(toml::Value::Table(lt)), Some(ot), Some(nt)) = (lv, table(ov, &empty), table(nv, &empty))
            && let Some(sub) = edit.get_mut(key).and_then(|i| i.as_table_like_mut())
        {
            let release_sub = release.and_then(|r| r.get(key)).and_then(|i| i.as_table_like());
            merge_tables(sub, release_sub, lt, ot, nt, &here, notes);
            continue;
        }
        let wins = RELEASE_WINS.iter().any(|w| {
            if w.ends_with('.') {
                here.starts_with(w)
            } else {
                here == *w
            }
        });
        if wins && nv.is_some() {
            notes.push(format!(
                "{here}: the release's {} replaced this application's {}.",
                show(nv),
                show(lv)
            ));
            take(edit, release, key);
        } else {
            // Including a key the application removed: it stays removed.
            notes.push(format!(
                "{here}: kept this application's {}; the release has {}.",
                show(lv),
                show(nv)
            ));
        }
    }
}

/// A table, or an empty one for nothing; `None` for any other value.
fn table<'a>(value: Option<&'a toml::Value>, empty: &'a toml::Table) -> Option<&'a toml::Table> {
    match value {
        None => Some(empty),
        Some(toml::Value::Table(t)) => Some(t),
        Some(_) => None,
    }
}

/// Make `key` what the release has: its item, or gone.
fn take(edit: &mut dyn TableLike, release: Option<&dyn TableLike>, key: &str) {
    match release.and_then(|r| r.get(key)) {
        // Replaced where it stands, so the key keeps the comment above it.
        Some(item) => match edit.get_mut(key) {
            Some(slot) => *slot = item.clone(),
            None => {
                edit.insert(key, item.clone());
            }
        },
        None => {
            edit.remove(key);
        }
    }
}

fn show(value: Option<&toml::Value>) -> String {
    match value {
        None => "nothing".to_owned(),
        Some(toml::Value::String(s)) => format!("\"{s}\""),
        Some(v) => v.to_string(),
    }
}
