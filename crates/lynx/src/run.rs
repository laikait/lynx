//! The application entry point: built-in commands plus the modules' own.

use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use lynx_asset::Assets;
use lynx_auth::Authorizer;
use lynx_console::{Commands, Input};
use lynx_core::{Config, Error, RequestContext, Result, Services};
use lynx_database::{Connections, Database};
use lynx_http::{HttpApp, ServerOptions};
use lynx_mail::{Mail, Mailer};
use lynx_migration::{Migrator, seed};
use lynx_module::{Booted, Engine};
use lynx_security::{Csrf, generate_key};
use lynx_session::Sessions;

use crate::make;

const ENGINE: &str = "Engine";

/// Loads `config/`, boots the modules `install` adds, and runs one command.
/// `LYNX_DATABASE_URL` overrides the default connection, `APP_ENV` overrides
/// `app.env`, `APP_URL` `app.url`, `APP_KEY` overrides `security.key`, `APP_PREVIOUS_KEYS` (comma separated)
/// `security.previous_keys`, and `MAIL_PASSWORD` `mail.smtp.password`.
pub fn run(base: impl AsRef<Path>, install: impl FnOnce(Engine) -> Engine) -> ExitCode {
    let _ = tracing_subscriber::fmt().with_writer(std::io::stderr).try_init();
    let base = base.as_ref().to_owned();
    let args: Vec<String> = std::env::args().skip(1).collect();

    let runtime = match tokio::runtime::Runtime::new() {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("could not start the async runtime: {error}");
            return ExitCode::FAILURE;
        }
    };
    let status = runtime.block_on(async {
        match start(&base, install) {
            Ok((commands, services)) => commands.dispatch(&args, services).await,
            Err(error) => {
                eprintln!("{error}");
                lynx_console::FAILURE
            }
        }
    });
    ExitCode::from(u8::try_from(status).unwrap_or(1))
}

fn start(base: &Path, install: impl FnOnce(Engine) -> Engine) -> Result<(Commands, Services)> {
    let mut config = Config::load(&base.join("config"))?;
    if let Ok(url) = std::env::var("LYNX_DATABASE_URL") {
        let name = config.str("database.default").unwrap_or("default").to_owned();
        config.set(&format!("database.connections.{name}.url"), url);
    }
    if let Ok(env) = std::env::var("APP_ENV") {
        config.set("app.env", env);
    }
    if let Ok(url) = std::env::var("APP_URL") {
        config.set("app.url", url);
    }
    if let Ok(key) = std::env::var("APP_KEY") {
        config.set("security.key", key);
    }
    if let Ok(keys) = std::env::var("APP_PREVIOUS_KEYS") {
        let keys: Vec<&str> = keys.split(',').map(str::trim).filter(|k| !k.is_empty()).collect();
        config.set("security.previous_keys", keys);
    }
    if let Ok(password) = std::env::var("MAIL_PASSWORD") {
        config.set("mail.smtp.password", password);
    }
    let engine = Engine::new(config, base.join("templates")).public(base.join("public/assets"));
    let booted = install(engine).boot()?;
    let services = booted.services.clone();
    let commands = with_builtins(booted, base)?;
    commands.check(&services)?;
    Ok((commands, services))
}

fn database(input: &Input, connections: &Connections) -> Result<Database> {
    connections.get(input.value("connection"))
}

// Destructive commands need --force unless `app.env` says this is not production.
fn guard(input: &Input, config: &Config) -> Result<()> {
    if production(config) && !input.flag("force") {
        return Err(Error::internal("this is production: add --force"));
    }
    Ok(())
}

// Unless it is said to be something else.
fn production(config: &Config) -> bool {
    config.str("app.env").unwrap_or("production") == "production"
}

// Unsigned CSRF tokens are for development.
fn require_signing(config: &Config, csrf: &Csrf) -> Result<()> {
    if !csrf.enabled() || csrf.is_signed() {
        return Ok(());
    }
    if production(config) {
        return Err(Error::internal(
            "no application key: set APP_KEY to the output of security:key, or APP_ENV=development",
        ));
    }
    tracing::warn!("no application key: CSRF tokens are not signed (see security:key)");
    Ok(())
}

