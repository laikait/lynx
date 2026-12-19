//! The application entry point: built-in commands plus the modules' own.

use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use lynx_asset::Assets;
use lynx_auth::Authorizer;
use lynx_cache::Cache;
use lynx_console::{Commands, Input};
use lynx_core::{Config, Error, RequestContext, Result, Services};
use lynx_database::{Connections, Database};
use lynx_feature::{Features, Flag};
use lynx_http::{HttpApp, ServerOptions};
use lynx_i18n::Translator;
use lynx_idempotency::Keys as IdempotencyKeys;
use lynx_log::{LogSettings, Logs, Record};
use lynx_mail::{Mail, Mailer};
use lynx_migration::{Migrator, seed, seed_pretend};
use lynx_module::{Booted, Engine};
use lynx_queue::{Queue, WorkOptions};
use lynx_schedule::{CommandRan, CommandRunner, ScheduleOutcome, ScheduleRun, Scheduler};
use lynx_security::{Csrf, Maintenance, generate_key};
use lynx_session::Sessions;

use crate::make;

const ENGINE: &str = "Engine";

/// Loads `config/`, boots the modules `install` adds, and runs one command.
/// `LYNX_DATABASE_URL` overrides the default connection, `APP_ENV` overrides
/// `app.env`, `APP_URL` `app.url`, `APP_BASE_PATH` `app.base_path`, `APP_KEY` overrides `security.key`, `APP_PREVIOUS_KEYS` (comma separated)
/// `security.previous_keys`, `MAIL_PASSWORD` `mail.smtp.password`, `QUEUE_STORE`
/// `queue.store`, `CACHE_STORE` `cache.store` and `SLOW_QUERY_MS` `database.slow_query_ms`.
pub fn run(base: impl AsRef<Path>, install: impl FnOnce(Engine) -> Engine) -> ExitCode {
    // Until the settings are read, errors go to standard error as text.
    let logs = Logs::install();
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
        let status = match start(&base, install, &logs) {
            Ok((commands, services)) => commands.dispatch(&args, services).await,
            Err(error) => {
                eprintln!("{error}");
                lynx_console::FAILURE
            }
        };
        // What the database writer still holds is written before the process ends.
        logs.shutdown().await;
        status
    });
    ExitCode::from(u8::try_from(status).unwrap_or(1))
}

