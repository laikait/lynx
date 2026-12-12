//! The same behaviour on every database LYNX supports: SQLite always, the
//! PostgreSQL database `LYNX_TEST_POSTGRES_URL` names, and the MySQL or MariaDB
//! server `LYNX_TEST_MYSQL_URL` names, where they name one. Each test empties
//! and uses a schema, or there a database, of its own: one run at a time.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use lynx::{
    Aggregate, Booted, Cache, CommandRunner, Config, Connections, Count, Database, Engine, Error, Executor,
    ForeignAction, Isolation, Job, Limit, Mailer, Method, Migration, Migrator, ModuleContext, Outcome, Owned, Query,
    Queue, RateLimiter, Raw, Request, RequestContext, ScheduleOutcome, Scheduler, StatusCode, Tables, TokenProvider,
    TransactionOptions, UserProvider, Value, header, seed, totp,
};
use module_accounts::{Accounts, EmailVerification, TwoFactor};
use serde::{Deserialize, Serialize};

const PASSWORD: &str = "correct horse battery";

// The URLs of one empty database of each kind.
async fn databases(name: &str) -> Vec<String> {
    let mut urls = vec!["sqlite::memory:".to_owned()];
    if let Ok(server) = std::env::var("LYNX_TEST_POSTGRES_URL") {
        let schema = format!("lynx_app_{name}");
        let mut database = Database::open(&server, 1).unwrap();
        for statement in [
            format!("DROP SCHEMA IF EXISTS {schema} CASCADE"),
            format!("CREATE SCHEMA {schema}"),
        ] {
            database.execute(&statement, Vec::new()).await.unwrap();
        }
        let join = if server.contains('?') { '&' } else { '?' };
        urls.push(format!("{server}{join}options[search_path]={schema}"));
    }
    if let Ok(server) = std::env::var("LYNX_TEST_MYSQL_URL") {
        urls.push(mysql(&server, &format!("lynx_app_{name}")).await);
    }
    urls
}

// An emptied database of the name on the MySQL or MariaDB server whose URL is
// given, and its URL.
async fn mysql(server: &str, name: &str) -> String {
    let mut database = Database::open(server, 1).unwrap();
    for statement in [
        format!("DROP DATABASE IF EXISTS {name}"),
        format!("CREATE DATABASE {name}"),
    ] {
        database.execute(&statement, Vec::new()).await.unwrap();
    }
    // mysql://user:password@host:port/database?options
    let (address, options) = server.split_at(server.find('?').unwrap_or(server.len()));
    let host = address.find("//").unwrap() + 2;
    let path = address[host..].find('/').map_or(address.len(), |at| host + at);
    format!("{}/{name}{options}", &address[..path])
}

fn is_mysql(url: &str) -> bool {
    url.starts_with("mysql:") || url.starts_with("mariadb:")
}

// Something a database role can hold.
fn capable(m: &mut ModuleContext) {
    m.capability("notes.probe", "For these tests.");
}

fn boot(url: &str) -> Booted {
    let mut config = Config::default();
    config.set("database.connections.default.url", url);
    // For links by mail.
    config.set("security.key", "base64:MDEyMzQ1Njc4OWFiY2RlZjAxMjM0NTY3ODlhYmNkZWY=");
    config.set("app.url", "https://app.example.test");
    config.set("mail.transport", "memory");
    config.set("mail.from.address", "app@example.test");
    let templates = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../templates");
    let engine = app::install(Engine::new(config, templates));
    engine.module("Capable", capable).boot().unwrap()
}

fn connection(booted: &Booted) -> Database {
    booted.services.get::<Connections>().unwrap().get(None).unwrap()
}

#[tokio::test]
async fn the_application_migrates_seeds_logs_in_and_rolls_back() {
    for url in databases("application").await {
        let booted = boot(&url);
        let database = connection(&booted);
        let migrator = Migrator::new(database.clone(), &booted.migrations);
        let count = booted.migrations.len();

        assert_eq!(migrator.migrate().await.unwrap().len(), count);
        assert!(migrator.migrate().await.unwrap().is_empty());
        seed(&database, &booted.seeders, None).await.unwrap();
        seed(&database, &booted.seeders, None).await.unwrap();
        let notes = Query::table("notes").count(&mut database.clone()).await.unwrap();
        assert_eq!(notes, 1);

        let accounts: Arc<Accounts> = booted.services.get().unwrap();
        accounts.create("Ada@Example.test", "Ada", PASSWORD).await.unwrap();
        let again = accounts.create("ada@example.test", "Ada", PASSWORD).await;
        assert!(matches!(again, Err(Error::Duplicate(_))), "{again:?}");
        accounts.grant("ada@example.test", "admin").await.unwrap();
        accounts.set_active("ada@example.test", false).await.unwrap();
        accounts.set_active("ada@example.test", true).await.unwrap();
        let listed = accounts.list().await.unwrap();
        assert!(listed.len() == 1 && listed[0].active && listed[0].roles == ["admin"]);
        accounts.revoke("ada@example.test", "admin").await.unwrap();

        // A database role is saved, replaced, loaded with its account and deleted.
        let ada = async || accounts.by_login("ada@example.test").await.unwrap().unwrap();
        for _ in 0..2 {
            accounts.save_role("support", &["notes.probe"]).await.unwrap();
        }
        accounts.grant("ada@example.test", "support").await.unwrap();
        accounts.grant("ada@example.test", "support").await.unwrap();
        let held = ada().await.identity.stored_roles;
        assert!(held.len() == 1 && held["support"] == ["notes.probe"], "{url}: {held:?}");
        accounts.delete_role("support").await.unwrap();
        assert!(ada().await.identity.stored_roles.is_empty(), "{url}");

        // A token is found by its fingerprint, until it runs out or is revoked.
        let provider: &dyn TokenProvider = &*accounts;
        let old = accounts.create_token("ada@example.test", "old", Some(0)).await.unwrap();
        let kept = accounts.create_token("ada@example.test", "kept", None).await.unwrap();
        let short = accounts
            .create_token("ada@example.test", "short", Some(1))
            .await
            .unwrap();
        assert!(provider.by_token(&old).await.unwrap().is_none(), "{url}");
        assert!(provider.by_token(&kept).await.unwrap().is_some(), "{url}");
        assert!(provider.by_token(&short).await.unwrap().is_some(), "{url}");
        let tokens = accounts.tokens("ada@example.test").await.unwrap();
        assert!(tokens.len() == 3 && tokens[1].expires_at.is_none(), "{url}");
        accounts.revoke_token("ada@example.test", tokens[1].id).await.unwrap();
        assert!(provider.by_token(&kept).await.unwrap().is_none(), "{url}");

        // A page, then a login that has to read and write the session.
        let first = booted.http.handle(Request::new(Method::GET, "/login").unwrap()).await;
        assert_eq!(first.status, StatusCode::OK);
        let cookies: Vec<&str> = first
            .headers
            .get_all(header::SET_COOKIE)
            .into_iter()
            .map(|c| c.to_str().unwrap().split(';').next().unwrap())
            .collect();
        let token = cookies
            .iter()
            .find_map(|c| c.strip_prefix("__Host-XSRF-TOKEN="))
            .unwrap();
        let mut login = Request::new(Method::POST, "/login").unwrap();
        for (name, value) in [
            (header::COOKIE.as_str(), cookies.join("; ")),
            (
                header::CONTENT_TYPE.as_str(),
                "application/x-www-form-urlencoded".into(),
            ),
            ("x-csrf-token", token.to_owned()),
        ] {
            let name: header::HeaderName = name.parse().unwrap();
            login.headers.insert(name, value.parse().unwrap());
        }
        login.body = format!("login=ada@example.test&password={}", PASSWORD.replace(' ', "+")).into();
        let response = booted.http.handle(login).await;
        assert_eq!(response.headers[header::LOCATION], "/account", "{url}");

        verify_addresses(&booted, &url).await;
        use_codes_once(&booted, &url).await;

        migrator.rollback(1).await.unwrap();
        assert!(migrator.status().await.unwrap().iter().all(|m| m.batch.is_none()));
        assert_eq!(migrator.migrate().await.unwrap().len(), count);
    }
}

// An address is verified; then two accounts ask for the same new one and confirm
// at the same time, and only one may get it.
async fn verify_addresses(booted: &Booted, url: &str) {
    let accounts: Arc<Accounts> = booted.services.get().unwrap();
    let verification: Arc<EmailVerification> = booted.services.get().unwrap();
    let mailer: Arc<Mailer> = booted.services.get().unwrap();
    let ctx = RequestContext::new();
    let token = || {
        let text = mailer.kept().pop().unwrap().text.unwrap();
        let (_, token) = text.lines().find_map(|line| line.split_once("?token=")).unwrap();
        token.to_owned()
    };
    let account = async |email: &str| accounts.by_login(email).await.unwrap().unwrap();

    assert!(verification.send(&ctx, "ada@example.test").await.unwrap(), "{url}");
    assert!(verification.confirm(&ctx, &token()).await.unwrap().is_some(), "{url}");
    let id = account("ada@example.test").await.identity.id;
    assert!(accounts.email_verified(&id).await.unwrap(), "{url}");
    assert!(!verification.send(&ctx, "ada@example.test").await.unwrap(), "{url}");

    accounts.create("bob@example.test", "Bob", PASSWORD).await.unwrap();
    let mut links = Vec::new();
    for email in ["ada@example.test", "bob@example.test"] {
        let asking = account(email).await;
        verification
            .request_change(&ctx, &asking, "shared@example.test")
            .await
            .unwrap();
        links.push(token());
    }
    let (first, second) = tokio::join!(
        verification.confirm(&ctx, &links[0]),
        verification.confirm(&ctx, &links[1]),
    );
    let got = [first.unwrap().is_some(), second.unwrap().is_some()];
    assert!(got[0] != got[1], "{url}: {got:?}");
    let listed = accounts.list().await.unwrap();
    let shared = listed.iter().filter(|a| a.email == "shared@example.test" && a.verified);
    assert_eq!(shared.count(), 1, "{url}");
}

