//! Accounts kept in the database, with pages to log in and out, to change a
//! password or an email address and to reset a forgotten password by mail, and
//! API tokens made on the command line. The engine knows nothing about them beyond the `UserProvider` and
//! `TokenProvider` implemented here. Which capabilities and roles exist is declared
//! by modules; which roles an account holds is stored here, as are further roles
//! made without building again.

mod reset;
mod role_pages;
mod roles;
mod site_pages;
mod social;
mod token_pages;
mod tokens;
mod two_factor;
mod verification;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::IsTerminal;
use std::sync::{Arc, LazyLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use lynx::{
    Account, Auth, Authorizer, BoxFuture, Cache, Client, Config, Connections, Database, ERROR_RESPONSE, Encrypter,
    Error, Field, Filters, Hooks, Identity, Input, Limit, Mailer, ModuleContext, PageRequest, Passwords, Query, Queue,
    RateLimiter, Request, RequestContext, Response, Result, Schema, Sessions, Social, StatusCode, Urls, UserProvider,
    Value, Views, header,
};
use serde::{Deserialize, Serialize};

pub use reset::PasswordReset;
pub use roles::StoredRole;
pub use social::{AUTH_SOCIAL_USER, SOCIAL_ACCOUNT, SocialDecision, SocialSignIn};
pub use tokens::ListedToken;
pub use two_factor::{
    AUTH_RECOVERY_CODE_USED, AUTH_TWO_FACTOR_DISABLED, AUTH_TWO_FACTOR_ENABLED, AUTH_TWO_FACTOR_FAILED,
    AUTH_TWO_FACTOR_THROTTLED, Enrolment, RecoveryCodeUsed, TwoFactor,
};
pub use verification::{EmailVerification, PendingEmail};

include!(concat!(env!("OUT_DIR"), "/embedded.rs"));

const TABLE: &str = "accounts";
const ROLES: &str = "account_roles";
const MINIMUM_PASSWORD: usize = 8;
const LOGIN_PATH: &str = "/login";
const CHANGED: &str = "Your password has been changed. Log in with the new one.";
// How many reset links one address is sent, whether or not it has an account.
const RESETS_PER_EMAIL: Limit = Limit {
    attempts: 3,
    window: Duration::from_secs(15 * 60),
};

// What a browser accepts in an `<input type="email">`, as HTML defines it.
const EMAIL: &str = concat!(
    r"[a-zA-Z0-9.!#$%&'*+/=?^_`{|}~-]+@",
    r"[a-zA-Z0-9]([a-zA-Z0-9-]{0,61}[a-zA-Z0-9])?(\.[a-zA-Z0-9]([a-zA-Z0-9-]{0,61}[a-zA-Z0-9])?)*",
);

#[derive(Serialize, Deserialize)]
struct NewAccount {
    email: String,
}

static NEW_ACCOUNT: LazyLock<Schema> = LazyLock::new(|| {
    let email = Field::string("email").trim().length(1..=254);
    Schema::new().field(email.pattern(EMAIL, "an email address"))
});

// A row of `accounts`.
const STORED: &[&str] = &[
    "id",
    "email",
    "name",
    "password_hash",
    "active",
    "revision",
    "created_at",
    "verified_at",
];

#[derive(Deserialize)]
struct Stored {
    id: i64,
    email: String,
    name: String,
    password_hash: String,
    active: bool,
    revision: String,
    created_at: i64,
    verified_at: Option<i64>,
}

impl Stored {
    fn into_account(self, roles: Vec<String>, stored_roles: BTreeMap<String, Vec<String>>) -> Account {
        Account {
            identity: Identity {
                id: self.id.to_string(),
                name: self.name,
                roles,
                stored_roles,
                verified_email: self.verified_at.map(|_| self.email),
                scopes: None,
            },
            password_hash: Some(self.password_hash),
            active: self.active,
            revision: Some(self.revision),
        }
    }
}

/// An account as `list` reports it.
pub struct Listed {
    pub email: String,
    pub name: String,
    pub active: bool,
    /// Whether the address has been proven to be the owner's.
    pub verified: bool,
    /// Whether a code is asked for after the password.
    pub two_factor: bool,
    pub roles: Vec<String>,
    /// Seconds since 1970.
    pub created_at: i64,
}

pub struct Accounts {
    connections: Arc<Connections>,
    passwords: Arc<Passwords>,
    authorizer: Arc<Authorizer>,
    // Whether any site is configured to sign in with.
    has_sites: bool,
}

// Email addresses are matched without regard to case or surrounding space.
fn normalised(email: &str) -> String {
    email.trim().to_lowercase()
}

// A new one ends the sessions started under the old one.
fn revision() -> Result<String> {
    let mut bytes = [0; 16];
    getrandom::fill(&mut bytes).map_err(Error::internal)?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

// Seconds since 1970, as the sessions table counts them.
fn now() -> Result<i64> {
    let since = SystemTime::now().duration_since(UNIX_EPOCH).map_err(Error::internal)?;
    i64::try_from(since.as_secs()).map_err(Error::internal)
}

// The date and time in UTC, by Howard Hinnant's days-to-date method.
fn utc(seconds: i64) -> String {
    let (days, rest) = (seconds.div_euclid(86400), seconds.rem_euclid(86400));
    let days = days + 719_468;
    let era = days.div_euclid(146_097);
    let of_era = days - era * 146_097;
    let year_of_era = (of_era - of_era / 1460 + of_era / 36524 - of_era / 146_096) / 365;
    let of_year = of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    // Months counted from March, so that the leap day comes last.
    let from_march = (5 * of_year + 2) / 153;
    let day = of_year - (153 * from_march + 2) / 5 + 1;
    let month = if from_march < 10 {
        from_march + 3
    } else {
        from_march - 9
    };
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02} {:02}:{:02}",
        rest / 3600,
        rest % 3600 / 60
    )
}

