//! Signing in with another site: which account somebody there is, and the pages
//! that start and finish the sign-in. `lynx::Social` runs the flow with the other
//! site; this decides who it was.
//!
//! The rule is the cautious one, and in this order:
//!
//! 1. the account already linked to that provider's id for them;
//! 2. else the account with the same email address, linked from now on, only when
//!    the provider says the address is theirs *and* the address has been proven
//!    here too. Linking on an address nobody proved is how one person signs in as
//!    another;
//! 3. else a new account, when `auth.social.register` is on and the provider
//!    vouches for the address. It has no password: password login refuses it
//!    until one is set;
//! 4. else nobody.
//!
//! The `social.account` filter may refuse what the rule decided. Two-factor still
//! applies: the other site is a first factor, as a password is.

use std::sync::Arc;

use lynx::{
    Account, Auth, Error, Filters, HookKey, Hooks, Query, Request, RequestContext, Response, Result, Sessions, Social,
    SocialUser, Urls, UserProvider, Value,
};

use crate::{
    Accounts, NEW_ACCOUNT, NewAccount, TABLE, TwoFactor, id_of, is_local, normalised, now, revision, two_factor,
};

pub(crate) const LINKS: &str = "account_social_links";

/// A site's name as people read it: `google` is Google.
pub(crate) fn label(name: &str) -> String {
    let mut chars = name.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => String::new(),
    }
}

// What came of linking a site to an account.
enum Linked {
    Done,
    AlreadyYours,
    SomebodyElse,
    AnotherOfTheSite,
}

/// Fired once the other site has said who somebody is there, before anything
/// here is decided: for a sign-in and for linking a site to an account alike. A
/// listener that fails stops the sign-in.
pub const AUTH_SOCIAL_USER: HookKey<SocialUser> = HookKey::new("auth.social_user");

/// Runs once the rule has chosen who somebody is, or that nobody is to be made for
/// them, so that an application can refuse: a company address only, say.
pub const SOCIAL_ACCOUNT: HookKey<SocialDecision> = HookKey::new("social.account");

/// One sign-in that the rule has allowed. It can only be turned into a refusal.
pub struct SocialDecision {
    user: SocialUser,
    new: bool,
    refused: bool,
}

impl SocialDecision {
    pub fn user(&self) -> &SocialUser {
        &self.user
    }

    /// Whether an account would be made for this person.
    pub fn is_new(&self) -> bool {
        self.new
    }

    pub fn refuse(&mut self) {
        self.refused = true;
    }
}

enum Found {
    Linked(Account),
    SameEmail(Account),
    New,
    Nobody,
}

impl Accounts {
    async fn social_find(&self, user: &SocialUser, register: bool) -> Result<Found> {
        let mut db = self.db()?;
        let linked = Query::table(LINKS)
            .filter("provider", "=", user.provider.as_str())
            .filter("subject", "=", user.id.as_str());
        if let Some(Value::Int(id)) = linked.value(&mut db, "account_id").await? {
            // A link to an account that is gone is not a way in.
            return Ok(match self.by_id(&id.to_string()).await? {
                Some(account) => Found::Linked(account),
                None => Found::Nobody,
            });
        }
        let (true, Some(email)) = (user.verified_email, user.email.as_deref()) else {
            return Ok(Found::Nobody);
        };
        let email = normalised(email);
        let Some(account) = self
            .first(Query::table(TABLE).filter("email", "=", email.as_str()))
            .await?
        else {
            return Ok(if register { Found::New } else { Found::Nobody });
        };
        // Proven here too, and not already somebody else at this provider.
        let theirs = Query::table(LINKS).filter("account_id", "=", id_of(&account)?).filter(
            "provider",
            "=",
            user.provider.as_str(),
        );
        if account.identity.verified_email.is_none() || theirs.count(&mut db).await? > 0 {
            return Ok(Found::Nobody);
        }
        Ok(Found::SameEmail(account))
    }

    async fn social_link(&self, account_id: i64, user: &SocialUser) -> Result<()> {
        let row = vec![
            ("account_id", account_id.into()),
            ("provider", user.provider.as_str().into()),
            ("subject", user.id.as_str().into()),
            ("created_at", now()?.into()),
        ];
        match Query::table(LINKS).insert(&mut self.db()?, row).await {
            // Linked at the same moment by another request.
            Err(Error::Duplicate(_)) => Ok(()),
            inserted => inserted.map(drop),
        }
    }

