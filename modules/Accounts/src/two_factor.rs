//! Two-factor login with an authenticator app (TOTP) and recovery codes.
//!
//! The password alone logs nobody in once it is on: the account waits in the
//! session for five minutes and five tries, and only a right code logs it in.
//! Switching it on takes two steps, so that a secret nobody scanned never locks
//! anybody out. API tokens do not ask for a code: they are made on purpose, and
//! cannot be typed.

use std::sync::Arc;
use std::time::Duration;

use lynx::{
    Account, Auth, Encrypter, Error, HookKey, Hooks, Identity, Input, Limit, Query, RateLimiter, Request,
    RequestContext, Response, Result, Session, Sessions, Urls, UserProvider, Value, Views, header, token_fingerprint,
    totp,
};
use serde::{Deserialize, Serialize};

use crate::{Accounts, MINIMUM_PASSWORD, id_of, is_local, now};

pub(crate) const SECRETS: &str = "account_two_factor";
const CODES: &str = "account_recovery_codes";
// What a secret is encrypted for, and to which account.
const PURPOSE: &str = "accounts.two-factor";
// Reserved session keys.
const PENDING: &str = "_auth.two_factor";
const ENROLMENT: &str = "_auth.two_factor_enrolment";
const WAITS_SECONDS: i64 = 300;
const TRIES: u32 = 5;
const RECOVERY_CODES: usize = 10;
// Codes one account may try across every session: typing the password again
// resets a session's five.
const PER_ACCOUNT: Limit = Limit {
    attempts: 10,
    window: Duration::from_secs(15 * 60),
};

/// Two-factor login was switched on for an account, by a code from its app.
pub const AUTH_TWO_FACTOR_ENABLED: HookKey<Identity> = HookKey::new("auth.two_factor_enabled");
/// It was switched off: by the account (which asked for its password and a code)
/// or by `accounts:two-factor:off`. Not fired for an account that had it off.
pub const AUTH_TWO_FACTOR_DISABLED: HookKey<Identity> = HookKey::new("auth.two_factor_disabled");
/// A code was tried for the account and was not right.
pub const AUTH_TWO_FACTOR_FAILED: HookKey<Identity> = HookKey::new("auth.two_factor_failed");
/// The account was tried with more codes than it takes in 15 minutes, so that
/// the code, right or not, was not looked at.
pub const AUTH_TWO_FACTOR_THROTTLED: HookKey<Identity> = HookKey::new("auth.two_factor_throttled");
/// A recovery code was used, which is how somebody who lost their phone gets in.
pub const AUTH_RECOVERY_CODE_USED: HookKey<RecoveryCodeUsed> = HookKey::new("auth.recovery_code_used");

/// What [`AUTH_RECOVERY_CODE_USED`] is told.
#[derive(Debug, Clone)]
pub struct RecoveryCodeUsed {
    pub identity: Identity,
    /// The recovery codes the account has left.
    pub left: u64,
}

/// A secret to be added to an authenticator app.
pub struct Enrolment {
    /// To type in, where the app cannot scan.
    pub secret: String,
    pub uri: String,
    /// The QR code of `uri`, as an SVG.
    pub svg: String,
}

pub struct TwoFactor {
    accounts: Arc<Accounts>,
    encrypter: Arc<Encrypter>,
    limiter: Arc<RateLimiter>,
    hooks: Arc<Hooks>,
    issuer: String,
}

// A recovery code as it is handed out: ten letters and digits, in two groups.
// Typed back in any case, with or without the dash.
fn canonical(code: &str) -> Option<String> {
    let plain: String = code
        .chars()
        .filter(|c| !c.is_whitespace() && *c != '-')
        .collect::<String>()
        .to_lowercase();
    if plain.len() != 10 || !plain.bytes().all(|b| matches!(b, b'a'..=b'z' | b'2'..=b'7')) {
        return None;
    }
    Some(format!("{}-{}", &plain[..5], &plain[5..]))
}