// Whether the browser may be sent here after logging in: a path of this site and
// nothing a browser could read as another one. `//host` and `/\host` are other
// sites, and browsers drop tabs and line breaks before reading an address.
fn is_local(target: &str) -> bool {
    let bytes = target.as_bytes();
    bytes.first() == Some(&b'/')
        && bytes.get(1) != Some(&b'/')
        && bytes.iter().all(|b| b.is_ascii_graphic() && *b != b'\\')
}

fn long_enough(password: &str) -> bool {
    password.chars().count() >= MINIMUM_PASSWORD
}

fn id_of(account: &Account) -> Result<i64> {
    account.identity.id.parse().map_err(Error::internal)
}

impl Accounts {
    fn db(&self) -> Result<Database> {
        self.connections.get(None)
    }

    async fn first(&self, query: Query) -> Result<Option<Account>> {
        let mut db = self.db()?;
        let Some(found) = query.select(STORED).first_as::<Stored>(&mut db).await? else {
            return Ok(None);
        };
        let held = Query::table(ROLES)
            .select(&["role"])
            .filter("account_id", "=", found.id)
            .order_by("role")
            .get(&mut db)
            .await?;
        let roles = held
            .iter()
            .map(|row| row.text("role").map(str::to_owned))
            .collect::<Result<_>>()?;
        let stored = self.stored_grants(&mut db, found.id).await?;
        Ok(Some(found.into_account(roles, stored)))
    }

    /// Every account, by email.
    pub async fn list(&self) -> Result<Vec<Listed>> {
        let mut db = self.db()?;
        let mut roles: HashMap<i64, Vec<String>> = HashMap::new();
        // Both kinds, by name.
        for table in [ROLES, roles::HELD] {
            let held = Query::table(table).select(&["account_id", "role"]);
            for row in held.get(&mut db).await? {
                let held = roles.entry(row.int("account_id")?).or_default();
                held.push(row.text("role")?.to_owned());
            }
        }
        for held in roles.values_mut() {
            held.sort();
            held.dedup();
        }
        let mut two_factor = HashSet::new();
        for row in Query::table(two_factor::SECRETS)
            .select(&["account_id"])
            .get(&mut db)
            .await?
        {
            two_factor.insert(row.int("account_id")?);
        }
        let query = Query::table(TABLE).select(STORED).order_by("email");
        let stored: Vec<Stored> = query.get_as(&mut db).await?;
        Ok(stored
            .into_iter()
            .map(|a| Listed {
                roles: roles.remove(&a.id).unwrap_or_default(),
                email: a.email,
                name: a.name,
                active: a.active,
                verified: a.verified_at.is_some(),
                two_factor: two_factor.contains(&a.id),
                created_at: a.created_at,
            })
            .collect())
    }

    // The account of that email, which has to exist.
    async fn existing(&self, email: &str) -> Result<Account> {
        let email = normalised(email);
        self.by_login(&email)
            .await?
            .ok_or_else(|| Error::internal(format!("there is no account \"{email}\"")))
    }

    /// Gives an account a role, one a module declares or a database role. It
    /// applies from the next request.
    pub async fn grant(&self, email: &str, role: &str) -> Result<()> {
        let account = self.existing(email).await?;
        if !self.authorizer.has_role(role) {
            return self.grant_stored(id_of(&account)?, role).await;
        }
        if account.identity.roles.iter().any(|held| held == role) {
            return Ok(());
        }
        let row = vec![("account_id", id_of(&account)?.into()), ("role", role.into())];
        Query::table(ROLES).insert(&mut self.db()?, row).await.map(drop)
    }

    /// Takes a role away, whether or not anything still declares it.
    pub async fn revoke(&self, email: &str, role: &str) -> Result<()> {
        let account = self.existing(email).await?;
        let id = id_of(&account)?;
        let mut db = self.db()?;
        let mut removed = 0;
        // Whichever kind it is: nothing of that name is left behind.
        for table in [ROLES, roles::HELD] {
            let query = Query::table(table)
                .filter("account_id", "=", id)
                .filter("role", "=", role);
            removed += query.delete(&mut db).await?;
        }
        if removed == 0 {
            return Err(Error::internal(format!(
                "that account does not have the role \"{role}\""
            )));
        }
        Ok(())
    }

    async fn hashed(&self, password: &str) -> Result<String> {
        if !long_enough(password) {
            return Err(Error::internal(format!(
                "a password needs at least {MINIMUM_PASSWORD} characters"
            )));
        }
        self.passwords.hash(password).await
    }

