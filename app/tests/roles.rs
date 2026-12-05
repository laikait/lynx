//! Roles kept in the database, through the real pipeline.

use std::path::PathBuf;
use std::sync::Arc;

use lynx::{
    Booted, Config, Connections, Database, Engine, Method, Migrator, ModuleContext, Query, Request, Response,
    StatusCode, Value, header,
};
use module_accounts::Accounts;

const ADA: &str = "ada@example.test";

fn probe(m: &mut ModuleContext) {
    m.capability("invoice.view", "See invoices.")
        .capability("invoice.void", "Cancel an invoice.")
        .role("auditor", &["invoice.view"], &[]);
    m.routes(|r| {
        r.get("/view", |_: Request| async { Ok(Response::text("seen")) })
            .can("invoice.view");
        r.get("/void", |_: Request| async { Ok(Response::text("void")) })
            .can("invoice.void");
    });
}

struct App {
    booted: Booted,
    accounts: Arc<Accounts>,
    token: String,
}

async fn boot() -> App {
    let mut config = Config::default();
    config.set("database.connections.default.url", "sqlite::memory:");
    let templates = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../templates");
    let booted = app::install(Engine::new(config, templates))
        .module("Probe", probe)
        .boot()
        .unwrap();
    let database = booted.services.get::<Connections>().unwrap().get(None).unwrap();
    Migrator::new(database, &booted.migrations).migrate().await.unwrap();
    let accounts = booted.services.get::<Accounts>().unwrap();
    accounts.create(ADA, "Ada", "correct horse battery").await.unwrap();
    let token = accounts.create_token(ADA, "tests", None).await.unwrap();
    App {
        booted,
        accounts,
        token,
    }
}

impl App {
    fn db(&self) -> Database {
        self.booted.services.get::<Connections>().unwrap().get(None).unwrap()
    }

    // Which of the two pages Ada may open now.
    async fn may(&self) -> (bool, bool) {
        let mut open = [false; 2];
        for (path, open) in ["/view", "/void"].into_iter().zip(&mut open) {
            let mut request = Request::new(Method::GET, path).unwrap();
            let bearer = format!("Bearer {}", self.token).parse().unwrap();
            request.headers.insert(header::AUTHORIZATION, bearer);
            let status = self.booted.http.handle(request).await.status;
            assert!(matches!(status, StatusCode::OK | StatusCode::FORBIDDEN), "{status}");
            *open = status == StatusCode::OK;
        }
        (open[0], open[1])
    }

    // Writes a row as somebody with the database in hand could.
    async fn write(&self, table: &str, row: Vec<(&str, Value)>) {
        Query::table(table).insert(&mut self.db(), row).await.unwrap();
    }

    async fn held(&self) -> Vec<String> {
        self.accounts.list().await.unwrap().remove(0).roles
    }
}

#[tokio::test]
async fn a_database_role_is_made_given_changed_and_taken_away() {
    let app = boot().await;
    let accounts = &app.accounts;
    assert_eq!(app.may().await, (false, false));

    accounts.save_role("support", &["invoice.view"]).await.unwrap();
    assert!(app.may().await == (false, false), "nobody has it yet");
    accounts.grant(ADA, "support").await.unwrap();
    accounts.grant(ADA, "support").await.unwrap();
    assert_eq!(app.may().await, (true, false));
    assert_eq!(app.held().await, ["support"]);

    // A change reaches whoever has the role, without a new login or grant.
    accounts
        .save_role("support", &["invoice.void", " invoice.void "])
        .await
        .unwrap();
    assert_eq!(app.may().await, (false, true));
    let roles = accounts.stored_roles().await.unwrap();
    assert!(roles.len() == 1 && roles[0].capabilities == ["invoice.void"]);

    // Roles of both kinds add up.
    accounts.grant(ADA, "auditor").await.unwrap();
    assert_eq!(app.may().await, (true, true));
    assert_eq!(app.held().await, ["auditor", "support"]);

    accounts.revoke(ADA, "support").await.unwrap();
    assert_eq!(app.may().await, (true, false));
    assert!(accounts.revoke(ADA, "support").await.is_err());
}