fn qr_svg(text: &str) -> Result<String> {
    let code = qrcode::QrCode::new(text.as_bytes()).map_err(Error::internal)?;
    let svg = code
        .render::<qrcode::render::svg::Color>()
        .min_dimensions(220, 220)
        .quiet_zone(true)
        .build();
    // Without the XML declaration, to sit inside a page.
    Ok(svg.find("<svg").map_or(svg.clone(), |at| svg[at..].to_owned()))
}

fn seconds() -> Result<u64> {
    u64::try_from(now()?).map_err(Error::internal)
}

impl TwoFactor {
    pub(crate) fn new(
        accounts: Arc<Accounts>,
        encrypter: Arc<Encrypter>,
        limiter: Arc<RateLimiter>,
        hooks: Arc<Hooks>,
        issuer: String,
    ) -> Self {
        Self {
            accounts,
            encrypter,
            limiter,
            hooks,
            issuer,
        }
    }

    // Tells the listeners of `key` about the account of that id, if there are
    // any: the account is only read for them.
    async fn announce<P: Clone + Send + Sync + 'static>(
        &self,
        ctx: &RequestContext,
        key: HookKey<P>,
        id: i64,
        payload: impl FnOnce(Identity) -> P,
    ) -> Result<()> {
        if !self.hooks.has(key) {
            return Ok(());
        }
        match self.accounts.by_id(&id.to_string()).await? {
            Some(account) => self.hooks.fire(key, ctx, &payload(account.identity)).await,
            None => Ok(()),
        }
    }

    /// Whether secrets can be kept: they are encrypted with `APP_KEY`.
    pub fn available(&self) -> bool {
        self.encrypter.is_configured()
    }

    fn purpose(id: i64) -> String {
        format!("{PURPOSE}.{id}")
    }

    /// Whether the account of that id asks for a code after its password.
    pub async fn enabled(&self, id: i64) -> Result<bool> {
        let query = Query::table(SECRETS).filter("account_id", "=", id);
        Ok(query.count(&mut self.accounts.db()?).await? > 0)
    }

    /// A new secret for the account of that id, sealed to be kept in its session
    /// until `confirm`. Nothing is stored yet.
    pub fn begin(&self, id: i64) -> Result<String> {
        self.encrypter.encrypt(&totp::generate_secret()?, &Self::purpose(id))
    }

    /// What to show to add a sealed secret to an app, `None` if it is not one
    /// this account was given.
    pub fn show(&self, id: i64, sealed: &str, label: &str) -> Result<Option<Enrolment>> {
        let Some(secret) = self.encrypter.decrypt(sealed, &Self::purpose(id)) else {
            return Ok(None);
        };
        let uri = totp::uri(&secret, label, &self.issuer);
        Ok(Some(Enrolment {
            svg: qr_svg(&uri)?,
            secret,
            uri,
        }))
    }

    /// Turns it on when `code` is one the app makes for the sealed secret, and
    /// returns the recovery codes, which cannot be seen again. `None` for a wrong
    /// code, or if it is on already.
    pub async fn confirm(
        &self,
        ctx: &RequestContext,
        id: i64,
        sealed: &str,
        code: &str,
    ) -> Result<Option<Vec<String>>> {
        let Some(secret) = self.encrypter.decrypt(sealed, &Self::purpose(id)) else {
            return Ok(None);
        };
        let Some(step) = totp::verify(&secret, code, None, seconds()?) else {
            return Ok(None);
        };
        let row = vec![
            ("account_id", id.into()),
            ("secret", self.encrypter.encrypt(&secret, &Self::purpose(id))?.into()),
            ("last_step", i64::try_from(step).map_err(Error::internal)?.into()),
            ("created_at", now()?.into()),
        ];
        match Query::table(SECRETS).insert(&mut self.accounts.db()?, row).await {
            Err(Error::Duplicate(_)) => return Ok(None),
            inserted => inserted.map(drop)?,
        }
        let codes = self.new_codes(id).await?;
        self.announce(ctx, AUTH_TWO_FACTOR_ENABLED, id, |identity| identity)
            .await?;
        Ok(Some(codes))
    }

    /// Replaces the recovery codes, which cannot be seen again.
    pub async fn new_codes(&self, id: i64) -> Result<Vec<String>> {
        let mut db = self.accounts.db()?;
        Query::table(CODES)
            .filter("account_id", "=", id)
            .delete(&mut db)
            .await?;
        let mut codes = Vec::with_capacity(RECOVERY_CODES);
        for _ in 0..RECOVERY_CODES {
            let mut random = [0; 7];
            getrandom::fill(&mut random).map_err(Error::internal)?;
            let letters = totp::base32_encode(&random).to_lowercase();
            let code = format!("{}-{}", &letters[..5], &letters[5..10]);
            let row = vec![
                ("account_id", id.into()),
                ("code_hash", token_fingerprint(&code).into()),
            ];
            Query::table(CODES).insert(&mut db, row).await?;
            codes.push(code);
        }
        Ok(codes)
    }

    /// Turns it off for the account of that id. `false` if it was off.
    pub async fn disable(&self, ctx: &RequestContext, id: i64) -> Result<bool> {
        let mut db = self.accounts.db()?;
        Query::table(CODES)
            .filter("account_id", "=", id)
            .delete(&mut db)
            .await?;
        let off = Query::table(SECRETS)
            .filter("account_id", "=", id)
            .delete(&mut db)
            .await?;
        if off > 0 {
            self.announce(ctx, AUTH_TWO_FACTOR_DISABLED, id, |identity| identity)
                .await?;
        }
        Ok(off > 0)
    }

    /// Whether `code` is one the app makes now, or one of the recovery codes
    /// left; either is used up. Every code tried is counted against the account,
    /// right ones too, so that guesses sent all at once cannot all be looked at,
    /// and past the limit the answer is `Error::Throttled`.
    pub async fn challenge(&self, ctx: &RequestContext, id: i64, code: &str) -> Result<bool> {
        let key = format!("two-factor:{id}");
        if let Err(error) = self.limiter.attempt(&key, PER_ACCOUNT).await {
            if matches!(error, Error::Throttled { .. }) {
                self.announce(ctx, AUTH_TWO_FACTOR_THROTTLED, id, |identity| identity)
                    .await?;
            }
            return Err(error);
        }
        let by_app = self.app_code(id, code).await?;
        let by_recovery = !by_app && self.recovery_code(id, code).await?;
        if !(by_app || by_recovery) {
            self.announce(ctx, AUTH_TWO_FACTOR_FAILED, id, |identity| identity)
                .await?;
            return Ok(false);
        }
        self.limiter.clear(&key).await?;
        if by_recovery && self.hooks.has(AUTH_RECOVERY_CODE_USED) {
            let left = self.codes_left(id).await?;
            self.announce(ctx, AUTH_RECOVERY_CODE_USED, id, |identity| RecoveryCodeUsed {
                identity,
                left,
            })
            .await?;
        }
        Ok(true)
    }

    async fn app_code(&self, id: i64, code: &str) -> Result<bool> {
        let mut db = self.accounts.db()?;
        let Some(row) = Query::table(SECRETS)
            .filter("account_id", "=", id)
            .first(&mut db)
            .await?
        else {
            return Ok(false);
        };
        let Some(secret) = self.encrypter.decrypt(row.text("secret")?, &Self::purpose(id)) else {
            tracing::error!(account = id, "a two-factor secret cannot be read: has APP_KEY changed?");
            return Ok(false);
        };
        let last = match row.get("last_step")? {
            Value::Int(step) => u64::try_from(*step).ok(),
            _ => None,
        };
        let Some(step) = totp::verify(&secret, code, last, seconds()?) else {
            return Ok(false);
        };
        // The database decides, so that two requests with the same code cannot
        // both get in.
        let step = i64::try_from(step).map_err(Error::internal)?;
        let claim = Query::table(SECRETS)
            .filter("account_id", "=", id)
            .filter_any(|any| any.filter_null("last_step").filter("last_step", "<", step));
        Ok(claim.update(&mut db, vec![("last_step", step.into())]).await? > 0)
    }

    async fn recovery_code(&self, id: i64, code: &str) -> Result<bool> {
        let Some(code) = canonical(code) else {
            return Ok(false);
        };
        let query =
            Query::table(CODES)
                .filter("account_id", "=", id)
                .filter("code_hash", "=", token_fingerprint(&code));
        Ok(query.delete(&mut self.accounts.db()?).await? == 1)
    }

    /// How many recovery codes are left.
    pub async fn codes_left(&self, id: i64) -> Result<u64> {
        let query = Query::table(CODES).filter("account_id", "=", id);
        query.count(&mut self.accounts.db()?).await
    }
}

