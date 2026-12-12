//! Encrypted model fields against a real database.

use std::sync::Arc;

use lynx::{
    Config, Database, Encrypter, Engine, Executor, Model, Query, Row, Tracked, find, generate_key, insert_many, load,
    reseal, store,
};
use serde::{Deserialize, Serialize};

#[derive(Debug, Serialize, Deserialize)]
struct Customer {
    id: Option<i64>,
    name: String,
    tax_number: String,
    note: Option<String>,
}

impl Model for Customer {
    const TABLE: &'static str = "customers";
    type Id = i64;
    const ENCRYPTED: &'static [&'static str] = &["tax_number", "note"];

    fn id_mut(&mut self) -> &mut Option<i64> {
        &mut self.id
    }
}

const SCHEMA: &str =
    "CREATE TABLE customers (id INTEGER PRIMARY KEY AUTOINCREMENT, name TEXT, tax_number TEXT, note TEXT)";

fn ada() -> Tracked<Customer> {
    Tracked::new(Customer {
        id: None,
        name: "Ada".to_owned(),
        tax_number: "GB123".to_owned(),
        note: None,
    })
}

fn encrypter(key: &str, previous: &[String]) -> Arc<Encrypter> {
    let mut config = Config::default();
    config.set("security.key", key);
    config.set("security.previous_keys", previous.to_vec());
    Arc::new(Encrypter::from_config(&config).unwrap())
}

async fn database() -> Database {
    let mut db = Database::open("sqlite::memory:", 1).unwrap();
    db.execute(SCHEMA, Vec::new()).await.unwrap();
    db
}

async fn row(db: &mut Database) -> Row {
    Query::table("customers").first(db).await.unwrap().unwrap()
}

#[tokio::test]
async fn a_field_is_a_token_in_the_database_and_text_in_the_model() {
    let plain = database().await;
    let encrypter = encrypter(&generate_key().unwrap(), &[]);
    let mut db = plain.with_cipher(encrypter.clone());
    let mut customer = ada();
    store(&mut db, &mut customer).await.unwrap();

    let stored = row(&mut db).await;
    let token = stored.text("tax_number").unwrap().to_owned();
    assert!(token.starts_with("v1."));
    assert_eq!(stored.text("name").unwrap(), "Ada");
    assert_eq!(
        encrypter.decrypt(&token, "customers.tax_number:1").as_deref(),
        Some("GB123")
    );
    assert_eq!(encrypter.decrypt(&token, "customers.note:1"), None);

    let mut found = find::<Customer>(&mut db, 1).await.unwrap().unwrap();
    assert_eq!((found.tax_number.as_str(), found.note.as_deref()), ("GB123", None));
    assert!(found.changes().unwrap().is_empty());

    // An unchanged field keeps the token it had.
    found.note = Some("called".to_owned());
    store(&mut db, &mut found).await.unwrap();
    let stored = row(&mut db).await;
    assert_eq!(stored.text("tax_number").unwrap(), token);
    assert!(stored.text("note").unwrap().starts_with("v1."));

    // Through a transaction, and with a query of one's own.
    let mut transaction = db.begin().await.unwrap();
    found.tax_number = "GB999".to_owned();
    store(&mut transaction, &mut found).await.unwrap();
    let all = load::<Customer>(&mut transaction, Query::table("customers"))
        .await
        .unwrap();
    assert_eq!(all[0].tax_number, "GB999");
    transaction.commit().await.unwrap();

    let raw: Customer = Query::table("customers").first_as(&mut db).await.unwrap().unwrap();
    assert!(raw.tax_number.starts_with("v1."));
    assert!(Tracked::loaded(raw).is_err());
}

#[tokio::test]
async fn nothing_is_written_or_read_without_the_right_key() {
    // No cipher at all, and a cipher with no key.
    let mut none = database().await;
    assert!(store(&mut none, &mut ada()).await.is_err());
    let mut unconfigured = database().await.with_cipher(Arc::new(Encrypter::default()));
    assert!(store(&mut unconfigured, &mut ada()).await.is_err());
    for db in [&mut none, &mut unconfigured] {
        assert_eq!(Query::table("customers").count(db).await.unwrap(), 0);
    }

    // Plain text left over from before the field was encrypted.
    let mut db = database().await.with_cipher(encrypter(&generate_key().unwrap(), &[]));
    Query::table("customers")
        .insert(&mut db, vec![("name", "Ada".into()), ("tax_number", "SECRET".into())])
        .await
        .unwrap();
    let error = find::<Customer>(&mut db, 1).await.unwrap_err().to_string();
    assert!(error.ends_with("\"customers.tax_number\" does not decrypt"), "{error}");
}

