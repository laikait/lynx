//! Capabilities and roles, following LPHP: grants are data, and deciding runs no
//! code of its own. A filter may refuse what the roles allow, never the reverse.
//!
//! - A **capability** is a name such as `invoice.void`, declared by a module.
//! - A **role** is a named set of grants, which may inherit other roles.
//! - A **grant** is a capability, `invoice.*` for every one under `invoice.`, or
//!   `*` for all of them.
//!
//! An identity may also bring roles its provider keeps, with their grants (see
//! `Identity::stored_roles`). They count the same way.

use std::any::Any;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use lynx_core::{Error, Filters, HookKey, RequestContext, Result};

use crate::Identity;

/// Runs when the roles allow something, so that the module that owns the data
/// can refuse it for one record.
pub const AUTHORIZATION_DECISION: HookKey<Decision> = HookKey::new("authorization.decision");

type Subject = Arc<dyn Any + Send + Sync>;

/// One question the roles have answered yes to. It can only be turned into a no.
pub struct Decision {
    capability: String,
    identity: Identity,
    subject: Option<Subject>,
    refused: bool,
}

impl Decision {
    pub fn capability(&self) -> &str {
        &self.capability
    }

    pub fn identity(&self) -> &Identity {
        &self.identity
    }

    /// What the question is about, if the caller said and it is a `T`.
    pub fn subject<T: 'static>(&self) -> Option<&T> {
        self.subject.as_deref().and_then(|s| (s as &dyn Any).downcast_ref())
    }

    pub fn refuse(&mut self) {
        self.refused = true;
    }
}

/// A capability a module declared.
#[derive(Clone, Debug)]
pub struct Permission {
    pub module: &'static str,
    pub description: String,
}

/// A role a module declared.
#[derive(Clone, Debug)]
pub struct Role {
    pub module: &'static str,
    pub grants: Vec<String>,
    pub inherits: Vec<String>,
}

// Lowercase letters and digits in parts joined by ".", "_" or "-".
fn is_name(name: &str) -> bool {
    name.starts_with(|c: char| c.is_ascii_lowercase())
        && name
            .split(['.', '_', '-'])
            .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit()))
}

fn is_grant(grant: &str) -> bool {
    grant == "*" || is_name(grant.strip_suffix(".*").unwrap_or(grant))
}

// `invoice.*` covers `invoice.void` and not `invoices.void`.
fn covers(grant: &str, capability: &str) -> bool {
    grant == "*"
        || grant == capability
        || grant
            .strip_suffix('*')
            .is_some_and(|prefix| prefix.ends_with('.') && capability.starts_with(prefix))
}

/// Everything modules declared, collected during registration.
#[derive(Default)]
pub struct Access {
    permissions: BTreeMap<String, Permission>,
    roles: BTreeMap<String, Role>,
}

impl Access {
    pub fn capability(&mut self, module: &'static str, name: &str, description: &str) -> Result<()> {
        if !is_name(name) {
            return Err(Error::boot(format!(
                "module {module}: \"{name}\" is not a capability name"
            )));
        }
        let permission = Permission {
            module,
            description: description.to_owned(),
        };
        if let Some(other) = self.permissions.insert(name.to_owned(), permission) {
            return Err(Error::boot(format!(
                "capability \"{name}\" is declared by both {} and {module}",
                other.module
            )));
        }
        Ok(())
    }

    pub fn role(&mut self, module: &'static str, name: &str, role: Role) -> Result<()> {
        if !is_name(name) {
            return Err(Error::boot(format!("module {module}: \"{name}\" is not a role name")));
        }
        if let Some(bad) = role.grants.iter().find(|g| !is_grant(g)) {
            return Err(Error::boot(format!("role {name} cannot grant \"{bad}\"")));
        }
        if let Some(other) = self.roles.insert(name.to_owned(), role) {
            return Err(Error::boot(format!(
                "role \"{name}\" is declared by both {} and {module}",
                other.module
            )));
        }
        Ok(())
    }

    pub fn has_role(&self, name: &str) -> bool {
        self.roles.contains_key(name)
    }