fn with_builtins(booted: Booted, base: &Path) -> Result<Commands> {
    let Booted {
        http,
        mut commands,
        migrations,
        seeders,
        modules,
        services,
        ..
    } = booted;

    let app: Arc<HttpApp> = http.clone();
    commands
        .add(
            "serve",
            ENGINE,
            move |input: Input, config: Arc<Config>, csrf: Arc<Csrf>| {
                let app = app.clone();
                async move {
                    require_signing(&config, &csrf)?;
                    listen(app, input, config).await
                }
            },
        )?
        .describe("Serve HTTP until interrupted.")
        .option("address", Some('a'), Some("127.0.0.1:8080"));

    let all = migrations.clone();
    commands
        .add("migrate", ENGINE, move |input: Input, db: Arc<Connections>| {
            let all = all.clone();
            async move {
                let migrator = Migrator::new(database(&input, &db)?, &all);
                if input.flag("pretend") {
                    for (id, statements) in migrator.pretend().await? {
                        println!("{id}");
                        statements.iter().for_each(|s| println!("  {s};"));
                    }
                    return Ok(());
                }
                let applied = migrator.migrate().await?;
                applied.iter().for_each(|id| println!("migrated {id}"));
                println!("{} migration(s) run", applied.len());
                Ok(())
            }
        })?
        .describe("Run pending migrations.")
        .option("connection", None, None)
        .flag("pretend", None);

    let all = migrations.clone();
    commands
        .add("migrate:status", ENGINE, move |input: Input, db: Arc<Connections>| {
            let all = all.clone();
            async move {
                for status in Migrator::new(database(&input, &db)?, &all).status().await? {
                    match status.batch {
                        Some(batch) => println!("batch {batch:<3} {}", status.id),
                        None => println!("pending   {}", status.id),
                    }
                }
                Ok(())
            }
        })?
        .describe("Show which migrations have run.")
        .option("connection", None, None);

    commands
        .add(
            "migrate:rollback",
            ENGINE,
            move |input: Input, db: Arc<Connections>, config: Arc<Config>| {
                let all = migrations.clone();
                async move {
                    guard(&input, &config)?;
                    let batches = input.required("batches")?.parse().ok().filter(|n| *n > 0);
                    let batches = batches.ok_or_else(|| Error::internal("--batches must be 1 or more"))?;
                    for id in Migrator::new(database(&input, &db)?, &all).rollback(batches).await? {
                        println!("rolled back {id}");
                    }
                    Ok(())
                }
            },
        )?
        .describe("Undo the last batch of migrations.")
        .option("connection", None, None)
        .option("batches", None, Some("1"))
        .flag("force", None);

    commands
        .add(
            "db:seed",
            ENGINE,
            move |input: Input, db: Arc<Connections>, config: Arc<Config>| {
                let seeders = seeders.clone();
                async move {
                    guard(&input, &config)?;
                    for id in seed(&database(&input, &db)?, &seeders, input.value("module")).await? {
                        println!("seeded {id}");
                    }
                    Ok(())
                }
            },
        )?
        .describe("Run every module's seeders.")
        .option("connection", None, None)
        .option("module", None, None)
        .flag("force", None);

    commands
        .add("session:gc", ENGINE, |_: Input, sessions: Arc<Sessions>| async move {
            println!("{} session(s) deleted", sessions.sweep().await?);
            Ok(())
        })?
        .describe("Delete expired sessions.");

    // Prints and does not write: replacing a live key by accident ends every token it signed.
    commands
        .add("security:key", ENGINE, |_: Input| async {
            println!("{}", generate_key()?);
            Ok(())
        })?
        .describe("Print a new application key.");

    let listed = http.clone();
    commands
        .add("route:list", ENGINE, move |_: Input| {
            let http = listed.clone();
            async move {
                for route in http.router().routes() {
                    let name = route.name.as_deref().unwrap_or("-");
                    let access = match (route.can.is_empty(), route.auth) {
                        (false, _) => route.can.join("+"),
                        (true, true) => "login".to_owned(),
                        (true, false) => "public".to_owned(),
                    };
                    let exempt = if route.csrf { "" } else { "  (no CSRF check)" };
                    let limited = match &route.rate_limit {
                        Some(Ok(limit)) => format!("  ({} per {}s)", limit.attempts, limit.window.as_secs()),
                        _ => String::new(),
                    };
                    println!(
                        "{:<7} {:<24} {:<14} {access:<7} {name}{exempt}{limited}",
                        route.method, route.path, route.module
                    );
                }
                Ok(())
            }
        })?
        .describe("List routes.");

    commands
        .add("asset:list", ENGINE, |_: Input, assets: Arc<Assets>| async move {
            assets.list().iter().for_each(|path| println!("{path}"));
            Ok(())
        })?
        .describe("List published files.");

    commands
        .add("mail:test", ENGINE, |input: Input, mailer: Arc<Mailer>| async move {
            let to = input.required("to")?;
            let mail = Mail::new()
                .to(to)
                .subject("Test mail")
                .text("Mail from this application arrives.");
            println!("transport: {}", mailer.describe());
            match mailer.send(&RequestContext::new(), mail).await? {
                Some(id) => println!("accepted {id}"),
                None => println!("a mail.message filter stopped it"),
            }
            Ok(())
        })?
        .describe("Send a short mail, to check the mail settings.")
        .argument("to", true);

    let authorizer = services.get::<Authorizer>()?;
    commands
        .add("auth:access", ENGINE, move |_: Input| {
            let authorizer = authorizer.clone();
            async move {
                println!("Capabilities");
                for (name, permission) in authorizer.permissions() {
                    println!("  {name:<24} {:<14} {}", permission.module, permission.description);
                }
                println!("Roles");
                for (name, role) in authorizer.roles() {
                    let mut grants = role.grants.join(", ");
                    if !role.inherits.is_empty() {
                        grants.push_str(&format!("  (inherits {})", role.inherits.join(", ")));
                    }
                    println!("  {name:<24} {:<14} {grants}", role.module);
                }
                Ok(())
            }
        })?
        .describe("List capabilities and roles.");

    let taken = Arc::new(make::Taken {
        modules: modules.iter().map(|m| m.id.to_string()).collect(),
        routes: http
            .router()
            .routes()
            .iter()
            .map(|r| (r.path.clone(), r.name.clone()))
            .collect(),
    });
    let base: PathBuf = base.to_owned();
    commands
        .add("module:make", ENGINE, move |input: Input| {
            let (base, taken) = (base.clone(), taken.clone());
            async move {
                for line in make::module(&base, input.required("name")?, &taken)? {
                    println!("{line}");
                }
                Ok(())
            }
        })?
        .describe("Create a module and add it to the app.")
        .argument("name", true);

    commands
        .add("module:list", ENGINE, move |_: Input| {
            let modules = modules.clone();
            async move {
                for module in modules {
                    let state = if module.enabled {
                        module.version.as_str()
                    } else {
                        "disabled"
                    };
                    println!("{:<20} {state}", module.id);
                }
                Ok(())
            }
        })?
        .describe("List modules in registration order.");

    Ok(commands)
}