// What the session holds between the password and the code.
#[derive(Serialize, Deserialize)]
struct Pending {
    id: String,
    revision: Option<String>,
    until: i64,
    tries: u32,
    next: Option<String>,
}

#[derive(Serialize, Deserialize)]
struct Enrolling {
    id: String,
    sealed: String,
}

/// Keeps an account whose password was right waiting for its code.
pub(crate) fn wait_for_code(session: &Session, account: &Account, next: Option<String>) -> Result<()> {
    let pending = Pending {
        id: account.identity.id.clone(),
        revision: account.revision.clone(),
        until: now()? + WAITS_SECONDS,
        tries: 0,
        next,
    };
    session.set_reserved(PENDING, pending)
}

fn waiting(session: &Session) -> Result<Option<Pending>> {
    Ok(session
        .reserved::<Pending>(PENDING)
        .filter(|p| p.until > now().unwrap_or(0) && p.tries < TRIES))
}

pub(crate) async fn code_form(
    request: Request,
    sessions: Arc<Sessions>,
    views: Arc<Views>,
    urls: Arc<Urls>,
) -> Result<Response> {
    let session = sessions.open(&request.ctx).await?;
    if waiting(&session)?.is_none() {
        return Response::redirect(&urls.to("login", &[])?);
    }
    let data = serde_json::json!({ "status": session.get::<String>("status") });
    let page = views.render(&request.ctx, "@Accounts/code", data).await?;
    Ok(Response::html(page))
}