    // A role's own grants and everything it inherits.
    fn flatten<'a>(&'a self, name: &'a str, path: &mut Vec<&'a str>, into: &mut BTreeSet<String>) -> Result<()> {
        if path.contains(&name) {
            path.push(name);
            return Err(Error::boot(format!("roles inherit each other: {}", path.join(" -> "))));
        }
        let Some(role) = self.roles.get(name) else {
            let from = path.last().copied().unwrap_or_default();
            return Err(Error::boot(format!(
                "role {from} inherits \"{name}\", which nothing declares"
            )));
        };
        path.push(name);
        into.extend(role.grants.iter().cloned());
        for parent in &role.inherits {
            self.flatten(parent, path, into)?;
        }
        path.pop();
        Ok(())
    }
}

/// Answers whether an identity may do something. Frozen at boot.
pub struct Authorizer {
    access: Access,
    // Each role with its inherited grants.
    flattened: BTreeMap<String, BTreeSet<String>>,
    filters: Arc<Filters>,
}

impl Authorizer {
    pub fn new(access: Access, filters: Arc<Filters>) -> Result<Self> {
        let mut flattened = BTreeMap::new();
        for name in access.roles.keys() {
            let mut grants = BTreeSet::new();
            access.flatten(name, &mut Vec::new(), &mut grants)?;
            flattened.insert(name.clone(), grants);
        }
        Ok(Self {
            access,
            flattened,
            filters,
        })
    }

    pub fn permissions(&self) -> impl Iterator<Item = (&str, &Permission)> {
        self.access.permissions.iter().map(|(n, p)| (n.as_str(), p))
    }

    pub fn roles(&self) -> impl Iterator<Item = (&str, &Role)> {
        self.access.roles.iter().map(|(n, r)| (n.as_str(), r))
    }

    pub fn has_capability(&self, name: &str) -> bool {
        self.access.permissions.contains_key(name)
    }

    pub fn has_role(&self, name: &str) -> bool {
        self.access.roles.contains_key(name)
    }

    /// Whether `name` may name a role or a capability.
    pub fn is_name(name: &str) -> bool {
        is_name(name)
    }

    /// Whether `text` can be a token's scope: a capability name, `invoice.*` or `*`.
    pub fn is_scope(text: &str) -> bool {
        is_grant(text)
    }

    /// Whether the scope covers at least one declared capability: one that
    /// covers none is a typo, and would give a token that can do nothing.
    pub fn scope_is_used(&self, scope: &str) -> bool {
        self.access
            .permissions
            .keys()
            .any(|capability| covers(scope, capability))
    }

    // A role nothing declares grants nothing. A token's scopes only narrow: what
    // they cover and the roles do not is still refused.
    fn granted(&self, identity: &Identity, capability: &str) -> bool {
        let declared = identity
            .roles
            .iter()
            .filter_map(|role| self.flattened.get(role))
            .flatten();
        let by_role = declared
            .chain(identity.stored_roles.values().flatten())
            .any(|grant| covers(grant, capability));
        by_role
            && identity
                .scopes
                .as_ref()
                .is_none_or(|scopes| scopes.iter().any(|scope| covers(scope, capability)))
    }

    /// The declared capabilities a declared role grants, what it inherits included.
    /// `None` when no module declares the role.
    pub fn role_capabilities(&self, role: &str) -> Option<Vec<&str>> {
        let grants = self.flattened.get(role)?;
        Some(
            self.access
                .permissions
                .keys()
                .map(String::as_str)
                .filter(|capability| grants.iter().any(|grant| covers(grant, capability)))
                .collect(),
        )
    }

    /// The declared capabilities this identity's roles cover.
    pub fn capabilities_for(&self, identity: &Identity) -> Vec<&str> {
        self.access
            .permissions
            .keys()
            .map(String::as_str)
            .filter(|capability| self.granted(identity, capability))
            .collect()
    }

    // Asking about a capability nothing declares is a mistake, not a "no".
    async fn decide(
        &self,
        ctx: &RequestContext,
        identity: &Identity,
        capability: &str,
        subject: Option<Subject>,
    ) -> Result<bool> {
        if !self.has_capability(capability) {
            return Err(Error::internal(format!(
                "nothing declares the capability \"{capability}\""
            )));
        }
        // Filters are not asked about what the roles already refuse.
        if !self.granted(identity, capability) {
            return Ok(false);
        }
        if !self.filters.has(AUTHORIZATION_DECISION) {
            return Ok(true);
        }
        let decision = Decision {
            capability: capability.to_owned(),
            identity: identity.clone(),
            subject,
            refused: false,
        };
        let decision = self.filters.apply(AUTHORIZATION_DECISION, ctx, decision).await?;
        Ok(!decision.refused)
    }