    /// `Error::Invalid` for something that is not an email address, and
    /// `Error::Duplicate` for one already taken.
    pub async fn create(&self, email: &str, name: &str, password: &str) -> Result<()> {
        let NewAccount { email } = NEW_ACCOUNT.check(&NewAccount {
            email: normalised(email),
        })?;
        let name = match name.trim() {
            "" => email.clone(),
            name => name.to_owned(),
        };
        let row = vec![
            ("password_hash", self.hashed(password).await?.into()),
            ("email", email.as_str().into()),
            ("name", name.into()),
            ("created_at", now()?.into()),
            ("revision", revision()?.into()),
        ];
        // The database decides, so two at once cannot both pass.
        match Query::table(TABLE).insert(&mut self.db()?, row).await {
            Err(Error::Duplicate(_)) => Err(Error::Duplicate(format!("there is already an account \"{email}\""))),
            inserted => inserted.map(drop),
        }
    }

    /// Also logs the account out everywhere.
    pub async fn set_password(&self, email: &str, password: &str) -> Result<()> {
        let changes = vec![
            ("password_hash", self.hashed(password).await?.into()),
            ("revision", revision()?.into()),
        ];
        self.change(email, changes).await
    }

    /// A new password for an account as it was just read, which also logs it out
    /// everywhere. `false`, and nothing changed, if it has since been suspended
    /// or had its password set: whoever did that meant it to stand.
    pub async fn change_password(&self, account: &Account, password: &str) -> Result<bool> {
        let Some(read) = account.revision.as_deref() else {
            return Ok(false);
        };
        let changes = vec![
            ("password_hash", self.hashed(password).await?.into()),
            ("revision", revision()?.into()),
        ];
        let unchanged = Query::table(TABLE)
            .filter("id", "=", id_of(account)?)
            .filter("revision", "=", read)
            .filter("active", "=", true);
        Ok(unchanged.update(&mut self.db()?, changes).await? > 0)
    }

    // Whether the account has a password: one made by signing in with another
    // site has none until it is set.
    async fn has_password(&self, id: i64) -> Result<bool> {
        let query = Query::table(TABLE).filter("id", "=", id);
        Ok(matches!(query.value(&mut self.db()?, "password_hash").await?, Some(Value::Text(hash)) if !hash.is_empty()))
    }

    // What the account of that id logs in with.
    async fn email_of(&self, id: &str) -> Result<String> {
        let id: i64 = id.parse().map_err(Error::internal)?;
        let query = Query::table(TABLE).filter("id", "=", id);
        match query.value(&mut self.db()?, "email").await? {
            Some(Value::Text(email)) => Ok(email),
            _ => Err(Error::not_found()),
        }
    }

    /// A suspended account cannot log in and loses the sessions it has.
    pub async fn set_active(&self, email: &str, active: bool) -> Result<()> {
        self.change(email, vec![("active", active.into())]).await
    }

    async fn change(&self, email: &str, changes: Vec<(&str, Value)>) -> Result<()> {
        let email = normalised(email);
        self.existing(&email).await?;
        let query = Query::table(TABLE).filter("email", "=", email);
        query.update(&mut self.db()?, changes).await.map(drop)
    }
}

impl UserProvider for Accounts {
    fn by_id<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<Option<Account>>> {
        Box::pin(async move {
            let Ok(id) = id.parse::<i64>() else {
                return Ok(None);
            };
            self.first(Query::table(TABLE).filter("id", "=", id)).await
        })
    }

    fn by_login<'a>(&'a self, login: &'a str) -> BoxFuture<'a, Result<Option<Account>>> {
        Box::pin(async move {
            let login = normalised(login);
            self.first(Query::table(TABLE).filter("email", "=", login)).await
        })
    }

    fn rehash<'a>(&'a self, id: &'a str, hash: &'a str) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let Ok(id) = id.parse::<i64>() else {
                return Ok(());
            };
            let query = Query::table(TABLE).filter("id", "=", id);
            query
                .update(&mut self.db()?, vec![("password_hash", hash.into())])
                .await
                .map(drop)
        })
    }
}

