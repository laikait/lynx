//! Registration order: `Shared` first, then by name, moved only where a
//! dependency forces it.

use lynx_core::{Error, Result};

pub(crate) const SHARED: &str = "Shared";

pub(crate) struct Declared<'a> {
    pub id: &'a str,
    pub version: &'a str,
    pub requires: &'a [(String, String)],
}

/// Indexes into `modules`, in registration order.
pub(crate) fn order(modules: &[Declared<'_>], disabled: &[String]) -> Result<Vec<usize>> {
    for module in modules {
        parse(module.version, true).ok_or_else(|| {
            Error::boot(format!(
                "module {} has version \"{}\", not MAJOR.MINOR.PATCH",
                module.id, module.version
            ))
        })?;
        for (needed, constraint) in module.requires {
            if module.id == SHARED {
                return Err(Error::boot("Shared may not depend on any module"));
            }
            if disabled.contains(needed) {
                return Err(Error::boot(format!(
                    "{} requires {needed}, which is disabled",
                    module.id
                )));
            }
            let found = modules
                .iter()
                .find(|m| m.id == needed)
                .ok_or_else(|| Error::boot(format!("{} requires {needed}, which is not installed", module.id)))?;
            if !satisfies(found.version, constraint)? {
                return Err(Error::boot(format!(
                    "{} requires {needed} {constraint}, but {} is installed",
                    module.id, found.version
                )));
            }
        }
    }

    let mut waiting: Vec<usize> = (0..modules.len()).collect();
    waiting.sort_by_key(|&i| (modules[i].id != SHARED, modules[i].id));
    let mut placed: Vec<usize> = Vec::new();
    while !waiting.is_empty() {
        let ready = waiting.iter().position(|&i| {
            modules[i]
                .requires
                .iter()
                .all(|(needed, _)| placed.iter().any(|&p| modules[p].id == needed))
        });
        let Some(ready) = ready else {
            let names: Vec<&str> = waiting.iter().map(|&i| modules[i].id).collect();
            return Err(Error::boot(format!("circular dependency among: {}", names.join(", "))));
        };
        placed.push(waiting.remove(ready));
    }
    Ok(placed)
}

// A bare partial version such as "1.2" is refused as ambiguous.
fn satisfies(version: &str, constraint: &str) -> Result<bool> {
    if constraint == "*" {
        return Ok(true);
    }
    let bad = || Error::boot(format!("\"{constraint}\" is not a version constraint"));
    let found = parse(version, true).ok_or_else(bad)?;
    if let Some(base) = constraint.strip_prefix('^') {
        let low = parse(base, false).ok_or_else(bad)?;
        let high = match low {
            [0, 0, patch] if base.matches('.').count() == 2 => [0, 0, patch + 1],
            [0, minor, _] => [0, minor + 1, 0],
            [major, ..] => [major + 1, 0, 0],
        };
        return Ok(found >= low && found < high);
    }
    if let Some(base) = constraint.strip_prefix('~') {
        let low = parse(base, false).ok_or_else(bad)?;
        let high = if base.matches('.').count() == 2 {
            [low[0], low[1] + 1, 0]
        } else {
            [low[0] + 1, 0, 0]
        };
        return Ok(found >= low && found < high);
    }
    Ok(found == parse(constraint, true).ok_or_else(bad)?)
}

fn parse(version: &str, exact: bool) -> Option<[u64; 3]> {
    let parts: Vec<&str> = version.split('.').collect();
    if parts.len() > 3 || (exact && parts.len() != 3) || parts.len() < 2 {
        return None;
    }
    let mut numbers = [0; 3];
    for (slot, part) in numbers.iter_mut().zip(&parts) {
        *slot = part.parse().ok()?;
    }
    Some(numbers)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn declared<'a>(id: &'a str, requires: &'a [(String, String)]) -> Declared<'a> {
        Declared {
            id,
            version: "1.2.0",
            requires,
        }
    }

    fn on(module: &str, constraint: &str) -> Vec<(String, String)> {
        vec![(module.to_owned(), constraint.to_owned())]
    }

    #[test]
    fn a_dependency_moves_only_the_module_that_has_to_wait() {
        let alpha = on("Zulu", "^1.0");
        let modules = [
            declared("Alpha", &alpha),
            declared("Shared", &[]),
            declared("Mike", &[]),
            declared("Zulu", &[]),
        ];

        let ids: Vec<&str> = order(&modules, &[])
            .unwrap()
            .into_iter()
            .map(|i| modules[i].id)
            .collect();

        assert_eq!(ids, ["Shared", "Mike", "Zulu", "Alpha"]);
    }

    #[test]
    fn missing_disabled_circular_and_mismatched_dependencies_fail() {
        let b = on("B", "*");
        let a = on("A", "*");
        let old = on("B", "^2.0");

        assert!(order(&[declared("A", &b)], &[]).is_err());
        assert!(order(&[declared("A", &b)], &["B".to_owned()]).is_err());
        assert!(order(&[declared("A", &b), declared("B", &a)], &[]).is_err());
        assert!(order(&[declared("A", &old), declared("B", &[])], &[]).is_err());
    }

    #[test]
    fn constraints_follow_composer() {
        assert!(satisfies("1.9.0", "^1.2").unwrap());
        assert!(!satisfies("2.0.0", "^1.2").unwrap());
        assert!(!satisfies("0.4.0", "^0.3").unwrap());
        assert!(!satisfies("1.3.0", "~1.2.3").unwrap());
        assert!(satisfies("1.2.0", "1.2").is_err());
    }
}
