//! Models against a real database.

use lynx::{
    Database, Error, Executor, Model, Query, Tracked, Value, delete, find, group_by, index_by, insert_many, load, store,
};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
enum Tier {
    Free,
    Paid,
}

#[derive(Debug, Serialize, Deserialize)]
struct Customer {
    id: Option<i64>,
    name: String,
    owner_id: Option<i64>,
    active: bool,
    tier: Tier,
    key: Vec<u8>,
    #[serde(skip)]
    greeted: bool,
}

impl Model for Customer {
    const TABLE: &'static str = "customers";
    type Id = i64;

    fn id_mut(&mut self) -> &mut Option<i64> {
        &mut self.id
    }
}

fn ada() -> Customer {
    Customer {
        id: None,
        name: "Ada".to_owned(),
        owner_id: None,
        active: true,
        tier: Tier::Free,
        key: vec![0, 255],
        greeted: true,
    }
}

async fn database() -> Database {
    let mut db = Database::open("sqlite::memory:", 1).unwrap();
    db.execute(
        "CREATE TABLE customers (id INTEGER PRIMARY KEY AUTOINCREMENT, name TEXT, owner_id BIGINT, \
         active BIGINT, tier TEXT, key BLOB, untouched TEXT)",
        Vec::new(),
    )
    .await
    .unwrap();
    db
}

// What a handler needs: the futures can move between threads.
fn send<T: Send>(future: T) -> T {
    future
}

#[tokio::test]
async fn a_model_is_inserted_loaded_and_deleted() {
    let mut db = database().await;
    let mut new = Tracked::new(ada());
    assert!(new.is_new());
    assert!(send(store(&mut db, &mut new)).await.unwrap());
    assert_eq!((new.id, new.is_new()), (Some(1), false));
    assert!(new.changes().unwrap().is_empty());

    let loaded = send(find::<Customer>(&mut db, 1)).await.unwrap().unwrap();
    assert_eq!(loaded.name, "Ada");
    assert_eq!(loaded.owner_id, None);
    assert_eq!((loaded.active, loaded.tier), (true, Tier::Free));
    assert_eq!(loaded.key, [0, 255]);
    assert!(!loaded.greeted);
    assert!(loaded.changes().unwrap().is_empty());

    assert!(send(delete(&mut db, loaded)).await.unwrap());
    assert!(find::<Customer>(&mut db, 1).await.unwrap().is_none());
    // `new` still thinks the row is there.
    new.name = "Grace".to_owned();
    assert!(matches!(
        store(&mut db, &mut new).await,
        Err(Error::Http { status: 404, .. })
    ));
    assert!(!delete(&mut db, new).await.unwrap());
    assert!(delete(&mut db, Tracked::new(ada())).await.is_err());
}

#[tokio::test]
async fn only_what_changed_is_written() {
    let mut db = database().await;
    let mut customer = Tracked::new(ada());
    store(&mut db, &mut customer).await.unwrap();
    assert!(!store(&mut db, &mut customer).await.unwrap());

    // Someone else writes other columns, one of them unknown to the model.
    Query::table("customers")
        .filter("id", "=", 1)
        .update(&mut db, vec![("name", "Grace".into()), ("untouched", "kept".into())])
        .await
        .unwrap();

    customer.active = false;
    customer.owner_id = Some(7);
    let names: Vec<String> = customer.changes().unwrap().into_iter().map(|(c, _)| c).collect();
    assert_eq!(names, ["owner_id", "active"]);
    assert!(store(&mut db, &mut customer).await.unwrap());

    let row = Query::table("customers").first(&mut db).await.unwrap().unwrap();
    assert_eq!(row.text("name").unwrap(), "Grace");
    assert_eq!(row.text("untouched").unwrap(), "kept");
    assert_eq!(row.int("owner_id").unwrap(), 7);

    // Changing a value back to NULL is a change too.
    customer.owner_id = None;
    store(&mut db, &mut customer).await.unwrap();
    let row = Query::table("customers").first(&mut db).await.unwrap().unwrap();
    assert_eq!(row.get("owner_id").unwrap(), &Value::Null);

    customer.id = Some(2);
    assert!(store(&mut db, &mut customer).await.is_err());
}

