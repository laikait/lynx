//! Proving that an account's email address is its owner's, by a link sent to it.
//! The same link, sent to another address, is how the address is changed: it
//! changes only once whoever reads mail there says so.

use std::sync::Arc;
use std::time::Duration;

use lynx::{
    Account, Encrypter, Error, Job, Limit, Mail, Mailer, Query, Queue, RateLimiter, RequestContext, Result, Urls,
    UserProvider,
};
use serde::{Deserialize, Serialize};

use crate::{Accounts, NEW_ACCOUNT, NewAccount, TABLE, id_of, normalised, now, revision};

// What a token is for, so that no other token of this application passes as one.
const PURPOSE: &str = "accounts.email-verification";
// How many links one account may ask for.
const LINKS: Limit = Limit {
    attempts: 3,
    window: Duration::from_secs(15 * 60),
};

// A link still to be made: what waits on the queue, and what the token says.
#[derive(Serialize, Deserialize)]
pub(crate) struct VerificationMail {
    account_id: i64,
    email: String,
    // For a change of address, the account's revision when it was asked for.
    // Whatever gives the account another one ends the link.
    replacing: Option<String>,
}

impl Job for VerificationMail {
    const NAME: &'static str = "accounts.email-verification";
}

#[derive(Serialize, Deserialize)]
struct Claims {
    link: VerificationMail,
    expires: i64,
}

// Tells the old address that it no longer is the account's.
#[derive(Serialize, Deserialize)]
pub(crate) struct ChangedMail {
    to: String,
    name: String,
    email: String,
}

impl Job for ChangedMail {
    const NAME: &'static str = "accounts.email-changed";
}

/// What a good token would do.
pub struct PendingEmail {
    pub account: Account,
    /// The address it proves.
    pub email: String,
    /// Whether that is a new address for the account.
    pub changes: bool,
}

#[derive(Deserialize)]
struct Address {
    email: String,
    verified_at: Option<i64>,
}

impl Accounts {
    // The address of the account of that id, and whether it is verified.
    pub(crate) async fn address(&self, id: i64) -> Result<Option<(String, bool)>> {
        let query = Query::table(TABLE)
            .select(&["email", "verified_at"])
            .filter("id", "=", id);
        let found: Option<Address> = query.first_as(&mut self.db()?).await?;
        Ok(found.map(|a| (a.email, a.verified_at.is_some())))
    }

    /// Whether the account of that id, as in `Identity::id`, has proven its
    /// address.
    pub async fn email_verified(&self, id: &str) -> Result<bool> {
        let Ok(id) = id.parse::<i64>() else {
            return Ok(false);
        };
        Ok(self.address(id).await?.is_some_and(|(_, verified)| verified))
    }

    async fn mark_verified(&self, id: i64, email: &str) -> Result<()> {
        // The first time is the one kept.
        let query = Query::table(TABLE)
            .filter("id", "=", id)
            .filter("email", "=", email)
            .filter_null("verified_at");
        let changes = vec![("verified_at", now()?.into())];
        query.update(&mut self.db()?, changes).await.map(drop)
    }

    // Gives the account its new address, which also logs it out everywhere and
    // ends links sent to the old one. `false` if the account has changed since
    // it was read, or another one has the address.
    async fn move_to(&self, account: &Account, email: &str) -> Result<bool> {
        let Some(read) = account.revision.as_deref() else {
            return Ok(false);
        };
        let unchanged = Query::table(TABLE)
            .filter("id", "=", id_of(account)?)
            .filter("revision", "=", read)
            .filter("active", "=", true);
        let changes = vec![
            ("email", email.into()),
            ("verified_at", now()?.into()),
            ("revision", revision()?.into()),
        ];
        match unchanged.update(&mut self.db()?, changes).await {
            Err(Error::Duplicate(_)) => Ok(false),
            updated => Ok(updated? > 0),
        }
    }
}

pub struct EmailVerification {
    accounts: Arc<Accounts>,
    encrypter: Arc<Encrypter>,
    mailer: Arc<Mailer>,
    urls: Arc<Urls>,
    queue: Arc<Queue>,
    limiter: Arc<RateLimiter>,
    minutes: u64,
}

impl EmailVerification {
    pub(crate) fn new(
        accounts: Arc<Accounts>,
        encrypter: Arc<Encrypter>,
        mailer: Arc<Mailer>,
        urls: Arc<Urls>,
        queue: Arc<Queue>,
        limiter: Arc<RateLimiter>,
        minutes: u64,
    ) -> Self {
        Self {
            accounts,
            encrypter,
            mailer,
            urls,
            queue,
            limiter,
            minutes,
        }
    }

    /// Whether a link can be made: it takes the application key (`APP_KEY`)
    /// and the site's address (`app.url`).
    pub fn available(&self) -> bool {
        self.encrypter.is_configured() && self.urls.has_address()
    }

    /// Mails the account of that address a link that verifies it. `false` if
    /// there is nothing to verify: no such account, a suspended one, or one
    /// verified already. With a queue the mail waits there.
    pub async fn send(&self, ctx: &RequestContext, email: &str) -> Result<bool> {
        self.require()?;
        let email = normalised(email);
        let Some(account) = self.accounts.by_login(&email).await?.filter(|a| a.active) else {
            return Ok(false);
        };
        if self.accounts.email_verified(&account.identity.id).await? {
            return Ok(false);
        }
        let link = VerificationMail {
            account_id: id_of(&account)?,
            email,
            replacing: None,
        };
        self.queue.push(ctx, &link).await?;
        Ok(true)
    }