async fn listen(app: Arc<HttpApp>, input: Input, config: Arc<Config>) -> Result<()> {
    let defaults = ServerOptions::default();
    let options = ServerOptions {
        max_body_bytes: config.u64("http.max_body_bytes", defaults.max_body_bytes as u64) as usize,
        max_buffered_bytes: config.u64("http.max_buffered_bytes", defaults.max_buffered_bytes as u64) as usize,
        max_connections: config
            .u64("http.max_connections", defaults.max_connections as u64)
            .max(1) as usize,
        request_timeout: Duration::from_secs(config.u64("http.request_timeout", 30)),
        write_timeout: Duration::from_secs(config.u64("http.write_timeout", 30)),
        min_write_rate: config.u64("http.min_write_rate", defaults.min_write_rate),
        ..defaults
    };
    let address = input.required("address")?;
    let listener = tokio::net::TcpListener::bind(address)
        .await
        .map_err(|e| Error::internal(format!("cannot listen on {address}: {e}")))?;
    // Before saying so: a stop sent as soon as the line appears must be seen.
    let stop = stop_requested();
    println!(
        "listening on http://{}",
        listener.local_addr().map_err(Error::internal)?
    );
    lynx_http::serve(app, listener, options, stop)
        .await
        .map_err(Error::internal)
}

// Resolves on SIGINT (Ctrl-C) or SIGTERM, which service managers and containers send.
// The handlers are installed by the call, not by the first poll. A signal that cannot
// be handled is left alone and kills.
#[cfg(unix)]
fn stop_requested() -> impl Future<Output = ()> + Send {
    use tokio::signal::unix::{SignalKind, signal};

    let wait = |kind: SignalKind| {
        let installed = signal(kind);
        async move {
            match installed {
                Ok(mut signals) => {
                    signals.recv().await;
                }
                Err(_) => std::future::pending().await,
            }
        }
    };
    let interrupt = wait(SignalKind::interrupt());
    let terminate = wait(SignalKind::terminate());
    async move {
        tokio::select! {
            () = interrupt => {}
            () = terminate => {}
        }
    }
}

#[cfg(not(unix))]
async fn stop_requested() {
    // If Ctrl-C cannot be handled, serve until killed.
    if tokio::signal::ctrl_c().await.is_err() {
        std::future::pending::<()>().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_development_serves_without_a_key() {
        let check = |env: Option<&str>, key: Option<String>| {
            let mut config = Config::default();
            if let Some(env) = env {
                config.set("app.env", env);
            }
            if let Some(key) = key {
                config.set("security.key", key);
            }
            require_signing(&config, &Csrf::from_config(&config).unwrap()).is_ok()
        };

        assert!(!check(None, None));
        assert!(!check(Some("production"), None));
        assert!(check(Some("development"), None));
        assert!(check(None, Some(generate_key().unwrap())));
    }

    // Signals the test process itself: without the handler it would die here.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_stop_signal_ends_serving() {
        for name in ["TERM", "INT"] {
            let stop = stop_requested();
            let sent = std::process::Command::new("kill")
                .args(["-s", name, &std::process::id().to_string()])
                .status()
                .unwrap();
            assert!(sent.success());
            tokio::time::timeout(Duration::from_secs(10), stop)
                .await
                .unwrap_or_else(|_| panic!("SIG{name} was not seen"));
        }
    }
}