pub fn module(m: &mut ModuleContext) {
    m.version("1.0.0").embedded(embedded());
    // How long a link to reset a password works.
    m.config("reset_minutes", 60);
    // And one to confirm an email address.
    m.config("verification_minutes", 1440);
    // The name an authenticator app shows for this application.
    m.config("issuer", "LYNX");

    m.services(|s| {
        s.singleton(|b| {
            Ok(Accounts {
                connections: b.get::<Connections>()?,
                passwords: b.get::<Passwords>()?,
                authorizer: b.get::<Authorizer>()?,
                has_sites: b
                    .get::<Config>()?
                    .get("auth.social.providers")
                    .and_then(serde_json::Value::as_object)
                    .is_some_and(|providers| !providers.is_empty()),
            })
        });
        s.singleton(|b| {
            Ok(PasswordReset::new(
                b.get::<Accounts>()?,
                b.get::<Encrypter>()?,
                b.get::<Mailer>()?,
                b.get::<Urls>()?,
                b.get::<Queue>()?,
                b.get::<Config>()?.u64("Accounts.reset_minutes", 60),
            ))
        });
        s.singleton(|b| {
            Ok(EmailVerification::new(
                b.get::<Accounts>()?,
                b.get::<Encrypter>()?,
                b.get::<Mailer>()?,
                b.get::<Urls>()?,
                b.get::<Queue>()?,
                b.get::<RateLimiter>()?,
                b.get::<Config>()?.u64("Accounts.verification_minutes", 1440),
            ))
        });
        // Read here and at boot, so that a mistake in config/auth.toml stops it.
        s.singleton(|b| {
            let config = b.get::<Config>()?;
            Social::from_config(
                &config,
                &*b.get::<Client>()?,
                Some(b.get::<Cache>()?),
                b.get::<Encrypter>()?,
            )
        });
        s.singleton(|b| {
            Ok(SocialSignIn::new(
                b.get::<Social>()?,
                b.get::<Accounts>()?,
                b.get::<Filters>()?,
                b.get::<Hooks>()?,
                b.get::<Urls>()?,
            ))
        });
        s.singleton(|b| {
            let issuer = b.get::<Config>()?.str("Accounts.issuer").unwrap_or("LYNX").to_owned();
            Ok(TwoFactor::new(
                b.get::<Accounts>()?,
                b.get::<Encrypter>()?,
                b.get::<RateLimiter>()?,
                b.get::<Hooks>()?,
                issuer,
            ))
        });
    });
    m.on_boot(|services| services.get::<Social>().map(drop));
    m.user_provider::<Accounts>();
    m.token_provider::<Accounts>();
    m.job(|job: reset::ResetMail, reset: Arc<PasswordReset>| async move { reset.send(&job.email).await.map(drop) });
    m.job(
        |job: verification::VerificationMail, verification: Arc<EmailVerification>| async move {
            verification.deliver(job).await
        },
    );
    m.job(
        |job: verification::ChangedMail, verification: Arc<EmailVerification>| async move {
            verification.tell_old_address(job).await
        },
    );
    // Only the rows that have run out; needs `schedule:run` to be called.
    m.schedules(|s| {
        s.command("session:gc", &[])
            .daily_at("03:00")
            .describe("Delete expired sessions");
    });
    // Everything any module declares. Given only on purpose, with accounts:grant.
    m.capability(
        role_pages::MANAGE,
        "Make, change and delete roles, and give them to accounts and take them away.",
    );
    m.role("admin", &["*"], &[]);

    m.routes(|r| {
        r.get(LOGIN_PATH, form).name("login");
        r.post(LOGIN_PATH, log_in);
        r.get("/login/code", two_factor::code_form).name("login.code");
        r.post("/login/code", two_factor::code).rate_limit("15/1m");
        r.get("/auth/{provider}", social::redirect)
            .name("social.redirect")
            .rate_limit("30/1m");
        r.get("/auth/{provider}/callback", social::callback)
            .name("social.callback")
            .rate_limit("30/1m");
        // Apple posts its answer from its own site, without this site's CSRF token.
        r.post("/auth/{provider}/callback", social::bounce)
            .without_csrf()
            .rate_limit("30/1m");
        r.post("/logout", log_out).name("logout");
        r.get("/account", home).name("account").auth();
        r.post("/account/password", change_own_password)
            .name("account.password")
            .auth()
            .rate_limit("10/1m");
        r.get("/account/two-factor", two_factor::settings)
            .name("account.two-factor")
            .auth();
        r.post("/account/two-factor/begin", two_factor::begin)
            .name("account.two-factor.begin")
            .auth()
            .rate_limit("5/1m");
        r.post("/account/two-factor/confirm", two_factor::confirm)
            .name("account.two-factor.confirm")
            .auth()
            .rate_limit("10/1m");
        r.post("/account/two-factor/disable", two_factor::disable)
            .name("account.two-factor.disable")
            .auth()
            .rate_limit("5/1m");
        r.post("/account/two-factor/recovery", two_factor::recovery)
            .name("account.two-factor.recovery")
            .auth()
            .rate_limit("5/1m");
        r.get("/account/sites", site_pages::page).name("account.sites").auth();
        r.post("/account/sites/{provider}/link", site_pages::link)
            .name("account.sites.link")
            .auth()
            .rate_limit("10/1m");
        r.post("/account/sites/{provider}/unlink", site_pages::unlink)
            .name("account.sites.unlink")
            .auth()
            .rate_limit("10/1m");
        r.get("/account/tokens", token_pages::page)
            .name("account.tokens")
            .auth();
        r.post("/account/tokens", token_pages::make)
            .name("account.tokens.make")
            .auth()
            .rate_limit("5/1m");
        r.post("/account/tokens/{id}/revoke", token_pages::end)
            .name("account.tokens.revoke")
            .auth()
            .rate_limit("20/1m");
        r.get("/account/roles", role_pages::page)
            .name("account.roles")
            .can(role_pages::MANAGE);
        r.post("/account/roles", role_pages::save)
            .name("account.roles.save")
            .can(role_pages::MANAGE)
            .rate_limit("20/1m");
        r.post("/account/roles/{role}/delete", role_pages::delete)
            .name("account.roles.delete")
            .can(role_pages::MANAGE)
            .rate_limit("20/1m");
        r.post("/account/roles/{role}/grant", role_pages::grant)
            .name("account.roles.grant")
            .can(role_pages::MANAGE)
            .rate_limit("20/1m");
        r.post("/account/roles/{role}/revoke", role_pages::revoke)
            .name("account.roles.revoke")
            .can(role_pages::MANAGE)
            .rate_limit("20/1m");
        r.post("/account/email", change_email)
            .name("account.email")
            .auth()
            .rate_limit("10/1m");
        r.post("/account/email/verify", send_verification)
            .name("account.email.send")
            .auth()
            .rate_limit("10/1m");
        r.get("/email/verify", verify_form).name("email.verify");
        r.post("/email/verify", verify).rate_limit("10/1m");
        r.get("/password/forgot", forgot_form).name("password.forgot");
        r.post("/password/forgot", forgot).rate_limit("10/15m");
        r.get("/password/reset", reset_form).name("password.reset");
        r.post("/password/reset", reset_password).rate_limit("10/1m");
    });

    // A browser asking for a page it must be logged in for is shown the way.
    m.filters(|f| {
        f.add(ERROR_RESPONSE, 50, |ctx, response: Response| {
            match ctx.get::<PageRequest>() {
                Some(page) if response.status == StatusCode::UNAUTHORIZED => {
                    let next: String = form_urlencoded::byte_serialize(page.target.as_bytes()).collect();
                    let base = ctx
                        .get::<lynx::BasePath>()
                        .map(|base| base.0.clone())
                        .unwrap_or_default();
                    Response::redirect(&format!("{base}{LOGIN_PATH}?next={next}"))
                }
                _ => Ok(response),
            }
        })
    });

    m.commands(|c| {
        c.add("accounts:list", list)?.describe("List accounts.");
        c.add("accounts:create", create)?
            .describe("Create an account; asks for the password.")
            .argument("email", true)
            .option("name", None, None);
        c.add("accounts:password", password)?
            .describe("Set a password and log the account out everywhere.")
            .argument("email", true);
        c.add("accounts:suspend", suspend)?
            .describe("Stop an account being used.")
            .argument("email", true);
        c.add("accounts:restore", restore)?
            .describe("Let a suspended account be used again.")
            .argument("email", true);
        c.add("accounts:grant", grant)?
            .describe("Give an account a role.")
            .argument("email", true)
            .argument("role", true);
        c.add("accounts:revoke", revoke)?
            .describe("Take a role away from an account.")
            .argument("email", true)
            .argument("role", true);
        c.add("accounts:two-factor:off", two_factor::turn_off)?
            .describe("Turn off two-factor login for an account, for whoever lost the phone and the codes.")
            .argument("email", true);
        c.add("accounts:role:set", roles::set)?
            .describe("Make or change a database role; capabilities are separated by commas.")
            .argument("role", true)
            .argument("capabilities", true);
        c.add("accounts:role:list", roles::list)?
            .describe("List database roles and what they hold.");
        c.add("accounts:role:delete", roles::delete)?
            .describe("Delete a database role and take it from every account.")
            .argument("role", true);
        c.add("accounts:token:create", tokens::create)?
            .describe(
                "Make an API token for an account; --days 0 for one that does not expire,                  --scopes orders.read,invoice.* to limit what it may do.",
            )
            .argument("email", true)
            .argument("name", true)
            .option("days", None, None)
            .option("scopes", None, None);
        c.add("accounts:token:list", tokens::list)?
            .describe("List an account's API tokens.")
            .argument("email", true);
        c.add("accounts:token:revoke", tokens::revoke)?
            .describe("End one API token of an account.")
            .argument("email", true)
            .argument("id", true);
        Ok(())
    });

    m.slot_with("layout.sidebar", "@Accounts/sidebar", 10, sidebar);
}

