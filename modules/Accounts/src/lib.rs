//! Accounts kept in the database, with pages to log in and out. The engine knows
//! nothing about them beyond the `UserProvider` implemented here. Which roles
//! exist is declared by modules; which of them an account holds is stored here.

use std::io::IsTerminal;
use std::sync::Arc;

use lynx::{
    Account, Auth, Authorizer, BoxFuture, Connections, Error, Identity, Input, ModuleContext, Passwords, Query,
    Request, RequestContext, Response, Result, Row, Sessions, Urls, UserProvider, Value, Views,
};

include!(concat!(env!("OUT_DIR"), "/embedded.rs"));

const TABLE: &str = "accounts";
const ROLES: &str = "account_roles";
const MINIMUM_PASSWORD: usize = 8;

pub struct Accounts {
    connections: Arc<Connections>,
    passwords: Arc<Passwords>,
    authorizer: Arc<Authorizer>,
}

// Logins are matched without regard to case or surrounding space.
fn normalised(login: &str) -> String {
    login.trim().to_lowercase()
}

// A new one ends the sessions started under the old one.
fn revision() -> Result<String> {
    let mut bytes = [0; 16];
    getrandom::fill(&mut bytes).map_err(Error::internal)?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

fn account(row: &Row) -> Result<Account> {
    Ok(Account {
        identity: Identity {
            id: row.int("id")?.to_string(),
            name: row.text("name")?.to_owned(),
            roles: Vec::new(),
        },
        password_hash: Some(row.text("password_hash")?.to_owned()),
        active: matches!(row.get("active")?, Value::Bool(true) | Value::Int(1)),
        revision: Some(row.text("revision")?.to_owned()),
    })
}

fn id_of(account: &Account) -> Result<i64> {
    account.identity.id.parse().map_err(Error::internal)
}

impl Accounts {
    async fn first(&self, query: Query) -> Result<Option<Account>> {
        let mut db = self.connections.get(None)?;
        let Some(mut found) = query.first(&mut db).await?.as_ref().map(account).transpose()? else {
            return Ok(None);
        };
        let held = Query::table(ROLES)
            .select(&["role"])
            .filter("account_id", "=", id_of(&found)?)
            .order_by("role")
            .get(&mut db)
            .await?;
        found.identity.roles = held
            .iter()
            .map(|row| row.text("role").map(str::to_owned))
            .collect::<Result<_>>()?;
        Ok(Some(found))
    }

    // The account of that login, which has to exist.
    async fn existing(&self, login: &str) -> Result<Account> {
        let login = normalised(login);
        self.by_login(&login)
            .await?
            .ok_or_else(|| Error::internal(format!("there is no account \"{login}\"")))
    }

    /// Gives an account a role. It applies from the next request.
    pub async fn grant(&self, login: &str, role: &str) -> Result<()> {
        if !self.authorizer.has_role(role) {
            return Err(Error::internal(format!("nothing declares the role \"{role}\"")));
        }
        let account = self.existing(login).await?;
        if account.identity.roles.iter().any(|held| held == role) {
            return Ok(());
        }
        let row = vec![("account_id", id_of(&account)?.into()), ("role", role.into())];
        let mut db = self.connections.get(None)?;
        Query::table(ROLES).insert(&mut db, row).await.map(drop)
    }

    /// Takes a role away, whether or not anything still declares it.
    pub async fn revoke(&self, login: &str, role: &str) -> Result<()> {
        let account = self.existing(login).await?;
        let mut db = self.connections.get(None)?;
        let query = Query::table(ROLES)
            .filter("account_id", "=", id_of(&account)?)
            .filter("role", "=", role);
        if query.delete(&mut db).await? == 0 {
            return Err(Error::internal(format!(
                "that account does not have the role \"{role}\""
            )));
        }
        Ok(())
    }

    async fn hashed(&self, password: &str) -> Result<String> {
        if password.chars().count() < MINIMUM_PASSWORD {
            return Err(Error::internal(format!(
                "a password needs at least {MINIMUM_PASSWORD} characters"
            )));
        }
        self.passwords.hash(password).await
    }

    pub async fn create(&self, login: &str, name: &str, password: &str) -> Result<()> {
        let login = normalised(login);
        if login.is_empty() {
            return Err(Error::internal("an account needs a login"));
        }
        if self.by_login(&login).await?.is_some() {
            return Err(Error::internal(format!("there is already an account \"{login}\"")));
        }
        let name = match name.trim() {
            "" => login.clone(),
            name => name.to_owned(),
        };
        let row = vec![
            ("password_hash", self.hashed(password).await?.into()),
            ("login", login.into()),
            ("name", name.into()),
            ("revision", revision()?.into()),
        ];
        let mut db = self.connections.get(None)?;
        Query::table(TABLE).insert(&mut db, row).await.map(drop)
    }

    /// Also logs the account out everywhere.
    pub async fn set_password(&self, login: &str, password: &str) -> Result<()> {
        let changes = vec![
            ("password_hash", self.hashed(password).await?.into()),
            ("revision", revision()?.into()),
        ];
        self.change(login, changes).await
    }

    /// A suspended account cannot log in and loses the sessions it has.
    pub async fn set_active(&self, login: &str, active: bool) -> Result<()> {
        self.change(login, vec![("active", active.into())]).await
    }

    async fn change(&self, login: &str, changes: Vec<(&str, Value)>) -> Result<()> {
        let login = normalised(login);
        self.existing(&login).await?;
        let mut db = self.connections.get(None)?;
        let query = Query::table(TABLE).filter("login", "=", login);
        query.update(&mut db, changes).await.map(drop)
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
            self.first(Query::table(TABLE).filter("login", "=", login)).await
        })
    }

    fn rehash<'a>(&'a self, id: &'a str, hash: &'a str) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let Ok(id) = id.parse::<i64>() else {
                return Ok(());
            };
            let mut db = self.connections.get(None)?;
            let query = Query::table(TABLE).filter("id", "=", id);
            query
                .update(&mut db, vec![("password_hash", hash.into())])
                .await
                .map(drop)
        })
    }
}