#[tokio::test]
async fn deleting_a_role_takes_it_from_everybody_for_good() {
    let app = boot().await;
    let accounts = &app.accounts;
    accounts.save_role("support", &["invoice.view"]).await.unwrap();
    accounts.grant(ADA, "support").await.unwrap();

    accounts.delete_role("support").await.unwrap();
    assert_eq!(app.may().await, (false, false));
    assert!(app.held().await.is_empty());
    assert!(accounts.delete_role("support").await.is_err());
    assert!(accounts.grant(ADA, "support").await.is_err());

    accounts.save_role("support", &["invoice.view"]).await.unwrap();
    assert_eq!(app.may().await, (false, false));
}

#[tokio::test]
async fn a_role_holds_only_declared_capabilities_and_takes_no_declared_name() {
    let app = boot().await;
    let accounts = &app.accounts;
    for capabilities in [
        &[][..],
        &[""],
        &["invoice.vie"],
        &["invoice.*"],
        &["*"],
        &["invoice.view", "x"],
    ] {
        assert!(
            accounts.save_role("support", capabilities).await.is_err(),
            "{capabilities:?}"
        );
    }
    for name in [
        "",
        "Support",
        "two words",
        "support.",
        "admin",
        "auditor",
        &"a".repeat(41),
    ] {
        assert!(accounts.save_role(name, &["invoice.view"]).await.is_err(), "{name:?}");
    }
    assert!(accounts.stored_roles().await.unwrap().is_empty());
    accounts.save_role(&"a".repeat(40), &["invoice.view"]).await.unwrap();
    assert!(accounts.grant(ADA, "nobody-made-this").await.is_err());
    accounts.save_role("support", &["invoice.view"]).await.unwrap();
    assert!(accounts.grant(ADA, "SUPPORT").await.is_err());
}

#[tokio::test]
async fn the_tables_cannot_hand_out_more_than_a_role_may_hold() {
    let app = boot().await;
    let accounts = &app.accounts;
    let ada: i64 = 1;

    // A database assignment named like a declared role is not that role, as
    // when a module comes to declare a name the database already used.
    let held = |role: &str| vec![("account_id", ada.into()), ("role", role.into())];
    app.write("account_database_roles", held("admin")).await;
    app.write("account_database_roles", held("auditor")).await;
    assert_eq!(app.may().await, (false, false));
    // What it holds of its own does count, and only that.
    let row = vec![("role", "auditor".into()), ("capabilities", "invoice.void".into())];
    app.write("account_role_definitions", row).await;
    assert_eq!(app.may().await, (false, true));
    accounts.revoke(ADA, "auditor").await.unwrap();
    accounts.revoke(ADA, "admin").await.unwrap();

    // Neither a pattern nor an undeclared name written by hand grants anything.
    let row = vec![
        ("role", "all".into()),
        ("capabilities", "*,invoice.*,other.thing".into()),
    ];
    app.write("account_role_definitions", row).await;
    accounts.grant(ADA, "all").await.unwrap();
    assert_eq!(app.may().await, (false, false));
}

#[tokio::test]
async fn database_roles_are_managed_on_the_command_line() {
    let app = boot().await;
    let run = async |args: &[&str]| {
        let args: Vec<String> = args.iter().map(|a| (*a).to_owned()).collect();
        app.booted.commands.dispatch(&args, app.booted.services.clone()).await
    };
    assert_eq!(run(&["accounts:role:list"]).await, 0);
    assert_eq!(
        run(&["accounts:role:set", "support", "invoice.view, invoice.void"]).await,
        0
    );
    assert_ne!(run(&["accounts:role:set", "support", "invoice.nope"]).await, 0);
    assert_ne!(run(&["accounts:role:set", "support"]).await, 0);
    assert_eq!(run(&["accounts:grant", ADA, "support"]).await, 0);
    assert_eq!(app.may().await, (true, true));
    assert_eq!(run(&["accounts:role:list"]).await, 0);
    assert_eq!(run(&["accounts:role:delete", "support"]).await, 0);
    assert_ne!(run(&["accounts:role:delete", "support"]).await, 0);
    assert_eq!(app.may().await, (false, false));
}