#[derive(Serialize, Deserialize)]
struct Misnamed {
    id: Option<i64>,
    tax_number: String,
}

impl Model for Misnamed {
    const TABLE: &'static str = "customers";
    type Id = i64;
    const ENCRYPTED: &'static [&'static str] = &["taxnumber"];

    fn id_mut(&mut self) -> &mut Option<i64> {
        &mut self.id
    }
}

#[tokio::test]
async fn a_misspelled_name_stores_nothing() {
    let mut db = database().await.with_cipher(encrypter(&generate_key().unwrap(), &[]));
    let mut model = Tracked::new(Misnamed {
        id: None,
        tax_number: "GB123".to_owned(),
    });
    assert!(store(&mut db, &mut model).await.is_err());
    assert_eq!(Query::table("customers").count(&mut db).await.unwrap(), 0);
}

#[tokio::test]
async fn a_key_is_replaced_by_writing_every_row_again() {
    let (old, new) = (generate_key().unwrap(), generate_key().unwrap());
    let plain = database().await;
    let mut before = plain.clone().with_cipher(encrypter(&old, &[]));
    store(&mut before, &mut ada()).await.unwrap();

    let mut during = plain.clone().with_cipher(encrypter(&new, std::slice::from_ref(&old)));
    let mut customer = find::<Customer>(&mut during, 1).await.unwrap().unwrap();
    assert!(!store(&mut during, &mut customer).await.unwrap());
    assert!(reseal(&mut during, &mut customer).await.unwrap());

    let mut after = plain.with_cipher(encrypter(&new, &[]));
    let customer = find::<Customer>(&mut after, 1).await.unwrap().unwrap();
    assert_eq!(customer.tax_number, "GB123");
    assert!(find::<Customer>(&mut before, 1).await.is_err());
}

#[tokio::test]
async fn the_application_gives_its_connections_the_key() {
    let mut config = Config::default();
    config.set("database.connections.default.url", "sqlite::memory:");
    config.set("security.key", generate_key().unwrap());
    let booted = Engine::new(config, "templates").boot().unwrap();
    let mut db = booted.services.get::<lynx::Connections>().unwrap().get(None).unwrap();
    db.execute(SCHEMA, Vec::new()).await.unwrap();
    store(&mut db, &mut ada()).await.unwrap();

    let service = booted.services.get::<Encrypter>().unwrap();
    let token = row(&mut db).await.text("tax_number").unwrap().to_owned();
    assert!(service.decrypt(&token, "customers.tax_number:1").is_some());
}

#[tokio::test]
async fn debug_output_shows_neither_the_model_nor_the_stored_row() {
    let mut db = database().await.with_cipher(encrypter(&generate_key().unwrap(), &[]));
    let mut customer = ada();
    assert_eq!(
        format!("{customer:?}"),
        r#"Tracked { table: "customers", id: None, .. }"#
    );
    store(&mut db, &mut customer).await.unwrap();

    let found = find::<Customer>(&mut db, 1).await.unwrap().unwrap();
    assert_eq!(
        format!("{found:?}"),
        r#"Tracked { table: "customers", id: Some(1), .. }"#
    );
    assert_eq!(
        format!("{:?}", row(&mut db).await),
        r#"Row { columns: ["id", "name", "tax_number", "note"], .. }"#
    );
}

async fn refused(db: &mut Database, id: i64) -> bool {
    let found = find::<Customer>(db, id).await;
    found.is_err_and(|e| e.to_string().ends_with("does not decrypt"))
}

#[tokio::test]
async fn a_token_opens_only_in_the_row_it_was_written_for() {
    let mut db = database().await.with_cipher(encrypter(&generate_key().unwrap(), &[]));
    store(&mut db, &mut ada()).await.unwrap();
    store(&mut db, &mut ada()).await.unwrap();

    let copy = "UPDATE customers SET tax_number = (SELECT tax_number FROM customers WHERE id = 1) WHERE id = 2";
    db.execute(copy, Vec::new()).await.unwrap();
    assert!(refused(&mut db, 2).await);
    // Nor under another id.
    let renumber = "UPDATE customers SET id = 7 WHERE id = 1";
    db.execute(renumber, Vec::new()).await.unwrap();
    assert!(refused(&mut db, 7).await);
}