#[tokio::test]
async fn a_model_from_a_query_is_tracked_and_stored_in_a_transaction() {
    let mut db = database().await;
    store(&mut db, &mut Tracked::new(ada())).await.unwrap();

    let found: Customer = Query::table("customers").first_as(&mut db).await.unwrap().unwrap();
    let mut customer = Tracked::loaded(found).unwrap();
    customer.tier = Tier::Paid;

    let mut transaction = db.begin().await.unwrap();
    store(&mut transaction, &mut customer).await.unwrap();
    transaction.commit().await.unwrap();

    let stored = find::<Customer>(&mut db, 1).await.unwrap().unwrap();
    assert_eq!(stored.into_inner().tier, Tier::Paid);
    assert!(Tracked::loaded(ada()).is_err());
}

// `Customer`, saying which columns to read.
#[derive(Debug, Serialize, Deserialize)]
struct Named {
    id: Option<i64>,
    name: String,
}

impl Model for Named {
    const TABLE: &'static str = "customers";
    type Id = i64;
    const COLUMNS: &'static [&'static str] = &["id", "name"];

    fn id_mut(&mut self) -> &mut Option<i64> {
        &mut self.id
    }
}

// Its list forgets a field that would then read as `None`.
#[derive(Serialize, Deserialize)]
struct Forgetful {
    id: Option<i64>,
    name: Option<String>,
}

impl Model for Forgetful {
    const TABLE: &'static str = "customers";
    type Id = i64;
    const COLUMNS: &'static [&'static str] = &["id"];

    fn id_mut(&mut self) -> &mut Option<i64> {
        &mut self.id
    }
}

#[tokio::test]
async fn a_model_reads_the_columns_it_names() {
    let mut db = database().await;
    store(&mut db, &mut Tracked::new(ada())).await.unwrap();

    let named = find::<Named>(&mut db, 1).await.unwrap().unwrap();
    assert_eq!(named.name, "Ada");
    let error = find::<Forgetful>(&mut db, 1).await.err().unwrap().to_string();
    assert!(error.contains("does not name its field \"name\""), "{error}");

    // A query that says what to read is left as it is.
    let query = Query::table("customers").select(&["id", "name"]);
    let all = load::<Forgetful>(&mut db, query).await.unwrap();
    assert_eq!(all[0].name.as_deref(), Some("Ada"));
}

#[tokio::test]
async fn a_name_that_is_no_column_is_an_error_not_a_string() {
    let mut db = database().await;
    store(&mut db, &mut Tracked::new(ada())).await.unwrap();
    let customers = || Query::table("customers");

    assert!(customers().select(&["missing"]).get(&mut db).await.is_err());
    // As a string, 'missing' would differ from 'x' in every row.
    let typo = customers().filter("missing", "!=", "x");
    assert!(typo.exists(&mut db).await.is_err());
    assert!(typo.delete(&mut db).await.is_err());
    assert_eq!(customers().count(&mut db).await.unwrap(), 1);
    assert!(customers().exists(&mut db).await.unwrap());
    assert!(!customers().offset(1).exists(&mut db).await.unwrap());
}

#[derive(Serialize, Deserialize)]
struct Nested {
    id: Option<i64>,
    tags: Vec<String>,
}

impl Model for Nested {
    const TABLE: &'static str = "customers";
    type Id = i64;

    fn id_mut(&mut self) -> &mut Option<i64> {
        &mut self.id
    }
}

#[derive(Serialize, Deserialize)]
struct Skipping {
    id: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<String>,
}

impl Model for Skipping {
    const TABLE: &'static str = "customers";
    type Id = i64;

    fn id_mut(&mut self) -> &mut Option<i64> {
        &mut self.id
    }
}