pub(crate) async fn code(
    request: Request,
    auth: Arc<Auth>,
    two_factor: Arc<TwoFactor>,
    sessions: Arc<Sessions>,
    urls: Arc<Urls>,
) -> Result<Response> {
    let session = sessions.open(&request.ctx).await?;
    let login = |status: &str| -> Result<Response> {
        session.forget_reserved(PENDING);
        session.flash("status", status)?;
        Response::redirect(&urls.to("login", &[])?)
    };
    let Some(mut pending) = waiting(&session)? else {
        return login("That took too long. Log in again.");
    };
    let account = two_factor.accounts.by_id(&pending.id).await?;
    let Some(account) = account.filter(|a| a.active && a.revision == pending.revision) else {
        return login("Those details are not right.");
    };
    let code = request.input("code").unwrap_or_default();
    if two_factor.challenge(&request.ctx, id_of(&account)?, &code).await? {
        session.forget_reserved(PENDING);
        auth.login(&request.ctx, &account).await?;
        return match pending.next.as_deref().filter(|n| is_local(n)) {
            Some(next) => Response::redirect(next),
            None => Response::redirect(&urls.to("account", &[])?),
        };
    }
    pending.tries += 1;
    if pending.tries >= TRIES {
        return login("Too many wrong codes. Log in again.");
    }
    session.set_reserved(PENDING, pending)?;
    session.flash("status", "That code is not right.")?;
    Response::redirect(&urls.to("login.code", &[])?)
}

