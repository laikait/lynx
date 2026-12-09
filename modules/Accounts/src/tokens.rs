//! API tokens of accounts. A token acts as its account, with all its roles, until
//! it expires, is revoked, or the account is suspended. Changing the password
//! does not end it. A token may be limited to some of what its account may do
//! (its scopes), never more.

use std::collections::BTreeSet;
use std::sync::Arc;

use lynx::{
    Account, Authorizer, BoxFuture, Error, Input, Query, Result, TokenProvider, UserProvider, generate_token,
    token_fingerprint,
};
use serde::Deserialize;

use crate::{Accounts, id_of, normalised, now, utc};

const TABLE: &str = "account_tokens";
const DEFAULT_DAYS: u32 = 90;
pub(crate) const LONGEST_NAME: usize = 100;

/// A token as `tokens` reports it. The token itself cannot be shown again.
#[derive(Deserialize)]
pub struct ListedToken {
    pub id: i64,
    pub name: String,
    /// Seconds since 1970.
    pub created_at: i64,
    pub expires_at: Option<i64>,
    /// What the token is limited to, separated by commas; none for all its account's access.
    pub scopes: Option<String>,
}

fn split(scopes: &str) -> impl Iterator<Item = &str> {
    scopes.split(',').map(str::trim).filter(|s| !s.is_empty())
}

impl Accounts {
    /// A new token for an account, to be handed over now: only its fingerprint
    /// is kept. With no `days` it does not expire.
    pub async fn create_token(&self, email: &str, name: &str, days: Option<u32>) -> Result<String> {
        self.insert_token(email, name, days, None).await
    }

    /// `create_token` for one that may do only what `scopes` cover, such as
    /// `orders.read` or `invoice.*`, and only if its account may too. At least
    /// one is needed, each must be a capability name, `name.*` or `*`, and each
    /// must cover something a module declares: a misspelt scope would give a
    /// token that can do nothing.
    pub async fn create_scoped_token(
        &self,
        email: &str,
        name: &str,
        days: Option<u32>,
        scopes: &[&str],
    ) -> Result<String> {
        let wanted: BTreeSet<&str> = scopes.iter().map(|s| s.trim()).filter(|s| !s.is_empty()).collect();
        if wanted.is_empty() {
            return Err(Error::internal(
                "name at least one scope, or make a token without any to give it all its account's access",
            ));
        }
        for scope in &wanted {
            if !Authorizer::is_scope(scope) {
                return Err(Error::internal(format!(
                    "\"{scope}\" is not a scope: a capability name, \"name.*\" or \"*\""
                )));
            }
            if !self.authorizer.scope_is_used(scope) {
                return Err(Error::internal(format!(
                    "no capability matches the scope \"{scope}\"; auth:access lists them"
                )));
            }
        }
        let joined = wanted.into_iter().collect::<Vec<_>>().join(",");
        self.insert_token(email, name, days, Some(joined)).await
    }

    async fn insert_token(&self, email: &str, name: &str, days: Option<u32>, scopes: Option<String>) -> Result<String> {
        let name = name.trim();
        if name.is_empty() || name.chars().count() > LONGEST_NAME {
            return Err(Error::internal(format!(
                "a token needs a name of 1 to {LONGEST_NAME} characters"
            )));
        }
        let account = self.existing(email).await?;
        let (token, created) = (generate_token()?, now()?);
        let mut row = vec![
            ("account_id", id_of(&account)?.into()),
            ("name", name.into()),
            ("fingerprint", token_fingerprint(&token).into()),
            ("created_at", created.into()),
        ];
        if let Some(days) = days {
            row.push(("expires_at", (created + i64::from(days) * 86400).into()));
        }
        if let Some(scopes) = scopes {
            row.push(("scopes", scopes.into()));
        }
        Query::table(TABLE).insert(&mut self.db()?, row).await?;
        Ok(token)
    }

