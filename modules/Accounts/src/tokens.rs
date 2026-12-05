//! API tokens of accounts. A token acts as its account, with all its roles, until
//! it expires, is revoked, or the account is suspended. Changing the password
//! does not end it.

use std::sync::Arc;

use lynx::{
    Account, BoxFuture, Error, Input, Query, Result, TokenProvider, UserProvider, Value, generate_token,
    token_fingerprint,
};
use serde::Deserialize;

use crate::{Accounts, id_of, normalised, now, utc};

const TABLE: &str = "account_tokens";
const DEFAULT_DAYS: u32 = 90;
const LONGEST_NAME: usize = 100;

/// A token as `tokens` reports it. The token itself cannot be shown again.
#[derive(Deserialize)]
pub struct ListedToken {
    pub id: i64,
    pub name: String,
    /// Seconds since 1970.
    pub created_at: i64,
    pub expires_at: Option<i64>,
}

impl Accounts {
    /// A new token for an account, to be handed over now: only its fingerprint
    /// is kept. With no `days` it does not expire.
    pub async fn create_token(&self, email: &str, name: &str, days: Option<u32>) -> Result<String> {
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
        Query::table(TABLE).insert(&mut self.db()?, row).await?;
        Ok(token)
    }

    /// An account's tokens, expired ones too, oldest first.
    pub async fn tokens(&self, email: &str) -> Result<Vec<ListedToken>> {
        let account = self.existing(email).await?;
        let query = Query::table(TABLE)
            .select(&["id", "name", "created_at", "expires_at"])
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
                .filter("fingerprint", "=", token_fingerprint(token))
                .filter_any(|any| any.filter_null("expires_at").filter("expires_at", ">", now));
            match query.value(&mut self.db()?, "account_id").await? {
                Some(Value::Int(id)) => self.by_id(&id.to_string()).await,
                _ => Ok(None),
            }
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
    let token = accounts.create_token(email, name, days).await?;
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
        println!(
            "{:<6} made {} UTC  {until:<28} {}",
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