    pub async fn allows(&self, ctx: &RequestContext, identity: &Identity, capability: &str) -> Result<bool> {
        self.decide(ctx, identity, capability, None).await
    }

    /// `allows`, about one particular thing.
    pub async fn allows_on<S: Send + Sync + 'static>(
        &self,
        ctx: &RequestContext,
        identity: &Identity,
        capability: &str,
        subject: Arc<S>,
    ) -> Result<bool> {
        self.decide(ctx, identity, capability, Some(subject)).await
    }

    /// An error unless allowed: 401 for a guest, who may log in and try again,
    /// and 403 for anybody else.
    pub async fn authorize(&self, ctx: &RequestContext, identity: &Identity, capability: &str) -> Result<()> {
        self.require(
            identity,
            capability,
            self.decide(ctx, identity, capability, None).await?,
        )
    }

    /// `authorize`, about one particular thing.
    pub async fn authorize_on<S: Send + Sync + 'static>(
        &self,
        ctx: &RequestContext,
        identity: &Identity,
        capability: &str,
        subject: Arc<S>,
    ) -> Result<()> {
        let allowed = self.decide(ctx, identity, capability, Some(subject)).await?;
        self.require(identity, capability, allowed)
    }

    fn require(&self, identity: &Identity, capability: &str, allowed: bool) -> Result<()> {
        match (allowed, identity.is_guest()) {
            (true, _) => Ok(()),
            (false, true) => Err(Error::http(401, "You need to be logged in.")),
            (false, false) => Err(Error::http(
                403,
                format!("This account does not have \"{capability}\"."),
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grants_cover_whole_parts_only() {
        assert!(covers("*", "invoice.void"));
        assert!(covers("invoice.void", "invoice.void"));
        assert!(covers("invoice.*", "invoice.void"));
        assert!(covers("invoice.*", "invoice.line.add"));
        assert!(!covers("invoice.*", "invoices.void"));
        assert!(!covers("invoice.*", "invoice"));
        assert!(!covers("invoice*", "invoice.void"));
        assert!(!covers("invoice", "invoice.void"));
    }

    #[test]
    fn names_and_grants_are_checked() {
        for good in ["invoice", "invoice.void", "a-b_c.d2"] {
            assert!(is_name(good) && is_grant(good), "{good}");
        }
        for bad in ["", "Invoice", "2fa", "invoice.", ".void", "a..b", "a b", "é"] {
            assert!(!is_name(bad), "{bad}");
        }
        assert!(is_grant("*") && is_grant("invoice.*"));
        assert!(!is_grant("invoice*") && !is_grant("*.void") && !is_grant("**"));
        assert!(!is_name("invoice.*"));
    }

    fn role(grants: &[&str], inherits: &[&str]) -> Role {
        Role {
            module: "Test",
            grants: grants.iter().map(|g| (*g).to_owned()).collect(),
            inherits: inherits.iter().map(|r| (*r).to_owned()).collect(),
        }
    }

    #[test]
    fn roles_must_exist_and_not_go_round_in_circles() {
        for roles in [
            vec![("a", role(&[], &["missing"]))],
            vec![("a", role(&[], &["b"])), ("b", role(&[], &["a"]))],
            vec![("a", role(&[], &["a"]))],
        ] {
            let mut access = Access::default();
            for (name, role) in roles {
                access.role("Test", name, role).unwrap();
            }
            assert!(Authorizer::new(access, Arc::default()).is_err());
        }

        // Two paths to one role are not a circle.
        let mut access = Access::default();
        access.role("Test", "base", role(&["x"], &[])).unwrap();
        access.role("Test", "left", role(&[], &["base"])).unwrap();
        access.role("Test", "top", role(&[], &["left", "base"])).unwrap();
        assert!(Authorizer::new(access, Arc::default()).is_ok());
    }
}