// The same code, or the same recovery code, used by two requests at once gets
// one of them in.
async fn use_codes_once(booted: &Booted, url: &str) {
    let accounts: Arc<Accounts> = booted.services.get().unwrap();
    let two_factor: Arc<TwoFactor> = booted.services.get().unwrap();
    let id: i64 = accounts
        .by_login("shared@example.test")
        .await
        .unwrap()
        .unwrap()
        .identity
        .id
        .parse()
        .unwrap();
    let ctx = lynx::RequestContext::new();
    let sealed = two_factor.begin(id).unwrap();
    let secret = two_factor.show(id, &sealed, "ada").unwrap().unwrap().secret;
    let now = std::time::UNIX_EPOCH.elapsed().unwrap().as_secs();
    let code = |steps: u64| totp::code(&secret, now + steps * totp::PERIOD).unwrap();
    let codes = two_factor.confirm(&ctx, id, &sealed, &code(0)).await.unwrap().unwrap();
    assert_eq!(codes.len(), 10, "{url}");
    assert!(
        two_factor.confirm(&ctx, id, &sealed, &code(1)).await.unwrap().is_none(),
        "on already: {url}"
    );

    let next = code(1);
    let (a, b) = tokio::join!(
        two_factor.challenge(&ctx, id, &next),
        two_factor.challenge(&ctx, id, &next)
    );
    assert!(a.unwrap() != b.unwrap(), "{url}");
    let (a, b) = tokio::join!(
        two_factor.challenge(&ctx, id, &codes[0]),
        two_factor.challenge(&ctx, id, &codes[0])
    );
    assert!(a.unwrap() != b.unwrap(), "{url}");
    assert_eq!(two_factor.codes_left(id).await.unwrap(), 9, "{url}");
    assert!(
        two_factor.disable(&ctx, id).await.unwrap() && !two_factor.disable(&ctx, id).await.unwrap(),
        "{url}"
    );
    assert_eq!(two_factor.codes_left(id).await.unwrap(), 0, "{url}");
}

fn items() -> [Owned<Migration>; 1] {
    fn up(tables: &mut Tables) {
        tables.create("items", |t| {
            t.id();
            t.string("name").unique();
            t.big_integer("score").nullable();
            t.text("note").nullable();
            t.boolean("active").default_value(true);
        });
    }
    [Owned {
        module: "Probe",
        name: "2026_12_04_000000_create_items",
        item: Migration::new(up),
    }]
}

async fn with_items(url: &str) -> Database {
    let database = Database::open(url, 4).unwrap();
    Migrator::new(database.clone(), &items()).migrate().await.unwrap();
    database
}

fn named(name: &str) -> Vec<(&str, Value)> {
    vec![("name", name.into())]
}

#[tokio::test]
async fn values_and_queries_mean_the_same() {
    for url in databases("values").await {
        let mut db = with_items(&url).await;
        let items = || Query::table("items");

        let first = items()
            .insert_id(
                &mut db,
                vec![("name", "a".into()), ("score", Value::Null), ("note", "é ? '".into())],
            )
            .await
            .unwrap();
        // The same statement with a number where there was a NULL.
        let second = items()
            .insert_id(
                &mut db,
                vec![("name", "b".into()), ("score", 7.into()), ("note", Value::Null)],
            )
            .await
            .unwrap();
        assert!(second > first);

        let row = items().filter("id", "=", first).first(&mut db).await.unwrap().unwrap();
        assert_eq!(row.text("note").unwrap(), "é ? '");
        assert_eq!(row.get("score").unwrap(), &Value::Null);
        #[derive(serde::Deserialize)]
        struct Item {
            active: bool,
            score: Option<i64>,
        }
        let item: Item = row.read().unwrap();
        assert!(item.active && item.score.is_none());

        // The same text with a binding of another type, either way round.
        let string = if is_mysql(&url) { "CHAR" } else { "TEXT" };
        let raw = format!("SELECT name FROM items WHERE CAST(? AS {string}) = CAST(score AS {string})");
        for binding in [Value::Int(7), Value::Text("7".into()), Value::Int(7)] {
            assert_eq!(db.fetch(&raw, vec![binding]).await.unwrap().len(), 1, "{url}");
        }

        assert_eq!(items().filter("active", "=", true).count(&mut db).await.unwrap(), 2);
        let some = items().filter_in("name", ["a", "z"]).get(&mut db).await.unwrap();
        assert_eq!(some.len(), 1);
        let rest = items().order_by("id").offset(1).get(&mut db).await.unwrap();
        assert_eq!(rest.len(), 1);

        let walk = items().order_by("name");
        let page = walk.cursor(&mut db, 1, None).await.unwrap();
        let next = walk.cursor(&mut db, 1, page.next.as_deref()).await.unwrap();
        assert_eq!(next.items[0].text("name").unwrap(), "b");

        let again = items().insert(&mut db, named("a")).await;
        assert!(matches!(again, Err(Error::Duplicate(_))), "{again:?}");

        // Case matters to what is unique and to what is equal.
        items().insert(&mut db, named("A")).await.unwrap();
        assert_eq!(items().filter("name", "=", "a").count(&mut db).await.unwrap(), 1);
        items().filter("name", "=", "A").delete(&mut db).await.unwrap();

        // An id the caller chose comes back as chosen.
        let chosen = vec![("id", 900.into()), ("name", "chosen".into())];
        assert_eq!(items().insert_id(&mut db, chosen).await.unwrap(), 900);

        // An unchanged row still counts as one the update found.
        let unchanged = items().filter("name", "=", "a");
        assert_eq!(unchanged.update(&mut db, named("a")).await.unwrap(), 1);

        // PostgreSQL cannot hold a zero byte in text: the sender's mistake, not
        // the server's.
        match items().filter("name", "=", "a\0").count(&mut db).await {
            Ok(found) => assert!(!url.starts_with("postgres") && found == 0, "{url}"),
            Err(error) => assert!(matches!(error, Error::Invalid(_)), "{url}: {error}"),
        }
    }
}

#[tokio::test]
async fn a_cursor_of_the_wrong_type_never_fails_the_server() {
    for url in databases("cursor").await {
        let mut db = with_items(&url).await;
        Query::table("items").insert(&mut db, named("a")).await.unwrap();
        let walk = Query::table("items").order_by("name");
        // {"o":["name:asc","id:asc"],"v":[{"b":true},{"s":"x"}],"b":false}
        let forged = "eyJvIjpbIm5hbWU6YXNjIiwiaWQ6YXNjIl0sInYiOlt7ImIiOnRydWV9LHsicyI6IngifV0sImIiOmZhbHNlfQ";
        match walk.cursor(&mut db, 5, Some(forged)).await {
            Ok(_) => assert!(!url.starts_with("postgres"), "{url}"),
            Err(error) => assert!(matches!(error, Error::Invalid(_)), "{url}: {error}"),
        }
    }
}

// A table the application made itself need not hold every character, and a
// server may refuse to compare one it cannot.
#[tokio::test]
async fn a_cursor_a_table_cannot_hold_never_fails_the_server() {
    for url in databases("charset").await.into_iter().filter(|url| is_mysql(url)) {
        let mut db = Database::open(&url, 2).unwrap();
        let table = "CREATE TABLE old (id BIGINT PRIMARY KEY, name VARCHAR(20)) CHARACTER SET latin1";
        db.execute(table, Vec::new()).await.unwrap();
        // {"o":["name:asc","id:asc"],"v":[{"s":"漢"},{"i":1}],"b":false}
        let forged = "eyJvIjpbIm5hbWU6YXNjIiwiaWQ6YXNjIl0sInYiOlt7InMiOiJcdTZmMjIifSx7ImkiOjF9XSwiYiI6ZmFsc2V9";
        let walk = Query::table("old").order_by("name");
        if let Err(error) = walk.cursor(&mut db, 5, Some(forged)).await {
            assert!(matches!(error, Error::Invalid(_)), "{error}");
        }
    }
}