fn start(base: &Path, install: impl FnOnce(Engine) -> Engine, logs: &Logs) -> Result<(Arc<Commands>, Services)> {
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
    if let Ok(path) = std::env::var("APP_BASE_PATH") {
        config.set("app.base_path", path);
    }
    if let Ok(key) = std::env::var("APP_KEY") {
        config.set("security.key", key);
    }
    if let Ok(keys) = std::env::var("APP_PREVIOUS_KEYS") {
        let keys: Vec<&str> = keys.split(',').map(str::trim).filter(|k| !k.is_empty()).collect();
        config.set("security.previous_keys", keys);
    }
    if let Ok(header) = std::env::var("LOCALIZATION_COUNTRY_HEADER") {
        config.set("localization.country_header", header);
    }
    if let Ok(password) = std::env::var("MAIL_PASSWORD") {
        config.set("mail.smtp.password", password);
    }
    if let Ok(store) = std::env::var("QUEUE_STORE") {
        config.set("queue.store", store);
    }
    if let Ok(store) = std::env::var("CACHE_STORE") {
        config.set("cache.store", store);
    }
    if let Ok(level) = std::env::var("LOG_LEVEL") {
        config.set("logging.level", level);
    }
    if let Ok(ms) = std::env::var("SLOW_QUERY_MS") {
        match ms.trim().parse::<u64>() {
            Ok(ms) => config.set("database.slow_query_ms", ms),
            Err(_) => return Err(Error::boot("SLOW_QUERY_MS is a whole number of milliseconds")),
        }
    }
    logs.configure(&LogSettings::from_config(&config, Some(&base.join("storage")))?);
    let engine = Engine::new(config, base.join("templates"))
        .public(base.join("public/assets"))
        .runtime(base.join("system/runtime"))
        .storage(base.join("storage"))
        .lang(base.join("lang"))
        .root(base);
    let booted = install(engine).boot()?;
    let services = booted.services.clone();
    logs.attach_database(services.get::<Connections>()?)?;
    let mut commands = with_builtins(booted, base, logs)?;
    schedule_commands(&mut commands)?;
    commands.check(&services)?;
    // A task naming a command that is not there stops every command, `serve`
    // among them: otherwise it would only be noticed when it was due.
    for task in services.get::<Scheduler>()?.tasks() {
        if let Some(line) = &task.command {
            commands
                .accepts(line)
                .map_err(|e| Error::boot(format!("schedule \"{}\" (module {}): {e}", task.id, task.module)))?;
        }
    }
    Ok((Arc::new(commands), services))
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

fn with_builtins(booted: Booted, base: &Path, logs: &Logs) -> Result<Commands> {
    let Booted {
        http,
        mut commands,
        migrations,
        seeders,
        modules,
        services,
        activation,
        ..
    } = booted;

    let app: Arc<HttpApp> = http.clone();
    commands
        .add(
            "serve",
            ENGINE,
            move |input: Input, config: Arc<Config>, csrf: Arc<Csrf>, maintenance: Arc<Maintenance>| {
                let app = app.clone();
                async move {
                    require_signing(&config, &csrf)?;
                    if maintenance.is_down() {
                        eprintln!("maintenance mode is on: every request gets a 503. `up` ends it.");
                    }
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
                    let database = database(&input, &db)?;
                    // Nothing is kept, so it needs no --force in production.
                    if input.flag("pretend") {
                        let sent = seed_pretend(&database, &seeders, input.value("module")).await?;
                        for (id, statements) in &sent {
                            println!("{id}");
                            for statement in statements {
                                match statement.bindings.as_slice() {
                                    [] => println!("  {};", statement.sql),
                                    values => println!("  {};  -- {values:?}", statement.sql),
                                }
                            }
                        }
                        println!("{} seeder(s) ran and were rolled back. Nothing was kept.", sent.len());
                        return Ok(());
                    }
                    guard(&input, &config)?;
                    for id in seed(&database, &seeders, input.value("module")).await? {
                        println!("seeded {id}");
                    }
                    Ok(())
                }
            },
        )?
        .describe("Run every module's seeders.")
        .option("connection", None, None)
        .option("module", None, None)
        .about("Only this module's seeders")
        .flag("pretend", None)
        .about("Run them in a transaction that is rolled back, and print what they sent")
        .flag("force", None);

    commands
        .add("session:gc", ENGINE, |_: Input, sessions: Arc<Sessions>| async move {
            println!("{} session(s) deleted", sessions.sweep().await?);
            Ok(())
        })?
        .describe("Delete expired sessions.");

    commands
        .add("cache:status", ENGINE, |_: Input, cache: Arc<Cache>| async move {
            println!("{}", cache.describe());
            Ok(())
        })?
        .describe("Say where the cache is kept.");
    commands
        .add("cache:clear", ENGINE, |_: Input, cache: Arc<Cache>| async move {
            cache.clear().await?;
            println!("cache emptied");
            Ok(())
        })?
        .describe("Delete everything in the cache.");
    commands
        .add("cache:prune", ENGINE, |_: Input, cache: Arc<Cache>| async move {
            println!("{} expired entr(ies) deleted", cache.store().prune().await?);
            Ok(())
        })?
        .describe("Delete expired entries from the cache.");

    let status_logs = logs.clone();
    commands
        .add("log:status", ENGINE, move |input: Input| {
            let logs = status_logs.clone();
            async move {
                let before = logs.status();
                println!("level   {} and above", before.level.as_str().to_ascii_lowercase());
                for (writer, working) in &before.writers {
                    println!("writer  {writer}{}", if *working { "" } else { "  STOPPED" });
                }
                if input.flag("write") {
                    // Through the real writers, at a level they all take.
                    logs.record(
                        Record::new(before.level, "app", "log:status test record").field("written_by", "console"),
                    );
                    logs.flush().await;
                }
                let after = logs.status();
                if input.flag("write") {
                    let reached = after.written > before.written;
                    println!(
                        "test    {}",
                        if reached {
                            "written"
                        } else {
                            "NOT WRITTEN: no writer took it"
                        }
                    );
                }
                for failure in &after.failures {
                    println!("failure {failure}");
                }
                let healthy = after.failures.is_empty() && after.writers.iter().all(|(_, working)| *working);
                match healthy && (!input.flag("write") || after.written > before.written) {
                    true => Ok(()),
                    false => Err(Error::internal("logging is not working as it should")),
                }
            }
        })?
        .flag("write", None)
        .describe("Say where logs go, and with --write send a record through to prove it.");
    let prune_logs = logs.clone();
    commands
        .add("log:prune", ENGINE, move |_: Input| {
            let logs = prune_logs.clone();
            async move {
                let (files, rows) = logs.prune().await?;
                println!("{files} log file(s) and {rows} log row(s) deleted");
                Ok(())
            }
        })?
        .describe("Delete log files and rows older than logging.*.retention_days.");

    commands
        .add(
            "idempotency:prune",
            ENGINE,
            |_: Input, keys: Arc<IdempotencyKeys>| async move {
                println!("{} expired idempotency key(s) deleted", keys.prune().await?);
                Ok(())
            },
        )?
        .describe("Delete the Idempotency-Key records older than idempotency.ttl_hours.");

    commands
        .add(
            "workflow:prune",
            ENGINE,
            |_: Input,
             inbox: Arc<lynx_workflow::Inbox>,
             audit: Arc<lynx_workflow::Audit>,
             imports: Arc<lynx_workflow::Imports>,
             connections: Arc<Connections>,
             config: Arc<Config>| async move {
                let retention = lynx_workflow::Retention::from_config(&config);
                let (mut inboxed, mut audited, mut imported) = (0, 0, 0);
                if retention.inbox > 0 {
                    inboxed = inbox.prune(retention.inbox).await?;
                }
                if retention.audit > 0 {
                    audited = audit.prune(&connections, retention.audit).await?;
                }
                if retention.imports > 0 {
                    imported = imports.prune(retention.imports).await?;
                }
                println!(
                    "{inboxed} webhook delivery record(s), {audited} audit entr(ies) and {imported} import(s) deleted"
                );
                Ok(())
            },
        )?
        .describe("Delete webhook inbox, audit and import records older than workflow.*_days.");

    commands
        .add(
            "openapi:export",
            ENGINE,
            |input: Input, description: Arc<lynx_module::ApiDescription>| async move {
                match input.value("file") {
                    Some(file) => {
                        std::fs::write(file, format!("{}\n", description.json())).map_err(Error::internal)?;
                        println!("the API description is written to {file}");
                    }
                    None => println!("{}", description.json()),
                }
                Ok(())
            },
        )?
        .option("file", None, None)
        .describe("Print the OpenAPI description of the routes that have an operation, or write it to --file.");

    commands
        .add(
            "mcp:stdio",
            ENGINE,
            |input: Input, server: Arc<lynx_mcp::Server>, auth: Arc<lynx_auth::Auth>| async move {
                let settings = server.settings();
                if !settings.enabled || !settings.stdio {
                    return Err(Error::internal("MCP over STDIO is off: see mcp.enabled and mcp.stdio"));
                }
                let identity = match input.value("user") {
                    Some(login) => auth.find(login).await?.ok_or_else(|| {
                        Error::internal(format!("--user {login}: no active account with this login or id"))
                    })?,
                    None => auth.guest(),
                };
                // Everything else this process says goes to standard error.
                let session = lynx_mcp::Session::new(identity, "stdio");
                let input = tokio::io::BufReader::new(tokio::io::stdin());
                lynx_mcp::serve_stdio(&server, &session, input, tokio::io::stdout()).await
            },
        )?
        .option("user", None, None)
        .describe("Serve one MCP client over standard input and output, as --user (a login or an id) or a guest.");

    commands
        .add(
            "mcp:list",
            ENGINE,
            |_: Input, server: Arc<lynx_mcp::Server>| async move {
                let listed = server.list();
                if listed.is_empty() {
                    println!("No module offers an MCP tool, resource or prompt.");
                }
                for line in listed {
                    println!(
                        "{:<9} {:<32} {:<16} {}",
                        line.kind,
                        line.name,
                        line.module,
                        line.permission.as_deref().unwrap_or("-")
                    );
                }
                Ok(())
            },
        )?
        .describe("List the MCP tools, resources and prompts, their module and the permission each needs.");

    commands
        .add(
            "down",
            ENGINE,
            |input: Input, maintenance: Arc<Maintenance>| async move {
                let retry = number(&input, "retry")?;
                let allow: Vec<String> = input
                    .value("allow")
                    .unwrap_or_default()
                    .split(',')
                    .map(str::trim)
                    .filter(|entry| !entry.is_empty())
                    .map(str::to_owned)
                    .collect();
                let down = maintenance.down(
                    retry,
                    input.value("message").unwrap_or_default(),
                    &allow,
                    input.value("secret"),
                )?;
                println!("The application is down for maintenance: the web gets 503.");
                println!("  Retry-After  {} seconds", down.retry);
                println!(
                    "  Allowed      {}",
                    if down.allow.is_empty() {
                        "nobody".to_owned()
                    } else {
                        down.allow.join(", ")
                    }
                );
                println!("  Bypass link  {}", down.bypass.as_deref().unwrap_or("none"));
                println!("The console, queue workers and the scheduler keep running. Bring it back with: up");
                println!("A running server notices within a second. Each machine needs its own `down`.");
                Ok(())
            },
        )?
        .describe("Answer every web request with 503 until `up`.")
        .option("retry", None, Some("60"))
        .option("message", None, None)
        .option("allow", None, None)
        .option("secret", None, None);
    commands
        .add("up", ENGINE, |_: Input, maintenance: Arc<Maintenance>| async move {
            match maintenance.up()? {
                true => println!("The application is up."),
                false => println!("The application was not down."),
            }
            Ok(())
        })?
        .describe("End maintenance mode.");

    commands
        .add("feature:list", ENGINE, |_: Input, features: Arc<Features>| async move {
            let flags = features.flags();
            if flags.is_empty() {
                println!("No feature flags: add them to config/features.toml.");
            }
            for name in flags.names() {
                let rule = match flags.get(name) {
                    Some(Flag::On) => "on".to_owned(),
                    Some(Flag::Rules {
                        accounts,
                        roles,
                        percent,
                    }) => format!(
                        "{} accounts, roles [{}], {percent}% of signed-in users",
                        accounts.len(),
                        roles.join(", ")
                    ),
                    _ => "off".to_owned(),
                };
                println!("{name:<28} {rule}");
            }
            Ok(())
        })?
        .describe("Show the feature flags and who each is on for.");
    commands
        .add(
            "lang:list",
            ENGINE,
            |_: Input, translator: Arc<Translator>| async move {
                println!("The default language is {}.", translator.default_locale());
                let languages = translator.available();
                if languages.is_empty() {
                    println!("There are no translation files: put one at lang/en.toml.");
                }
                for locale in languages {
                    println!("{locale:<12} {} messages", translator.count(locale));
                }
                Ok(())
            },
        )?
        .describe("Show the languages there are translation files for.");
    commands
        .add(
            "lang:check",
            ENGINE,
            |_: Input, translator: Arc<Translator>| async move {
                let mut problems = 0;
                for found in translator.compare() {
                    let lists = [
                        ("has no", &found.missing),
                        ("has, and the default does not,", &found.extra),
                        ("writes other :placeholders in", &found.placeholders),
                    ];
                    for (what, keys) in lists {
                        for key in keys {
                            println!("{} {what} {key}", found.locale);
                            problems += 1;
                        }
                    }
                }
                match problems {
                    0 => {
                        println!("Every language has the messages of {}.", translator.default_locale());
                        Ok(())
                    }
                    n => Err(Error::internal(format!("{n} differences between the languages"))),
                }
            },
        )?
        .describe("Say which messages a language lacks that the default has, and the reverse.");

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
                    let signed = if route.signed { "  (signed link)" } else { "" };
                    let once = if route.idempotent { "  (idempotent)" } else { "" };
                    let flagged = route
                        .feature
                        .as_deref()
                        .map(|f| format!("  (feature {f})"))
                        .unwrap_or_default();
                    let limited = match &route.rate_limit {
                        Some(Ok(limit)) => format!("  ({} per {}s)", limit.attempts, limit.window.as_secs()),
                        _ => String::new(),
                    };
                    let sized = route
                        .max_body
                        .map(|bytes| format!("  (body up to {})", crate::security_check::size(bytes as u64)))
                        .unwrap_or_default();
                    println!(
                        "{:<7} {:<24} {:<14} {access:<7} {name}{exempt}{signed}{once}{flagged}{limited}{sized}",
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

    queue_commands(&mut commands)?;
    webhook_commands(&mut commands)?;
    storage_commands(&mut commands)?;
    crate::system_commands::commands(&mut commands)?;
    crate::update_commands::commands(&mut commands)?;
    crate::deploy_commands::commands(&mut commands)?;
    crate::security_check::command(&mut commands, http.clone(), &base.join("public/assets"))?;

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

    let listed = activation.clone();
    commands
        .add("module:list", ENGINE, move |_: Input| {
            let (modules, activation) = (modules.clone(), listed.clone());
            async move {
                for module in modules {
                    let mut state = match module.enabled {
                        true => module.version.clone(),
                        false => "disabled".to_owned(),
                    };
                    if module.opt_in {
                        state.push_str("  opt-in");
                    }
                    if let Some(on) = activation.switch(module.id) {
                        state.push_str(if on { "  (module:enable)" } else { "  (module:disable)" });
                    }
                    println!("{:<20} {state}", module.id);
                }
                Ok(())
            }
        })?
        .describe("List modules in registration order, then the disabled ones.");
    commands
        .add(
            "template:list",
            ENGINE,
            |_: Input, views: Arc<lynx_template::Views>| async move {
                for helper in views.helpers() {
                    let kind = match helper.kind() {
                        lynx_template::HelperKind::Filter => "filter",
                        lynx_template::HelperKind::Function => "function",
                    };
                    let safe = if helper.is_safe() { "  (safe)" } else { "" };
                    println!("{kind:<9} {:<24} {}{safe}", helper.name(), helper.module());
                }
                Ok(())
            },
        )?
        .describe("List the template filters and functions modules offer.");
    for (name, on) in [("module:enable", true), ("module:disable", false)] {
        let activation = activation.clone();
        commands
            .add(name, ENGINE, move |input: Input| {
                let activation = activation.clone();
                async move {
                    let (said, changed) = activation.set(input.required("module")?, on)?;
                    println!("{said}");
                    if changed {
                        if on {
                            println!("Run migrate if it has tables.");
                        }
                        println!("Restart running servers, workers and the scheduler to see it. Each machine keeps its own switches.");
                    }
                    Ok(())
                }
            })?
            .describe(match on {
                true => "Turn an installed module on from the next start.",
                false => "Turn a module off from the next start; its tables stay.",
            })
            .argument("module", true);
    }

    Ok(commands)
}

fn number(input: &Input, name: &str) -> Result<u64> {
    let given = input.required(name)?.parse();
    given.map_err(|_| Error::internal(format!("--{name} must be a whole number")))
}

fn queue_commands(commands: &mut Commands) -> Result<()> {
    commands
        .add("queue:work", ENGINE, |input: Input, queue: Arc<Queue>| async move {
            let options = WorkOptions {
                queue: input.required("queue")?.to_owned(),
                max_jobs: number(&input, "max-jobs")?,
                max_time: Duration::from_secs(number(&input, "max-time")?),
                sleep: Duration::from_secs(number(&input, "sleep")?.max(1)),
                until_empty: input.flag("until-empty"),
                max_memory: number(&input, "memory")?.saturating_mul(1024 * 1024),
                ..WorkOptions::default()
            };
            if queue.in_this_process() {
                return Err(Error::internal(
                    "queue.store is memory: jobs wait in the process that pushed them, so this one has none to work. Use file or database",
                ));
            }
            // Before the first job: a stop sent during it must be seen.
            let stop = stop_requested();
            println!("working the queue \"{}\"", options.queue);
            let worked = queue.work(&options, stop).await?;
            println!(
                "{} done, {} to be tried again, {} given up on",
                worked.done, worked.retrying, worked.gave_up
            );
            if worked.over_memory {
                println!("stopped: over the memory limit of {} MB", input.required("memory")?);
            }
            match worked.gave_up {
                0 => Ok(()),
                _ => Err(Error::internal("some jobs were given up on: see queue:failed")),
            }
        })?
        .describe("Run queued jobs until interrupted.")
        .option("queue", None, Some("default"))
        .option("max-jobs", None, Some("0"))
        .option("max-time", None, Some("0"))
        .option("sleep", None, Some("1"))
        .about("Seconds to wait before looking again at an empty queue")
        .option("memory", None, Some("0"))
        .about("Stop between jobs past this many MB of resident memory (Linux; 0 is no limit)")
        .flag("until-empty", None);

    commands
        .add("queue:status", ENGINE, |_: Input, queue: Arc<Queue>| async move {
            println!("store: {}", queue.describe());
            let counts = queue.counts().await?;
            if counts.is_empty() {
                println!("no jobs");
            }
            for count in counts {
                println!(
                    "{:<20} {} waiting, {} running, {} failed",
                    count.queue, count.waiting, count.running, count.failed
                );
            }
            Ok(())
        })?
        .describe("Count the jobs in each queue.");

    commands
        .add("queue:failed", ENGINE, |input: Input, queue: Arc<Queue>| async move {
            let id = |text: &str| {
                let id = text.parse::<i64>();
                id.map_err(|_| Error::internal("a job's id is a number"))
            };
            if input.flag("retry-all") {
                println!("{} job(s) queued again", queue.retry(None).await?);
            } else if let Some(text) = input.value("retry") {
                if queue.retry(Some(id(text)?)).await? == 0 {
                    return Err(Error::internal("no failed job has that id"));
                }
                println!("queued again");
            } else if let Some(text) = input.value("forget") {
                if !queue.forget(id(text)?).await? {
                    return Err(Error::internal("no failed job has that id"));
                }
                println!("forgotten");
            } else {
                for job in queue.failed(100).await? {
                    let error = printable(&job.error.unwrap_or_default());
                    println!(
                        "{:<6} {:<12} {:<28} {} attempt(s): {error}",
                        job.id, job.queue, job.name, job.attempts
                    );
                    // What to look for in the log.
                    if let Some(correlation) = &job.correlation_id {
                        println!("       correlation_id={}", printable(correlation));
                    }
                }
            }
            Ok(())
        })?
        .describe("List jobs given up on, or retry or forget them.")
        .option("retry", None, None)
        .option("forget", None, None)
        .flag("retry-all", None);

    Ok(())
}

fn storage_commands(commands: &mut Commands) -> Result<()> {
    commands
        .add(
            "storage:disks",
            ENGINE,
            |_: Input, storage: Arc<lynx_storage::Storage>| async move {
                let default = storage.default_name().map(str::to_owned);
                for name in storage.names() {
                    let disk = storage.disk(&name)?;
                    let mark = if default.as_deref() == Some(name.as_str()) {
                        "*"
                    } else {
                        " "
                    };
                    let seen = if disk.shared() {
                        ""
                    } else {
                        "  (this process or machine only)"
                    };
                    println!("{mark} {name:<16} {}{seen}", disk.describe());
                }
                Ok(())
            },
        )?
        .describe("List the storage disks, the default marked with *.");

    commands
        .add(
            "storage:list",
            ENGINE,
            |input: Input, storage: Arc<lynx_storage::Storage>| async move {
                let disk = disk_named(&input, &storage)?;
                let prefix = input.value("prefix").unwrap_or("");
                let files = disk.list(prefix).await?;
                for file in &files {
                    println!("{file}");
                }
                println!("{} file(s) on {}", files.len(), disk.describe());
                Ok(())
            },
        )?
        .describe("List the files of a disk, at most 10,000, below a prefix if given.")
        .option("disk", None, None)
        .option("prefix", None, None);

    commands
        .add(
            "storage:check",
            ENGINE,
            |input: Input, storage: Arc<lynx_storage::Storage>| async move {
                let disk = disk_named(&input, &storage)?;
                println!("checking {}", disk.describe());
                disk.check(|step| println!("  {step}")).await?;
                println!("the disk works");
                Ok(())
            },
        )?
        .describe("Write, read, list and delete a small file, to prove a disk's settings and credentials work.")
        .option("disk", None, None);

    Ok(())
}

fn disk_named(input: &Input, storage: &lynx_storage::Storage) -> Result<lynx_storage::Disk> {
    match input.value("disk").filter(|name| !name.is_empty()) {
        Some(name) => storage.disk(name),
        None => storage.default_disk(),
    }
}

fn webhook_commands(commands: &mut Commands) -> Result<()> {
    commands
        .add(
            "webhook:attempts",
            ENGINE,
            |input: Input, log: Arc<lynx_webhook::WebhookLog>| async move { webhook_attempts(&input, &log).await },
        )?
        .describe("List the latest attempts to send webhooks, for an endpoint's key or one message.")
        .option("endpoint", None, None)
        .option("message", None, None)
        .option("outcome", None, None)
        .option("limit", None, Some("50"));

    Ok(())
}

async fn webhook_attempts(input: &Input, log: &lynx_webhook::WebhookLog) -> Result<()> {
    use lynx_webhook::outcome::{DELIVERED, FAILED, REFUSED};

    let limit = input.value("limit").unwrap_or("50");
    let limit = limit.parse::<u64>().ok().filter(|n| (1..=1000).contains(n));
    let limit = limit.ok_or_else(|| Error::internal("--limit is a number from 1 to 1000"))?;
    let outcome = input.value("outcome").filter(|o| !o.is_empty());
    if outcome.is_some_and(|o| ![DELIVERED, FAILED, REFUSED].contains(&o)) {
        return Err(Error::internal("--outcome is delivered, failed or refused"));
    }
    let attempts = match (input.value("endpoint"), input.value("message")) {
        (Some(_), Some(_)) => return Err(Error::internal("give --endpoint or --message, not both")),
        (Some(key), None) => log.for_endpoint(key, limit).await?,
        (None, Some(id)) => log.for_message(id).await?,
        (None, None) => log.recent(outcome, limit).await?,
    };
    let shown = attempts.iter().filter(|a| outcome.is_none_or(|o| a.outcome == o));
    let mut any = false;
    for attempt in shown {
        any = true;
        let when = jiff::Timestamp::from_second(attempt.attempted_at)
            .map_or_else(|_| attempt.attempted_at.to_string(), |t| t.to_string());
        let status = attempt.status.map_or_else(|| "-".to_owned(), |s| s.to_string());
        println!(
            "{when}  {:<9} {status:>3}  #{:<2} {:>6}ms  {:<24} {:<28} {}",
            attempt.outcome,
            attempt.attempt,
            attempt.milliseconds,
            printable(&attempt.event),
            printable(&attempt.host),
            printable(&attempt.message_id),
        );
        if let Some(error) = &attempt.error {
            println!("{:22}{}", "", printable(error));
        }
    }
    if !any {
        println!("no attempts");
    }
    Ok(())
}

// What a scheduled command is run with: this program again, in a process of its
// own, so that what the command prints is kept as the task's. It has the same
// folder and environment, so it finds the same application.
fn runner() -> Result<CommandRunner> {
    let program =
        std::env::current_exe().map_err(|e| Error::internal(format!("this program cannot find itself: {e}")))?;
    Ok(Arc::new(move |line: Vec<String>| {
        let program = program.clone();
        Box::pin(async move {
            let ran = tokio::process::Command::new(&program)
                .args(&line)
                .stdin(std::process::Stdio::null())
                .kill_on_drop(true)
                .output()
                .await;
            match ran {
                Ok(done) => {
                    let mut output = String::from_utf8_lossy(&done.stdout).into_owned();
                    let errors = String::from_utf8_lossy(&done.stderr);
                    if !errors.is_empty() && !output.is_empty() && !output.ends_with('\n') {
                        output.push('\n');
                    }
                    output.push_str(&errors);
                    // Killed by a signal has no code: a failure all the same.
                    CommandRan {
                        code: done.status.code().unwrap_or(FAILURE_CODE),
                        output,
                    }
                }
                Err(error) => CommandRan {
                    code: FAILURE_CODE,
                    output: format!("it could not be started: {error}"),
                },
            }
        })
    }))
}

const FAILURE_CODE: i32 = 1;

fn report(run: &ScheduleRun) {
    let outcome = run.outcome.map_or("", ScheduleOutcome::name);
    println!(
        "{outcome:<8} {:<32} {:>6}ms {}",
        run.id,
        run.took.as_millis(),
        printable(&run.message)
    );
    for line in run.output.lines() {
        println!("    | {}", printable(line));
    }
}

// On one line, and nothing in it may steer the terminal.
fn printable(text: &str) -> String {
    text.chars().map(|c| if c.is_control() { ' ' } else { c }).collect()
}

fn schedule_commands(commands: &mut Commands) -> Result<()> {
    commands
        .add(
            "schedule:list",
            ENGINE,
            |_: Input, scheduler: Arc<Scheduler>| async move {
                let tasks = scheduler.tasks();
                if tasks.is_empty() {
                    println!("no schedules");
                    return Ok(());
                }
                let now = SystemTime::now();
                let running = scheduler.running().await?;
                for task in tasks {
                    let next = scheduler.next_run(&task.id, now)?;
                    let mut state = match (running.contains(&task.id), task.overlaps) {
                        (true, _) => "  (running)",
                        (false, true) => "  (may overlap)",
                        (false, false) => "",
                    }
                    .to_owned();
                    if task.conditional {
                        state.push_str("  (when)");
                    }
                    println!(
                        "{:<32} {:<16} next {} {}  {:<10} {}{state}",
                        task.id,
                        task.expression,
                        next.as_deref().unwrap_or("never"),
                        task.timezone,
                        task.module,
                        task.runs
                    );
                }
                Ok(())
            },
        )?
        .describe("List scheduled tasks and when each is next due.");

    commands
        .add(
            "schedule:run",
            ENGINE,
            |input: Input, scheduler: Arc<Scheduler>| async move {
                let now = SystemTime::now();
                let force = input.flag("force");
                if input.flag("dry-run") {
                    return dry_run(&scheduler, input.value("id"), now, force);
                }
                let commands = runner()?;
                let done = match input.value("id") {
                    Some(id) => match scheduler.run_one(id, now, force, &commands).await? {
                        Some(run) => vec![run],
                        None => {
                            println!("{id} is not due: --force runs it anyway");
                            return Ok(());
                        }
                    },
                    None if force => return Err(Error::internal("--force needs --id")),
                    None => scheduler.run(now, &commands).await?,
                };
                if done.is_empty() {
                    println!("nothing is due");
                }
                done.iter().for_each(report);
                match done.iter().any(|run| run.outcome == Some(ScheduleOutcome::Failed)) {
                    false => Ok(()),
                    true => Err(Error::internal("a scheduled task failed")),
                }
            },
        )?
        .describe("Run the tasks that are due this minute.")
        .option("id", None, None)
        .about("Only this task (see schedule:list)")
        .flag("force", None)
        .about("With --id: run it even if it is not due")
        .flag("dry-run", None)
        .about("Say what would run, and run nothing");

    commands
        .add(
            "schedule:unlock",
            ENGINE,
            |input: Input, scheduler: Arc<Scheduler>| async move {
                let id = input.value("id");
                let id = id.ok_or_else(|| Error::internal("say which with --id (see schedule:list)"))?;
                match scheduler.unlock(id).await? {
                    true => println!("unlocked"),
                    false => println!("{id} was not locked"),
                }
                Ok(())
            },
        )?
        .describe("Remove a task's lock, after a run died.")
        .option("id", None, None);

    Ok(())
}

// Which tasks would run, without asking their conditions: those may do work.
fn dry_run(scheduler: &Scheduler, id: Option<&str>, now: SystemTime, force: bool) -> Result<()> {
    let due = match id {
        Some(id) => {
            let tasks = scheduler.tasks();
            let task = tasks.iter().find(|t| t.id == id);
            let task = task.ok_or_else(|| Error::internal(format!("no schedule is called \"{id}\"")))?;
            if !force && !scheduler.due(now)?.contains(&task.id) {
                println!("{id} is not due: --force runs it anyway");
                return Ok(());
            }
            vec![task.clone()]
        }
        None if force => return Err(Error::internal("--force needs --id")),
        None => {
            let due = scheduler.due(now)?;
            scheduler.tasks().into_iter().filter(|t| due.contains(&t.id)).collect()
        }
    };
    if due.is_empty() {
        println!("nothing is due");
    }
    for task in &due {
        let when = if task.conditional {
            "  (if its condition allows)"
        } else {
            ""
        };
        println!("would run {:<32} {}{when}", task.id, task.runs);
    }
    println!("Nothing ran: --dry-run.");
    Ok(())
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
        stream_timeout: Duration::from_secs(config.u64("http.stream_timeout", defaults.stream_timeout.as_secs())),
        stream_idle_timeout: Duration::from_secs(
            config
                .u64("http.stream_idle_timeout", defaults.stream_idle_timeout.as_secs())
                .max(1),
        ),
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

    #[test]
    fn a_task_naming_no_command_stops_every_command() {
        fn known(m: &mut lynx_module::ModuleContext) {
            m.schedules(|s| {
                s.command("queue:work", &["--until-empty"]);
            });
        }
        fn unknown(m: &mut lynx_module::ModuleContext) {
            m.schedules(|s| {
                s.command("no:such", &[]);
            });
        }
        fn misspelt(m: &mut lynx_module::ModuleContext) {
            m.schedules(|s| {
                s.command("session:gc", &["--al"]);
            });
        }
        let boot = |declare| {
            let started = start(
                Path::new("no-such-directory"),
                |e| e.module("Probe", declare),
                &Logs::new(),
            );
            started.map(drop).map_err(|e| e.to_string())
        };

        assert_eq!(boot(known), Ok(()));
        for wrong in [unknown, misspelt] {
            let problem = boot(wrong).unwrap_err();
            assert!(problem.contains("module Probe"), "{problem}");
        }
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

    #[tokio::test]
    async fn webhook_attempts_are_listed_and_the_options_checked() {
        let mut config = Config::default();
        config.set("database.connections.default.url", "sqlite::memory:");
        let booted = Engine::new(config, "no-such-directory").boot().unwrap();
        let connections = booted.services.get::<Connections>().unwrap();
        lynx_migration::Migrator::new(connections.get(None).unwrap(), &booted.migrations)
            .migrate()
            .await
            .unwrap();
        let mut commands = Commands::default();
        webhook_commands(&mut commands).unwrap();
        commands.check(&booted.services).unwrap();
        let run = |line: &[&str]| {
            let args: Vec<String> = line.iter().map(|s| (*s).to_owned()).collect();
            let (commands, services) = (&commands, booted.services.clone());
            async move { commands.dispatch(&args, services).await }
        };
        for line in [
            &["webhook:attempts"][..],
            &["webhook:attempts", "--outcome=refused"],
            &["webhook:attempts", "--endpoint=ok", "--limit=5"],
            &["webhook:attempts", "--message=msg_x"],
        ] {
            assert_eq!(run(line).await, 0, "{line:?}");
        }
        for line in [
            &["webhook:attempts", "--endpoint=ok", "--message=msg_x"][..],
            &["webhook:attempts", "--outcome=lost"],
            &["webhook:attempts", "--limit=0"],
            &["webhook:attempts", "--limit=lots"],
        ] {
            assert_eq!(run(line).await, 1, "{line:?}");
        }
    }
}