async fn form(
    request: Request,
    views: Arc<Views>,
    sessions: Arc<Sessions>,
    reset: Arc<PasswordReset>,
    signin: Arc<SocialSignIn>,
    urls: Arc<Urls>,
) -> Result<Response> {
    let status = sessions.open(&request.ctx).await?.get::<String>("status");
    let next = request.query_value("next").filter(|n| is_local(n));
    let data = serde_json::json!({
        "status": status,
        "next": next,
        "can_reset": reset.available(),
        "providers": signin.links(next.as_deref(), &urls)?,
    });
    let page = views.render(&request.ctx, "@Accounts/login", data).await?;
    Ok(Response::html(page))
}

async fn log_in(
    request: Request,
    auth: Arc<Auth>,
    sessions: Arc<Sessions>,
    urls: Arc<Urls>,
    two_factor: Arc<TwoFactor>,
) -> Result<Response> {
    let login = request.input("login").unwrap_or_default();
    let password = request.input("password").unwrap_or_default();
    // The form carries it, so it is checked again.
    let next = request.input("next").filter(|n| is_local(n));
    if let Some(account) = auth.verify(&request.ctx, &login, &password).await? {
        // The password alone logs nobody in who has asked for a code too.
        if two_factor.enabled(id_of(&account)?).await? {
            two_factor::wait_for_code(&sessions.open(&request.ctx).await?, &account, next)?;
            return Response::redirect(&urls.to("login.code", &[])?);
        }
        auth.login(&request.ctx, &account).await?;
        return match next {
            Some(next) => Response::redirect(&next),
            None => Response::redirect(&urls.to("account", &[])?),
        };
    }
    // One answer for every kind of failure.
    let session = sessions.open(&request.ctx).await?;
    session.flash("status", "Those details are not right.")?;
    let kept: Vec<(&str, &str)> = next.iter().map(|n| ("next", n.as_str())).collect();
    Response::redirect(&urls.to("login", &kept)?)
}

