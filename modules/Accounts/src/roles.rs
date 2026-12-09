//! Roles kept in the database, as in LPHP: made and changed without building the
//! application again. Modules still say what can be allowed; such a role is a set
//! of those capabilities, each named in full.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use lynx::{Authorizer, Database, Error, Input, Query, Result, Value};

use crate::Accounts;

pub(crate) const DEFINITIONS: &str = "account_role_definitions";
pub(crate) const HELD: &str = "account_database_roles";
const LONGEST_NAME: usize = 40;

/// A role kept in the database.
pub struct StoredRole {
    pub name: String,
    /// Everything it was given, also what no enabled module declares now.
    pub capabilities: Vec<String>,
}

fn split(capabilities: &str) -> impl Iterator<Item = &str> {
    capabilities.split(',').map(str::trim).filter(|c| !c.is_empty())
}

fn stored(row: &lynx::Row) -> Result<StoredRole> {
    Ok(StoredRole {
        name: row.text("role")?.to_owned(),
        capabilities: split(row.text("capabilities")?).map(str::to_owned).collect(),
    })
}

impl Accounts {
    /// Makes a database role, or replaces what it holds. Accounts that have it
    /// get the change on their next request.
    pub async fn save_role(&self, name: &str, capabilities: &[&str]) -> Result<()> {
        if name.len() > LONGEST_NAME || !Authorizer::is_name(name) {
            return Err(Error::internal(format!(
                "\"{name}\" is not a role name: lowercase letters and digits, joined by \".\", \"_\" or \"-\", \
                 at most {LONGEST_NAME} characters"
            )));
        }
        if self.authorizer.has_role(name) {
            return Err(Error::internal(format!(
                "a module declares the role \"{name}\"; change it there"
            )));
        }
        let wanted: BTreeSet<&str> = capabilities
            .iter()
            .map(|c| c.trim())
            .filter(|c| !c.is_empty())
            .collect();
        if wanted.is_empty() {
            return Err(Error::internal(
                "name at least one capability, or delete the role instead",
            ));
        }
        if let Some(unknown) = wanted.iter().find(|c| !self.authorizer.has_capability(c)) {
            return Err(Error::internal(format!(
                "nothing declares the capability \"{unknown}\"; auth:access lists them"
            )));
        }
        let joined = wanted.into_iter().collect::<Vec<_>>().join(",");
        let mut db = self.db()?;
        let row = vec![("role", name.into()), ("capabilities", joined.as_str().into())];
        match Query::table(DEFINITIONS).insert(&mut db, row).await {
            Err(Error::Duplicate(_)) => {
                let existing = Query::table(DEFINITIONS).filter("role", "=", name);
                let changes = vec![("capabilities", joined.into())];
                existing.update(&mut db, changes).await.map(drop)
            }
            inserted => inserted.map(drop),
        }
    }

    /// Every database role, by name.
    pub async fn stored_roles(&self) -> Result<Vec<StoredRole>> {
        let query = Query::table(DEFINITIONS)
            .select(&["role", "capabilities"])
            .order_by("role");
        query.get(&mut self.db()?).await?.iter().map(stored).collect()
    }

    /// Removes a database role and takes it from every account that has it.
    pub async fn delete_role(&self, name: &str) -> Result<()> {
        let mut db = self.db()?;
        let role = || Query::table(DEFINITIONS).filter("role", "=", name);
        if !Authorizer::is_name(name) || role().delete(&mut db).await? == 0 {
            return Err(Error::internal(format!("there is no database role \"{name}\"")));
        }
        // So that a role made later under this name starts with nobody.
        let held = Query::table(HELD).filter("role", "=", name);
        held.delete(&mut db).await.map(drop)
    }

    /// The emails of the accounts that hold a role, declared or kept in the database.
    pub async fn holders(&self, role: &str) -> Result<Vec<String>> {
        let mut db = self.db()?;
        let table = if self.authorizer.has_role(role) {
            crate::ROLES
        } else {
            HELD
        };
        let ids = Query::table(table)
            .filter("role", "=", role)
            .column(&mut db, "account_id")
            .await?;
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let found = Query::table(crate::TABLE)
            .select(&["email"])
            .filter_in("id", ids)
            .order_by("email");
        found
            .get(&mut db)
            .await?
            .iter()
            .map(|row| row.text("email").map(str::to_owned))
            .collect()
    }

    pub(crate) async fn grant_stored(&self, account_id: i64, role: &str) -> Result<()> {
        let mut db = self.db()?;
        let defined = Query::table(DEFINITIONS).filter("role", "=", role);
        // The name is checked first: some databases compare without regard to case.
        if !Authorizer::is_name(role) || defined.count(&mut db).await? == 0 {
            return Err(Error::internal(format!(
                "no module declares the role \"{role}\", and there is no database role of that name"
            )));
        }
        let row = vec![("account_id", account_id.into()), ("role", role.into())];
        match Query::table(HELD).insert(&mut db, row).await {
            // Already held.
            Err(Error::Duplicate(_)) => Ok(()),
            inserted => inserted.map(drop),
        }
    }

    // The database roles of an account and what each grants now: only what an
    // enabled module declares, whatever the table says.
    pub(crate) async fn stored_grants(
        &self,
        db: &mut Database,
        account_id: i64,
    ) -> Result<BTreeMap<String, Vec<String>>> {
        let held = Query::table(HELD)
            .select(&["role"])
            .filter("account_id", "=", account_id);
        let mut grants = BTreeMap::new();
        for row in held.get(db).await? {
            grants.insert(row.text("role")?.to_owned(), Vec::new());
        }
        if grants.is_empty() {
            return Ok(grants);
        }
        let names: Vec<Value> = grants.keys().map(|name| name.as_str().into()).collect();
        let defined = Query::table(DEFINITIONS)
            .select(&["role", "capabilities"])
            .filter_in("role", names);
        for row in defined.get(db).await? {
            let role = stored(&row)?;
            if let Some(into) = grants.get_mut(&role.name) {
                *into = role.capabilities;
                into.retain(|c| self.authorizer.has_capability(c));
            }
        }
        Ok(grants)
    }
}

pub(crate) async fn set(input: Input, accounts: Arc<Accounts>) -> Result<()> {
    let (role, capabilities) = (input.required("role")?, input.required("capabilities")?);
    accounts
        .save_role(role, &split(capabilities).collect::<Vec<_>>())
        .await?;
    println!("saved the database role {role}");
    Ok(())
}

pub(crate) async fn list(_: Input, accounts: Arc<Accounts>) -> Result<()> {
    let roles = accounts.stored_roles().await?;
    if roles.is_empty() {
        println!("no database roles");
    }
    for role in roles {
        let shown: Vec<String> = role
            .capabilities
            .iter()
            .map(|c| match accounts.authorizer.has_capability(c) {
                true => c.clone(),
                false => format!("{c} (not declared now)"),
            })
            .collect();
        println!("{:<24} {}", role.name, shown.join(", "));
    }
    Ok(())
}

pub(crate) async fn delete(input: Input, accounts: Arc<Accounts>) -> Result<()> {
    let role = input.required("role")?;
    accounts.delete_role(role).await?;
    println!("deleted the database role {role}");
    Ok(())
}