#[tokio::test]
async fn what_cannot_be_written_is_refused() {
    let mut db = database().await;

    let mut nested = Tracked::new(Nested {
        id: None,
        tags: vec!["secret".to_owned()],
    });
    let error = store(&mut db, &mut nested).await.unwrap_err().to_string();
    assert!(error.ends_with("field \"tags\" is not a column value"), "{error}");

    // Setting such a field to `None` would otherwise be lost without a word.
    let mut skipping = Tracked::new(Skipping {
        id: None,
        name: Some("Ada".to_owned()),
    });
    store(&mut db, &mut skipping).await.unwrap();
    skipping.name = None;
    assert!(store(&mut db, &mut skipping).await.is_err());
}

#[test]
fn related_rows_are_matched_by_key() {
    let owners = index_by([(1, "Ada"), (2, "Grace")], |o| o.0);
    assert_eq!(owners[&2].1, "Grace");

    let notes = group_by([(1, "a"), (2, "b"), (1, "c")], |n| n.0);
    assert_eq!(notes[&1], [(1, "a"), (1, "c")]);
    assert_eq!(notes.get(&3), None);
}

#[derive(Debug, Serialize, Deserialize)]
struct Document {
    id: Option<i64>,
    title: String,
    body: String,
    version: i64,
}

impl Model for Document {
    const TABLE: &'static str = "documents";
    type Id = i64;
    const VERSION: Option<&'static str> = Some("version");

    fn id_mut(&mut self) -> &mut Option<i64> {
        &mut self.id
    }

    fn version_mut(&mut self) -> Option<&mut i64> {
        Some(&mut self.version)
    }
}

async fn documents() -> Database {
    let mut db = Database::open("sqlite::memory:", 1).unwrap();
    db.execute(
        "CREATE TABLE documents (id INTEGER PRIMARY KEY AUTOINCREMENT, title TEXT, body TEXT, version BIGINT)",
        Vec::new(),
    )
    .await
    .unwrap();
    db
}

fn draft() -> Tracked<Document> {
    Tracked::new(Document {
        id: None,
        title: "Plan".to_owned(),
        body: "first".to_owned(),
        version: 0,
    })
}

#[tokio::test]
async fn the_second_of_two_editors_is_told_it_is_too_late() {
    let mut db = documents().await;
    let mut new = draft();
    store(&mut db, &mut new).await.unwrap();
    // A row starts at 1, whatever the field held.
    assert_eq!(new.version, 1);

    let mut ann = find::<Document>(&mut db, 1).await.unwrap().unwrap();
    let mut bob = find::<Document>(&mut db, 1).await.unwrap().unwrap();
    ann.body = "ann's words".to_owned();
    bob.title = "bob's title".to_owned();

    assert!(store(&mut db, &mut ann).await.unwrap());
    assert_eq!(ann.version, 2);
    // Bob read version 1; the row is at 2 now. Nothing of his is written.
    let error = store(&mut db, &mut bob).await.unwrap_err();
    assert!(matches!(error, Error::Stale(_)), "{error:?}");
    let row = find::<Document>(&mut db, 1).await.unwrap().unwrap();
    assert_eq!(
        (row.title.as_str(), row.body.as_str(), row.version),
        ("Plan", "ann's words", 2)
    );

    // Reloaded, Bob's change goes through, and again after that.
    let mut bob = find::<Document>(&mut db, 1).await.unwrap().unwrap();
    bob.title = "bob's title".to_owned();
    assert!(store(&mut db, &mut bob).await.unwrap());
    bob.body = "more".to_owned();
    assert!(store(&mut db, &mut bob).await.unwrap());
    assert_eq!(bob.version, 4);
    // Nothing changed: nothing written, and no new version.
    assert!(!store(&mut db, &mut bob).await.unwrap());
    assert_eq!(bob.version, 4);
}