async fn log_out(request: Request, auth: Arc<Auth>, urls: Arc<Urls>) -> Result<Response> {
    auth.logout(&request.ctx).await?;
    Response::redirect(&urls.to("login", &[])?)
}

async fn home(
    request: Request,
    auth: Arc<Auth>,
    views: Arc<Views>,
    sessions: Arc<Sessions>,
    accounts: Arc<Accounts>,
    verification: Arc<EmailVerification>,
    two_factor: Arc<TwoFactor>,
) -> Result<Response> {
    let user = auth.identity(&request.ctx).await?;
    let can_roles = user.scopes.is_none()
        && accounts
            .authorizer
            .allows(&request.ctx, &user, role_pages::MANAGE)
            .await?;
    let status = sessions.open(&request.ctx).await?.get::<String>("status");
    let id = user.id.parse().map_err(Error::internal)?;
    let (email, verified) = accounts.address(id).await?.ok_or_else(Error::not_found)?;
    let data = serde_json::json!({
        "name": user.name,
        "email": email,
        "verified": verified,
        "can_verify": verification.available(),
        "can_two_factor": two_factor.available(),
        "can_roles": can_roles,
        "can_sites": accounts.has_sites,
        "status": status,
        "minimum": MINIMUM_PASSWORD,
    });
    let page = views.render(&request.ctx, "@Accounts/account", data).await?;
    Ok(Response::html(page))
}

// What is wrong with a new password as typed, twice.
fn unusable(password: &str, again: &str) -> Option<String> {
    if !long_enough(password) {
        Some(format!("A new password needs at least {MINIMUM_PASSWORD} characters."))
    } else if password != again {
        Some("The two new passwords are not the same.".to_owned())
    } else {
        None
    }
}

fn require(reset: &PasswordReset) -> Result<()> {
    if reset.available() {
        return Ok(());
    }
    // As if there were no such page: it is a choice, not a fault.
    Err(Error::not_found())
}

async fn forgot_form(
    request: Request,
    views: Arc<Views>,
    sessions: Arc<Sessions>,
    reset: Arc<PasswordReset>,
) -> Result<Response> {
    require(&reset)?;
    let status = sessions.open(&request.ctx).await?.get::<String>("status");
    let data = serde_json::json!({ "status": status });
    let page = views.render(&request.ctx, "@Accounts/forgot", data).await?;
    Ok(Response::html(page))
}

// Nothing here depends on whether the address has an account: not the answer,
// not the limit and not how long it takes.
async fn forgot(
    request: Request,
    reset: Arc<PasswordReset>,
    limiter: Arc<RateLimiter>,
    sessions: Arc<Sessions>,
    urls: Arc<Urls>,
) -> Result<Response> {
    require(&reset)?;
    let email = normalised(&request.input("email").unwrap_or_default());
    let session = sessions.open(&request.ctx).await?;
    if email.is_empty() || email.len() > 254 {
        session.flash("status", "Enter your email address.")?;
        return Response::redirect(&urls.to("password.forgot", &[])?);
    }
    limiter
        .attempt(&format!("password-reset:{email}"), RESETS_PER_EMAIL)
        .await?;
    reset.send_later(&request.ctx, email).await?;
    session.flash(
        "status",
        "If that address has an account, a link to reset its password is on its way.",
    )?;
    Response::redirect(&urls.to("login", &[])?)
}

async fn reset_form(
    request: Request,
    views: Arc<Views>,
    sessions: Arc<Sessions>,
    reset: Arc<PasswordReset>,
) -> Result<Response> {
    require(&reset)?;
    let status = sessions.open(&request.ctx).await?.get::<String>("status");
    let mut token = request.query_value("token");
    if let Some(given) = &token
        && reset.check(given).await?.is_none()
    {
        token = None;
    }
    let data = serde_json::json!({ "status": status, "token": token, "minimum": MINIMUM_PASSWORD });
    let page = views.render(&request.ctx, "@Accounts/reset", data).await?;
    // The address of this page holds the token: it is not to be kept, nor passed
    // on in a Referer.
    Ok(Response::html(page)
        .with_header(header::CACHE_CONTROL, header::HeaderValue::from_static("no-store"))
        .with_header(
            header::REFERRER_POLICY,
            header::HeaderValue::from_static("strict-origin"),
        ))
}

