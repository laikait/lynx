//! The API description: built from the routes that have an operation, served only
//! behind a guard, and a mistake in an operation stops the boot.

use std::path::PathBuf;

use lynx::{
    ApiResponse, Booted, Config, Connections, Engine, Field, Method, Migrator, ModuleContext, Operation, Request,
    Response, Schema, StatusCode, header,
};
use module_accounts::Accounts;
use serde_json::{Value, json};

fn customer() -> Schema {
    Schema::new()
        .field(Field::int("id"))
        .field(Field::string("name").described("The name on the card.").length(1..=40))
        .field(Field::string("plan").one_of(["free", "pro"]).default("free"))
        .field(Field::string("code").pattern("[A-Z]{3}", "three capital letters"))
        .field(
            Field::string("note")
                .optional()
                .nullable()
                .check("kind", |t| t != "rude"),
        )
}

fn probe(m: &mut ModuleContext) {
    m.routes(|r| {
        let ok = |_: Request| async { Ok(Response::text("ok")) };
        r.get("/customers/{id}", ok)
            .constrain("id", "[0-9]+")
            .document(
                Operation::new()
                    .summary("One customer")
                    .path(Schema::new().field(Field::int("id").described("The customer id.")))
                    .respond(200, ApiResponse::new("The customer").item(customer()))
                    .respond(404, ApiResponse::new("No such customer")),
            )
            .name("customers.show")
            .auth();
        r.post("/customers", ok)
            .document(
                Operation::new()
                    .body(customer())
                    .respond(201, ApiResponse::new("Made").item(customer())),
            )
            .rate_limit("10/1m")
            .without_csrf();
        r.get("/customers", ok).document(
            Operation::new()
                .query(Schema::new().field(Field::int("page").range(1..=1000).default(1)))
                .respond(200, ApiResponse::new("A page").collection(customer())),
        );
        r.get("/login", ok);
    });
}

fn config(extra: &[(&str, Value)]) -> Config {
    let mut config = Config::default();
    config.set("database.connections.default.url", "sqlite::memory:");
    config.set("app.url", "https://shop.test/");
    config.set("openapi.title", "Shop");
    for (name, value) in extra {
        config.set(name, value.clone());
    }
    config
}

fn boot(extra: &[(&str, Value)]) -> lynx::Result<Booted> {
    let templates = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../templates");
    app::install(Engine::new(config(extra), templates))
        .module("Probe", probe)
        .boot()
}

#[tokio::test]
async fn only_documented_routes_are_described_with_their_schemas() {
    let booted = boot(&[]).unwrap();
    let text = booted.services.get::<lynx::ApiDescription>().unwrap().json().to_owned();
    let doc: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(doc["openapi"], "3.1.0");
    assert_eq!(doc["info"]["title"], "Shop");
    assert_eq!(doc["servers"][0]["url"], "https://shop.test");
    let paths = doc["paths"].as_object().unwrap();
    assert!(!paths.contains_key("/login"), "{text}");
    assert_eq!(paths.len(), 2);

    let show = &paths["/customers/{id}"]["get"];
    assert_eq!(show["operationId"], "customers_show");
    assert_eq!(show["tags"][0], "Probe");
    assert_eq!(show["parameters"][0]["description"], "The customer id.");
    assert_eq!(show["parameters"][0]["schema"]["type"], "integer");
    assert_eq!(show["responses"]["401"]["description"], "Not logged in.");
    let item = &show["responses"]["200"]["content"]["application/json"]["schema"]["properties"]["data"];
    assert_eq!(item["required"], json!(["id", "name", "code"]));
    assert_eq!(item["properties"]["name"]["maxLength"], 40);
    assert_eq!(item["properties"]["plan"]["enum"], json!(["free", "pro"]));
    assert_eq!(item["properties"]["plan"]["default"], "free");
    assert_eq!(item["properties"]["code"]["pattern"], "^(?:[A-Z]{3})$");
    assert_eq!(item["properties"]["note"]["type"], json!(["string", "null"]));
    assert!(
        item["properties"]["note"]["description"]
            .as_str()
            .unwrap()
            .contains("kind")
    );

    let make = &paths["/customers"]["post"];
    assert_eq!(make["responses"]["429"]["description"], "Too many requests.");
    assert!(make.get("security").is_none());
    assert_eq!(
        make["requestBody"]["content"]["application/json"]["schema"]["type"],
        "object"
    );
    let list = &paths["/customers"]["get"];
    assert_eq!(list["parameters"][0]["in"], "query");
    assert_eq!(list["parameters"][0]["required"], false);
    assert_eq!(list["parameters"][0]["schema"]["maximum"], 1000);
    assert_eq!(
        list["responses"]["200"]["content"]["application/json"]["schema"]["properties"]["data"]["type"],
        "array"
    );
}

#[tokio::test]
async fn the_description_is_served_only_where_it_is_asked_for_and_guarded() {
    // Not served unless asked for.
    let booted = boot(&[]).unwrap();
    let got = booted
        .http
        .handle(Request::new(Method::GET, "/openapi.json").unwrap())
        .await;
    assert_eq!(got.status, StatusCode::NOT_FOUND);

    // In production an open one is refused at boot.
    let open = boot(&[("openapi.route", json!("/openapi.json"))]);
    assert!(open.err().unwrap().to_string().contains("openapi.auth"));

    let booted = boot(&[("openapi.route", json!("/openapi.json")), ("openapi.auth", json!(true))]).unwrap();
    let database = booted.services.get::<Connections>().unwrap().get(None).unwrap();
    Migrator::new(database, &booted.migrations).migrate().await.unwrap();
    let accounts = booted.services.get::<Accounts>().unwrap();
    accounts
        .create("ada@example.test", "Ada", "correct horse battery")
        .await
        .unwrap();
    let token = accounts.create_token("ada@example.test", "tests", None).await.unwrap();

    let guest = booted
        .http
        .handle(Request::new(Method::GET, "/openapi.json").unwrap())
        .await;
    assert_eq!(guest.status, StatusCode::UNAUTHORIZED);

    let mut request = Request::new(Method::GET, "/openapi.json").unwrap();
    request
        .headers
        .insert(header::AUTHORIZATION, format!("Bearer {token}").parse().unwrap());
    let served = booted.http.handle(request).await;
    assert_eq!(served.status, StatusCode::OK);
    assert_eq!(served.headers[header::CONTENT_TYPE], "application/json");
    let doc: Value = serde_json::from_slice(&served.body).unwrap();
    assert_eq!(doc["info"]["title"], "Shop");

    let mut again = Request::new(Method::GET, "/openapi.json").unwrap();
    again
        .headers
        .insert(header::AUTHORIZATION, format!("Bearer {token}").parse().unwrap());
    again
        .headers
        .insert(header::IF_NONE_MATCH, served.headers[header::ETAG].clone());
    assert_eq!(booted.http.handle(again).await.status, StatusCode::NOT_MODIFIED);
}

#[test]
fn a_mistake_in_an_operation_stops_the_boot_and_names_the_route() {
    fn wrong(m: &mut ModuleContext) {
        m.routes(|r| {
            r.get("/things", |_: Request| async { Ok(Response::text("ok")) })
                .document(Operation::new().path(Schema::new().field(Field::int("id"))));
        });
    }
    let templates = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../templates");
    let error = app::install(Engine::new(config(&[]), templates))
        .module("Wrong", wrong)
        .boot()
        .err()
        .unwrap()
        .to_string();
    assert!(
        error.contains("GET /things") && error.contains("module Wrong"),
        "{error}"
    );
}
