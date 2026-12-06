//! The API described as an OpenAPI 3.1 document, built from what the routes
//! already declare, as LPHP does. Nothing runs to build it, so what a handler
//! answers is only what its `Operation` says.
//!
//! ```ignore
//! r.get("/customers/{id}", show)
//!     .document(
//!         Operation::new()
//!             .summary("One customer")
//!             .path(Schema::new().field(Field::int("id").described("The customer id.")))
//!             .respond(200, Response::new("The customer").item(customer()))
//!             .respond(404, Response::new("No such customer")),
//!     );
//! ```
//!
//! Only a route with an operation appears, so a page or a login form is never
//! listed by accident. The same routes give the same bytes.

use std::collections::{BTreeMap, BTreeSet};

use lynx_core::{Error, Result};
use lynx_schema::Schema;
use serde_json::{Map, Value, json};

/// What a response carries.
#[derive(Clone, Default)]
enum Body {
    #[default]
    Nothing,
    Plain(Schema),
    List(Schema),
    // `{"data": ..}`, as an item of an API is usually sent.
    Item(Schema),
    // `{"data": [..], "meta": {..}}`
    Collection(Schema),
}

/// One answer a route can give.
#[derive(Clone)]
pub struct Response {
    description: String,
    body: Body,
}

impl Response {
    pub fn new(description: &str) -> Self {
        Self {
            description: description.to_owned(),
            body: Body::Nothing,
        }
    }

    /// A JSON body of this shape.
    pub fn json(mut self, schema: Schema) -> Self {
        self.body = Body::Plain(schema);
        self
    }

    /// A JSON list of this shape.
    pub fn list(mut self, schema: Schema) -> Self {
        self.body = Body::List(schema);
        self
    }

    /// `{"data": ..}` of this shape.
    pub fn item(mut self, schema: Schema) -> Self {
        self.body = Body::Item(schema);
        self
    }

    /// `{"data": [..], "meta": {..}}` of this shape.
    pub fn collection(mut self, schema: Schema) -> Self {
        self.body = Body::Collection(schema);
        self
    }

    fn describe(&self) -> Value {
        let content = |schema: Value| json!({ "application/json": { "schema": schema } });
        let mut out = Map::new();
        out.insert("description".into(), self.description.clone().into());
        match &self.body {
            Body::Nothing => {}
            Body::Plain(s) => {
                out.insert("content".into(), content(s.json_schema()));
            }
            Body::List(s) => {
                out.insert(
                    "content".into(),
                    content(json!({ "type": "array", "items": s.json_schema() })),
                );
            }
            Body::Item(s) => {
                let schema =
                    json!({ "type": "object", "properties": { "data": s.json_schema() }, "required": ["data"] });
                out.insert("content".into(), content(schema));
            }
            Body::Collection(s) => {
                let schema = json!({
                    "type": "object",
                    "properties": { "data": { "type": "array", "items": s.json_schema() }, "meta": { "type": "object" } },
                    "required": ["data"]
                });
                out.insert("content".into(), content(schema));
            }
        }
        Value::Object(out)
    }
}

/// What to say about a route.
#[derive(Clone)]
pub struct Operation {
    summary: Option<String>,
    description: Option<String>,
    tags: Vec<String>,
    id: Option<String>,
    path: Option<Schema>,
    query: Option<Schema>,
    headers: Option<Schema>,
    body: Option<Schema>,
    body_type: String,
    responses: BTreeMap<String, Response>,
    security: Option<bool>,
    deprecated: bool,
}

impl Default for Operation {
    fn default() -> Self {
        Self::new()
    }
}

impl Operation {
    pub fn new() -> Self {
        Self {
            summary: None,
            description: None,
            tags: Vec::new(),
            id: None,
            path: None,
            query: None,
            headers: None,
            body: None,
            body_type: "application/json".to_owned(),
            responses: BTreeMap::new(),
            security: None,
            deprecated: false,
        }
    }

    pub fn summary(mut self, text: &str) -> Self {
        self.summary = Some(text.to_owned());
        self
    }

    pub fn description(mut self, text: &str) -> Self {
        self.description = Some(text.to_owned());
        self
    }

    /// Groups the operation. The default is the module that owns the route.
    pub fn tag(mut self, tag: &str) -> Self {
        self.tags.push(tag.to_owned());
        self
    }

    /// Unique in the document. The default is the route's name, with `_` for `.`.
    pub fn operation_id(mut self, id: &str) -> Self {
        self.id = Some(id.to_owned());
        self
    }