async fn reset_password(
    request: Request,
    reset: Arc<PasswordReset>,
    auth: Arc<Auth>,
    sessions: Arc<Sessions>,
    urls: Arc<Urls>,
) -> Result<Response> {
    require(&reset)?;
    let typed = |name: &str| request.input(name).unwrap_or_default();
    let (token, new) = (typed("token"), typed("password"));
    let back = urls.to("password.reset", &[("token", &token)])?;
    if let Some(problem) = unusable(&new, &typed("password_confirmation")) {
        sessions.open(&request.ctx).await?.flash("status", problem)?;
        return Response::redirect(&back);
    }
    // The page it goes back to says the link no longer works.
    let Some(account) = reset.reset(&token, &new).await? else {
        return Response::redirect(&back);
    };
    if auth.identity(&request.ctx).await?.id == account.identity.id {
        auth.logout(&request.ctx).await?;
    }
    sessions.open(&request.ctx).await?.flash("status", CHANGED)?;
    Response::redirect(&urls.to("login", &[])?)
}

// The current password is asked for again: a browser left logged in, or a
// stolen session, is not enough to take the account over.
async fn change_own_password(
    request: Request,
    accounts: Arc<Accounts>,
    auth: Arc<Auth>,
    sessions: Arc<Sessions>,
    urls: Arc<Urls>,
) -> Result<Response> {
    let identity = auth.identity(&request.ctx).await?;
    let typed = |name: &str| request.input(name).unwrap_or_default();
    let new = typed("password");

    // Said before the current one is looked at.
    let mut problem = unusable(&new, &typed("password_confirmation"));
    if problem.is_none() {
        let email = accounts.email_of(&identity.id).await?;
        // Counted as a login is, so that guessing here is limited too.
        match auth.verify(&request.ctx, &email, &typed("current_password")).await? {
            Some(account) if accounts.change_password(&account, &new).await? => {}
            Some(_) => return Err(Error::http(409, "The account has just changed. Log in again.")),
            None => problem = Some("The current password is not right.".to_owned()),
        }
    }
    if let Some(problem) = problem {
        sessions.open(&request.ctx).await?.flash("status", problem)?;
        return Response::redirect(&urls.to("account", &[])?);
    }

    // As LPHP does, this browser logs in again too.
    auth.logout(&request.ctx).await?;
    let session = sessions.open(&request.ctx).await?;
    session.flash("status", CHANGED)?;
    Response::redirect(&urls.to("login", &[])?)
}

fn require_verification(verification: &EmailVerification) -> Result<()> {
    if verification.available() {
        return Ok(());
    }
    Err(Error::not_found())
}

// As with the password, the current one is asked for: a browser left logged in
// is not enough to move the account to another address.
async fn change_email(
    request: Request,
    accounts: Arc<Accounts>,
    verification: Arc<EmailVerification>,
    auth: Arc<Auth>,
    sessions: Arc<Sessions>,
    urls: Arc<Urls>,
) -> Result<Response> {
    require_verification(&verification)?;
    let identity = auth.identity(&request.ctx).await?;
    let typed = |name: &str| request.input(name).unwrap_or_default();
    let new = normalised(&typed("email"));
    let current = accounts.email_of(&identity.id).await?;

    let status = if NEW_ACCOUNT.check(&NewAccount { email: new.clone() }).is_err() {
        "Enter a new email address.".to_owned()
    } else if new == current {
        "That is your email address already.".to_owned()
    } else {
        match auth.verify(&request.ctx, &current, &typed("current_password")).await? {
            None => "The current password is not right.".to_owned(),
            Some(account) => {
                verification.limit(&identity.id).await?;
                verification.request_change(&request.ctx, &account, &new).await?;
                // The same whether or not another account has the address.
                format!("A link is on its way to {new}. Your address changes when you open it and confirm.")
            }
        }
    };
    sessions.open(&request.ctx).await?.flash("status", status)?;
    Response::redirect(&urls.to("account", &[])?)
}

async fn send_verification(
    request: Request,
    accounts: Arc<Accounts>,
    verification: Arc<EmailVerification>,
    auth: Arc<Auth>,
    sessions: Arc<Sessions>,
    urls: Arc<Urls>,
) -> Result<Response> {
    require_verification(&verification)?;
    let identity = auth.identity(&request.ctx).await?;
    let email = accounts.email_of(&identity.id).await?;
    verification.limit(&identity.id).await?;
    let status = match verification.send(&request.ctx, &email).await? {
        true => format!("A link to confirm it is on its way to {email}."),
        false => "Your email address is confirmed already.".to_owned(),
    };
    sessions.open(&request.ctx).await?.flash("status", status)?;
    Response::redirect(&urls.to("account", &[])?)
}

// Opening the link changes nothing, since mail scanners open links too: the
// page has a button that does.
async fn verify_form(request: Request, views: Arc<Views>, verification: Arc<EmailVerification>) -> Result<Response> {
    require_verification(&verification)?;
    let token = request.query_value("token").unwrap_or_default();
    let data = match verification.check(&token).await? {
        Some(pending) => serde_json::json!({ "token": token, "email": pending.email, "changes": pending.changes }),
        None => serde_json::json!({ "token": null }),
    };
    let page = views.render(&request.ctx, "@Accounts/verify", data).await?;
    // As for a password reset, the address of this page holds the token.
    Ok(Response::html(page)
        .with_header(header::CACHE_CONTROL, header::HeaderValue::from_static("no-store"))
        .with_header(
            header::REFERRER_POLICY,
            header::HeaderValue::from_static("strict-origin"),
        ))
}