#[tokio::test]
async fn an_insert_that_cannot_be_finished_leaves_no_row() {
    let mut db = database().await.with_cipher(encrypter(&generate_key().unwrap(), &[]));
    let stop = "CREATE TRIGGER stop BEFORE UPDATE ON customers BEGIN SELECT RAISE(ABORT, 'stop'); END";
    db.execute(stop, Vec::new()).await.unwrap();

    let mut customer = ada();
    assert!(store(&mut db, &mut customer).await.is_err());
    assert!(customer.is_new() && customer.id.is_none());
    assert_eq!(Query::table("customers").count(&mut db).await.unwrap(), 0);

    // With an id of its own there is nothing to write twice.
    customer.id = Some(40);
    assert!(store(&mut db, &mut customer).await.unwrap());
    let found = find::<Customer>(&mut db, 40).await.unwrap().unwrap();
    assert_eq!(found.tax_number, "GB123");
}

#[tokio::test]
async fn an_insert_inside_a_transaction_stays_part_of_it() {
    let mut db = database().await.with_cipher(encrypter(&generate_key().unwrap(), &[]));

    let mut transaction = db.begin().await.unwrap();
    store(&mut transaction, &mut ada()).await.unwrap();
    transaction.rollback().await.unwrap();
    assert_eq!(Query::table("customers").count(&mut db).await.unwrap(), 0);

    let mut transaction = db.begin().await.unwrap();
    let mut customer = ada();
    store(&mut transaction, &mut customer).await.unwrap();
    transaction.commit().await.unwrap();
    let found = find::<Customer>(&mut db, customer.id.unwrap()).await.unwrap().unwrap();
    assert_eq!(found.tax_number, "GB123");
}

#[derive(Debug, Serialize, Deserialize)]
struct Secret {
    id: Option<String>,
    value: String,
}

impl Model for Secret {
    const TABLE: &'static str = "secrets";
    type Id = String;
    const ENCRYPTED: &'static [&'static str] = &["value"];

    fn id_mut(&mut self) -> &mut Option<String> {
        &mut self.id
    }
}

fn secret(id: Option<&str>, value: &str) -> Secret {
    Secret {
        id: id.map(str::to_owned),
        value: value.to_owned(),
    }
}

#[tokio::test]
async fn a_token_is_made_for_a_text_id_and_works_with_no_other() {
    let mut plain = Database::open("sqlite::memory:", 1).unwrap();
    plain
        .execute("CREATE TABLE secrets (id TEXT PRIMARY KEY, value TEXT)", Vec::new())
        .await
        .unwrap();
    let encrypter = encrypter(&generate_key().unwrap(), &[]);
    let mut db = plain.with_cipher(encrypter.clone());

    let mut one = Tracked::new(secret(Some("one"), "alpha"));
    store(&mut db, &mut one).await.unwrap();
    let token = Query::table("secrets")
        .filter("id", "=", "one")
        .first(&mut db)
        .await
        .unwrap()
        .unwrap()
        .text("value")
        .unwrap()
        .to_owned();
    assert_eq!(encrypter.decrypt(&token, "secrets.value:one").as_deref(), Some("alpha"));
    assert_eq!(encrypter.decrypt(&token, "secrets.value:two"), None);
    assert_eq!(
        find::<Secret>(&mut db, "one".to_owned()).await.unwrap().unwrap().value,
        "alpha"
    );

    // Many at once, each sealed for its own id; one that brings none cannot be.
    let batch = vec![secret(Some("two"), "beta"), secret(Some("three"), "gamma")];
    assert_eq!(insert_many(&mut db, batch).await.unwrap(), 2);
    assert_eq!(
        find::<Secret>(&mut db, "three".to_owned())
            .await
            .unwrap()
            .unwrap()
            .value,
        "gamma"
    );
    let mut customers = database().await.with_cipher(encrypter);
    let without = insert_many(&mut customers, vec![ada().into_inner()]).await;
    assert!(without.unwrap_err().to_string().contains("bring its id"));

    // A token moved to another row does not decrypt there.
    Query::table("secrets")
        .filter("id", "=", "two")
        .update(&mut db, vec![("value", token.into())])
        .await
        .unwrap();
    assert!(find::<Secret>(&mut db, "two".to_owned()).await.is_err());
}