    /// Types and words for the path's parameters, by name. A parameter left out
    /// is a string, with the route's constraint as its pattern.
    pub fn path(mut self, schema: Schema) -> Self {
        self.path = Some(schema);
        self
    }

    /// One query parameter per field.
    pub fn query(mut self, schema: Schema) -> Self {
        self.query = Some(schema);
        self
    }

    /// One header parameter per field.
    pub fn headers(mut self, schema: Schema) -> Self {
        self.headers = Some(schema);
        self
    }

    /// The request body. It is described, not checked: the handler validates it.
    pub fn body(mut self, schema: Schema) -> Self {
        self.body = Some(schema);
        self
    }

    /// The body's media type, `application/json` unless this says otherwise.
    pub fn body_type(mut self, media_type: &str) -> Self {
        self.body_type = media_type.to_owned();
        self
    }

    pub fn respond(mut self, status: u16, response: Response) -> Self {
        self.responses.insert(status.to_string(), response);
        self
    }

    /// For any other status.
    pub fn respond_otherwise(mut self, response: Response) -> Self {
        self.responses.insert("default".to_owned(), response);
        self
    }

    /// Says whether a bearer token is needed, where the route's own `auth` and
    /// `can` would otherwise decide.
    pub fn secured(mut self, secured: bool) -> Self {
        self.security = Some(secured);
        self
    }

    pub fn deprecated(mut self) -> Self {
        self.deprecated = true;
        self
    }
}

/// A route with an operation, as the engine hands it over.
pub struct Described {
    pub method: &'static str,
    pub path: String,
    pub name: Option<String>,
    pub module: &'static str,
    /// The route needs somebody logged in.
    pub guarded: bool,
    /// The route needs a capability.
    pub capable: bool,
    pub limited: bool,
    /// A regular expression each named parameter must match.
    pub constraints: Vec<(String, String)>,
    pub operation: Operation,
}

/// What the document says about the API as a whole.
pub struct Settings {
    pub title: String,
    pub version: String,
    pub description: String,
    /// Where the API is, such as `https://example.com/shop`. Never read from a request.
    pub server: Option<String>,
}

fn error_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "status": { "type": "integer" },
            "title": { "type": "string" },
            "message": { "type": "string" },
            "fields": { "type": "object", "additionalProperties": { "type": "array", "items": { "type": "string" } } }
        },
        "required": ["status", "title", "message"]
    })
}

fn error_response(description: &str) -> Value {
    json!({
        "description": description,
        "content": { "application/json": { "schema": { "$ref": "#/components/schemas/Error" } } }
    })
}

// `/reports/{year?}` is `/reports/{year}` and `/reports`: OpenAPI has no optional segment.
fn paths_of(route: &str) -> (Vec<String>, Vec<String>) {
    let mut variants = vec![String::new()];
    let mut names = Vec::new();
    for segment in route.split('/').filter(|s| !s.is_empty()) {
        let parameter = segment.strip_prefix('{').and_then(|s| s.strip_suffix('}'));
        match parameter {
            Some(inner) => {
                let (name, optional) = inner.strip_suffix('?').map_or((inner, false), |n| (n, true));
                names.push(name.to_owned());
                let with = variants.iter().map(|v| format!("{v}/{{{name}}}")).collect::<Vec<_>>();
                variants = if optional {
                    variants.into_iter().chain(with).collect()
                } else {
                    with
                };
            }
            None => variants = variants.iter().map(|v| format!("{v}/{segment}")).collect(),
        }
    }
    let variants = variants
        .into_iter()
        .map(|v| if v.is_empty() { "/".to_owned() } else { v })
        .collect();
    (variants, names)
}

fn mistake(route: &Described, what: &str) -> Error {
    Error::boot(format!(
        "route {} {} (module {}): the API description: {what}",
        route.method, route.path, route.module
    ))
}