    /// Mails a link to the new address of an account as it was just read. The
    /// address changes when the link is confirmed, and until then nothing does.
    /// Whether another account has it is not said here: the link will not work.
    /// `Error::Invalid` for something that is not an email address.
    ///
    /// The caller is to have made sure that the account's owner is asking.
    pub async fn request_change(&self, ctx: &RequestContext, account: &Account, email: &str) -> Result<()> {
        self.require()?;
        let NewAccount { email } = NEW_ACCOUNT.check(&NewAccount {
            email: normalised(email),
        })?;
        let Some(read) = account.revision.clone() else {
            return Err(Error::internal("this account has no revision to bind a link to"));
        };
        let link = VerificationMail {
            account_id: id_of(account)?,
            email,
            replacing: Some(read),
        };
        self.queue.push(ctx, &link).await
    }

    // Counted for each account, however it asks.
    pub(crate) async fn limit(&self, account_id: &str) -> Result<()> {
        self.limiter
            .attempt(&format!("email-verification:{account_id}"), LINKS)
            .await
            .map(drop)
    }

    fn require(&self) -> Result<()> {
        if self.available() {
            return Ok(());
        }
        Err(Error::internal("email verification needs APP_KEY and app.url"))
    }

    // The account a link is about, while it still applies to it.
    async fn applies(&self, link: &VerificationMail) -> Result<Option<Account>> {
        let found = self.accounts.by_id(&link.account_id.to_string()).await?;
        let Some(account) = found.filter(|a| a.active) else {
            return Ok(None);
        };
        let applies = match &link.replacing {
            // A link verifies one address: the one it was sent to.
            None => (self.accounts.address(link.account_id).await?).is_some_and(|(email, _)| email == link.email),
            Some(read) => account.revision.as_ref() == Some(read),
        };
        Ok(applies.then_some(account))
    }

    fn token(&self, link: &VerificationMail) -> Result<String> {
        let seconds = self.minutes.saturating_mul(60);
        let expires = now()?.saturating_add(i64::try_from(seconds).unwrap_or(i64::MAX));
        let link = VerificationMail {
            account_id: link.account_id,
            email: link.email.clone(),
            replacing: link.replacing.clone(),
        };
        let claims = serde_json::to_string(&Claims { link, expires }).map_err(Error::internal)?;
        self.encrypter.encrypt(&claims, PURPOSE)
    }

    // The job: the link is made, and the account looked at, when it is sent.
    pub(crate) async fn deliver(&self, link: VerificationMail) -> Result<()> {
        self.require()?;
        let Some(account) = self.applies(&link).await? else {
            return Ok(());
        };
        let address = self.urls.full("email.verify", &[("token", &self.token(&link)?)])?;
        let lasts = match (self.minutes / 60, self.minutes % 60) {
            (1, 0) => "1 hour".to_owned(),
            (hours @ 2.., 0) => format!("{hours} hours"),
            _ => format!("{} minutes", self.minutes),
        };
        let data = serde_json::json!({
            "name": account.identity.name,
            "link": address,
            "lasts": lasts,
            "changes": link.replacing.is_some(),
        });
        let mail = Mail::new()
            .to(&link.email)
            .subject("Confirm your email address")
            .view("@Accounts/emails/verify-email", data);
        self.mailer.send(&RequestContext::new(), mail).await?;
        Ok(())
    }

    pub(crate) async fn tell_old_address(&self, notice: ChangedMail) -> Result<()> {
        let data = serde_json::json!({ "name": notice.name, "email": notice.email });
        let mail = Mail::new()
            .to(&notice.to)
            .subject("Your email address was changed")
            .view("@Accounts/emails/email-changed", data);
        self.mailer.send(&RequestContext::new(), mail).await?;
        Ok(())
    }

    /// What the token would do, while it is still good: made here, not expired,
    /// the account not suspended, and nothing changed that it depends on.
    pub async fn check(&self, token: &str) -> Result<Option<PendingEmail>> {
        let Some(claims) = self.encrypter.decrypt(token, PURPOSE) else {
            return Ok(None);
        };
        let Ok(Claims { link, expires }) = serde_json::from_str(&claims) else {
            return Ok(None);
        };
        if now()? >= expires {
            return Ok(None);
        }
        let Some(account) = self.applies(&link).await? else {
            return Ok(None);
        };
        let changes = link.replacing.is_some();
        if changes && self.accounts.by_login(&link.email).await?.is_some() {
            return Ok(None);
        }
        Ok(Some(PendingEmail {
            account,
            email: link.email,
            changes,
        }))
    }

    /// Does what the token is for. A new address logs the account out everywhere
    /// and is told to the old one. `None` if the token is not good.
    pub async fn confirm(&self, ctx: &RequestContext, token: &str) -> Result<Option<PendingEmail>> {
        let Some(pending) = self.check(token).await? else {
            return Ok(None);
        };
        let id = id_of(&pending.account)?;
        if !pending.changes {
            // Confirming twice does no harm.
            self.accounts.mark_verified(id, &pending.email).await?;
            return Ok(Some(pending));
        }
        let Some((old, _)) = self.accounts.address(id).await? else {
            return Ok(None);
        };
        // Refused if another use of the link got there first.
        if !self.accounts.move_to(&pending.account, &pending.email).await? {
            return Ok(None);
        }
        let notice = ChangedMail {
            to: old,
            name: pending.account.identity.name.clone(),
            email: pending.email.clone(),
        };
        // The change is made: a notice that cannot be sent does not undo it.
        if let Err(error) = self.queue.push(ctx, &notice).await {
            tracing::error!(%error, "the old address was not told of the change");
        }
        Ok(Some(pending))
    }
}
