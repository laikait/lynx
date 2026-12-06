//! Feature flags, as in LPHP: switch code on for some people before everyone.
//!
//! ```toml
//! # config/features.toml
//! dark-mode = true
//! old-search = false
//! new-checkout = { roles = ["staff"], percent = 10 }
//! ```
//!
//! A flag is `true`, `false`, or rules, **any one of which** switches it on:
//!
//! - `accounts`: identity ids;
//! - `roles`: role names the identity holds, declared or kept by the provider;
//! - `percent`: 0 to 100 of signed-in identities, chosen by a hash of the flag's
//!   name and the id, so the same person stays in or out on every request and on
//!   every machine, raising the number only adds people, and two flags at 10%
//!   reach different tenths. A guest has no id to hash, so a percentage never
//!   includes guests.
//!
//! A flag nobody configured is off. Rules that do not parse, and a route behind a
//! flag nobody configured, stop the boot, so that a typo cannot quietly switch a
//! feature off. The `feature.active` filter has the last word: an override kept in
//! a database, a query-string switch for staff.

use std::collections::BTreeMap;
use std::sync::Arc;

use lynx_auth::{Auth, Identity};
use lynx_core::{Config, Error, Filters, HookKey, RequestContext, Result};
use serde_json::Value;
use sha2::{Digest, Sha256};

/// Applied to every answer, with the flag, the identity and what the rules said.
/// Whatever the filter returns is the answer.
pub const FEATURE_ACTIVE: HookKey<Feature> = HookKey::new("feature.active");

/// A flag's answer, for the `feature.active` filter.
#[derive(Clone, Debug)]
pub struct Feature {
    pub name: String,
    pub identity: Identity,
    pub active: bool,
}

/// What a flag says: on, off, or who it is on for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Flag {
    On,
    Off,
    Rules {
        accounts: Vec<String>,
        roles: Vec<String>,
        percent: u8,
    },
}

/// The flags of `features.*`, read and checked. Made at boot so that a mistake
/// stops it, and so that a route can be checked against them.
#[derive(Clone, Debug, Default)]
pub struct Flags(BTreeMap<String, Flag>);

const RULES: [&str; 3] = ["accounts", "roles", "percent"];

fn invalid(name: &str, why: impl std::fmt::Display) -> Error {
    Error::boot(format!("the feature flag \"{name}\" is not valid: {why}"))
}

fn strings(name: &str, key: &str, value: Option<&Value>) -> Result<Vec<String>> {
    let Some(value) = value else {
        return Ok(Vec::new());
    };
    let list = value
        .as_array()
        .ok_or_else(|| invalid(name, format!("{key} is a list")))?;
    list.iter()
        .map(|item| match item {
            Value::String(text) => Ok(text.clone()),
            Value::Number(number) if number.is_i64() || number.is_u64() => Ok(number.to_string()),
            _ => Err(invalid(name, format!("{key} holds strings"))),
        })
        .collect()
}

impl Flags {
    pub fn from_config(config: &Config) -> Result<Self> {
        let mut flags = BTreeMap::new();
        let Some(configured) = config.get("features") else {
            return Ok(Self(flags));
        };
        let table = configured
            .as_object()
            .ok_or_else(|| Error::boot("features is a table of flags"))?;
        for (name, rule) in table {
            flags.insert(name.clone(), Self::parse(name, rule)?);
        }
        Ok(Self(flags))
    }

    fn parse(name: &str, rule: &Value) -> Result<Flag> {
        let plain = |c: char| c.is_ascii_alphanumeric() || "-_.".contains(c);
        if name.is_empty() || !name.chars().all(plain) {
            return Err(invalid(name, "a name is letters, digits and - _ ."));
        }
        let table = match rule {
            Value::Bool(true) => return Ok(Flag::On),
            Value::Bool(false) => return Ok(Flag::Off),
            Value::Object(table) => table,
            _ => return Err(invalid(name, "use true, false or a table of rules")),
        };
        if let Some(unknown) = table.keys().find(|key| !RULES.contains(&key.as_str())) {
            return Err(invalid(
                name,
                format!("\"{unknown}\" is not a rule; use {}", RULES.join(", ")),
            ));
        }
        let percent = match table.get("percent") {
            None => 0,
            Some(value) => value
                .as_i64()
                .and_then(|n| u8::try_from(n).ok())
                .filter(|n| *n <= 100)
                .ok_or_else(|| invalid(name, "percent is a whole number from 0 to 100"))?,
        };
        Ok(Flag::Rules {
            accounts: strings(name, "accounts", table.get("accounts"))?,
            roles: strings(name, "roles", table.get("roles"))?,
            percent,
        })
    }

