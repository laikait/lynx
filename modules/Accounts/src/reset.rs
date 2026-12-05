//! "Forgot your password?": a link by mail that works once, for a while.

use std::sync::Arc;

use lynx::{Account, Encrypter, Error, Job, Mail, Mailer, Queue, RequestContext, Result, Urls, UserProvider};
use serde::{Deserialize, Serialize};
use tokio::sync::Semaphore;

use crate::{Accounts, normalised, now};

// What a token is for, so that no other token of this application passes as one.
const PURPOSE: &str = "accounts.password-reset";
// The most mails being sent at once. Past it a request is dropped, whoever it is
// for, so that a slow mail server cannot pile up work without end.
const AT_ONCE: u32 = 32;

// What waits on the queue is the address and not the link: that is made, and
// the account looked up, when the mail is sent.
#[derive(Serialize, Deserialize)]
pub(crate) struct ResetMail {
    pub(crate) email: String,
}

impl Job for ResetMail {
    const NAME: &'static str = "accounts.password-reset";
}

pub struct PasswordReset {
    accounts: Arc<Accounts>,
    encrypter: Arc<Encrypter>,
    mailer: Arc<Mailer>,
    urls: Arc<Urls>,
    queue: Arc<Queue>,
    minutes: u64,
    sending: Arc<Semaphore>,
}

impl PasswordReset {
    pub(crate) fn new(
        accounts: Arc<Accounts>,
        encrypter: Arc<Encrypter>,
        mailer: Arc<Mailer>,
        urls: Arc<Urls>,
        queue: Arc<Queue>,
        minutes: u64,
    ) -> Self {
        Self {
            accounts,
            encrypter,
            mailer,
            urls,
            queue,
            minutes,
            sending: Arc::new(Semaphore::new(AT_ONCE as usize)),
        }
    }

    /// Whether a link can be made: it takes the application key (`APP_KEY`)
    /// and the site's address (`app.url`).
    pub fn available(&self) -> bool {
        self.encrypter.is_configured() && self.urls.has_address()
    }

    // Bound to the revision, which every new password changes: the link, and any
    // other outstanding one, stops working with it.
    fn token(&self, account: &Account) -> Result<String> {
        let seconds = self.minutes.saturating_mul(60);
        let expires = now()?.saturating_add(i64::try_from(seconds).unwrap_or(i64::MAX));
        let revision = account.revision.as_deref().unwrap_or_default();
        let claims = format!("{}:{expires}:{revision}", account.identity.id);
        self.encrypter.encrypt(&claims, PURPOSE)
    }

    /// The account a token is for, while it is still good: made here, not
    /// expired, the password not set since and the account not suspended.
    pub async fn check(&self, token: &str) -> Result<Option<Account>> {
        let Some(claims) = self.encrypter.decrypt(token, PURPOSE) else {
            return Ok(None);
        };
        let mut claims = claims.splitn(3, ':');
        let (Some(id), Some(expires), Some(revision)) = (claims.next(), claims.next(), claims.next()) else {
            return Ok(None);
        };
        if expires
            .parse::<i64>()
            .map_or(true, |expires| now().map_or(true, |now| now >= expires))
        {
            return Ok(None);
        }
        let account = self.accounts.by_id(id).await?;
        Ok(account.filter(|a| a.active && a.revision.as_deref() == Some(revision)))
    }

    /// Sets the password of the account the token is for, which logs it out
    /// everywhere. `None` if the token is not good.
    pub async fn reset(&self, token: &str, password: &str) -> Result<Option<Account>> {
        let Some(account) = self.check(token).await? else {
            return Ok(None);
        };
        // Refused if another use of the link got there first.
        let changed = self.accounts.change_password(&account, password).await?;
        Ok(changed.then_some(account))
    }

    /// Mails a link to the account of that address, if there is one that may
    /// log in. How long this takes says whether there is, so a page uses
    /// [`PasswordReset::send_later`].
    pub async fn send(&self, email: &str) -> Result<bool> {
        if !self.available() {
            return Err(Error::internal("a password reset needs APP_KEY and app.url"));
        }
        let email = normalised(email);
        let Some(account) = self.accounts.by_login(&email).await?.filter(|a| a.active) else {
            return Ok(false);
        };
        let link = self.urls.full("password.reset", &[("token", &self.token(&account)?)])?;
        let data = serde_json::json!({
            "name": account.identity.name,
            "link": link,
            "minutes": self.minutes,
        });
        let mail = Mail::new()
            .to(&email)
            .subject("Reset your password")
            .view("@Accounts/emails/password-reset", data);
        self.mailer.send(&RequestContext::new(), mail).await?;
        Ok(true)
    }

    /// [`PasswordReset::send`] without waiting for it, and in the same time
    /// whether or not the address has an account. With a queue the job waits
    /// there. Under `sync` it is sent from a task of this process: a failure is
    /// only logged, and a mail still on its way when the application stops is
    /// lost.
    pub async fn send_later(self: &Arc<Self>, ctx: &RequestContext, email: String) -> Result<()> {
        if self.queue.deferred() {
            return self.queue.push(ctx, &ResetMail { email }).await;
        }
        let Ok(permit) = self.sending.clone().try_acquire_owned() else {
            tracing::warn!("too many password reset mails at once: one was not sent");
            return Ok(());
        };
        let reset = self.clone();
        tokio::spawn(async move {
            if let Err(error) = reset.send(&email).await {
                tracing::error!(%error, "a password reset mail was not sent");
            }
            drop(permit);
        });
        Ok(())
    }

    /// Waits until no task of this process is still sending.
    pub async fn settled(&self) {
        // It fails only on a closed semaphore, and this one is never closed.
        let _all = self.sending.acquire_many(AT_ONCE).await;
    }
}