#[tokio::test]
async fn a_commit_never_claims_to_have_saved_what_it_did_not() {
    for url in databases("commit").await {
        let mut db = with_items(&url).await;

        let mut transaction = db.begin().await.unwrap();
        Query::table("items")
            .insert(&mut transaction, named("kept"))
            .await
            .unwrap();
        let duplicate = Query::table("items").insert(&mut transaction, named("kept")).await;
        assert!(duplicate.is_err());
        // The others carry on after the failure; PostgreSQL has thrown the whole
        // transaction away and has to say so.
        let committed = transaction.commit().await;
        let saved = Query::table("items").count(&mut db).await.unwrap();
        assert_eq!(committed.is_ok(), saved == 1, "{url}: {committed:?} with {saved} rows");
        assert_eq!(committed.is_ok(), !url.starts_with("postgres"), "{url}");

        let mut transaction = db.begin().await.unwrap();
        Query::table("items")
            .insert(&mut transaction, named("dropped"))
            .await
            .unwrap();
        drop(transaction);
        let dropped = Query::table("items").filter("name", "=", "dropped");
        assert!(!dropped.exists(&mut db).await.unwrap());
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn migration_runs_that_start_together_apply_each_once() {
    // One writer at a time is SQLite's own doing; this is for a server.
    for url in databases("together").await.into_iter().skip(1) {
        let runs: Vec<_> = (0..4)
            .map(|_| {
                let url = url.clone();
                tokio::spawn(async move {
                    let database = Database::open(&url, 2).unwrap();
                    Migrator::new(database, &items()).migrate().await.unwrap().len()
                })
            })
            .collect();
        let mut applied = 0;
        for run in runs {
            applied += run.await.unwrap();
        }
        assert_eq!(applied, 1);
    }
}

// A deadlock makes MySQL drop the transaction without ending it: what is sent
// next would be saved on its own.
#[tokio::test]
async fn nothing_is_saved_after_a_deadlock_has_ended_a_transaction() {
    for url in databases("deadlock").await.into_iter().filter(|url| is_mysql(url)) {
        let mut db = with_items(&url).await;
        for name in ["a", "b"] {
            Query::table("items").insert(&mut db, named(name)).await.unwrap();
        }
        let touch = |name: &str| Query::table("items").filter("name", "=", name);
        let score = || vec![("score", Value::Int(1))];

        let mut first = db.begin().await.unwrap();
        let mut second = db.begin().await.unwrap();
        touch("a").update(&mut first, score()).await.unwrap();
        touch("b").update(&mut second, score()).await.unwrap();
        // Each now wants what the other holds.
        let (waiting, closing) = tokio::join!(async { (touch("b").update(&mut first, score()).await, first) }, async {
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            (touch("a").update(&mut second, score()).await, second)
        },);
        let (survivor, mut victim, error) = match (waiting, closing) {
            ((Ok(_), survivor), (Err(error), victim)) | ((Err(error), victim), (Ok(_), survivor)) => {
                (survivor, victim, error)
            }
            _ => panic!("one of the two is given up"),
        };
        assert!(
            matches!(error, Error::Conflict(_)),
            "a deadlock can be run again: {error}"
        );
        survivor.commit().await.unwrap();

        let late = Query::table("items").insert(&mut victim, named("late")).await;
        assert!(late.is_err());
        assert!(victim.commit().await.is_err());
        assert!(!touch("late").exists(&mut db).await.unwrap());
    }
}

#[tokio::test]
async fn text_too_long_for_a_mysql_string_is_the_senders_mistake() {
    for url in databases("long").await.into_iter().filter(|url| is_mysql(url)) {
        let mut db = with_items(&url).await;
        let long = "x".repeat(256);
        let refused = Query::table("items").insert(&mut db, named(&long)).await;
        assert!(matches!(refused, Err(Error::Invalid(_))), "{refused:?}");
        assert!(
            !Query::table("items").exists(&mut db).await.unwrap(),
            "nothing cut short"
        );

        // A default on long text, which MySQL takes only as an expression, and
        // one on a string, both with what SQL might want escaped.
        fn up(tables: &mut Tables) {
            tables.create("defaults", |t| {
                t.id();
                t.text("body").default_value("a \\ ' b\n\té");
                t.string("title").default_value("a \\ ' b\n\té");
                t.text("empty").default_value("");
            });
        }
        let migration = [Owned {
            module: "Probe",
            name: "2026_12_04_000001_defaults",
            item: Migration::new(up),
        }];
        Migrator::new(db.clone(), &migration).migrate().await.unwrap();
        db.execute("INSERT INTO defaults (id) VALUES (1)", Vec::new())
            .await
            .unwrap();
        let row = Query::table("defaults").first(&mut db).await.unwrap().unwrap();
        assert_eq!(row.text("body").unwrap(), "a \\ ' b\n\té");
        assert_eq!(row.text("title").unwrap(), "a \\ ' b\n\té");
        assert_eq!(row.text("empty").unwrap(), "");
    }
}

fn migration(name: &'static str, item: Migration) -> Owned<Migration> {
    Owned {
        module: "Probe",
        name,
        item,
    }
}

async fn can_rename(db: &mut Database, _url: &str) -> bool {
    lynx::supports(db, lynx::Capability::RenameColumn).await.unwrap()
}

#[tokio::test]
async fn a_table_can_be_altered_and_put_back() {
    fn up(tables: &mut Tables) {
        tables.alter("items", |t| {
            t.string("title").default_value("untitled").index();
            t.big_integer("rank").nullable().unique();
            t.text("extra").default_value("a \\ ' b\n");
            t.drop_column("note");
            t.index(&["active", "score"]);
        });
    }
    fn down(tables: &mut Tables) {
        tables.alter("items", |t| {
            t.drop_index(&["title"]);
            t.drop_unique(&["rank"]);
            t.drop_index(&["active", "score"]);
            t.drop_column("title");
            t.drop_column("rank");
            t.drop_column("extra");
            t.text("note").nullable();
        });
    }
    fn rename(tables: &mut Tables) {
        tables.alter("items", |t| t.rename_column("score", "points"));
    }
    for url in databases("alter").await {
        let mut db = with_items(&url).await;
        let items = || Query::table("items");
        items().insert(&mut db, named("old")).await.unwrap();
        // Run before the change, on the connections that run it after.
        for _ in 0..8 {
            items().get(&mut db).await.unwrap();
        }

        let changes = [migration(
            "2026_12_04_000002_alter",
            Migration::new(up).reversible(down),
        )];
        let migrator = Migrator::new(db.clone(), &changes);
        migrator.migrate().await.unwrap();
        for _ in 0..8 {
            let row = items().first(&mut db).await.unwrap().unwrap();
            assert_eq!(row.text("name").unwrap(), "old", "{url}");
            assert_eq!(row.text("title").unwrap(), "untitled", "{url}");
            assert_eq!(row.text("extra").unwrap(), "a \\ ' b\n", "{url}");
            assert_eq!(row.get("rank").unwrap(), &Value::Null);
            assert!(row.get("note").is_err(), "{url}");
        }

        items()
            .filter("name", "=", "old")
            .update(&mut db, vec![("rank", 1.into())])
            .await
            .unwrap();
        let twice = items()
            .insert(&mut db, vec![("name", "new".into()), ("rank", 1.into())])
            .await;
        assert!(matches!(twice, Err(Error::Duplicate(_))), "{twice:?} on {url}");

        migrator.rollback(1).await.unwrap();
        for _ in 0..8 {
            let row = items().first(&mut db).await.unwrap().unwrap();
            assert!(row.get("note").is_ok() && row.get("title").is_err(), "{url}");
        }

        let renames = [migration("2026_12_04_000003_rename", Migration::new(rename))];
        let renamed = Migrator::new(db.clone(), &renames).migrate().await;
        if can_rename(&mut db, &url).await {
            renamed.unwrap();
            let row = items().first(&mut db).await.unwrap().unwrap();
            assert!(row.get("points").is_ok() && row.get("score").is_err(), "{url}");
        } else {
            let error = renamed.unwrap_err().to_string();
            assert!(error.contains("MariaDB 10.5.2"), "{error}");
        }
    }
}

fn family(tables: &mut Tables) {
    tables.create("parents", |t| {
        t.id();
        t.string("name");
    });
    tables.create("children", |t| {
        t.id();
        t.big_integer("parent_id");
        t.big_integer("guardian_id").nullable();
        t.big_integer("sponsor_id").nullable();
        t.foreign("parent_id")
            .references("parents")
            .on_delete(ForeignAction::Cascade);
        t.foreign("guardian_id")
            .references("parents")
            .on_delete(ForeignAction::SetNull);
        t.foreign("sponsor_id").references("parents");
        t.unique(&["parent_id", "guardian_id"]);
    });
}

#[tokio::test]
async fn foreign_keys_hold_and_act() {
    fn later(tables: &mut Tables) {
        tables.alter("children", |t| {
            t.big_integer("mentor_id").nullable();
            t.foreign("mentor_id")
                .references("parents")
                .on_delete(ForeignAction::Restrict);
        });
    }
    for url in databases("foreign").await {
        let mut db = Database::open(&url, 4).unwrap();
        let all = [
            migration("2026_12_04_000004_family", Migration::new(family)),
            migration("2026_12_04_000005_mentor", Migration::new(later)),
        ];
        Migrator::new(db.clone(), &all).migrate().await.unwrap();
        let parents = || Query::table("parents");
        let children = || Query::table("children");
        let one = parents().insert_id(&mut db, named("one")).await.unwrap();
        let two = parents().insert_id(&mut db, named("two")).await.unwrap();
        let three = parents().insert_id(&mut db, named("three")).await.unwrap();

        let orphan = children().insert(&mut db, vec![("parent_id", 999.into())]).await;
        assert!(orphan.is_err(), "{url}");
        let child = vec![
            ("parent_id", one.into()),
            ("guardian_id", two.into()),
            ("mentor_id", three.into()),
        ];
        children().insert(&mut db, child).await.unwrap();
        children()
            .insert(&mut db, vec![("parent_id", two.into()), ("sponsor_id", three.into())])
            .await
            .unwrap();

        // Pointed at by a sponsor and a mentor.
        let kept = parents().filter("id", "=", three).delete(&mut db).await;
        assert!(kept.is_err(), "{url}");
        children().filter("parent_id", "=", two).delete(&mut db).await.unwrap();
        let still_a_mentor = parents().filter("id", "=", three).delete(&mut db).await;
        assert!(still_a_mentor.is_err(), "the key added later holds on {url}");

        parents().filter("id", "=", two).delete(&mut db).await.unwrap();
        let row = children().first(&mut db).await.unwrap().unwrap();
        assert_eq!(row.get("guardian_id").unwrap(), &Value::Null, "{url}");
        parents().filter("id", "=", one).delete(&mut db).await.unwrap();
        assert!(!children().exists(&mut db).await.unwrap(), "{url}");
    }
}

#[tokio::test]
async fn a_column_changes_its_type_and_a_table_its_name() {
    fn base(tables: &mut Tables) {
        tables.create("accounts", |t| {
            t.id();
            t.string("code").unique();
            t.big_integer("level");
            t.text("note").nullable();
        });
        tables.create("members", |t| {
            t.id();
            t.big_integer("account_id");
            t.foreign("account_id").references("accounts");
        });
    }
    fn change(tables: &mut Tables) {
        tables.alter("accounts", |t| {
            t.big_integer("code").nullable().change();
            t.string("level").default_value("none").change();
            t.boolean("flagged").default_value(false);
        });
    }
    fn change_back(tables: &mut Tables) {
        tables.alter("accounts", |t| {
            t.drop_column("flagged");
            t.string("code").change();
            t.big_integer("level").change();
        });
    }
    fn rename(tables: &mut Tables) {
        tables.rename("accounts", "customers");
    }
    fn rename_back(tables: &mut Tables) {
        tables.rename("customers", "accounts");
    }
    for url in databases("changes").await {
        let mut db = Database::open(&url, 1).unwrap();
        let first = migration("2026_12_11_000020_accounts", Migration::new(base));
        Migrator::new(db.clone(), &[first]).migrate().await.unwrap();
        for (code, level) in [("10", 1), ("20", 2), ("30", 3)] {
            let row = vec![("code", code.into()), ("level", level.into()), ("note", "hi".into())];
            Query::table("accounts").insert(&mut db, row).await.unwrap();
        }
        Query::table("members")
            .insert(&mut db, vec![("account_id", 2.into())])
            .await
            .unwrap();
        // The highest id goes, and is not to be given again.
        Query::table("accounts")
            .filter("id", "=", 3)
            .delete(&mut db)
            .await
            .unwrap();

        let all = [
            first,
            migration(
                "2026_12_11_000021_change",
                Migration::new(change).reversible(change_back),
            ),
            migration(
                "2026_12_11_000022_rename",
                Migration::new(rename).reversible(rename_back),
            ),
        ];
        let migrator = Migrator::new(db.clone(), &all);
        migrator.migrate().await.unwrap();

        let customers = || Query::table("customers");
        let row = customers().filter("id", "=", 2).first(&mut db).await.unwrap().unwrap();
        assert_eq!(row.int("code").unwrap(), 20, "{url}");
        assert_eq!(row.text("level").unwrap(), "2", "{url}");
        assert_eq!(row.text("note").unwrap(), "hi", "{url}");
        let next = customers()
            .insert_id(&mut db, vec![("code", Value::Null), ("level", "top".into())])
            .await
            .unwrap();
        assert_eq!(next, 4, "{url}");
        // The unique index, the key that points here and its rows all came along.
        let twice = customers().insert(&mut db, vec![("code", 20.into())]).await;
        assert!(twice.is_err(), "{url}");
        let orphan = Query::table("members")
            .insert(&mut db, vec![("account_id", 999.into())])
            .await;
        assert!(orphan.is_err(), "{url}");
        let pointed_at = customers().filter("id", "=", 2).delete(&mut db).await;
        assert!(pointed_at.is_err(), "{url}");
        assert!(Query::table("accounts").count(&mut db).await.is_err(), "{url}");

        // Both undone, the rows still there.
        customers().filter("id", "=", next).delete(&mut db).await.unwrap();
        migrator.rollback(1).await.unwrap();
        let row = Query::table("accounts")
            .filter("id", "=", 1)
            .first(&mut db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.int("level").unwrap(), 1, "{url}");
        assert_eq!(row.text("code").unwrap(), "10", "{url}");
        assert!(row.get("flagged").is_err(), "{url}");
        assert_eq!(Query::table("accounts").count(&mut db).await.unwrap(), 2, "{url}");
    }
}

#[tokio::test]
async fn a_table_a_cascade_points_at_is_rebuilt_without_setting_it_off() {
    fn base(tables: &mut Tables) {
        tables.create("owners", |t| {
            t.id();
            t.big_integer("age");
        });
        tables.create("pets", |t| {
            t.id();
            t.big_integer("owner_id");
            t.foreign("owner_id")
                .references("owners")
                .on_delete(ForeignAction::Cascade);
        });
        tables.create("toys", |t| {
            t.id();
            t.big_integer("owner_id").nullable();
            t.foreign("owner_id")
                .references("owners")
                .on_delete(ForeignAction::SetNull);
        });
    }
    fn change(tables: &mut Tables) {
        tables.alter("owners", |t| {
            t.string("age").change();
        });
    }
    // On a file too, whose connection is closed after the migration rather
    // than going back to the pool without foreign keys.
    let file = std::env::temp_dir().join(format!("lynx_app_cascade-{}.db", std::process::id()));
    let _ = std::fs::remove_file(&file);
    let mut urls = databases("cascade_rebuild").await;
    urls.push(format!("sqlite://{}", file.display().to_string().replace('\\', "/")));
    for url in urls {
        let mut db = Database::open(&url, 2).unwrap();
        let first = migration("2026_12_11_000030_owners", Migration::new(base));
        Migrator::new(db.clone(), &[first]).migrate().await.unwrap();
        for age in [3, 4] {
            Query::table("owners")
                .insert(&mut db, vec![("age", age.into())])
                .await
                .unwrap();
        }
        for table in ["pets", "toys"] {
            Query::table(table)
                .insert(&mut db, vec![("owner_id", 1.into())])
                .await
                .unwrap();
        }
        let all = [first, migration("2026_12_11_000031_age", Migration::new(change))];
        Migrator::new(db.clone(), &all).migrate().await.unwrap();

        // Nothing pointing at the table went with the rebuild.
        assert_eq!(Query::table("pets").count(&mut db).await.unwrap(), 1, "{url}");
        let toy = Query::table("toys").value(&mut db, "owner_id").await.unwrap();
        assert_eq!(toy, Some(Value::Int(1)), "{url}");
        // Foreign keys are checked again, and do what they say.
        let stray = Query::table("pets")
            .insert(&mut db, vec![("owner_id", 99.into())])
            .await;
        assert!(stray.is_err(), "{url}");
        Query::table("owners")
            .filter("id", "=", 1)
            .delete(&mut db)
            .await
            .unwrap();
        assert_eq!(Query::table("pets").count(&mut db).await.unwrap(), 0, "{url}");
        let toy = Query::table("toys").value(&mut db, "owner_id").await.unwrap();
        assert_eq!(toy, Some(Value::Null), "{url}");
    }
    let _ = std::fs::remove_file(&file);
}

#[tokio::test]
async fn a_key_is_added_to_and_dropped_from_a_column_that_is_there() {
    fn tables_without(tables: &mut Tables) {
        tables.create("parents", |t| {
            t.id();
            t.string("name");
        });
        tables.create("children", |t| {
            t.id();
            t.big_integer("parent_id");
        });
    }
    fn add(tables: &mut Tables) {
        tables.alter("children", |t| {
            t.string("seen").nullable();
        });
        tables.alter("children", |t| {
            t.foreign("parent_id").references("parents");
        });
    }
    fn remove(tables: &mut Tables) {
        tables.alter("children", |t| t.drop_foreign("parent_id"));
    }
    for url in databases("later").await {
        let mut db = Database::open(&url, 4).unwrap();
        let base = migration("2026_12_04_000006_plain", Migration::new(tables_without));
        let keyed = migration("2026_12_04_000007_key", Migration::new(add).reversible(remove));
        Migrator::new(db.clone(), &[base]).migrate().await.unwrap();
        let all = [base, keyed];
        let migrator = Migrator::new(db.clone(), &all);
        let child = || vec![("parent_id", 999.into())];

        // A row that points at nothing stops the key, and the whole migration.
        Query::table("children").insert(&mut db, child()).await.unwrap();
        assert!(migrator.migrate().await.is_err(), "{url}");
        if url.starts_with("sqlite:") {
            let found = Query::table("children").first(&mut db).await.unwrap().unwrap();
            assert!(found.get("seen").is_err(), "{url}: the column before the key stayed");
        }
        Query::table("children")
            .filter("parent_id", "=", 999)
            .delete(&mut db)
            .await
            .unwrap();
        if is_mysql(&url) {
            // MySQL kept the column added before the key failed.
            db.execute("ALTER TABLE children DROP COLUMN seen", Vec::new())
                .await
                .unwrap();
        }
        migrator.migrate().await.unwrap();
        assert!(
            Query::table("children").insert(&mut db, child()).await.is_err(),
            "{url}"
        );
        migrator.rollback(1).await.unwrap();
        Query::table("children").insert(&mut db, child()).await.unwrap();
    }
}

// A server that is running while `lynx migrate` changes a table under it.
#[tokio::test]
async fn queries_go_on_after_another_connection_changes_the_table() {
    fn widen(tables: &mut Tables) {
        tables.alter("items", |t| {
            t.string("title").default_value("untitled");
        });
    }
    fn narrow(tables: &mut Tables) {
        tables.alter("items", |t| {
            t.drop_column("title");
            t.drop_column("note");
        });
    }
    let file = std::env::temp_dir().join(format!("lynx_app_alive-{}.db", std::process::id()));
    let _ = std::fs::remove_file(&file);
    let mut urls = databases("alive").await;
    urls[0] = format!("sqlite://{}", file.display().to_string().replace('\\', "/"));
    for url in urls {
        let mut server = with_items(&url).await;
        let items = || Query::table("items");
        items().insert(&mut server, named("old")).await.unwrap();
        let command = Database::open(&url, 1).unwrap();
        let steps = [
            (migration("2026_12_04_000008_widen", Migration::new(widen)), 6),
            (migration("2026_12_04_000009_narrow", Migration::new(narrow)), 4),
        ];
        for (step, columns) in steps {
            for _ in 0..8 {
                items().get(&mut server).await.unwrap();
            }
            Migrator::new(command.clone(), &[step]).migrate().await.unwrap();
            for _ in 0..8 {
                let row = items().first(&mut server).await.unwrap().unwrap();
                assert_eq!(row.text("name").unwrap(), "old", "{url}");
                assert_eq!(row.get("title").is_ok(), columns == 6, "{url}");
                let mut inside = server.begin().await.unwrap();
                assert_eq!(items().get(&mut inside).await.unwrap().len(), 1);
                inside.commit().await.unwrap();
            }
        }
    }
    let _ = std::fs::remove_file(&file);
}

#[tokio::test]
async fn ranges_and_either_or_stay_inside_their_brackets() {
    for url in databases("either").await {
        let mut db = with_items(&url).await;
        let items = || Query::table("items");
        for (name, score, active) in [
            ("a", Some(1), true),
            ("b", Some(5), true),
            ("c", Some(9), false),
            ("d", None, true),
        ] {
            let row = vec![
                ("name", name.into()),
                ("score", score.into()),
                ("active", active.into()),
            ];
            items().insert(&mut db, row).await.unwrap();
        }
        let names = async |query: Query, db: &mut Database| -> Vec<Value> {
            query.order_by("name").column(db, "name").await.unwrap()
        };
        let are = |names: &[&str]| names.iter().map(|n| Value::from(*n)).collect::<Vec<_>>();

        // Both ends are included, and a NULL is neither in nor out.
        let within = items().filter_between("score", 1, 5);
        assert_eq!(names(within, &mut db).await, are(&["a", "b"]), "{url}");
        let without = items().filter_not_between("score", 1, 5);
        assert_eq!(names(without, &mut db).await, are(&["c"]), "{url}");
        let by_name = items().filter_between("name", "b", "c");
        assert_eq!(names(by_name, &mut db).await, are(&["b", "c"]), "{url}");

        // The OR cannot reach past the filter beside it: c is not active.
        let either = || {
            items().filter("active", "=", true).filter_any(|any| {
                any.filter("score", ">", 3)
                    .filter_all(|all| all.filter_null("score").filter("name", "like", "d%"))
            })
        };
        assert_eq!(names(either(), &mut db).await, are(&["b", "d"]), "{url}");
        assert_eq!(either().count(&mut db).await.unwrap(), 2);
        assert_eq!(names(items().filter_any(|any| any), &mut db).await, are(&[]));

        // Nor past where a cursor is.
        let walk = either().order_by("name");
        let first = walk.cursor(&mut db, 1, None).await.unwrap();
        let second = walk.cursor(&mut db, 1, first.next.as_deref()).await.unwrap();
        assert_eq!(second.items[0].text("name").unwrap(), "d", "{url}");
        assert!(second.next.is_none());

        let ends = || items().filter_any(|any| any.filter("name", "=", "a").filter("name", "=", "d"));
        let noted = ends().filter("active", "=", true);
        assert_eq!(noted.update(&mut db, vec![("note", "end".into())]).await.unwrap(), 2);
        assert_eq!(items().filter_not_null("note").count(&mut db).await.unwrap(), 2);
        assert_eq!(ends().delete(&mut db).await.unwrap(), 2);
        assert_eq!(names(items(), &mut db).await, are(&["b", "c"]), "{url}");
    }
}

#[derive(Debug, PartialEq, serde::Deserialize)]
struct Region {
    region: String,
    orders: i64,
    total: i64,
    mean: f64,
}

#[tokio::test]
async fn tables_are_joined_grouped_and_added_up() {
    fn up(tables: &mut Tables) {
        tables.create("customers", |t| {
            t.id();
            t.string("region");
        });
        tables.create("orders", |t| {
            t.id();
            t.big_integer("customer_id");
            t.string("status");
            t.big_integer("total");
        });
    }
    for url in databases("joins").await {
        let mut db = Database::open(&url, 1).unwrap();
        let step = [migration("2026_12_04_000010_orders", Migration::new(up))];
        Migrator::new(db.clone(), &step).migrate().await.unwrap();
        for region in ["north", "south", "east"] {
            let row = vec![("region", region.into())];
            Query::table("customers").insert(&mut db, row).await.unwrap();
        }
        // Nobody in the east has ordered.
        for (customer, status, total) in [(1, "paid", 10), (1, "paid", 25), (1, "open", 7), (2, "paid", 4)] {
            let row = vec![
                ("customer_id", customer.into()),
                ("status", status.into()),
                ("total", total.into()),
            ];
            Query::table("orders").insert(&mut db, row).await.unwrap();
        }

        let paid = || {
            Query::table("customers AS c")
                .select(&["c.region"])
                .aggregate(Aggregate::count(), "orders")
                .aggregate(Aggregate::sum("o.total"), "total")
                .aggregate(Aggregate::avg("o.total"), "mean")
                .join_with("orders AS o", |join| {
                    join.on("o.customer_id", "=", "c.id").filter("o.status", "=", "paid")
                })
                .group_by(&["c.region"])
                .order_by_desc("total")
        };
        let region = |region: &str, orders, total, mean| Region {
            region: region.to_owned(),
            orders,
            total,
            mean,
        };
        let found: Vec<Region> = paid().get_as(&mut db).await.unwrap();
        let expected = [region("north", 2, 35, 17.5), region("south", 1, 4, 4.0)];
        assert_eq!(found, expected, "{url}");

        let large = paid().having(Aggregate::sum("o.total"), ">", 10);
        assert_eq!(large.count(&mut db).await.unwrap(), 1, "{url}");
        assert!(large.exists(&mut db).await.unwrap());
        let none = paid().having(Aggregate::count(), ">", 5);
        assert_eq!(none.count(&mut db).await.unwrap(), 0, "{url}");
        assert!(!none.exists(&mut db).await.unwrap());
        let second = paid().page(&mut db, 2, 1).await.unwrap();
        assert_eq!((second.total, second.pages), (2, 2), "{url}");
        assert_eq!(second.items[0].text("region").unwrap(), "south");

        // Every customer, with or without an order.
        let all = Query::table("customers")
            .select(&["customers.region AS name", "orders.total"])
            .left_join("orders", "orders.customer_id", "=", "customers.id");
        assert_eq!(all.count(&mut db).await.unwrap(), 5, "{url}");
        let without = all.clone().filter_null("orders.id").get(&mut db).await.unwrap();
        assert_eq!(without.len(), 1);
        assert_eq!(without[0].text("name").unwrap(), "east");
        assert_eq!(without[0].get("total").unwrap(), &Value::Null);
        let whole = Query::table("orders AS o")
            .select(&["o.*"])
            .join("customers AS c", "c.id", "=", "o.customer_id")
            .filter("c.region", "=", "south")
            .first(&mut db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(whole.int("total").unwrap(), 4);

        let orders = || Query::table("orders");
        let sum = orders().sum(&mut db, "total").await.unwrap();
        assert_eq!(sum, Some(Value::Int(46)), "{url}");
        assert_eq!(orders().min(&mut db, "total").await.unwrap(), Some(Value::Int(4)));
        assert_eq!(orders().max(&mut db, "total").await.unwrap(), Some(Value::Int(25)));
        let latest = orders().max(&mut db, "status").await.unwrap();
        assert_eq!(latest, Some(Value::Text("paid".to_owned())), "{url}");
        assert!(orders().avg(&mut db, "total").await.unwrap().is_some());
        let missing = orders().filter("id", ">", 100);
        assert_eq!(missing.sum(&mut db, "total").await.unwrap(), None, "{url}");

        // One row of aggregates, whatever matches.
        let counted = orders().aggregate(Aggregate::count_of("id"), "n");
        assert_eq!(counted.count(&mut db).await.unwrap(), 1, "{url}");
        let empty = counted.clone().filter("id", ">", 100);
        assert_eq!(empty.first(&mut db).await.unwrap().unwrap().int("n").unwrap(), 0);
        assert!(empty.exists(&mut db).await.unwrap());

        let bigger = orders().filter_column("total", ">", "customer_id");
        assert_eq!(bigger.count(&mut db).await.unwrap(), 4, "{url}");

        // What only reads is refused by writes, and joins by a cursor.
        let joined = orders()
            .join("customers", "customers.id", "=", "orders.customer_id")
            .filter("orders.id", "=", 1);
        assert!(joined.delete(&mut db).await.is_err());
        assert!(joined.cursor(&mut db, 10, None).await.is_err());
        assert!(paid().sum(&mut db, "o.total").await.is_err());
        let grouped = orders().group_by(&["status"]).filter("id", "=", 1);
        assert!(grouped.update(&mut db, vec![("total", 1.into())]).await.is_err());
        assert_eq!(orders().count(&mut db).await.unwrap(), 4);
    }
}

#[tokio::test]
async fn a_column_set_by_hand_is_written_the_same_everywhere() {
    for url in databases("set_raw").await {
        let mut db = with_items(&url).await;
        let items = || Query::table("items");
        let shout = || items().set_raw("note", Raw::new("UPPER(?)").bind("hi"));

        let id = shout().insert_id(&mut db, named("a")).await.unwrap();
        let written = shout()
            .insert_many(&mut db, vec![named("b"), named("c")])
            .await
            .unwrap();
        assert_eq!(written, 2, "{url}");
        let notes = items().order_by("id").column(&mut db, "note").await.unwrap();
        assert_eq!(notes, vec![Value::from("HI"); 3], "{url}");

        // Worked out from what the row holds, in the same statement.
        items()
            .filter("id", "=", id)
            .update(&mut db, vec![("score", 10.into())])
            .await
            .unwrap();
        for _ in 0..2 {
            items()
                .filter("id", "=", id)
                .set_raw("score", Raw::new("score - ?").bind(3))
                .update(&mut db, vec![("active", false.into())])
                .await
                .unwrap();
        }
        let row = items().filter("id", "=", id).first(&mut db).await.unwrap().unwrap();
        assert_eq!(row.int("score").unwrap(), 4, "{url}");
        let off = items()
            .filter("active", "=", false)
            .column(&mut db, "id")
            .await
            .unwrap();
        assert_eq!(off, [Value::Int(id)], "{url}");

        // An upsert can set a column by hand when the row is there.
        items()
            .set_raw("score", Raw::new("? * 2").bind(21))
            .upsert(&mut db, named("a"), &["name"], &["score"])
            .await
            .unwrap();
        let score = items().filter("id", "=", id).value(&mut db, "score").await.unwrap();
        assert_eq!(score, Some(Value::Int(42)), "{url}");

        // Mistakes are refused before anything runs.
        let twice = items()
            .filter("id", "=", id)
            .set_raw("score", Raw::new("1"))
            .update(&mut db, vec![("score", 2.into())])
            .await;
        assert!(twice.is_err(), "{url}");
        assert!(shout().get(&mut db).await.is_err(), "{url}");
        assert!(shout().filter("id", "=", id).delete(&mut db).await.is_err(), "{url}");
        assert!(
            items().filter("id", "=", id).update(&mut db, vec![]).await.is_err(),
            "{url}"
        );
        assert_eq!(items().count(&mut db).await.unwrap(), 3, "{url}");
    }
}

#[tokio::test]
async fn raw_sql_or_and_right_joins_read_the_same_everywhere() {
    fn up(tables: &mut Tables) {
        tables.create("agents", |t| {
            t.id();
            t.string("name");
        });
        tables.create("tickets", |t| {
            t.id();
            t.big_integer("owner_id").nullable();
            t.big_integer("helper_id").nullable();
            t.big_integer("minutes");
        });
    }
    for url in databases("raw_and_or").await {
        let mut db = Database::open(&url, 1).unwrap();
        let step = [migration("2026_12_11_000010_tickets", Migration::new(up))];
        Migrator::new(db.clone(), &step).migrate().await.unwrap();
        for name in ["Ada", "Bo", "Cy"] {
            Query::table("agents")
                .insert(&mut db, vec![("name", name.into())])
                .await
                .unwrap();
        }
        // Ada owns two and helps with one, Bo owns one, Cy nothing; one has nobody.
        for (owner, helper, minutes) in [
            (Some(1), None, 30),
            (Some(1), Some(2), 5),
            (Some(2), Some(1), 50),
            (None, None, 1),
        ] {
            let row = vec![
                ("owner_id", owner.into()),
                ("helper_id", helper.into()),
                ("minutes", minutes.into()),
            ];
            Query::table("tickets").insert(&mut db, row).await.unwrap();
        }

        // A ticket counts for whoever owns it or helps with it.
        let worked = || {
            Query::table("agents AS a")
                .select(&["a.name"])
                .aggregate(Aggregate::count(), "tickets")
                .aggregate(Aggregate::sum("t.minutes"), "minutes")
                .join_with("tickets AS t", |join| {
                    join.on_any(|any| any.on("t.owner_id", "=", "a.id").on("t.helper_id", "=", "a.id"))
                })
                .group_by(&["a.name"])
                .order_by("a.name")
        };
        let rows = worked().get(&mut db).await.unwrap();
        let read: Vec<(String, i64, i64)> = rows
            .iter()
            .map(|r| {
                (
                    r.text("name").unwrap().to_owned(),
                    r.int("tickets").unwrap(),
                    r.int("minutes").unwrap(),
                )
            })
            .collect();
        assert_eq!(read, [("Ada".to_owned(), 3, 85), ("Bo".to_owned(), 2, 55)], "{url}");

        // Busy is many tickets or many minutes.
        let busy = worked().having_any(|any| {
            any.having(Aggregate::count(), ">=", 3)
                .having(Aggregate::sum("t.minutes"), ">", 50)
        });
        assert_eq!(busy.count(&mut db).await.unwrap(), 2, "{url}");
        let either = worked().having_any(|any| any.having(Aggregate::count(), ">=", 3).filter("a.name", "=", "Cy"));
        assert_eq!(
            either.value(&mut db, "a.name").await.unwrap(),
            Some("Ada".into()),
            "{url}"
        );
        let by_hand = worked().having_raw(Raw::new("SUM(t.minutes) BETWEEN ? AND ?").bind(50).bind(60));
        assert_eq!(
            by_hand.value(&mut db, "a.name").await.unwrap(),
            Some("Bo".into()),
            "{url}"
        );
        let nobody = worked().having_any(|any| any);
        assert!(!nobody.exists(&mut db).await.unwrap(), "{url}");

        // Raw columns and conditions, their values in the right places.
        let found = Query::table("agents")
            .select(&["id"])
            .select_raw(Raw::new("UPPER(name) AS shouted"))
            .select_raw(Raw::new("? AS label").bind("agent"))
            .filter("id", ">", 0)
            .filter_raw(Raw::new("LOWER(name) = ? OR LOWER(name) = ?").bind("bo").bind("cy"))
            .order_by("id")
            .get(&mut db)
            .await
            .unwrap();
        let read: Vec<(String, String)> = found
            .iter()
            .map(|r| {
                (
                    r.text("shouted").unwrap().to_owned(),
                    r.text("label").unwrap().to_owned(),
                )
            })
            .collect();
        assert_eq!(
            read,
            [
                ("BO".to_owned(), "agent".to_owned()),
                ("CY".to_owned(), "agent".to_owned())
            ],
            "{url}"
        );
        let page = Query::table("agents")
            .select_raw(Raw::new("UPPER(name) AS shouted"))
            .order_by("name")
            .cursor(&mut db, 2, None)
            .await
            .unwrap();
        assert_eq!(page.items[1].text("shouted").unwrap(), "BO", "{url}");
        assert!(page.next.is_some());
        let renamed = Query::table("agents")
            .filter_raw(Raw::new("LOWER(name) = ?").bind("cy"))
            .update(&mut db, vec![("name", "Cyd".into())])
            .await
            .unwrap();
        assert_eq!(renamed, 1, "{url}");

        // Every ticket with its owner where it has one: a right join, and the
        // left join it is the same as.
        let right = Query::table("agents AS a")
            .select(&["t.id", "a.name"])
            .right_join("tickets AS t", "t.owner_id", "=", "a.id")
            .order_by("t.id");
        let left = Query::table("tickets AS t")
            .select(&["t.id", "a.name"])
            .left_join("agents AS a", "t.owner_id", "=", "a.id")
            .order_by("t.id");
        let owners = |rows: Vec<lynx::Row>| {
            rows.into_iter()
                .map(|r| r.get("name").unwrap().clone())
                .collect::<Vec<_>>()
        };
        let expected = vec!["Ada".into(), "Ada".into(), "Bo".into(), Value::Null];
        assert_eq!(owners(right.get(&mut db).await.unwrap()), expected, "{url}");
        assert_eq!(owners(left.get(&mut db).await.unwrap()), expected, "{url}");
        assert_eq!(right.count(&mut db).await.unwrap(), 4, "{url}");
    }
}

// What the servers add up in decimals loses no digit.
#[tokio::test]
async fn decimals_of_the_servers_are_read_exactly() {
    for url in databases("decimals").await {
        if url.starts_with("sqlite") {
            continue;
        }
        let mut db = Database::open(&url, 1).unwrap();
        let text = |v: &str| Value::Text(v.to_owned());
        for (written, expected) in [
            ("0", Value::Int(0)),
            ("-42", Value::Int(-42)),
            ("100000000", Value::Int(100_000_000)),
            ("9223372036854775807", Value::Int(i64::MAX)),
            ("92233720368547758070000", text("92233720368547758070000")),
            ("10.50", text("10.50")),
            ("-0.000012345", text("-0.000012345")),
            ("12345678901.000100", text("12345678901.000100")),
        ] {
            let places = written.split_once('.').map_or(0, |(_, fraction)| fraction.len());
            let sql = format!("SELECT CAST('{written}' AS DECIMAL(40, {places})) AS \"n\"");
            let rows = db.fetch(&sql, Vec::new()).await.unwrap();
            assert_eq!(rows[0].get("n").unwrap(), &expected, "{written} on {url}");
        }
    }
}

// What the jobs of the probe module were given, in the order they ran.
#[derive(Default)]
struct Ran(Mutex<Vec<i64>>);

#[derive(Serialize, Deserialize)]
struct Count1 {
    number: i64,
    fails: bool,
}

impl Job for Count1 {
    const NAME: &'static str = "probe.count";
}

fn probe(m: &mut ModuleContext) {
    m.services(|s| s.singleton(|_| Ok(Ran::default())));
    m.job(|job: Count1, ran: Arc<Ran>| async move {
        ran.0.lock().unwrap().push(job.number);
        match job.fails {
            true => Err(Error::internal(format!("number {} is unlucky", job.number))),
            false => Ok(()),
        }
    });
}

// Makes every waiting job due, and every claim lapse.
async fn hurry(database: &mut Database) {
    let changes = vec![("available_at", 0.into()), ("reserved_until", Value::Null)];
    Query::table("jobs")
        .filter_not_null("id")
        .update(database, changes)
        .await
        .unwrap();
}

#[tokio::test]
async fn the_queue_gives_each_job_to_one_worker_and_keeps_what_fails() {
    for url in databases("queue").await {
        let mut config = Config::default();
        config.set("database.connections.default.url", url.as_str());
        config.set("queue.store", "database");
        config.set("queue.tries", 2);
        let booted = Engine::new(config, "no-such-directory")
            .module("Probe", probe)
            .boot()
            .unwrap();
        let mut database = connection(&booted);
        Migrator::new(database.clone(), &booted.migrations)
            .migrate()
            .await
            .unwrap();
        let queue = booted.services.get::<Queue>().unwrap();
        let ran = booted.services.get::<Ran>().unwrap();
        let ctx = RequestContext::new();
        let job = |number, fails| Count1 { number, fails };
        let given = || std::mem::take(&mut *ran.0.lock().unwrap());
        let only = |waiting, running, failed| {
            vec![Count {
                queue: "default".to_owned(),
                waiting,
                running,
                failed,
            }]
        };

        // Waiting until a worker takes it, and gone once done.
        queue.push(&ctx, &job(1, false)).await.unwrap();
        queue
            .later(&ctx, Duration::from_secs(3600), &job(2, false))
            .await
            .unwrap();
        assert!(given().is_empty(), "{url}");
        assert_eq!(queue.counts().await.unwrap(), only(2, 0, 0), "{url}");
        assert_eq!(queue.run_next("another").await.unwrap(), None);
        assert_eq!(queue.run_next("default").await.unwrap(), Some(Outcome::Done), "{url}");
        assert_eq!(queue.run_next("default").await.unwrap(), None, "not due yet: {url}");
        assert_eq!(given(), [1]);
        hurry(&mut database).await;
        assert_eq!(queue.run_next("default").await.unwrap(), Some(Outcome::Done));
        assert!(queue.counts().await.unwrap().is_empty(), "{url}");
        given();

        // Twice, then onto the failed list, from which it can be queued again.
        queue.push(&ctx, &job(3, true)).await.unwrap();
        assert_eq!(queue.run_next("default").await.unwrap(), Some(Outcome::Retrying));
        assert_eq!(queue.run_next("default").await.unwrap(), None, "backing off: {url}");
        hurry(&mut database).await;
        assert_eq!(queue.run_next("default").await.unwrap(), Some(Outcome::GaveUp));
        hurry(&mut database).await;
        assert_eq!(queue.run_next("default").await.unwrap(), None);
        assert_eq!(queue.counts().await.unwrap(), only(0, 0, 1), "{url}");
        let failed = queue.failed(10).await.unwrap();
        assert_eq!(failed[0].name, "probe.count");
        assert_eq!(failed[0].attempts, 2);
        assert_eq!(failed[0].error.as_deref(), Some("number 3 is unlucky"));
        assert_eq!(queue.retry(Some(failed[0].id + 1)).await.unwrap(), 0);
        assert_eq!(queue.retry(None).await.unwrap(), 1, "{url}");
        assert_eq!(queue.run_next("default").await.unwrap(), Some(Outcome::Retrying));
        hurry(&mut database).await;
        assert_eq!(queue.run_next("default").await.unwrap(), Some(Outcome::GaveUp));
        let id = queue.failed(10).await.unwrap()[0].id;
        assert!(queue.forget(id).await.unwrap());
        assert!(!queue.forget(id).await.unwrap());
        assert_eq!(given(), [3, 3, 3, 3]);

        // A job whose workers all died is not started again and again.
        queue.push(&ctx, &job(4, false)).await.unwrap();
        let died = vec![("attempts", 2.into()), ("reserved_until", 0.into())];
        Query::table("jobs")
            .filter_not_null("id")
            .update(&mut database, died)
            .await
            .unwrap();
        assert_eq!(queue.run_next("default").await.unwrap(), Some(Outcome::GaveUp), "{url}");
        assert!(given().is_empty());
        queue.retry(None).await.unwrap();
        queue.run_next("default").await.unwrap();
        given();

        // Several workers at once: every job once.
        for number in 0..20 {
            queue.push(&ctx, &job(number, false)).await.unwrap();
        }
        let workers: Vec<_> = (0..4)
            .map(|_| {
                let queue = queue.clone();
                tokio::spawn(async move { while queue.run_next("default").await.unwrap().is_some() {} })
            })
            .collect();
        for worker in workers {
            worker.await.unwrap();
        }
        let mut numbers = given();
        numbers.sort_unstable();
        assert_eq!(numbers, (0..20).collect::<Vec<_>>(), "{url}");
        assert!(queue.counts().await.unwrap().is_empty(), "{url}");
    }
}

fn ticking(m: &mut ModuleContext) {
    m.schedules(|s| {
        s.call("probe.tick", |_: RequestContext| async {
            tokio::time::sleep(Duration::from_millis(20)).await;
            Ok(())
        })
        .every_minute();
    });
}

#[tokio::test]
async fn of_several_runners_one_runs_each_scheduled_minute() {
    for url in databases("schedule").await {
        let mut config = Config::default();
        config.set("database.connections.default.url", url.as_str());
        let booted = Engine::new(config, "no-such-directory")
            .module("Probe", ticking)
            .boot()
            .unwrap();
        Migrator::new(connection(&booted), &booted.migrations)
            .migrate()
            .await
            .unwrap();
        let scheduler = booted.services.get::<Scheduler>().unwrap();
        let none: CommandRunner = Arc::new(|_| Box::pin(async { lynx::CommandRan::code(0) }));
        let now = SystemTime::now();

        // The first round also writes the task's row, which all of them try to.
        for minute in 0..5 {
            let at = now + Duration::from_secs(minute * 60);
            let (one, two, three) = tokio::join!(
                scheduler.run(at, &none),
                scheduler.run(at, &none),
                scheduler.run(at, &none)
            );
            let mut outcomes: Vec<_> = [one, two, three]
                .into_iter()
                .map(|runs| runs.unwrap().pop().unwrap())
                .map(|run| (run.outcome.unwrap().name(), run.message))
                .collect();
            outcomes.sort();
            assert_eq!(outcomes[0].0, ScheduleOutcome::Ran.name(), "{url}: {outcomes:?}");
            for skipped in &outcomes[1..] {
                assert_eq!(skipped.0, ScheduleOutcome::Skipped.name(), "{url}: {outcomes:?}");
            }
            assert!(scheduler.running().await.unwrap().is_empty(), "{url}");
        }
        assert!(!scheduler.unlock("probe.tick").await.unwrap(), "{url}");
    }
}

#[tokio::test]
async fn a_row_is_written_whether_or_not_it_is_there() {
    for url in databases("upsert").await {
        let mut db = with_items(&url).await;
        let items = || Query::table("items");
        let row = |score: i64, note: &'static str| -> Vec<(&'static str, Value)> {
            vec![("name", "a".into()), ("score", score.into()), ("note", note.into())]
        };

        items()
            .upsert(&mut db, row(1, "first"), &["name"], &["score"])
            .await
            .unwrap();
        // Only the columns named are changed in the row that is there.
        let changed = items()
            .upsert(&mut db, row(2, "second"), &["name"], &["score"])
            .await
            .unwrap();
        assert!(changed > 0, "{url}");
        let found = items().filter("name", "=", "a").first(&mut db).await.unwrap().unwrap();
        assert_eq!(found.int("score").unwrap(), 2, "{url}");
        assert_eq!(found.text("note").unwrap(), "first", "{url}");
        assert_eq!(items().count(&mut db).await.unwrap(), 1, "{url}");

        items()
            .insert_missing(&mut db, row(9, "third"), &["name"])
            .await
            .unwrap();
        let found = items().filter("name", "=", "a").first(&mut db).await.unwrap().unwrap();
        assert_eq!(
            (found.int("score").unwrap(), found.text("note").unwrap()),
            (2, "first"),
            "{url}"
        );
        let made = items()
            .insert_missing(&mut db, vec![("name", "b".into())], &["name"])
            .await
            .unwrap();
        assert_eq!(made, 1, "{url}");
        assert_eq!(items().count(&mut db).await.unwrap(), 2, "{url}");

        // Mistakes are found before anything is sent.
        assert!(items().upsert(&mut db, row(1, "x"), &["name"], &[]).await.is_err());
        assert!(items().upsert(&mut db, row(1, "x"), &[], &["score"]).await.is_err());
        assert!(
            items()
                .upsert(&mut db, row(1, "x"), &["name"], &["active"])
                .await
                .is_err()
        );
        assert!(
            items()
                .upsert(&mut db, row(1, "x"), &["na me"], &["score"])
                .await
                .is_err()
        );
        assert!(
            items()
                .filter("id", ">", 0)
                .upsert(&mut db, row(1, "x"), &["name"], &["score"])
                .await
                .is_err()
        );

        // Many at once leave one row, with some one's score.
        let mut tasks = Vec::new();
        for score in 0..8 {
            let mut db = db.clone();
            tasks.push(tokio::spawn(async move {
                let row = vec![("name", "race".into()), ("score", Value::Int(score))];
                Query::table("items").upsert(&mut db, row, &["name"], &["score"]).await
            }));
        }
        for task in tasks {
            // SQLite may answer a writer that arrives together with another with "busy".
            let done = task.await.unwrap();
            assert!(done.is_ok() || url.starts_with("sqlite"), "{url}: {done:?}");
        }
        assert_eq!(
            items().filter("name", "=", "race").count(&mut db).await.unwrap(),
            1,
            "{url}"
        );
    }
}

#[tokio::test]
async fn part_of_a_transaction_is_undone_and_the_rest_kept() {
    for url in databases("savepoint").await {
        let mut db = with_items(&url).await;

        let mut transaction = db.begin().await.unwrap();
        Query::table("items")
            .insert(&mut transaction, named("a"))
            .await
            .unwrap();
        transaction.savepoint("before_b").await.unwrap();
        Query::table("items")
            .insert(&mut transaction, named("b"))
            .await
            .unwrap();
        // A failure after the point: PostgreSQL refuses all that follows, until it is gone back past.
        assert!(
            Query::table("items")
                .insert(&mut transaction, named("a"))
                .await
                .is_err()
        );
        transaction.rollback_to("before_b").await.unwrap();
        Query::table("items")
            .insert(&mut transaction, named("c"))
            .await
            .unwrap();
        transaction.savepoint("kept").await.unwrap();
        Query::table("items")
            .insert(&mut transaction, named("d"))
            .await
            .unwrap();
        transaction.release("kept").await.unwrap();
        assert!(transaction.savepoint("not a name; DROP TABLE items").await.is_err());
        transaction.commit().await.unwrap_or_else(|e| panic!("{url}: {e}"));

        let names = Query::table("items")
            .order_by("name")
            .column(&mut db, "name")
            .await
            .unwrap();
        assert_eq!(names, ["a", "c", "d"].map(Value::from), "{url}");

        // A point that was never made is an error, and in PostgreSQL ends the transaction.
        let mut transaction = db.begin().await.unwrap();
        assert!(transaction.rollback_to("never_made").await.is_err(), "{url}");
    }
}

#[tokio::test]
async fn locked_rows_make_others_wait() {
    // What is sent.
    for (dialect, update, shared) in [
        (lynx::Dialect::Sqlite, "", ""),
        (lynx::Dialect::Postgres, " FOR UPDATE", " FOR SHARE"),
        (lynx::Dialect::Mysql, " FOR UPDATE", " LOCK IN SHARE MODE"),
    ] {
        let query = Query::table("items").filter("id", "=", 1).limit(1);
        let plain = query.compile(dialect).unwrap().0;
        assert_eq!(
            query.clone().lock_for_update().compile(dialect).unwrap().0,
            format!("{plain}{update}")
        );
        assert_eq!(
            query.lock_shared().compile(dialect).unwrap().0,
            format!("{plain}{shared}")
        );
    }

    for url in databases("locks").await {
        let mut db = with_items(&url).await;
        Query::table("items")
            .insert(&mut db, vec![("name", "stock".into()), ("score", 0.into())])
            .await
            .unwrap();
        let stock = || Query::table("items").filter("name", "=", "stock");

        // A lock needs a transaction, and a count has no rows to lock.
        assert!(stock().lock_for_update().get(&mut db).await.is_err(), "{url}");
        let mut transaction = db.begin().await.unwrap();
        assert!(
            stock().lock_for_update().count(&mut transaction).await.is_err(),
            "{url}"
        );
        assert!(
            stock().lock_for_update().exists(&mut transaction).await.is_err(),
            "{url}"
        );
        assert!(
            stock().lock_shared().first(&mut transaction).await.unwrap().is_some(),
            "{url}"
        );
        assert!(
            stock()
                .lock_for_update()
                .skip_locked()
                .first(&mut transaction)
                .await
                .unwrap()
                .is_some(),
            "{url}"
        );
        assert!(stock().skip_locked().first(&mut transaction).await.is_err(), "{url}");
        transaction.rollback().await.unwrap();

        // SQLite has one writer: a second one is not made to wait, it is refused.
        if url.starts_with("sqlite") {
            continue;
        }

        // Counting up with no lock loses some of the counts: with one, none.
        let mut tasks = Vec::new();
        for _ in 0..8 {
            let db = db.clone();
            tasks.push(tokio::spawn(async move {
                let mut transaction = db.begin().await.unwrap();
                let row = stock()
                    .lock_for_update()
                    .first(&mut transaction)
                    .await
                    .unwrap()
                    .unwrap();
                let score = row.int("score").unwrap();
                tokio::time::sleep(Duration::from_millis(20)).await;
                stock()
                    .update(&mut transaction, vec![("score", (score + 1).into())])
                    .await
                    .unwrap();
                transaction.commit().await.unwrap();
            }));
        }
        for task in tasks {
            task.await.unwrap();
        }
        let score = stock().value(&mut db, "score").await.unwrap().unwrap();
        assert_eq!(score, Value::Int(8), "{url}");

        // Another waits for as long as the lock is held.
        let mut holder = db.begin().await.unwrap();
        stock().lock_for_update().first(&mut holder).await.unwrap();
        let waiter = {
            let db = db.clone();
            tokio::spawn(async move {
                let mut transaction = db.begin().await.unwrap();
                stock().lock_for_update().first(&mut transaction).await.unwrap();
                transaction.commit().await.unwrap();
            })
        };
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(!waiter.is_finished(), "{url}: it did not wait");

        // Others can skip the locked row, or fail at once, instead of waiting,
        // where the server can.
        let mut other = db.begin().await.unwrap();
        if lynx::supports(&mut other, lynx::Capability::SkipLocked).await.unwrap() {
            let skipped = stock().lock_for_update().skip_locked().first(&mut other).await.unwrap();
            assert!(skipped.is_none(), "{url}");
        }
        if lynx::supports(&mut other, lynx::Capability::NoWait).await.unwrap() {
            let refused = stock().lock_for_update().no_wait().first(&mut other).await;
            assert!(matches!(refused, Err(Error::Conflict(_))), "{url}: {refused:?}");
        }
        other.rollback().await.unwrap();
        holder.commit().await.unwrap();
        tokio::time::timeout(Duration::from_secs(5), waiter)
            .await
            .unwrap()
            .unwrap();
    }
}

fn boot_cached(url: &str) -> Booted {
    let mut config = Config::default();
    config.set("database.connections.default.url", url);
    config.set("security.key", "base64:MDEyMzQ1Njc4OWFiY2RlZjAxMjM0NTY3ODlhYmNkZWY=");
    config.set("cache.store", "database");
    config.set("cache.rate_limits", "shared");
    let templates = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../templates");
    app::install(Engine::new(config, templates)).boot().unwrap()
}

#[tokio::test]
async fn the_cache_in_the_database_is_one_cache_for_everyone() {
    for url in databases("cache").await {
        let booted = boot_cached(&url);
        let mut db = connection(&booted);
        Migrator::new(db.clone(), &booted.migrations).migrate().await.unwrap();
        let cache: Arc<Cache> = booted.services.get().unwrap();

        // Values, and a null that is not a miss.
        cache.set("n", &7).await.unwrap();
        cache.set("n", &8).await.unwrap();
        cache.set("none", &Option::<i32>::None).await.unwrap();
        assert_eq!(cache.get::<i32>("n").await.unwrap(), Some(8), "{url}");
        assert_eq!(cache.get::<Option<i32>>("none").await.unwrap(), Some(None), "{url}");
        assert_eq!(cache.get::<i32>("never").await.unwrap(), None, "{url}");

        // With a key, what is kept is not readable in the table.
        cache.set("secret", &"plain-text-value").await.unwrap();
        for row in Query::table("cache").get(&mut db).await.unwrap() {
            assert!(!row.text("value").unwrap().contains("plain-text-value"), "{url}");
        }
        assert_eq!(
            cache.get::<String>("secret").await.unwrap().unwrap(),
            "plain-text-value"
        );

        // A namespace is emptied alone; time ends an entry.
        let users = cache.namespace("users").unwrap();
        users.set("k", &1).await.unwrap();
        users.set_for("short", &1, 1).await.unwrap();
        users.clear().await.unwrap();
        assert!(!users.has("k").await.unwrap() && cache.has("n").await.unwrap(), "{url}");
        cache.set_for("short", &1, 1).await.unwrap();
        tokio::time::sleep(Duration::from_millis(1300)).await;
        assert!(!cache.has("short").await.unwrap(), "{url}");
        cache.set_for("gone", &1, 1).await.unwrap();
        tokio::time::sleep(Duration::from_millis(1300)).await;
        assert!(cache.store().prune().await.unwrap() >= 1, "{url}");

        // Of many that try at once to take a lock, one does.
        let mut tasks = Vec::new();
        for _ in 0..8 {
            let lock = cache.lock("race", 30).unwrap();
            tasks.push(tokio::spawn(async move { (lock.acquire().await.unwrap(), lock) }));
        }
        let mut holders = Vec::new();
        for task in tasks {
            let (won, lock) = task.await.unwrap();
            if won {
                holders.push(lock);
            } else {
                // Another's lock is not freed by one that never had it.
                assert!(!lock.release().await.unwrap(), "{url}");
            }
        }
        assert_eq!(holders.len(), 1, "{url}");
        assert!(
            cache
                .lock("race", 30)
                .unwrap()
                .block(Duration::from_millis(150))
                .await
                .is_err()
        );
        assert!(holders[0].release().await.unwrap(), "{url}");
        assert!(cache.lock("race", 30).unwrap().acquire().await.unwrap(), "{url}");
        // One that ran out can be taken again.
        let brief = cache.lock("brief", 1).unwrap();
        assert!(brief.acquire().await.unwrap());
        tokio::time::sleep(Duration::from_millis(1300)).await;
        assert!(cache.lock("brief", 1).unwrap().acquire().await.unwrap(), "{url}");
        assert!(!brief.release().await.unwrap(), "{url}");

        // Of many that miss at once, one makes the value.
        let made = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let mut tasks = Vec::new();
        for _ in 0..6 {
            let (cache, made) = (cache.clone(), made.clone());
            tasks.push(tokio::spawn(async move {
                cache
                    .remember("crowded", || async {
                        made.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        tokio::time::sleep(Duration::from_millis(300)).await;
                        Ok(9)
                    })
                    .await
                    .unwrap()
            }));
        }
        for task in tasks {
            assert_eq!(task.await.unwrap(), 9, "{url}");
        }
        assert_eq!(made.load(std::sync::atomic::Ordering::SeqCst), 1, "{url}");

        // A tag takes away what carries it.
        let tagged = cache.tags(&["posts", "blog"]).unwrap();
        tagged.set("p1", &1).await.unwrap();
        assert_eq!(tagged.get::<i32>("p1").await.unwrap(), Some(1), "{url}");
        cache.flush_tag("blog").await.unwrap();
        assert_eq!(tagged.get::<i32>("p1").await.unwrap(), None, "{url}");

        // Counters: each of many at once is counted once.
        let counters = cache.counters();
        let mut tasks = Vec::new();
        for _ in 0..12 {
            let counters = counters.clone();
            tasks.push(tokio::spawn(
                async move { counters.hit("crowd", 60).await.unwrap().count },
            ));
        }
        let mut counts = Vec::new();
        for task in tasks {
            counts.push(task.await.unwrap());
        }
        counts.sort();
        assert_eq!(counts, (1..=12).collect::<Vec<u64>>(), "{url}");
        counters.release("crowd").await.unwrap();
        assert_eq!(counters.hit("crowd", 60).await.unwrap().count, 12, "{url}");
        counters.forget("crowd").await.unwrap();
        assert_eq!(counters.hit("crowd", 60).await.unwrap().count, 1, "{url}");

        // A limit is met by every instance together.
        let limit = Limit {
            attempts: 3,
            window: Duration::from_secs(60),
        };
        let one: Arc<RateLimiter> = booted.services.get().unwrap();
        let other = RateLimiter::shared(cache.counters());
        assert!(one.is_shared());
        one.attempt("export", limit).await.unwrap();
        other.attempt("export", limit).await.unwrap();
        one.attempt("export", limit).await.unwrap();
        let refused = other.attempt("export", limit).await;
        assert!(matches!(refused, Err(Error::Throttled { .. })), "{url}: {refused:?}");
        // All or none: the one with room is not used by what is refused.
        let wide = Limit {
            attempts: 9,
            window: Duration::from_secs(60),
        };
        assert!(other.take(&[("wide", wide), ("export", limit)]).await.unwrap().is_err());
        assert_eq!(other.attempt("wide", wide).await.unwrap(), 8, "{url}");
        one.clear("export").await.unwrap();
        assert!(other.attempt("export", limit).await.is_ok());

        cache.clear().await.unwrap();
        assert!(!cache.has("n").await.unwrap(), "{url}");
    }
}

async fn names(db: &mut Database) -> Vec<String> {
    let rows = Query::table("items").order_by("name").get(db).await.unwrap();
    rows.iter().map(|r| r.text("name").unwrap().to_owned()).collect()
}

#[tokio::test]
async fn a_transaction_commits_rolls_back_and_nests() {
    for url in databases("transactions").await {
        let mut db = with_items(&url).await;
        let kept: i64 = db
            .transaction(TransactionOptions::default(), |tx| {
                Box::pin(async move {
                    let id = Query::table("items").insert_id(tx, named("kept")).await?;
                    // Undone with its savepoint; the rest stays.
                    let inner = tx
                        .nested(|tx| {
                            Box::pin(async move {
                                Query::table("items").insert(tx, named("undone")).await?;
                                Err::<(), _>(Error::internal("changed my mind"))
                            })
                        })
                        .await;
                    assert!(inner.is_err());
                    tx.nested(|tx| {
                        Box::pin(async move {
                            Query::table("items").insert(tx, named("nested")).await?;
                            tx.nested(|tx| {
                                Box::pin(async move { Query::table("items").insert(tx, named("deeper")).await })
                            })
                            .await
                        })
                    })
                    .await?;
                    Ok(id)
                })
            })
            .await
            .unwrap();
        assert!(kept > 0);
        assert_eq!(names(&mut db).await, ["deeper", "kept", "nested"], "{url}");

        let failed = db
            .transaction(TransactionOptions::default(), |tx| {
                Box::pin(async move {
                    Query::table("items").insert(tx, named("lost")).await?;
                    Query::table("items").insert(tx, named("kept")).await
                })
            })
            .await;
        assert!(matches!(failed, Err(Error::Duplicate(_))), "{url}: {failed:?}");
        assert_eq!(names(&mut db).await, ["deeper", "kept", "nested"], "{url}");
    }
}

#[tokio::test]
async fn an_isolation_level_is_given_or_refused() {
    for url in databases("isolation").await {
        let db = with_items(&url).await;
        let sqlite = url.starts_with("sqlite:");
        for level in [
            Isolation::ReadUncommitted,
            Isolation::ReadCommitted,
            Isolation::RepeatableRead,
            Isolation::Serializable,
        ] {
            // What the table says is what beginning one does.
            let given = lynx::supports(&mut db.clone(), lynx::Capability::Isolation(level))
                .await
                .unwrap();
            assert_eq!(given, !sqlite || level == Isolation::Serializable, "{url} {level:?}");
            let begun = db.begin_with(level).await;
            match given {
                true => {
                    let mut tx = begun.unwrap_or_else(|e| panic!("{url} {level:?}: {e}"));
                    if url.starts_with("postgres") {
                        let rows = tx.fetch("SHOW transaction_isolation", Vec::new()).await.unwrap();
                        let shown = rows[0].text("transaction_isolation").unwrap().to_owned();
                        assert_eq!(shown.to_uppercase(), level.name());
                    }
                    Query::table("items").insert(&mut tx, named("x")).await.unwrap();
                    tx.rollback().await.unwrap();
                }
                false => {
                    let error = begun.err().expect("a level SQLite does not have is refused");
                    assert!(error.to_string().contains(level.name()), "{error}");
                }
            }
        }
        let options = TransactionOptions::default().isolation(Isolation::Serializable);
        db.transaction(options, |tx| {
            Box::pin(async move { Query::table("items").insert(tx, named("y")).await })
        })
        .await
        .unwrap();
    }
}

#[tokio::test]
async fn only_a_conflict_is_run_again_and_only_as_often_as_asked() {
    use std::sync::atomic::{AtomicU32, Ordering};

    let mut db = with_items("sqlite::memory:").await;
    // Fails with a conflict the first `failing` times, after writing a row.
    let run = |db: Database, retries: u32, failing: u32, error: fn() -> Error| async move {
        let tries = Arc::new(AtomicU32::new(0));
        let counted = tries.clone();
        let outcome = db
            .transaction(TransactionOptions::default().retries(retries), move |tx| {
                let counted = counted.clone();
                Box::pin(async move {
                    let attempt = counted.fetch_add(1, Ordering::SeqCst) + 1;
                    Query::table("items")
                        .insert(tx, named(&format!("try {attempt}")))
                        .await?;
                    match attempt <= failing {
                        true => Err(error()),
                        false => Ok(attempt),
                    }
                })
            })
            .await;
        (outcome, tries.load(Ordering::SeqCst))
    };
    let conflict = || Error::Conflict("deadlock".into());

    let (outcome, tries) = run(db.clone(), 3, 2, conflict).await;
    assert_eq!((outcome.unwrap(), tries), (3, 3));
    assert_eq!(names(&mut db).await, ["try 3"], "the failed attempts were rolled back");

    let (outcome, tries) = run(db.clone(), 1, 5, conflict).await;
    assert!(matches!(outcome, Err(Error::Conflict(_))));
    assert_eq!(tries, 2, "once, and once more");

    let (outcome, tries) = run(db.clone(), 3, 5, || Error::internal("a bug")).await;
    assert!(outcome.is_err());
    assert_eq!(tries, 1, "anything else is never run again");
    assert_eq!(names(&mut db).await, ["try 3"]);
}
