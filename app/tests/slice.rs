//! The thin slice end to end, including the isolation test the design calls for.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use lynx::{
    Booted, Config, Connections, DISPATCH_BEFORE, Engine, Input, Method, Migrator, ModuleContext, Request,
    RequestContext, Response, ServerOptions, StatusCode, seed,
};

fn templates() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../templates")
}

async fn boot_with(config: Config, install: impl FnOnce(Engine) -> Engine) -> Booted {
    let mut config = config;
    config.set("database.connections.default.url", "sqlite::memory:");
    let booted = install(app::install(Engine::new(config, templates()))).boot().unwrap();
    let database = booted.services.get::<Connections>().unwrap().get(None).unwrap();
    Migrator::new(database.clone(), &booted.migrations)
        .migrate()
        .await
        .unwrap();
    seed(&database, &booted.seeders, None).await.unwrap();
    seed(&database, &booted.seeders, None).await.unwrap();
    booted
}

async fn get(booted: &Booted, path: &str) -> (StatusCode, String) {
    let response = booted.http.handle(Request::new(Method::GET, path).unwrap()).await;
    (response.status, String::from_utf8(response.body.to_vec()).unwrap())
}

async fn command(booted: &Booted, line: &[&str]) -> i32 {
    let args: Vec<String> = line.iter().map(|s| (*s).to_owned()).collect();
    booted.commands.dispatch(&args, booted.services.clone()).await
}

#[tokio::test]
async fn command_writes_and_page_reads_with_escaping_and_slot() {
    let booted = boot_with(Config::default(), |e| e).await;

    assert_eq!(command(&booted, &["notes:add", "<script>alert(1)</script>"]).await, 0);
    let (status, page) = get(&booted, "/notes").await;

    assert_eq!(status, StatusCode::OK);
    assert!(page.contains("Welcome to LYNX"), "the seeded note: {page}");
    let main = page.split("<aside>").next().unwrap();
    assert_eq!(main.matches("Welcome to LYNX").count(), 1, "seeding twice adds nothing");
    assert!(page.contains("&lt;script&gt;") && !page.contains("<script>"), "{page}");
    assert!(
        page.contains("<nav>"),
        "the module's slot partial is in the layout: {page}"
    );
}

#[tokio::test]
async fn json_and_errors() {
    let booted = boot_with(Config::default(), |e| e).await;

    let (status, body) = get(&booted, "/notes/1").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&body).unwrap()["title"],
        "Welcome to LYNX"
    );

    assert_eq!(get(&booted, "/notes/999").await.0, StatusCode::NOT_FOUND);
    assert_eq!(get(&booted, "/notes/abc").await.0, StatusCode::NOT_FOUND);
    let wrong_method = booted.http.handle(Request::new(Method::PUT, "/notes").unwrap()).await;
    assert_eq!(wrong_method.status, StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(wrong_method.headers["x-content-type-options"], "nosniff");
}

#[tokio::test]
async fn disabling_a_module_removes_its_routes_commands_and_slot() {
    let mut config = Config::default();
    config.set("modules.disabled", serde_json::json!(["Notes"]));
    let booted = app::install(Engine::new(config, templates())).boot().unwrap();

    assert_eq!(get(&booted, "/notes").await.0, StatusCode::NOT_FOUND);
    assert_eq!(command(&booted, &["notes:add", "x"]).await, 127);
    assert!(!get(&booted, "/").await.1.contains("<nav>"));
}

#[tokio::test]
async fn a_slot_shows_its_modules_data_on_another_modules_page() {
    let booted = boot_with(Config::default(), |e| e).await;

    let (status, home) = get(&booted, "/").await;

    assert_eq!(status, StatusCode::OK);
    assert!(home.contains("Welcome to LYNX"), "{home}");
    assert!(!home.contains('\0'), "no marker is left behind");
}

struct Unregistered;

fn needs_in_a_route(m: &mut ModuleContext) {
    m.routes(|r| {
        r.get("/broken", |_: Request, _: Arc<Unregistered>| async {
            Ok(Response::text(""))
        });
    });
}

fn needs_in_a_command(m: &mut ModuleContext) {
    m.commands(|c| {
        c.add("broken", |_: Input, _: Arc<Unregistered>| async { Ok(()) })?;
        Ok(())
    });
}

fn needs_in_a_slot(m: &mut ModuleContext) {
    m.slot_with(
        "layout.sidebar",
        "x",
        1,
        |_: RequestContext, _: Arc<Unregistered>| async { Ok(serde_json::Value::Null) },
    );
}

type Declare = fn(&mut ModuleContext);

#[test]
fn a_service_nobody_registered_stops_the_boot() {
    let cases: [(Declare, &str); 3] = [
        (needs_in_a_route, "route GET /broken"),
        (needs_in_a_command, "command broken"),
        (needs_in_a_slot, "slot layout.sidebar"),
    ];
    for (module, place) in cases {
        let engine = app::install(Engine::new(Config::default(), templates())).module("Broken", module);

        let Err(error) = engine.boot() else {
            panic!("{place}: booted without the service");
        };

        let message = error.to_string();
        assert!(message.contains(place) && message.contains("Unregistered"), "{message}");
    }
}