#[tokio::test]
async fn a_stale_delete_is_refused_and_a_gone_row_is_not_found() {
    let mut db = documents().await;
    let mut new = draft();
    store(&mut db, &mut new).await.unwrap();
    let mut ann = find::<Document>(&mut db, 1).await.unwrap().unwrap();
    let late = find::<Document>(&mut db, 1).await.unwrap().unwrap();
    ann.body = "changed".to_owned();
    store(&mut db, &mut ann).await.unwrap();

    let error = delete(&mut db, late).await.unwrap_err();
    assert!(matches!(error, Error::Stale(_)), "{error:?}");
    assert!(delete(&mut db, ann).await.unwrap());

    // The row is gone: a writer is told so, not that it was changed.
    let mut gone = draft();
    store(&mut db, &mut gone).await.unwrap();
    let mut other = find::<Document>(&mut db, 2).await.unwrap().unwrap();
    assert!(delete(&mut db, gone).await.unwrap());
    other.body = "too late".to_owned();
    let error = store(&mut db, &mut other).await.unwrap_err();
    assert!(matches!(error, Error::Http { status: 404, .. }), "{error:?}");
}

#[tokio::test]
async fn the_version_is_not_for_hand_editing() {
    let mut db = documents().await;
    let mut new = draft();
    store(&mut db, &mut new).await.unwrap();
    let mut doc = find::<Document>(&mut db, 1).await.unwrap().unwrap();
    doc.version = 99;
    doc.body = "x".to_owned();
    let error = store(&mut db, &mut doc).await.unwrap_err();
    assert!(error.to_string().contains("version"), "{error}");
}

// An id the application makes.
#[derive(Debug, Serialize, Deserialize)]
struct Tag {
    id: Option<String>,
    label: String,
}

impl Model for Tag {
    const TABLE: &'static str = "tags";
    type Id = String;

    fn id_mut(&mut self) -> &mut Option<String> {
        &mut self.id
    }
}

fn tag(id: Option<&str>, label: &str) -> Tag {
    Tag {
        id: id.map(str::to_owned),
        label: label.to_owned(),
    }
}

async fn tags() -> Database {
    let mut db = Database::open("sqlite::memory:", 1).unwrap();
    db.execute("CREATE TABLE tags (id TEXT PRIMARY KEY, label TEXT)", Vec::new())
        .await
        .unwrap();
    db
}

#[tokio::test]
async fn a_model_may_have_an_id_it_brings_itself() {
    let mut db = tags().await;
    let mut rust = Tracked::new(tag(Some("rust"), "Rust"));
    assert!(store(&mut db, &mut rust).await.unwrap());
    assert_eq!(rust.id.as_deref(), Some("rust"));
    assert!(!store(&mut db, &mut rust).await.unwrap());

    let mut found = find::<Tag>(&mut db, "rust".to_owned()).await.unwrap().unwrap();
    assert_eq!(found.label, "Rust");
    assert!(found.changes().unwrap().is_empty());
    assert!(find::<Tag>(&mut db, "go".to_owned()).await.unwrap().is_none());

    found.label = "The Rust language".to_owned();
    assert!(store(&mut db, &mut found).await.unwrap());
    let row = Query::table("tags").first(&mut db).await.unwrap().unwrap();
    assert_eq!(row.text("label").unwrap(), "The Rust language");

    // The id of a stored model is not one to change.
    *found.id_mut() = Some("rust-lang".to_owned());
    assert!(found.changes().is_err());
    *found.id_mut() = Some("rust".to_owned());

    // The database cannot choose it for the model, and two rows cannot share one.
    let nameless = store(&mut db, &mut Tracked::new(tag(None, "Nameless"))).await;
    assert!(nameless.unwrap_err().to_string().contains("give it one"));
    assert!(
        store(&mut db, &mut Tracked::new(tag(Some("rust"), "Again")))
            .await
            .is_err()
    );

    assert!(delete(&mut db, found).await.unwrap());
    assert!(find::<Tag>(&mut db, "rust".to_owned()).await.unwrap().is_none());
}