    // An account for somebody the other site vouches for. `None` if the address
    // was taken at the same moment.
    async fn social_create(&self, user: &SocialUser) -> Result<Option<Account>> {
        let email = user.email.as_deref().unwrap_or_default();
        let NewAccount { email } = NEW_ACCOUNT.check(&NewAccount {
            email: normalised(email),
        })?;
        let name = match user.name.trim() {
            "" => email.split('@').next().unwrap_or(&email).to_owned(),
            name => name.chars().take(100).collect(),
        };
        let row = vec![
            ("password_hash", "".into()),
            ("email", email.as_str().into()),
            ("name", name.into()),
            ("created_at", now()?.into()),
            ("verified_at", now()?.into()),
            ("revision", revision()?.into()),
        ];
        match Query::table(TABLE).insert(&mut self.db()?, row).await {
            Err(Error::Duplicate(_)) => return Ok(None),
            inserted => inserted.map(drop)?,
        }
        self.first(Query::table(TABLE).filter("email", "=", email.as_str()))
            .await
    }

    // Links who somebody is at a site to the account they are logged in as.
    async fn social_link_to(&self, account_id: i64, user: &SocialUser) -> Result<Linked> {
        let mut db = self.db()?;
        let owner = Query::table(LINKS)
            .filter("provider", "=", user.provider.as_str())
            .filter("subject", "=", user.id.as_str())
            .value(&mut db, "account_id")
            .await?;
        match owner {
            Some(Value::Int(id)) if id == account_id => return Ok(Linked::AlreadyYours),
            Some(_) => return Ok(Linked::SomebodyElse),
            None => {}
        }
        if self
            .links_of(account_id)
            .await?
            .iter()
            .any(|(p, _)| *p == user.provider)
        {
            return Ok(Linked::AnotherOfTheSite);
        }
        let row = vec![
            ("account_id", account_id.into()),
            ("provider", user.provider.as_str().into()),
            ("subject", user.id.as_str().into()),
            ("created_at", now()?.into()),
        ];
        match Query::table(LINKS).insert(&mut db, row).await {
            Err(Error::Duplicate(_)) => Ok(Linked::SomebodyElse),
            inserted => inserted.map(|_| Linked::Done),
        }
    }

    /// The sites an account is linked to, by name, and since when.
    pub(crate) async fn links_of(&self, account_id: i64) -> Result<Vec<(String, i64)>> {
        let rows = Query::table(LINKS)
            .select(&["provider", "created_at"])
            .filter("account_id", "=", account_id)
            .order_by("provider")
            .get(&mut self.db()?)
            .await?;
        rows.iter()
            .map(|row| Ok((row.text("provider")?.to_owned(), row.int("created_at")?)))
            .collect()
    }

    pub(crate) async fn social_unlink(&self, account_id: i64, provider: &str) -> Result<bool> {
        let gone = Query::table(LINKS)
            .filter("account_id", "=", account_id)
            .filter("provider", "=", provider)
            .delete(&mut self.db()?)
            .await?;
        Ok(gone > 0)
    }

    /// Which sites an account can be signed in from, as the names stored.
    pub async fn social_providers(&self, email: &str) -> Result<Vec<String>> {
        let account = self.existing(email).await?;
        let links = Query::table(LINKS)
            .select(&["provider"])
            .filter("account_id", "=", id_of(&account)?)
            .order_by("provider");
        let found = links.get(&mut self.db()?).await?;
        found
            .iter()
            .map(|row| row.text("provider").map(str::to_owned))
            .collect()
    }
}

/// The pages' service: the sites, who somebody there is, and where to send them.
pub struct SocialSignIn {
    social: Arc<Social>,
    accounts: Arc<Accounts>,
    filters: Arc<Filters>,
    hooks: Arc<Hooks>,
    urls: Arc<Urls>,
}

impl SocialSignIn {
    pub(crate) fn new(
        social: Arc<Social>,
        accounts: Arc<Accounts>,
        filters: Arc<Filters>,
        hooks: Arc<Hooks>,
        urls: Arc<Urls>,
    ) -> Self {
        Self {
            social,
            accounts,
            filters,
            hooks,
            urls,
        }
    }

    /// The sites that can be signed in with, for the login page: a name for
    /// each, and where its link goes, which brings the visitor back to `next`.
    pub(crate) fn links(&self, next: Option<&str>, urls: &Urls) -> Result<Vec<serde_json::Value>> {
        let mut links = Vec::new();
        for name in self.social.names() {
            let mut values = vec![("provider", name)];
            values.extend(next.map(|next| ("return", next)));
            let url = urls.to("social.redirect", &values)?;
            links.push(serde_json::json!({ "name": name, "label": label(name), "url": url }));
        }
        Ok(links)
    }

    /// The names of the sites that can be signed in with.
    pub fn names(&self) -> Vec<String> {
        self.social.names().into_iter().map(str::to_owned).collect()
    }

    fn callback(&self, provider: &str) -> Result<String> {
        self.urls.full("social.callback", &[("provider", provider)])
    }