#[derive(Debug)]
struct User(String);

// Identifies the caller before dispatch, then yields so requests interleave.
fn probe(m: &mut ModuleContext) {
    m.hooks(|h| {
        h.on(DISPATCH_BEFORE, 10, |ctx, info| {
            if let Some(name) = info.path.strip_prefix("/who/") {
                ctx.insert(User(name.to_owned()));
            }
            Ok(())
        })
    });
    m.routes(|r| {
        r.get("/who/{name}", |request: Request| async move {
            tokio::time::sleep(Duration::from_millis(5)).await;
            let user = request.ctx.get::<User>().expect("set by the hook");
            Ok(Response::text(user.0.clone()))
        });
        r.get("/panic", |_: Request| async { panic!("boom") });
        r.get("/slow", |_: Request| async {
            tokio::time::sleep(Duration::from_secs(5)).await;
            Ok(Response::text("late"))
        });
    });
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn parallel_requests_never_see_each_others_state() {
    let booted = Arc::new(boot_with(Config::default(), |e| e.module("Probe", probe)).await);

    let requests: Vec<_> = (0..200)
        .map(|n| {
            let booted = booted.clone();
            tokio::spawn(async move {
                let (_, body) = get(&booted, &format!("/who/user{n}")).await;
                assert_eq!(body, format!("user{n}"));
            })
        })
        .collect();
    for request in requests {
        request.await.unwrap();
    }
}

#[tokio::test]
async fn a_panicking_handler_is_a_generic_500() {
    let booted = boot_with(Config::default(), |e| e.module("Probe", probe)).await;

    let (status, body) = get(&booted, "/panic").await;

    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert!(!body.contains("boom"));
}

#[tokio::test]
async fn the_server_answers_limits_bodies_times_out_and_shuts_down() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let booted = boot_with(Config::default(), |e| e.module("Probe", probe)).await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let options = ServerOptions {
        max_body_bytes: 16,
        request_timeout: Duration::from_millis(200),
        ..ServerOptions::default()
    };
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let server = tokio::spawn(lynx::serve(booted.http.clone(), listener, options, async {
        let _ = stopped.await;
    }));

    let send = |request: String| async move {
        let mut stream = tokio::net::TcpStream::connect(address).await.unwrap();
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut reply = String::new();
        stream.read_to_string(&mut reply).await.unwrap();
        reply
    };
    let get = |path: &str| format!("GET {path} HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n");

    assert!(send(get("/health")).await.starts_with("HTTP/1.1 200"));
    assert!(send(get("/who/a%20b")).await.ends_with("a b"));
    assert!(send(get("/slow")).await.starts_with("HTTP/1.1 503"));
    let big = "POST /health HTTP/1.1\r\nHost: x\r\nConnection: close\r\nContent-Length: 17\r\n\r\n12345678901234567";
    assert!(send(big.to_owned()).await.starts_with("HTTP/1.1 413"));

    stop.send(()).unwrap();
    server.await.unwrap().unwrap();
}

// Offers `money` and `badge` to every template, with a service behind `money`.
fn helpers(m: &mut ModuleContext) {
    m.embedded(lynx::Embedded {
        templates: vec![(
            "page",
            "{{ 1250|money }} {{ badge(\"<new>\") }} {{ \"<i>\"|money_raw }}",
        )],
        ..Default::default()
    });
    m.templates(|t| {
        t.filter_with("money", |services: &lynx::Services| {
            let config = services.get::<Config>()?;
            let sign = config.str("helpers.sign").unwrap_or("?").to_owned();
            Ok(move |call: lynx::HelperCall| {
                let cents = call.arg(0)?.as_i64().unwrap_or(0);
                Ok(serde_json::json!(format!("{sign}{}.{:02}", cents / 100, cents % 100)))
            })
        });
        t.function("badge", |call| {
            let text = call
                .arg(0)?
                .as_str()
                .unwrap_or_default()
                .replace('<', "&lt;")
                .replace('>', "&gt;");
            Ok(serde_json::json!(format!("<span>{text}</span>")))
        })
        .safe();
        t.filter("money_raw", |call| Ok(call.arg(0)?.clone()));
    });
    m.routes(|r| {
        r.get("/helpers", |request: Request, views: Arc<lynx::Views>| async move {
            Ok(Response::html(views.render(&request.ctx, "@Helpers/page", ()).await?))
        });
    });
}

#[tokio::test]
async fn a_modules_template_helpers_reach_every_template() {
    let mut config = Config::default();
    config.set("helpers.sign", "€");
    let booted = boot_with(config, |engine| engine.module("Helpers", helpers)).await;

    let (status, page) = get(&booted, "/helpers").await;

    assert_eq!(status, StatusCode::OK, "{page}");
    assert_eq!(page, "€12.50 <span>&lt;new&gt;</span> &lt;i&gt;");

    let taken = app::install(Engine::new(Config::default(), templates())).module("Taken", |m| {
        m.templates(|t| {
            t.function("url", |_| Ok(serde_json::Value::Null));
        });
    });
    let error = taken.boot().err().expect("url is the engine's").to_string();
    assert!(error.contains("template function \"url\" (module Taken)"), "{error}");
}