    pub fn has(&self, name: &str) -> bool {
        self.0.contains_key(name)
    }

    pub fn get(&self, name: &str) -> Option<&Flag> {
        self.0.get(name)
    }

    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.0.keys().map(String::as_str)
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// What the rules say for `identity`, before any filter. A flag that is not
    /// there is off.
    pub fn says(&self, name: &str, identity: &Identity) -> bool {
        match self.0.get(name) {
            None | Some(Flag::Off) => false,
            Some(Flag::On) => true,
            Some(Flag::Rules {
                accounts,
                roles,
                percent,
            }) => {
                let holds = |role: &String| identity.roles.contains(role) || identity.stored_roles.contains_key(role);
                if roles.iter().any(holds) {
                    return true;
                }
                // A guest has no id to hash or to list.
                !identity.is_guest()
                    && (accounts.contains(&identity.id) || bucket(name, &identity.id) < u32::from(*percent))
            }
        }
    }
}

/// Which of 100 buckets an identity falls in for a flag: stable, and different for
/// each flag.
pub fn bucket(name: &str, id: &str) -> u32 {
    let mut hash = Sha256::new();
    hash.update(name.as_bytes());
    hash.update([0]);
    hash.update(id.as_bytes());
    let digest = hash.finalize();
    u32::from_be_bytes([digest[0], digest[1], digest[2], digest[3]]) % 100
}

/// What the flags were for the identity a page was made for, in its context, for
/// the template function `feature()`.
struct Evaluated(BTreeMap<String, bool>);

/// The feature flag service. Flags are `features.*`.
pub struct Features {
    flags: Flags,
    auth: Arc<Auth>,
    filters: Arc<Filters>,
}

impl Features {
    pub fn new(flags: Flags, auth: Arc<Auth>, filters: Arc<Filters>) -> Self {
        Self { flags, auth, filters }
    }

    pub fn flags(&self) -> &Flags {
        &self.flags
    }

    /// Whether the flag is on for whoever the request `ctx` belongs to.
    pub async fn active(&self, ctx: &RequestContext, name: &str) -> Result<bool> {
        let identity = self.auth.identity(ctx).await?;
        self.active_for(ctx, name, &identity).await
    }

    /// Whether the flag is on for `identity`, and the filter agrees.
    pub async fn active_for(&self, ctx: &RequestContext, name: &str, identity: &Identity) -> Result<bool> {
        let feature = Feature {
            name: name.to_owned(),
            identity: identity.clone(),
            active: self.flags.says(name, identity),
        };
        Ok(self.filters.apply(FEATURE_ACTIVE, ctx, feature).await?.active)
    }

    /// Every configured flag, for whoever the request belongs to.
    pub async fn all(&self, ctx: &RequestContext) -> Result<BTreeMap<String, bool>> {
        let identity = self.auth.identity(ctx).await?;
        let mut all = BTreeMap::new();
        for name in self.flags.names() {
            all.insert(name.to_owned(), self.active_for(ctx, name, &identity).await?);
        }
        Ok(all)
    }

    /// Works out every flag for the request and keeps it in its context, for
    /// [`Features::evaluated`]. Done before a template is rendered, since looking
    /// up who somebody is waits and a template does not. Does nothing without flags.
    pub async fn prepare(&self, ctx: &RequestContext) -> Result<()> {
        if !self.flags.is_empty() {
            ctx.insert(Evaluated(self.all(ctx).await?));
        }
        Ok(())
    }

    /// What [`Features::prepare`] kept, as the template variable `features`.
    pub fn evaluated(ctx: &RequestContext) -> Option<Value> {
        let kept = ctx.get::<Evaluated>()?;
        Some(Value::Object(
            kept.0
                .iter()
                .map(|(name, on)| (name.clone(), Value::Bool(*on)))
                .collect(),
        ))
    }
}

#[cfg(test)]
mod tests;