async fn verify(
    request: Request,
    verification: Arc<EmailVerification>,
    auth: Arc<Auth>,
    sessions: Arc<Sessions>,
    urls: Arc<Urls>,
) -> Result<Response> {
    require_verification(&verification)?;
    let token = request.input("token").unwrap_or_default();
    // The page it goes back to says the link no longer works.
    let Some(done) = verification.confirm(&request.ctx, &token).await? else {
        return Response::redirect(&urls.to("email.verify", &[("token", &token)])?);
    };
    let mine = auth.identity(&request.ctx).await?.id == done.account.identity.id;
    let (status, to) = match done.changes {
        true => {
            if mine {
                auth.logout(&request.ctx).await?;
            }
            ("Your email address has been changed. Log in with the new one.", "login")
        }
        false if mine => ("Your email address is confirmed.", "account"),
        false => ("Your email address is confirmed.", "login"),
    };
    sessions.open(&request.ctx).await?.flash("status", status)?;
    Response::redirect(&urls.to(to, &[])?)
}

async fn sidebar(ctx: RequestContext, auth: Arc<Auth>) -> Result<serde_json::Value> {
    Ok(serde_json::json!({ "signed_in": auth.check(&ctx).await? }))
}

// From the terminal without echo, or from a pipe. Never from the command line,
// which would leave it in the shell's history.
fn read_password() -> Result<String> {
    if std::io::stdin().is_terminal() {
        return rpassword::prompt_password("Password: ").map_err(Error::internal);
    }
    let mut line = String::new();
    std::io::stdin().read_line(&mut line).map_err(Error::internal)?;
    Ok(line.trim_end_matches(['\r', '\n']).to_owned())
}

async fn list(_: Input, accounts: Arc<Accounts>) -> Result<()> {
    for account in accounts.list().await? {
        let state = if account.active { "active" } else { "suspended" };
        let address = if account.verified { "confirmed" } else { "unconfirmed" };
        let second = if account.two_factor { "2fa" } else { "-" };
        println!(
            "{:<32} {:<20} {state:<9} {address:<11} {second:<4} {} UTC  {}",
            account.email,
            account.name,
            utc(account.created_at),
            account.roles.join(", ")
        );
    }
    Ok(())
}

async fn create(input: Input, accounts: Arc<Accounts>, verification: Arc<EmailVerification>) -> Result<()> {
    let email = input.required("email")?;
    let name = input.value("name").unwrap_or_default();
    accounts.create(email, name, &read_password()?).await?;
    println!("created {}", normalised(email));
    if verification.available() {
        // The account is made either way, and its owner can ask again.
        match verification.send(&RequestContext::new(), email).await {
            Ok(_) => println!("a link to confirm the address is on its way"),
            Err(error) => eprintln!("the link to confirm the address was not sent: {error}"),
        }
    }
    Ok(())
}

async fn password(input: Input, accounts: Arc<Accounts>) -> Result<()> {
    let email = input.required("email")?;
    accounts.set_password(email, &read_password()?).await?;
    println!("password changed for {}", normalised(email));
    Ok(())
}

async fn suspend(input: Input, accounts: Arc<Accounts>) -> Result<()> {
    let email = input.required("email")?;
    accounts.set_active(email, false).await?;
    println!("suspended {}", normalised(email));
    Ok(())
}

async fn grant(input: Input, accounts: Arc<Accounts>) -> Result<()> {
    let (email, role) = (input.required("email")?, input.required("role")?);
    accounts.grant(email, role).await?;
    println!("{} now has the role {role}", normalised(email));
    Ok(())
}

async fn revoke(input: Input, accounts: Arc<Accounts>) -> Result<()> {
    let (email, role) = (input.required("email")?, input.required("role")?);
    accounts.revoke(email, role).await?;
    println!("{} no longer has the role {role}", normalised(email));
    Ok(())
}

async fn restore(input: Input, accounts: Arc<Accounts>) -> Result<()> {
    let email = input.required("email")?;
    accounts.set_active(email, true).await?;
    println!("restored {}", normalised(email));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_path_of_this_site_is_followed() {
        for target in ["/", "/account", "/notes?page=2", "/a%20b"] {
            assert!(is_local(target), "{target}");
        }
        let elsewhere = [
            "",
            "account",
            "https://evil.test",
            "//evil.test",
            "/\\evil.test",
            "/\t/evil.test",
            "/\n/evil.test",
            " /account",
            "/a b",
        ];
        for target in elsewhere {
            assert!(!is_local(target), "{target:?}");
        }
    }

    #[test]
    fn times_are_written_as_dates() {
        assert_eq!(utc(0), "1970-01-01 00:00");
        assert_eq!(utc(951_782_400), "2000-02-29 00:00");
        assert_eq!(utc(1_767_225_599), "2025-12-31 23:59");
        assert_eq!(utc(1_767_225_600), "2026-01-01 00:00");
    }
}