fn unavailable(two_factor: &TwoFactor) -> Result<()> {
    if two_factor.available() {
        return Ok(());
    }
    // As if there were no such page: it is a choice, not a fault.
    Err(Error::not_found())
}

fn no_store(response: Response) -> Response {
    response
        .with_header(header::CACHE_CONTROL, header::HeaderValue::from_static("no-store"))
        .with_header(header::PRAGMA, header::HeaderValue::from_static("no-cache"))
}

pub(crate) async fn settings(
    request: Request,
    auth: Arc<Auth>,
    two_factor: Arc<TwoFactor>,
    sessions: Arc<Sessions>,
    views: Arc<Views>,
) -> Result<Response> {
    unavailable(&two_factor)?;
    let identity = auth.identity(&request.ctx).await?;
    let id: i64 = identity.id.parse().map_err(Error::internal)?;
    let session = sessions.open(&request.ctx).await?;
    let enabled = two_factor.enabled(id).await?;
    let mut data = serde_json::json!({
        "status": session.get::<String>("status"),
        "enabled": enabled,
        "minimum": MINIMUM_PASSWORD,
    });
    if enabled {
        data["codes_left"] = two_factor.codes_left(id).await?.into();
    } else if let Some(enrolling) = session.reserved::<Enrolling>(ENROLMENT).filter(|e| e.id == identity.id) {
        let label = two_factor.accounts.email_of(&identity.id).await?;
        if let Some(shown) = two_factor.show(id, &enrolling.sealed, &label)? {
            data["secret"] = shown.secret.into();
            data["qr"] = shown.svg.into();
        }
    }
    let page = views.render(&request.ctx, "@Accounts/two-factor", data).await?;
    Ok(no_store(Response::html(page)))
}

// The password typed again: a browser left logged in is not enough to change
// how the account is protected.
async fn reauthenticated(request: &Request, auth: &Auth, two_factor: &TwoFactor) -> Result<Option<Account>> {
    let identity = auth.identity(&request.ctx).await?;
    let email = two_factor.accounts.email_of(&identity.id).await?;
    let password = request.input("current_password").unwrap_or_default();
    auth.verify(&request.ctx, &email, &password).await
}

async fn back(request: &Request, sessions: &Sessions, urls: &Urls, status: &str) -> Result<Response> {
    sessions.open(&request.ctx).await?.flash("status", status)?;
    Response::redirect(&urls.to("account.two-factor", &[])?)
}

pub(crate) async fn begin(
    request: Request,
    auth: Arc<Auth>,
    two_factor: Arc<TwoFactor>,
    sessions: Arc<Sessions>,
    urls: Arc<Urls>,
) -> Result<Response> {
    unavailable(&two_factor)?;
    let Some(account) = reauthenticated(&request, &auth, &two_factor).await? else {
        return back(&request, &sessions, &urls, "The current password is not right.").await;
    };
    let id = id_of(&account)?;
    if two_factor.enabled(id).await? {
        return back(&request, &sessions, &urls, "Two-factor login is on already.").await;
    }
    let enrolling = Enrolling {
        id: account.identity.id.clone(),
        sealed: two_factor.begin(id)?,
    };
    sessions.open(&request.ctx).await?.set_reserved(ENROLMENT, enrolling)?;
    Response::redirect(&urls.to("account.two-factor", &[])?)
}

async fn show_codes(request: &Request, views: &Views, codes: Vec<String>, status: &str) -> Result<Response> {
    let data = serde_json::json!({ "codes": codes, "status": status });
    let page = views.render(&request.ctx, "@Accounts/recovery-codes", data).await?;
    Ok(no_store(Response::html(page)))
}