fn parameters(route: &Described, names: &[String]) -> Result<Vec<Value>> {
    let operation = &route.operation;
    let mut out = Vec::new();
    let declared: Vec<Value> = operation
        .path
        .as_ref()
        .map(|s| s.parameters("path"))
        .unwrap_or_default();
    for declared in &declared {
        let name = declared["name"].as_str().unwrap_or_default();
        if !names.iter().any(|n| n == name) {
            return Err(mistake(route, &format!("the path has no parameter \"{name}\"")));
        }
    }
    for name in names {
        if let Some(found) = declared.iter().find(|d| d["name"] == name.as_str()) {
            out.push(found.clone());
            continue;
        }
        let mut schema = json!({ "type": "string" });
        let pattern = route.constraints.iter().find(|(n, _)| n == name).map(|(_, p)| p);
        if let Some(pattern) = pattern.and_then(|p| lynx_schema::json_pattern(p)) {
            schema["pattern"] = pattern.into();
        }
        out.push(json!({ "name": name, "in": "path", "required": true, "schema": schema }));
    }
    if let Some(query) = &operation.query {
        out.extend(query.parameters("query"));
    }
    if let Some(headers) = &operation.headers {
        let parameters = headers.parameters("header");
        for parameter in &parameters {
            let name = parameter["name"].as_str().unwrap_or_default().to_ascii_lowercase();
            if ["accept", "content-type", "authorization"].contains(&name.as_str()) {
                return Err(mistake(
                    route,
                    &format!("the header \"{name}\" is described by OpenAPI itself"),
                ));
            }
        }
        out.extend(parameters);
    }
    Ok(out)
}

/// The document, as JSON. A mistake in an operation (a path parameter the path
/// does not have, an operation id used twice, two routes at one path) is an error
/// that names the route.
pub fn build(settings: &Settings, routes: &[Described]) -> Result<Value> {
    let mut paths: BTreeMap<String, Map<String, Value>> = BTreeMap::new();
    let mut ids = BTreeSet::new();
    let (mut uses_errors, mut uses_bearer) = (false, false);
    for route in routes {
        let operation = &route.operation;
        let (variants, names) = paths_of(&route.path);
        let id = operation
            .id
            .clone()
            .or_else(|| route.name.as_ref().map(|n| n.replace('.', "_")))
            .unwrap_or_else(|| {
                let path: String = route
                    .path
                    .chars()
                    .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
                    .collect();
                format!("{}{path}", route.method.to_ascii_lowercase())
            });
        if !ids.insert(id.clone()) {
            return Err(mistake(route, &format!("the operation id \"{id}\" is used twice")));
        }
        let mut item = Map::new();
        if let Some(summary) = &operation.summary {
            item.insert("summary".into(), summary.clone().into());
        }
        if let Some(description) = &operation.description {
            item.insert("description".into(), description.clone().into());
        }
        let tags = if operation.tags.is_empty() {
            vec![route.module.to_owned()]
        } else {
            operation.tags.clone()
        };
        item.insert("tags".into(), tags.into());
        item.insert("operationId".into(), id.into());
        if operation.deprecated {
            item.insert("deprecated".into(), true.into());
        }
        let parameters = parameters(route, &names)?;
        if !parameters.is_empty() {
            item.insert("parameters".into(), parameters.into());
        }
        if let Some(body) = &operation.body {
            item.insert(
                "requestBody".into(),
                json!({ "required": true, "content": { operation.body_type.clone(): { "schema": body.json_schema() } } }),
            );
        }
        let mut responses = Map::new();
        for (status, response) in &operation.responses {
            responses.insert(status.clone(), response.describe());
        }
        let secured = operation.security.unwrap_or(route.guarded);
        let mut add = |status: &str, description: &str, wanted: bool| {
            if wanted && !responses.contains_key(status) {
                responses.insert(status.into(), error_response(description));
                uses_errors = true;
            }
        };
        add("401", "Not logged in.", secured);
        add("403", "The caller may not do this.", route.capable);
        add("429", "Too many requests.", route.limited);
        if responses.is_empty() {
            responses.insert(
                "default".into(),
                json!({ "description": "The response is not described." }),
            );
        }
        item.insert("responses".into(), Value::Object(responses));
        if secured {
            item.insert("security".into(), json!([{ "bearerAuth": [] }]));
            uses_bearer = true;
        }
        let method = route.method.to_ascii_lowercase();
        for variant in variants {
            let entry = paths.entry(variant).or_default();
            if entry.insert(method.clone(), Value::Object(item.clone())).is_some() {
                return Err(mistake(
                    route,
                    "another documented route answers the same method and path",
                ));
            }
        }
    }
    let mut info = json!({ "title": settings.title, "version": settings.version });
    if !settings.description.is_empty() {
        info["description"] = settings.description.clone().into();
    }
    let mut document = json!({
        "openapi": "3.1.0",
        "info": info,
        "paths": paths.into_iter().map(|(p, m)| (p, Value::Object(m))).collect::<Map<_, _>>(),
    });
    if let Some(server) = &settings.server {
        document["servers"] = json!([{ "url": server }]);
    }
    let mut components = Map::new();
    if uses_errors {
        components.insert("schemas".into(), json!({ "Error": error_schema() }));
    }
    if uses_bearer {
        components.insert(
            "securitySchemes".into(),
            json!({ "bearerAuth": { "type": "http", "scheme": "bearer" } }),
        );
    }
    if !components.is_empty() {
        document["components"] = Value::Object(components);
    }
    Ok(document)
}