    /// An account's tokens, expired ones too, oldest first.
    pub async fn tokens(&self, email: &str) -> Result<Vec<ListedToken>> {
        let account = self.existing(email).await?;
        let query = Query::table(TABLE)
            .select(&["id", "name", "created_at", "expires_at", "scopes"])
            .filter("account_id", "=", id_of(&account)?)
            .order_by("id");
        query.get_as(&mut self.db()?).await
    }

    /// Ends one token of an account at once.
    pub async fn revoke_token(&self, email: &str, id: i64) -> Result<()> {
        let account = self.existing(email).await?;
        let query = Query::table(TABLE)
            .filter("id", "=", id)
            .filter("account_id", "=", id_of(&account)?);
        if query.delete(&mut self.db()?).await? == 0 {
            return Err(Error::internal(format!("that account has no token {id}")));
        }
        Ok(())
    }
}

impl TokenProvider for Accounts {
    fn by_token<'a>(&'a self, token: &'a str) -> BoxFuture<'a, Result<Option<Account>>> {
        Box::pin(async move {
            let now = now()?;
            let query = Query::table(TABLE)
                .select(&["account_id", "scopes"])
                .filter("fingerprint", "=", token_fingerprint(token))
                .filter_any(|any| any.filter_null("expires_at").filter("expires_at", ">", now));
            let Some(row) = query.first(&mut self.db()?).await? else {
                return Ok(None);
            };
            let Some(mut account) = self.by_id(&row.int("account_id")?.to_string()).await? else {
                return Ok(None);
            };
            // No scopes in the row: all its account's access. Empty ones: none.
            if let Ok(scopes) = row.text("scopes") {
                account.identity.scopes = Some(split(scopes).map(str::to_owned).collect());
            }
            Ok(Some(account))
        })
    }
}

pub(crate) async fn create(input: Input, accounts: Arc<Accounts>) -> Result<()> {
    let (email, name) = (input.required("email")?, input.required("name")?);
    let days = match input.value("days") {
        Some(text) => text
            .parse::<u32>()
            .map_err(|_| Error::internal("--days takes a whole number, or 0 for a token that does not expire"))?,
        None => DEFAULT_DAYS,
    };
    let days = Some(days).filter(|d| *d > 0);
    let token = match input.value("scopes") {
        Some(scopes) => {
            let scopes: Vec<&str> = split(scopes).collect();
            accounts.create_scoped_token(email, name, days, &scopes).await?
        }
        None => accounts.create_token(email, name, days).await?,
    };
    // The token alone on standard output, so that a script can take it.
    println!("{token}");
    let until = match days {
        Some(days) => format!("It works for {days} days."),
        None => "It does not expire.".to_owned(),
    };
    eprintln!(
        "Token for {}, shown this once. {until} Keep it like a password.",
        normalised(email)
    );
    Ok(())
}

pub(crate) async fn list(input: Input, accounts: Arc<Accounts>) -> Result<()> {
    let tokens = accounts.tokens(input.required("email")?).await?;
    if tokens.is_empty() {
        println!("no tokens");
    }
    let now = now()?;
    for token in tokens {
        let until = match token.expires_at {
            None => "never expires".to_owned(),
            Some(at) if at <= now => format!("expired {} UTC", utc(at)),
            Some(at) => format!("expires {} UTC", utc(at)),
        };
        let scopes = match &token.scopes {
            Some(scopes) => format!("  [{scopes}]"),
            None => String::new(),
        };
        println!(
            "{:<6} made {} UTC  {until:<28} {}{scopes}",
            token.id,
            utc(token.created_at),
            token.name
        );
    }
    Ok(())
}

pub(crate) async fn revoke(input: Input, accounts: Arc<Accounts>) -> Result<()> {
    let (email, id) = (input.required("email")?, input.required("id")?);
    let id: i64 = id
        .parse()
        .map_err(|_| Error::internal("a token is named by its number, as accounts:token:list shows it"))?;
    accounts.revoke_token(email, id).await?;
    println!("revoked token {id} of {}", normalised(email));
    Ok(())
}