pub fn module(m: &mut ModuleContext) {
    m.version("1.0.0").embedded(embedded());

    m.services(|s| {
        s.singleton(|b| {
            Ok(Accounts {
                connections: b.get::<Connections>()?,
                passwords: b.get::<Passwords>()?,
                authorizer: b.get::<Authorizer>()?,
            })
        });
    });
    m.user_provider::<Accounts>();
    // Everything any module declares. Given only on purpose, with accounts:grant.
    m.role("admin", &["*"], &[]);

    m.routes(|r| {
        r.get("/login", form).name("login");
        r.post("/login", log_in);
        r.post("/logout", log_out).name("logout");
        r.get("/account", home).name("account").auth();
    });

    m.commands(|c| {
        c.add("accounts:create", create)?
            .describe("Create an account; asks for the password.")
            .argument("login", true)
            .option("name", None, None);
        c.add("accounts:password", password)?
            .describe("Set a password and log the account out everywhere.")
            .argument("login", true);
        c.add("accounts:suspend", suspend)?
            .describe("Stop an account being used.")
            .argument("login", true);
        c.add("accounts:restore", restore)?
            .describe("Let a suspended account be used again.")
            .argument("login", true);
        c.add("accounts:grant", grant)?
            .describe("Give an account a role.")
            .argument("login", true)
            .argument("role", true);
        c.add("accounts:revoke", revoke)?
            .describe("Take a role away from an account.")
            .argument("login", true)
            .argument("role", true);
        Ok(())
    });

    m.slot_with("layout.sidebar", "@Accounts/sidebar", 10, sidebar);
}

async fn form(request: Request, views: Arc<Views>, sessions: Arc<Sessions>) -> Result<Response> {
    let status = sessions.open(&request.ctx).await?.get::<String>("status");
    let data = serde_json::json!({ "status": status });
    let page = views.render(&request.ctx, "@Accounts/login", data).await?;
    Ok(Response::html(page))
}

async fn log_in(request: Request, auth: Arc<Auth>, sessions: Arc<Sessions>, urls: Arc<Urls>) -> Result<Response> {
    let login = request.input("login").unwrap_or_default();
    let password = request.input("password").unwrap_or_default();
    if auth.attempt(&request.ctx, &login, &password).await?.is_some() {
        return Response::redirect(&urls.to("account", &[])?);
    }
    // One answer for every kind of failure.
    let session = sessions.open(&request.ctx).await?;
    session.flash("status", "Those details are not right.")?;
    Response::redirect(&urls.to("login", &[])?)
}

async fn log_out(request: Request, auth: Arc<Auth>, urls: Arc<Urls>) -> Result<Response> {
    auth.logout(&request.ctx).await?;
    Response::redirect(&urls.to("login", &[])?)
}

async fn home(request: Request, auth: Arc<Auth>, views: Arc<Views>) -> Result<Response> {
    let user = auth.identity(&request.ctx).await?;
    let data = serde_json::json!({ "name": user.name });
    let page = views.render(&request.ctx, "@Accounts/account", data).await?;
    Ok(Response::html(page))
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

async fn create(input: Input, accounts: Arc<Accounts>) -> Result<()> {
    let login = input.required("login")?;
    let name = input.value("name").unwrap_or_default();
    accounts.create(login, name, &read_password()?).await?;
    println!("created {}", normalised(login));
    Ok(())
}

async fn password(input: Input, accounts: Arc<Accounts>) -> Result<()> {
    let login = input.required("login")?;
    accounts.set_password(login, &read_password()?).await?;
    println!("password changed for {}", normalised(login));
    Ok(())
}

async fn suspend(input: Input, accounts: Arc<Accounts>) -> Result<()> {
    let login = input.required("login")?;
    accounts.set_active(login, false).await?;
    println!("suspended {}", normalised(login));
    Ok(())
}

async fn grant(input: Input, accounts: Arc<Accounts>) -> Result<()> {
    let (login, role) = (input.required("login")?, input.required("role")?);
    accounts.grant(login, role).await?;
    println!("{} now has the role {role}", normalised(login));
    Ok(())
}

async fn revoke(input: Input, accounts: Arc<Accounts>) -> Result<()> {
    let (login, role) = (input.required("login")?, input.required("role")?);
    accounts.revoke(login, role).await?;
    println!("{} no longer has the role {role}", normalised(login));
    Ok(())
}

async fn restore(input: Input, accounts: Arc<Accounts>) -> Result<()> {
    let login = input.required("login")?;
    accounts.set_active(login, true).await?;
    println!("restored {}", normalised(login));
    Ok(())
}