#[cfg(test)]
mod tests {
    use super::*;
    use lynx_schema::Field;

    fn settings() -> Settings {
        Settings {
            title: "Shop".into(),
            version: "1.0.0".into(),
            description: String::new(),
            server: Some("https://example.com".into()),
        }
    }

    fn route(method: &'static str, path: &str, operation: Operation) -> Described {
        Described {
            method,
            path: path.into(),
            name: None,
            module: "Shop",
            guarded: false,
            capable: false,
            limited: false,
            constraints: Vec::new(),
            operation,
        }
    }

    #[test]
    fn an_optional_segment_is_two_paths_and_a_constraint_is_a_pattern() {
        let mut r = route("GET", "/reports/{year?}", Operation::new());
        r.constraints.push(("year".into(), "[0-9]{4}".into()));
        let doc = build(&settings(), &[r]).unwrap();
        let paths = doc["paths"].as_object().unwrap();
        assert!(paths.contains_key("/reports") && paths.contains_key("/reports/{year}"));
        let parameter = &paths["/reports/{year}"]["get"]["parameters"][0];
        assert_eq!(parameter["schema"]["pattern"], "^(?:[0-9]{4})$");
        assert_eq!(parameter["required"], true);
        assert_eq!(
            paths["/reports"]["get"]["responses"]["default"]["description"],
            "The response is not described."
        );
    }

    #[test]
    fn guards_add_their_answers_and_a_declared_one_wins() {
        let operation = Operation::new()
            .body(Schema::new().field(Field::string("name").length(1..=5)))
            .respond(201, Response::new("Made").item(Schema::new().field(Field::int("id"))))
            .respond(403, Response::new("Mine"));
        let mut r = route("POST", "/customers", operation);
        (r.guarded, r.capable, r.limited) = (true, true, true);
        let doc = build(&settings(), &[r]).unwrap();
        let op = &doc["paths"]["/customers"]["post"];
        assert_eq!(
            op["responses"]["401"]["content"]["application/json"]["schema"]["$ref"],
            "#/components/schemas/Error"
        );
        assert_eq!(op["responses"]["403"]["description"], "Mine");
        assert_eq!(op["responses"]["429"]["description"], "Too many requests.");
        assert_eq!(
            op["responses"]["201"]["content"]["application/json"]["schema"]["required"][0],
            "data"
        );
        assert_eq!(
            op["requestBody"]["content"]["application/json"]["schema"]["properties"]["name"]["maxLength"],
            5
        );
        assert_eq!(op["security"][0]["bearerAuth"], json!([]));
        assert_eq!(doc["components"]["securitySchemes"]["bearerAuth"]["scheme"], "bearer");
    }

    #[test]
    fn a_mistake_names_the_route() {
        let wrong = Operation::new().path(Schema::new().field(Field::int("id")));
        let error = build(&settings(), &[route("GET", "/customers", wrong)])
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("GET /customers") && error.contains("no parameter \"id\""),
            "{error}"
        );
        let twice = [
            route("GET", "/a", Operation::new()),
            route("GET", "/a", Operation::new()),
        ];
        assert!(build(&settings(), &twice).is_err());
        let ids = [
            route("GET", "/a", Operation::new().operation_id("x")),
            route("GET", "/b", Operation::new().operation_id("x")),
        ];
        assert!(build(&settings(), &ids).unwrap_err().to_string().contains("used twice"));
        let header = Operation::new().headers(Schema::new().field(Field::string("Authorization")));
        assert!(build(&settings(), &[route("GET", "/h", header)]).is_err());
    }

    #[test]
    fn the_same_routes_give_the_same_bytes() {
        let make = || {
            let routes = [
                route("GET", "/b", Operation::new()),
                route(
                    "GET",
                    "/a",
                    Operation::new().query(Schema::new().field(Field::int("page").default(1))),
                ),
            ];
            build(&settings(), &routes).unwrap().to_string()
        };
        assert_eq!(make(), make());
        assert!(make().find("\"/a\"").unwrap() < make().find("\"/b\"").unwrap());
    }
}
