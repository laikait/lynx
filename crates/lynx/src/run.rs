//! The application entry point: built-in commands plus the modules' own.

use std::path::Path;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use lynx_console::{Commands, Input};
use lynx_core::{Config, Error, Result, Services};
use lynx_database::{Connections, Database};
use lynx_http::{HttpApp, ServerOptions};
use lynx_migration::{Migrator, seed};
use lynx_module::{Booted, Engine};

const ENGINE: &str = "Engine";

/// Loads `config/`, boots the modules `install` adds, and runs one command.
/// `LYNX_DATABASE_URL` overrides the default connection.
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
    let booted = install(Engine::new(config, base.join("templates"))).boot()?;
    let services = booted.services.clone();
    Ok((with_builtins(booted)?, services))
}

fn database(input: &Input) -> Result<Database> {
    input.services.get::<Connections>()?.get(input.value("connection"))
}

// Destructive commands need --force unless `app.env` says this is not production.
fn guard(input: &Input) -> Result<()> {
    let config = input.services.get::<Config>()?;
    if config.str("app.env").unwrap_or("production") == "production" && !input.flag("force") {
        return Err(Error::internal("this is production: add --force"));
    }
    Ok(())
}

fn with_builtins(booted: Booted) -> Result<Commands> {
    let Booted {
        http,
        mut commands,
        migrations,
        seeders,
        modules,
        ..
    } = booted;

    let app: Arc<HttpApp> = http.clone();
    commands
        .add("serve", ENGINE, move |input| listen(app.clone(), input))?
        .describe("Serve HTTP until interrupted.")
        .option("address", Some('a'), Some("127.0.0.1:8080"));

    let all = migrations.clone();
    commands
        .add("migrate", ENGINE, move |input| {
            let all = all.clone();
            async move {
                let migrator = Migrator::new(database(&input)?, &all);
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
        .add("migrate:status", ENGINE, move |input| {
            let all = all.clone();
            async move {
                for status in Migrator::new(database(&input)?, &all).status().await? {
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
        .add("migrate:rollback", ENGINE, move |input| {
            let all = migrations.clone();
            async move {
                guard(&input)?;
                let batches = input.required("batches")?.parse().ok().filter(|n| *n > 0);
                let batches = batches.ok_or_else(|| Error::internal("--batches must be 1 or more"))?;
                for id in Migrator::new(database(&input)?, &all).rollback(batches).await? {
                    println!("rolled back {id}");
                }
                Ok(())
            }
        })?
        .describe("Undo the last batch of migrations.")
        .option("connection", None, None)
        .option("batches", None, Some("1"))
        .flag("force", None);

    commands
        .add("db:seed", ENGINE, move |input| {
            let seeders = seeders.clone();
            async move {
                guard(&input)?;
                for id in seed(&database(&input)?, &seeders, input.value("module")).await? {
                    println!("seeded {id}");
                }
                Ok(())
            }
        })?
        .describe("Run every module's seeders.")
        .option("connection", None, None)
        .option("module", None, None)
        .flag("force", None);

    commands
        .add("route:list", ENGINE, move |_| {
            let http = http.clone();
            async move {
                for route in http.router().routes() {
                    let name = route.name.as_deref().unwrap_or("-");
                    println!("{:<7} {:<24} {:<14} {name}", route.method, route.path, route.module);
                }
                Ok(())
            }
        })?
        .describe("List routes.");

    commands
        .add("module:list", ENGINE, move |_| {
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

async fn listen(app: Arc<HttpApp>, input: Input) -> Result<()> {
    let config = input.services.get::<Config>()?;
    let defaults = ServerOptions::default();
    let options = ServerOptions {
        max_body_bytes: config.u64("http.max_body_bytes", defaults.max_body_bytes as u64) as usize,
        max_connections: config
            .u64("http.max_connections", defaults.max_connections as u64)
            .max(1) as usize,
        request_timeout: Duration::from_secs(config.u64("http.request_timeout", 30)),
        ..defaults
    };
    let address = input.required("address")?;
    let listener = tokio::net::TcpListener::bind(address)
        .await
        .map_err(|e| Error::internal(format!("cannot listen on {address}: {e}")))?;
    println!(
        "listening on http://{}",
        listener.local_addr().map_err(Error::internal)?
    );
    let interrupted = async {
        // If the signal cannot be installed, serve until killed.
        if tokio::signal::ctrl_c().await.is_err() {
            std::future::pending::<()>().await;
        }
    };
    lynx_http::serve(app, listener, options, interrupted)
        .await
        .map_err(Error::internal)
}