#[tokio::test]
async fn many_models_are_inserted_at_once_or_not_at_all() {
    let mut db = database().await;
    let people: Vec<Customer> = (0..5).map(|_| ada()).collect();
    assert_eq!(insert_many(&mut db, people).await.unwrap(), 5);
    assert_eq!(Query::table("customers").count(&mut db).await.unwrap(), 5);
    assert_eq!(insert_many(&mut db, Vec::<Customer>::new()).await.unwrap(), 0);

    // Some with an id and some without name different columns.
    let mixed = vec![Customer { id: Some(50), ..ada() }, ada()];
    assert!(insert_many(&mut db, mixed).await.is_err());

    // Many more than one statement holds.
    let many: Vec<Customer> = (0..20_000).map(|_| ada()).collect();
    assert_eq!(insert_many(&mut db, many).await.unwrap(), 20_000);
    assert_eq!(Query::table("customers").count(&mut db).await.unwrap(), 20_005);

    // One that cannot go in takes the rest with it, in a statement of its own or several.
    let mut db = tags().await;
    let clash = vec![tag(Some("a"), "A"), tag(Some("b"), "B"), tag(Some("a"), "Again")];
    assert!(insert_many(&mut db, clash).await.is_err());
    assert_eq!(Query::table("tags").count(&mut db).await.unwrap(), 0);
    let nameless = insert_many(&mut db, vec![tag(None, "Nameless")]).await;
    assert!(nameless.unwrap_err().to_string().contains("give it one"));
    let fine = vec![tag(Some("a"), "A"), tag(Some("b"), "B")];
    assert_eq!(insert_many(&mut db, fine).await.unwrap(), 2);
    assert!(find::<Tag>(&mut db, "b".to_owned()).await.unwrap().is_some());
}

#[tokio::test]
async fn many_documents_start_at_version_one() {
    let mut db = documents().await;
    let new = |title: &str| Document {
        id: None,
        title: title.to_owned(),
        body: String::new(),
        version: 9,
    };

    assert_eq!(insert_many(&mut db, vec![new("a"), new("b")]).await.unwrap(), 2);

    let versions: Vec<i64> = Query::table("documents")
        .get(&mut db)
        .await
        .unwrap()
        .iter()
        .map(|row| row.int("version").unwrap())
        .collect();
    assert_eq!(versions, [1, 1]);
}

#[derive(Debug, Serialize, Deserialize)]
struct Page {
    slug: Option<String>,
    title: String,
}

impl Model for Page {
    const TABLE: &'static str = "pages";
    const KEY: &'static str = "slug";
    type Id = String;

    fn id_mut(&mut self) -> &mut Option<String> {
        &mut self.slug
    }
}

#[tokio::test]
async fn the_id_column_may_have_another_name() {
    let mut db = Database::open("sqlite::memory:", 1).unwrap();
    db.execute("CREATE TABLE pages (slug TEXT PRIMARY KEY, title TEXT)", Vec::new())
        .await
        .unwrap();
    let page = |slug: &str, title: &str| Page {
        slug: Some(slug.to_owned()),
        title: title.to_owned(),
    };

    store(&mut db, &mut Tracked::new(page("about", "About"))).await.unwrap();
    assert_eq!(insert_many(&mut db, vec![page("team", "Team")]).await.unwrap(), 1);
    let mut about = find::<Page>(&mut db, "about".to_owned()).await.unwrap().unwrap();
    about.title = "About us".to_owned();
    store(&mut db, &mut about).await.unwrap();

    let titles: Vec<String> = Query::table("pages")
        .order_by("slug")
        .get(&mut db)
        .await
        .unwrap()
        .iter()
        .map(|row| row.text("title").unwrap().to_owned())
        .collect();
    assert_eq!(titles, ["About us", "Team"]);
    assert!(delete(&mut db, about).await.unwrap());
    assert!(find::<Page>(&mut db, "about".to_owned()).await.unwrap().is_none());
}