pub(crate) async fn confirm(
    request: Request,
    auth: Arc<Auth>,
    two_factor: Arc<TwoFactor>,
    sessions: Arc<Sessions>,
    urls: Arc<Urls>,
    views: Arc<Views>,
) -> Result<Response> {
    unavailable(&two_factor)?;
    let identity = auth.identity(&request.ctx).await?;
    let id: i64 = identity.id.parse().map_err(Error::internal)?;
    let session = sessions.open(&request.ctx).await?;
    let Some(enrolling) = session.reserved::<Enrolling>(ENROLMENT).filter(|e| e.id == identity.id) else {
        return back(&request, &sessions, &urls, "Start again.").await;
    };
    let code = request.input("code").unwrap_or_default();
    let Some(codes) = two_factor.confirm(&request.ctx, id, &enrolling.sealed, &code).await? else {
        return back(
            &request,
            &sessions,
            &urls,
            "That code is not right. Try the next one the app shows.",
        )
        .await;
    };
    session.forget_reserved(ENROLMENT);
    show_codes(&request, &views, codes, "Two-factor login is on.").await
}

pub(crate) async fn disable(
    request: Request,
    auth: Arc<Auth>,
    two_factor: Arc<TwoFactor>,
    sessions: Arc<Sessions>,
    urls: Arc<Urls>,
) -> Result<Response> {
    unavailable(&two_factor)?;
    let Some(account) = reauthenticated(&request, &auth, &two_factor).await? else {
        return back(&request, &sessions, &urls, "The current password is not right.").await;
    };
    let id = id_of(&account)?;
    if !two_factor
        .challenge(&request.ctx, id, &request.input("code").unwrap_or_default())
        .await?
    {
        return back(&request, &sessions, &urls, "That code is not right.").await;
    }
    two_factor.disable(&request.ctx, id).await?;
    back(&request, &sessions, &urls, "Two-factor login is off.").await
}

pub(crate) async fn recovery(
    request: Request,
    auth: Arc<Auth>,
    two_factor: Arc<TwoFactor>,
    sessions: Arc<Sessions>,
    urls: Arc<Urls>,
    views: Arc<Views>,
) -> Result<Response> {
    unavailable(&two_factor)?;
    let Some(account) = reauthenticated(&request, &auth, &two_factor).await? else {
        return back(&request, &sessions, &urls, "The current password is not right.").await;
    };
    let id = id_of(&account)?;
    if !two_factor.enabled(id).await? {
        return back(&request, &sessions, &urls, "Two-factor login is off.").await;
    }
    if !two_factor
        .challenge(&request.ctx, id, &request.input("code").unwrap_or_default())
        .await?
    {
        return back(&request, &sessions, &urls, "That code is not right.").await;
    }
    let codes = two_factor.new_codes(id).await?;
    show_codes(&request, &views, codes, "These replace the old ones.").await
}

// For whoever has lost both the phone and the codes.
pub(crate) async fn turn_off(input: Input, two_factor: Arc<TwoFactor>) -> Result<()> {
    let email = input.required("email")?;
    let account = two_factor.accounts.existing(email).await?;
    match two_factor.disable(&RequestContext::new(), id_of(&account)?).await? {
        true => println!("two-factor login is off for {}", crate::normalised(email)),
        false => println!("it was off for {}", crate::normalised(email)),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::canonical;

    #[test]
    fn a_recovery_code_is_read_however_it_is_typed() {
        for typed in ["abcde-23456", "ABCDE-23456", " abcde 23456 ", "abcde23456"] {
            assert_eq!(canonical(typed).as_deref(), Some("abcde-23456"), "{typed:?}");
        }
        for bad in [
            "",
            "abcde-2345",
            "abcde-234567",
            "abcde-23451",
            "abcde-2345!",
            "abcdé-23456",
        ] {
            assert_eq!(canonical(bad), None, "{bad:?}");
        }
    }
}