    // Sends the visitor to the site to link it to the account `account_id`,
    // and back to `return_to` afterwards.
    pub(crate) async fn start_link(&self, provider: &str, account_id: &str, return_to: &str) -> Result<Response> {
        self.social
            .redirect_to_link(provider, &self.callback(provider)?, account_id, Some(return_to))
            .await
    }

    // Who somebody is, by the rule above and then the filter. `None` for nobody.
    async fn account(&self, ctx: &RequestContext, user: &SocialUser) -> Result<Option<Account>> {
        let found = self.accounts.social_find(user, self.social.registers()).await?;
        if matches!(found, Found::Nobody) {
            return Ok(None);
        }
        if self.filters.has(SOCIAL_ACCOUNT) {
            let decision = SocialDecision {
                user: user.clone(),
                new: matches!(found, Found::New),
                refused: false,
            };
            if self.filters.apply(SOCIAL_ACCOUNT, ctx, decision).await?.refused {
                return Ok(None);
            }
        }
        let account = match found {
            Found::Linked(account) => return Ok(Some(account)),
            Found::SameEmail(account) => account,
            Found::New => match self.accounts.social_create(user).await? {
                Some(account) => account,
                None => return Ok(None),
            },
            Found::Nobody => return Ok(None),
        };
        self.accounts.social_link(id_of(&account)?, user).await?;
        Ok(Some(account))
    }
}

pub(crate) async fn redirect(request: Request, signin: Arc<SocialSignIn>) -> Result<Response> {
    let provider = request.param("provider").unwrap_or_default().to_owned();
    if !signin.social.has(&provider) {
        return Err(Error::not_found());
    }
    let back = request.query_value("return").filter(|r| is_local(r));
    signin
        .social
        .redirect(&provider, &signin.callback(&provider)?, back.as_deref())
        .await
}

pub(crate) async fn callback(
    request: Request,
    signin: Arc<SocialSignIn>,
    auth: Arc<Auth>,
    sessions: Arc<Sessions>,
    two_factor: Arc<TwoFactor>,
) -> Result<Response> {
    let provider = request.param("provider").unwrap_or_default().to_owned();
    if !signin.social.has(&provider) {
        return Err(Error::not_found());
    }
    let arrived = signin
        .social
        .callback(&provider, &request, &signin.callback(&provider)?)
        .await?;
    let forget = signin.social.forget();
    signin.hooks.fire(AUTH_SOCIAL_USER, &request.ctx, &arrived.user).await?;
    if let Some(account_id) = arrived.linking {
        // Only the account that began it: whoever is logged in now has to be it.
        let current = auth.identity(&request.ctx).await?;
        if current.is_guest() || current.id != account_id || current.scopes.is_some() {
            return Err(Error::http(
                403,
                "Log in as the account that began linking this site, then link it again.",
            ));
        }
        let id: i64 = account_id.parse().map_err(Error::internal)?;
        let site = label(&provider);
        let status = match signin.accounts.social_link_to(id, &arrived.user).await? {
            Linked::Done => format!("{site} is linked: you can sign in with it."),
            Linked::AlreadyYours => format!("That {site} account was already linked to yours."),
            Linked::SomebodyElse => format!("That {site} account belongs to another account here."),
            Linked::AnotherOfTheSite => format!("Another {site} account is linked. Unlink it first."),
        };
        sessions.open(&request.ctx).await?.flash("status", &status)?;
        let to = match arrived.return_to.filter(|n| is_local(n)) {
            Some(to) => to,
            None => signin.urls.to("account.sites", &[])?,
        };
        return Response::redirect(&to)?.with_cookie(&forget);
    }
    let account = signin
        .account(&request.ctx, &arrived.user)
        .await?
        .filter(|account| account.active);
    let Some(account) = account else {
        return Err(Error::http(
            403,
            format!("No account here belongs to that {provider} account."),
        ));
    };
    let next = arrived.return_to.filter(|n| is_local(n));
    // The other site is a first factor, as a password is.
    if two_factor.enabled(id_of(&account)?).await? {
        two_factor::wait_for_code(&sessions.open(&request.ctx).await?, &account, next)?;
        return Response::redirect(&signin.urls.to("login.code", &[])?)?.with_cookie(&forget);
    }
    auth.login(&request.ctx, &account).await?;
    let to = match next {
        Some(next) => next,
        None => signin.urls.to("account", &[])?,
    };
    Response::redirect(&to)?.with_cookie(&forget)
}

/// A site that posts its answer from its own site (Apple): sent on to the
/// callback as a `GET`, which brings this site's cookies. See `Social::bounce`.
pub(crate) async fn bounce(request: Request, signin: Arc<SocialSignIn>) -> Result<Response> {
    let provider = request.param("provider").unwrap_or_default().to_owned();
    if !signin.social.has(&provider) {
        return Err(Error::not_found());
    }
    signin.social.bounce(&provider, &request, &signin.callback(&provider)?)
}
