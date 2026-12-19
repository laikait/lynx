use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};

use lynx_asset::Assets;
use lynx_auth::{Access, Auth, Authorizer, NoUsers, Passwords, Role, Throttle};
use lynx_cache::CacheSettings;
use lynx_client::Client;
use lynx_console::Commands;
use lynx_core::{Cipher, Config, Error, Filters, Hooks, RequestContext, Result, ServiceBuilder, Services};
use lynx_database::Connections;
use lynx_feature::{Features, Flags};
use lynx_http::{ASSET_PREFIX, HttpApp, RESPONSE_INSTANCE, Response, SecurityHeaders, TrustedProxies};
use lynx_i18n::Translator;
use lynx_mail::{Mail, MailSettings, Mailer};
use lynx_migration::{Migration, Owned, Seeder};
use lynx_queue::{Handler, Queue, QueueSettings};
use lynx_routing::{Route, Router, Urls};
use lynx_schedule::{ScheduleCollector, ScheduleSettings, Scheduler};
use lynx_security::{Csrf, CsrfExempt, Encrypter, KnownDevices, Maintenance, RateLimiter, SignedUrls, client_key};
use lynx_session::Sessions;
use lynx_template::{Slots, Views};

use crate::activation::{Activation, Declare, ENGINE, Installed};
use crate::context::{CommandCollector, FilterCollector, HookCollector, ModuleContext, RouteCollector};
use crate::resolve::{Declared, SHARED, order};

pub struct Engine {
    config: Config,
    templates: PathBuf,
    public: Option<PathBuf>,
    runtime: Option<PathBuf>,
    storage: Option<PathBuf>,
    lang: Option<PathBuf>,
    root: Option<PathBuf>,
    modules: Vec<Installed>,
}

#[derive(Debug, Clone)]
pub struct ModuleInfo {
    pub id: &'static str,
    pub version: String,
    pub enabled: bool,
    /// Off unless `<id>.enabled` or `module:enable` turns it on.
    pub opt_in: bool,
}

/// A started application. Nothing in it changes from here on.
pub struct Booted {
    pub http: Arc<HttpApp>,
    pub commands: Commands,
    pub services: Services,
    pub migrations: Arc<Vec<Owned<Migration>>>,
    pub seeders: Arc<Vec<Owned<Seeder>>>,
    /// Enabled modules in registration order, then disabled ones.
    pub modules: Vec<ModuleInfo>,
    /// Turns modules on and off from the next boot (`module:enable`).
    pub activation: Arc<Activation>,
}

impl Engine {
    pub fn new(config: Config, templates: impl Into<PathBuf>) -> Self {
        Self {
            config,
            templates: templates.into(),
            public: None,
            runtime: None,
            storage: None,
            lang: None,
            root: None,
            modules: Vec::new(),
        }
    }

    /// The application's own folder: what its crontab block and systemd units
    /// are named for, unless `system.cron.owner` names them. Without one, the
    /// folder this process started in.
    pub fn root(mut self, folder: impl Into<PathBuf>) -> Self {
        self.root = Some(folder.into());
        self
    }

    /// Where what changes while the application runs is kept: the state of
    /// maintenance mode, `maintenance.json`, and the module switches,
    /// `module-activation.json`. Without one there is neither.
    pub fn runtime(mut self, folder: impl Into<PathBuf>) -> Self {
        self.runtime = Some(folder.into());
        self
    }

    /// The folder a local disk's relative `root` is below (`config/storage.toml`).
    /// Without one, a local disk must give an absolute `root`.
    pub fn storage(mut self, folder: impl Into<PathBuf>) -> Self {
        self.storage = Some(folder.into());
        self
    }

    /// The folder of the application's own translations, `en.toml`, `bn.toml` and so
    /// on. Without one only the modules' are there.
    pub fn lang(mut self, folder: impl Into<PathBuf>) -> Self {
        self.lang = Some(folder.into());
        self
    }

    /// The folder of the application's own files, served below `/assets/core/`.
    pub fn public(mut self, folder: impl Into<PathBuf>) -> Self {
        self.public = Some(folder.into());
        self
    }

    /// `id` is the module's folder name.
    pub fn module(mut self, id: &'static str, declare: Declare) -> Self {
        self.modules.push(Installed {
            id,
            declare,
            opt_in: false,
        });
        self
    }

    /// A module that is installed but runs only once `<id>.enabled = true`
    /// (`config/<id>.toml`) or `module:enable <id>` turns it on.
    pub fn opt_in(mut self, id: &'static str, declare: Declare) -> Self {
        self.modules.push(Installed {
            id,
            declare,
            opt_in: true,
        });
        self
    }

    pub fn boot(self) -> Result<Booted> {
        let Self {
            mut config,
            templates,
            public,
            runtime,
            storage,
            lang,
            root,
            modules,
        } = self;
        let activation = Activation::load(modules, &config, runtime.as_deref())?;
        let disabled = activation.inactive();

        // Load: a disabled module's code never runs.
        let mut contexts = Vec::new();
        let mut inactive = Vec::new();
        let mut opt_in = Vec::new();
        for (module, active) in activation.installed() {
            if module.opt_in {
                opt_in.push(module.id);
            }
            if !active {
                inactive.push(ModuleInfo {
                    id: module.id,
                    version: String::new(),
                    enabled: false,
                    opt_in: module.opt_in,
                });
                continue;
            }
            let mut context = ModuleContext::new(module.id);
            (module.declare)(&mut context);
            contexts.push(context);
        }

        // Resolve.
        let declared: Vec<Declared<'_>> = contexts
            .iter()
            .map(|c| Declared {
                id: c.id,
                version: &c.version,
                requires: &c.requires,
            })
            .collect();
        let positions = order(&declared, &disabled)?;
        let mut slotted: Vec<Option<ModuleContext>> = contexts.into_iter().map(Some).collect();
        let mut contexts: Vec<ModuleContext> = positions
            .into_iter()
            .map(|i| slotted[i].take().expect("each position once"))
            .collect();

        // Register, one category at a time.
        for context in &mut contexts {
            config.defaults(context.id, std::mem::take(&mut context.config));
        }

        let mut embedded_templates = HashMap::new();
        let mut embedded_translations = Vec::new();
        let mut migrations = vec![
            Owned {
                module: ENGINE,
                name: lynx_session::MIGRATION_NAME,
                item: lynx_session::MIGRATION,
            },
            Owned {
                module: ENGINE,
                name: lynx_cache::MIGRATION_NAME,
                item: lynx_cache::MIGRATION,
            },
            Owned {
                module: ENGINE,
                name: lynx_log::MIGRATION_NAME,
                item: lynx_log::MIGRATION,
            },
            Owned {
                module: ENGINE,
                name: lynx_queue::MIGRATION_NAME,
                item: lynx_queue::MIGRATION,
            },
            Owned {
                module: ENGINE,
                name: lynx_queue::CORRELATION_MIGRATION_NAME,
                item: lynx_queue::CORRELATION_MIGRATION,
            },
            Owned {
                module: ENGINE,
                name: lynx_idempotency::MIGRATION_NAME,
                item: lynx_idempotency::MIGRATION,
            },
            Owned {
                module: ENGINE,
                name: lynx_workflow::MIGRATION_NAME,
                item: lynx_workflow::MIGRATION,
            },
            Owned {
                module: ENGINE,
                name: lynx_schedule::MIGRATION_NAME,
                item: lynx_schedule::MIGRATION,
            },
            Owned {
                module: ENGINE,
                name: lynx_notifications::MIGRATION_NAME,
                item: lynx_notifications::MIGRATION,
            },
            Owned {
                module: ENGINE,
                name: lynx_webhook::ATTEMPTS_MIGRATION_NAME,
                item: lynx_webhook::ATTEMPTS_MIGRATION,
            },
        ];
        let mut seeders = Vec::new();
        let mut assets = Vec::new();
        for context in &mut contexts {
            let module = context.id;
            let embedded = std::mem::take(&mut context.embedded);
            // Shared has no name of its own that a URL could use.
            if module != SHARED {
                assets.push((module, embedded.assets));
            }
            for (name, source) in embedded.templates {
                embedded_templates.insert(format!("{module}/{name}"), source);
            }
            for (tag, text) in embedded.translations {
                embedded_translations.push((module, tag, text));
            }
            migrations.extend(
                embedded
                    .migrations
                    .into_iter()
                    .map(|(name, item)| Owned { module, name, item }),
            );
            seeders.extend(
                embedded
                    .seeders
                    .into_iter()
                    .map(|(name, item)| Owned { module, name, item }),
            );
        }

        let mut builder = ServiceBuilder::default();
        builder.instance(config.clone());
        let encrypter = Arc::new(Encrypter::from_config(&config)?);
        builder.shared(encrypter.clone());
        // A queued job's data is encrypted whenever there is a key to do it with.
        let sealer = encrypter.is_configured().then(|| encrypter.clone() as Arc<dyn Cipher>);
        let sealed = sealer.clone();
        builder.instance(Connections::from_config(&config).with_cipher(encrypter));
        let queue = QueueSettings::from_config(&config, storage.as_deref())?;
        builder.singleton(move |b| Ok(Queue::new(queue, b.get::<Connections>()?, b.get::<Hooks>()?, sealer)));
        let schedule = ScheduleSettings::from_config(&config, storage.as_deref())?;
        builder.singleton(move |b| {
            let (connections, queue) = (b.get::<Connections>()?, b.get::<Queue>()?);
            Ok(Scheduler::new(schedule, connections, queue, b.get::<Hooks>()?))
        });
        let sessions = Arc::new(Sessions::from_config(&config, builder.get::<Connections>()?)?);
        builder.shared(sessions.clone());
        let csrf = Arc::new(Csrf::from_config(&config)?);
        builder.shared(csrf.clone());
        let signed = Arc::new(SignedUrls::from_config(&config)?);
        builder.shared(signed.clone());
        builder.instance(Passwords::default());
        let cache_settings = CacheSettings::from_config(&config)?;
        let cache = cache_settings.open(builder.get::<Connections>()?);
        builder.instance(cache.clone());
        let new_limiter = || match cache_settings.shared_limits {
            true => RateLimiter::shared(cache.counters()),
            false => RateLimiter::default(),
        };
        let limiter = Arc::new(new_limiter());
        builder.shared(limiter.clone());
        // Logins are counted apart, so that no flood of other keys can push their
        // counters out.
        let login_limiter = Arc::new(new_limiter());
        let proxies = TrustedProxies::parse(&config.strings("http.trusted_proxies"))?;
        let trust_request_ids = config.bool("http.trust_request_ids", false);
        if trust_request_ids && proxies.is_empty() {
            return Err(Error::boot(
                "http.trust_request_ids is on, but http.trusted_proxies is empty: an X-Request-Id is only believed from a trusted proxy",
            ));
        }
        let trusted = proxies.clone();
        let throttle = Throttle::from_config(&config)?;
        let headers = SecurityHeaders::from_config(&config)?;
        let devices = Arc::new(KnownDevices::from_config(&config)?);
        builder.shared(devices.clone());
        let users = only("user provider", &contexts, |c| c.users)?;
        let api_tokens = only("token provider", &contexts, |c| c.tokens)?;
        let guest_roles = config.strings("auth.guest_roles");
        builder.singleton(move |b| {
            let users = match users {
                Some(get) => get(b)?,
                None => Arc::new(NoUsers),
            };
            let auth = Auth::new(
                users,
                b.get::<Sessions>()?,
                b.get::<Passwords>()?,
                b.get::<Hooks>()?,
                throttle.map(|throttle| (throttle, login_limiter.clone())),
                b.get::<KnownDevices>()?,
            );
            let auth = auth.with_guest_roles(guest_roles.clone());
            Ok(match api_tokens {
                Some(get) => auth.with_tokens(get(b)?),
                None => auth,
            })
        });
        // Read here, not when first asked for, so that a mistake stops the boot.
        let flags = Flags::from_config(&config)?;
        let any_flags = !flags.is_empty();
        let known_flags = flags.clone();
        let audit = Arc::new(lynx_workflow::Audit::from_config(&config));
        builder.shared(audit);
        builder.singleton(|b| Ok(lynx_workflow::Inbox::new(b.get::<Queue>()?)));
        let keys = lynx_idempotency::Settings::from_config(&config);
        builder.singleton(move |b| {
            Ok(lynx_idempotency::Keys::new(
                keys.clone(),
                b.get::<Connections>()?,
                b.get::<Auth>()?,
                sealed.clone(),
            ))
        });
        builder.singleton(move |b| Ok(Features::new(flags.clone(), b.get::<Auth>()?, b.get::<Filters>()?)));
        let access = access(&mut contexts)?;
        // Checked here, so that a role nobody declares stops the boot rather than
        // granting guests nothing. A role the database keeps cannot go to guests.
        let guests = config.strings("auth.guest_roles");
        if let Some(unknown) = guests.iter().find(|role| !access.has_role(role)) {
            return Err(Error::boot(format!(
                "auth.guest_roles names \"{unknown}\", which no enabled module declares as a role"
            )));
        }
        builder.singleton(move |b| Authorizer::new(access, b.get::<Filters>()?));
        // Both are made here, not when first asked for, so that a mistake in
        // config/client.toml or config/webhooks.toml stops the boot.
        let client = Client::from_config(&config)?;
        let client_for_storage = client.clone();
        builder.singleton(move |b| Ok(client.with_hooks(b.get::<Hooks>()?)));
        builder.instance(lynx_webhook::Webhooks::from_config(&config, cache.clone())?);
        let sending = lynx_webhook::SendSettings::from_config(&config)?;
        let webhook_tries = sending.tries;
        let log_days = sending.log_days;
        builder.singleton(move |b| Ok(lynx_webhook::WebhookLog::new(b.get::<Connections>()?, log_days)));
        builder.singleton(move |b| {
            let sender = lynx_webhook::WebhookSender::new(
                sending.clone(),
                b.get::<Queue>()?,
                b.get::<Client>()?.as_ref(),
                b.get::<Hooks>()?,
            );
            Ok(if sending.log {
                sender.with_log(b.get::<lynx_webhook::WebhookLog>()?)
            } else {
                sender
            })
        });
        system(&mut builder, &config, root)?;
        // Signed addresses for the files of a local disk: off unless storage.temporary_path names a path.
        let temporary = config.str("storage.temporary_path").unwrap_or_default().to_owned();
        let mut disks = lynx_storage::Storage::from_config(&config, storage.as_deref(), &client_for_storage)?;
        if !temporary.is_empty() {
            if !temporary.starts_with('/') || temporary.ends_with('/') || temporary.contains(['{', '}', '?', '#']) {
                return Err(Error::boot(
                    "storage.temporary_path must be a path such as /files, or \"\" to serve none",
                ));
            }
            if !signed.is_configured() {
                return Err(Error::boot("storage.temporary_path needs security.key"));
            }
            disks = lynx_security::link_local_disks(disks, signed.clone(), &config.base_path()?, &temporary);
        }
        builder.instance(disks);
        let maintenance = runtime
            .map(|folder| {
                Maintenance::new(
                    folder.join("maintenance.json"),
                    config.bool("session.cookie.secure", true),
                )
            })
            .map(Arc::new);
        if let Some(maintenance) = &maintenance {
            builder.shared(maintenance.clone());
        }
        let mail = MailSettings::from_config(&config)?;
        builder.singleton(move |b| {
            Ok(Mailer::new(
                mail,
                b.get::<Views>()?,
                b.get::<Hooks>()?,
                b.get::<Filters>()?,
            ))
        });
        for context in &mut contexts {
            for declare in context.services.drain(..) {
                declare(&mut builder)?;
            }
        }

        let mut routes = Vec::new();
        for context in &mut contexts {
            let mut collector = RouteCollector {
                module: context.id,
                routes: &mut routes,
            };
            for declare in context.routes.drain(..) {
                declare(&mut collector);
            }
        }

        if let Some(route) = routes.iter().find(|r| {
            let rest = r.path.strip_prefix(ASSET_PREFIX);
            rest.is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
        }) {
            return Err(Error::boot(format!(
                "route {} {} (module {}): paths below {ASSET_PREFIX} are for published files",
                route.method, route.path, route.module
            )));
        }

        // The engine's own files, under a name no module may take.
        assets.push((ENGINE, lynx_icons::ASSETS.to_vec()));
        embedded_templates.insert(format!("{ENGINE}/icons-demo"), lynx_icons::DEMO_TEMPLATE);
        let assets = Arc::new(Assets::new(&config, public, templates.clone(), assets)?);
        builder.shared(assets.clone());

        let mut slots = Slots::default();
        for context in &mut contexts {
            for d in context.slots.drain(..) {
                slots.add(&d.slot, context.id, &d.template, d.priority, d.data);
            }
        }
        let translator = Arc::new(Translator::new(&config, lang.as_deref(), &embedded_translations)?);
        builder.shared(translator.clone());
        let mut views = Views::new(
            templates,
            &config.strings("templates.themes"),
            embedded_templates,
            slots,
        )?;
        let icons = Arc::new(lynx_icons::Icons::new()?);
        builder.shared(icons.clone());
        let stylesheet = assets.clone();
        views.icons_with(icons, Arc::new(move || stylesheet.url(&format!("@{ENGINE}/icons.css"))));
        let mcp_settings = lynx_mcp::Settings::from_config(&config)?;
        if mcp_settings.enabled && mcp_settings.http {
            let mut served = Route::new(
                "POST",
                mcp_settings.path.clone(),
                ENGINE,
                lynx_core::binder(
                    |request: lynx_http::Request, server: Arc<lynx_mcp::Server>, auth: Arc<Auth>| async move {
                        Ok(lynx_mcp::serve_http(&server, &auth, request).await)
                    },
                ),
            );
            served.name = Some("mcp".to_owned());
            // A bearer token proves the caller; the session cookie is not asked.
            served.csrf = false;
            routes.push(served);
        }
        let server_settings = mcp_settings.clone();
        builder.singleton(move |b| Ok(lynx_mcp::Server::new(server_settings, b.get::<Authorizer>()?)));
        let base_path = config.base_path()?;
        // Served like any route, so its own guards apply. It is built from the routes
        // of the modules only: the route that serves it is not in it.
        let description = Arc::new(crate::openapi::ApiDescription::build(&config, &base_path, &routes)?);
        builder.shared(description.clone());
        if let Some(path) = config.str("openapi.route").filter(|p| !p.is_empty()) {
            let mut served = Route::new(
                "GET",
                path,
                ENGINE,
                lynx_core::binder(
                    |request: lynx_http::Request, description: Arc<crate::openapi::ApiDescription>| async move {
                        Ok(description.respond(&request))
                    },
                ),
            );
            served.name = Some("openapi".to_owned());
            // It maps the whole API: in production somebody has to be named to read it.
            let can = config.str("openapi.can").filter(|c| !c.is_empty());
            served.auth = can.is_some() || config.bool("openapi.auth", false);
            if let Some(can) = can {
                served.can.push(Box::leak(can.to_owned().into_boxed_str()));
            }
            if !served.auth && config.str("app.env").unwrap_or("production") == "production" {
                return Err(Error::boot(
                    "openapi.route is set in production without openapi.auth or openapi.can: the description maps the whole API",
                ));
            }
            routes.push(served);
        }
        // The icon catalog's page: off unless icons.demo names a path.
        let demo = config.str("icons.demo").unwrap_or_default();
        if !demo.is_empty() {
            if !demo.starts_with('/') || demo.ends_with('/') || demo.contains(['{', '}', '?', '#']) {
                return Err(Error::boot(
                    "icons.demo must be a path such as /icons-demo, or \"\" to serve none",
                ));
            }
            let mut served = Route::new("GET", demo, ENGINE, lynx_core::binder(lynx_icons::demo));
            served.name = Some("icons.demo".to_owned());
            routes.push(served);
        }
        if !temporary.is_empty() {
            routes.extend(lynx_security::storage_routes(&temporary, ENGINE));
        }
        // The inbox: on unless notifications.path is "".
        let inbox = config.str("notifications.path").unwrap_or("/notifications");
        if !inbox.is_empty() {
            if !inbox.starts_with('/') || inbox.ends_with('/') || inbox.contains(['{', '}', '?', '#']) {
                return Err(Error::boot(
                    "notifications.path must be a path such as /notifications, or \"\" to serve no inbox",
                ));
            }
            routes.extend(lynx_notifications::routes(inbox, ENGINE));
        }
        builder.singleton(|b| {
            Ok(lynx_notifications::Notifications::new(
                b.get::<Connections>()?,
                b.get::<Urls>()?,
                b.get::<Config>()?.as_ref(),
            ))
        });
        let mut urls = Urls::new(&routes).under(&base_path);
        if let Some(address) = config.str("app.url").filter(|a| !a.is_empty()) {
            urls = urls.at(address)?;
        }
        let urls = Arc::new(urls);
        builder.shared(urls.clone());
        views.link_with(Arc::new(move |name, values| urls.to(name, values)));
        let (own, themed) = (assets.clone(), assets.clone());
        views.link_assets(
            Arc::new(move |name| own.url(name)),
            Arc::new(move |theme, path| themed.template_url(theme, path)),
        );
        let tokens = csrf.clone();
        views.provide("csrf_token", Box::new(move |ctx| tokens.token(ctx)));
        // `locale` is also what `local` reads. A page made with it depends on what
        // chose it, which the response then says.
        let chosen = translator.clone();
        views.provide(
            "locale",
            Box::new(move |ctx| {
                chosen.used(ctx);
                Ok(Some(chosen.locale_of(ctx)))
            }),
        );
        let translating = translator.clone();
        views.translate_with(Arc::new(move |locale, key, params| {
            translating.get(locale, key, params)
        }));
        // `feature("name")` in a template: who the request is is worked out before it
        // renders, since a template cannot wait for it. Only with flags to ask about.
        let late_features: Arc<OnceLock<Arc<Features>>> = Arc::default();
        if any_flags {
            let ready = late_features.clone();
            views.prepare_with(Arc::new(move |ctx| {
                let features = ready.get().cloned();
                Box::pin(async move {
                    match features {
                        Some(features) => features.prepare(&ctx).await,
                        None => Ok(()),
                    }
                })
            }));
            views.provide_value("features", Box::new(Features::evaluated));
        }
        // After the engine's own, so a module cannot take one of their names.
        let mut helpers = Vec::new();
        for context in &mut contexts {
            let mut declared = lynx_template::TemplateHelpers::new(context.id);
            for declare in context.templates.drain(..) {
                declare(&mut declared);
            }
            helpers.extend(declared.into_helpers());
        }
        views.add_helpers(helpers)?;
        let views = Arc::new(views);
        builder.shared(views.clone());

        let mut commands = Commands::default();
        for context in &mut contexts {
            let mut collector = CommandCollector {
                module: context.id,
                commands: &mut commands,
            };
            for declare in context.commands.drain(..) {
                declare(&mut collector)?;
            }
        }

        // The engine's own job: a mail pushed to the queue is sent by the worker.
        let mut jobs = vec![Handler::new(ENGINE, |mail: Mail, mailer: Arc<Mailer>| async move {
            mailer.send(&RequestContext::new(), mail).await.map(drop)
        })];
        jobs.push(
            Handler::new(
                ENGINE,
                |message: lynx_webhook::Outgoing, sender: Arc<lynx_webhook::WebhookSender>| async move {
                    sender.deliver(message).await
                },
            )
            .tries(webhook_tries),
        );
        jobs.push(Handler::new(
            ENGINE,
            |job: lynx_workflow::RunImport, imports: Arc<lynx_workflow::Imports>| async move {
                imports.run(job.import).await
            },
        ));
        let mut imports = Vec::new();
        let mut mcp = lynx_mcp::Declared::default();
        for context in &mut contexts {
            jobs.append(&mut context.jobs);
            imports.append(&mut context.imports);
            let declared = std::mem::take(&mut context.mcp);
            mcp.tools.extend(declared.tools);
            mcp.resources.extend(declared.resources);
            mcp.prompts.extend(declared.prompts);
        }
        let import_settings = lynx_workflow::ImportSettings::from_config(&config);
        builder.singleton(move |b| {
            lynx_workflow::Imports::new(
                imports,
                import_settings,
                b.get::<Connections>()?,
                b.get::<lynx_storage::Storage>()?,
                b.get::<Queue>()?,
            )
        });

        let mut schedules = Vec::new();
        for context in &mut contexts {
            let mut collector = ScheduleCollector::new(context.id, &mut schedules);
            for declare in context.schedules.drain(..) {
                declare(&mut collector);
            }
        }

        let mut hooks = Hooks::default();
        for context in &mut contexts {
            let mut collector = HookCollector {
                module: context.id,
                hooks: &mut hooks,
            };
            for declare in context.hooks.drain(..) {
                declare(&mut collector)?;
            }
        }
        let mut filters = Filters::default();
        for context in &mut contexts {
            let mut collector = FilterCollector {
                module: context.id,
                filters: &mut filters,
            };
            for declare in context.filters.drain(..) {
                declare(&mut collector)?;
            }
        }

        // Last, so that a module's response filters can still change the session.
        // The token goes first: it depends on what the session was asked to do.
        let tokens = csrf.clone();
        filters.add(RESPONSE_INSTANCE, i32::MAX, ENGINE, move |ctx, response| {
            tokens.commit(ctx, response)
        })?;
        let varying = translator.clone();
        filters.add(RESPONSE_INSTANCE, i32::MAX, ENGINE, move |ctx, response| {
            Ok(varying.vary(ctx, response))
        })?;
        filters.add_async(
            RESPONSE_INSTANCE,
            i32::MAX,
            ENGINE,
            move |ctx: RequestContext, response: Response| {
                let sessions = sessions.clone();
                async move { sessions.commit(&ctx, response).await }
            },
        )?;

        filters.add(RESPONSE_INSTANCE, i32::MAX, ENGINE, move |ctx, response| {
            devices.commit(ctx, response)
        })?;

        // Boot: hooks are immutable now, so services may hold them.
        let hooks = Arc::new(hooks);
        let filters = Arc::new(filters);
        builder.shared(hooks.clone());
        builder.shared(filters.clone());
        let services = builder.build()?;
        let _ = late_features.set(services.get::<Features>()?);

        for route in &routes {
            if let Some(name) = route.feature.as_deref().filter(|name| !known_flags.has(name)) {
                return Err(Error::boot(format!(
                    "route {} {} (module {}) is behind the feature flag \"{name}\", which is not in                      config/features.toml: add it, as false to leave it off",
                    route.method, route.path, route.module
                )));
            }
            if route.signed && !signed.is_configured() {
                return Err(Error::boot(format!(
                    "route {} {} (module {}) wants a signed link, which needs security.key; make one with security:key",
                    route.method, route.path, route.module
                )));
            }
            if route.stream_body && route.idempotent {
                return Err(Error::boot(format!(
                    "route {} {} (module {}) reads its body as a stream and is idempotent: the body would have to be kept to be compared",
                    route.method, route.path, route.module
                )));
            }
            if let Some(Err(text)) = &route.rate_limit {
                return Err(Error::boot(format!(
                    "route {} {} (module {}): rate limit \"{text}\" cannot be read",
                    route.method, route.path, route.module
                )));
            }
        }

        // Every capability a route asks for must exist, or it would refuse
        // everybody. Checked once every module has declared its own.
        let authorizer = services.get::<Authorizer>()?;
        for route in &routes {
            if let Some(unknown) = route.can.iter().find(|c| !authorizer.has_capability(c)) {
                return Err(Error::boot(format!(
                    "route {} {} (module {}): nothing declares the capability \"{unknown}\"",
                    route.method, route.path, route.module
                )));
            }
        }

        // Every function that names services gets them now, or the boot fails.
        let routes = routes
            .into_iter()
            .map(|route| {
                let at = format!("route {} {} (module {})", route.method, route.path, route.module);
                route.try_map(|bind| bind(&services).map_err(|e| Error::boot(format!("{at}: {e}"))))
            })
            .collect::<Result<Vec<_>>>()?;
        let router = Router::compile(routes)?;
        views.bind(&services)?;
        services.get::<Queue>()?.register(jobs, &services)?;
        services.get::<lynx_mcp::Server>()?.register(mcp, &services)?;
        services.get::<Scheduler>()?.register(schedules, &services)?;
        commands.check(&services)?;

        for context in &mut contexts {
            for run in context.boot.drain(..) {
                run(&services)?;
            }
        }

        let mut info: Vec<ModuleInfo> = contexts
            .iter()
            .map(|c| ModuleInfo {
                id: c.id,
                version: c.version.clone(),
                enabled: true,
                opt_in: opt_in.contains(&c.id),
            })
            .collect();
        info.extend(inactive);

        let auth = services.get::<Auth>()?;
        let features = services.get::<Features>()?;
        let mut http = HttpApp::new(router, hooks, filters)
            .under(&base_path)
            .idempotent(services.get::<lynx_idempotency::Keys>()?);
        if let Some(maintenance) = maintenance {
            http = http.intercepting(Box::new(move |request| maintenance.intercept(request)));
        }
        Ok(Booted {
            http: Arc::new(
                http.trusting(proxies)
                    .trusting_request_ids(trust_request_ids)
                    .sending(headers)
                    .publishing(Box::new(move |request| {
                        let assets = assets.clone();
                        Box::pin(async move {
                            // Files are read on a thread that may wait.
                            tokio::task::spawn_blocking(move || assets.serve(&request))
                                .await
                                // The pipeline turns this into a 500.
                                .expect("serving a file failed")
                        })
                    }))
                    .guarded(Box::new(move |request, route| {
                        translator.choose(request, &trusted);
                        // Before CSRF, so that requests it would refuse are counted too.
                        // Where counts are shared the store is waited for, and then
                        // only what passes the CSRF check is counted.
                        let mut counted = None;
                        if let Some(Ok(limit)) = &route.rate_limit {
                            let key = format!(
                                "route:{} {}|{}",
                                route.method,
                                route.path,
                                client_key(request.ctx.client_ip())
                            );
                            match limiter.is_shared() {
                                true => counted = Some((key, *limit)),
                                false => {
                                    limiter.attempt_local(&key, *limit)?;
                                }
                            }
                        }
                        if route.signed {
                            signed.verify(request)?;
                        }
                        if route.csrf {
                            csrf.check(request)?;
                        } else {
                            request.ctx.insert(CsrfExempt);
                        }
                        if !route.auth && counted.is_none() && route.feature.is_none() {
                            return Ok(None);
                        }
                        let (auth, ctx) = (auth.clone(), request.ctx.clone());
                        let (features, feature) = (features.clone(), route.feature.clone());
                        let (authorizer, can) = (authorizer.clone(), route.can.clone());
                        let (limiter, needs_login) = (limiter.clone(), route.auth);
                        Ok(Some(Box::pin(async move {
                            if let Some((key, limit)) = counted {
                                limiter.attempt(&key, limit).await?;
                            }
                            // After the limit and before the login: a page that is
                            // switched off looks like no page at all.
                            if let Some(name) = feature
                                && !features.active(&ctx, &name).await?
                            {
                                return Err(Error::not_found());
                            }
                            if !needs_login {
                                return Ok(());
                            }
                            let identity = auth.identity(&ctx).await?;
                            if identity.is_guest() {
                                return Err(Error::http(401, "You need to be logged in."));
                            }
                            for capability in can {
                                authorizer.authorize(&ctx, &identity, capability).await?;
                            }
                            Ok(())
                        })))
                    })),
            ),
            commands,
            services,
            migrations: Arc::new(migrations),
            seeders: Arc::new(seeders),
            modules: info,
            activation: Arc::new(activation),
        })
    }
}

fn access(contexts: &mut [ModuleContext]) -> Result<Access> {
    let mut access = Access::default();
    for context in contexts {
        let module = context.id;
        for (name, description) in context.capabilities.drain(..) {
            access.capability(module, &name, &description)?;
        }
        for (name, grants, inherits) in context.roles.drain(..) {
            let role = Role {
                module,
                grants,
                inherits,
            };
            access.role(module, &name, role)?;
        }
    }
    Ok(access)
}

// What at most one module may declare.
fn only<T: Copy>(what: &str, contexts: &[ModuleContext], get: fn(&ModuleContext) -> Option<T>) -> Result<Option<T>> {
    let mut declared = contexts.iter().filter_map(|c| Some((c.id, get(c)?)));
    let first = declared.next();
    if let (Some((one, _)), Some((other, _))) = (first, declared.next()) {
        return Err(Error::boot(format!("both {one} and {other} declare a {what}")));
    }
    Ok(first.map(|(_, declared)| declared))
}

// Commands, services, the crontab and systemd units (`config/system.toml`),
// checked now so that a mistake stops the boot.
fn system(builder: &mut ServiceBuilder, config: &Config, root: Option<PathBuf>) -> Result<()> {
    use lynx_system::{
        Audit, CronManager, CronTable, Executor, PermissionManager, ServiceManager, SystemFilesystem, SystemSettings,
        SystemdManager,
    };

    let settings = SystemSettings::from_config(config)?;
    let root = match root {
        Some(root) => std::path::absolute(root),
        None => std::env::current_dir(),
    };
    let root = root.map_err(|e| Error::boot(format!("the application's folder: {e}")))?;
    let owner = match &settings.owner {
        Some(owner) => owner.clone(),
        None => lynx_system::owner_for(&root),
    };
    let (executor, services, log, cron) = (
        settings.executor.clone(),
        settings.services.clone(),
        settings.audit,
        settings.cron,
    );
    // A wrong owner is found now, not by the first cron command.
    CronManager::new(CronTable::memory(""), &owner).map_err(|e| Error::boot(format!("system.cron.owner: {e}")))?;
    let enabled = settings.executor.enabled;
    let policy = settings.filesystem.clone();
    // A wrong owner or group stopped the boot in SystemSettings already.
    let permissions = PermissionManager::new(
        settings.filesystem.clone(),
        settings.owners.clone(),
        settings.groups.clone(),
    )
    .map_err(|e| Error::boot(format!("system.permissions: {e}")))?
    .enabled(enabled);
    builder.instance(SystemRoot {
        root,
        owner: owner.clone(),
    });
    builder.instance(settings);
    builder.singleton(move |b| {
        let audit = Audit::new(Some(b.get::<Hooks>()?), log);
        Ok(Executor::new(executor, audit)?)
    });
    builder.singleton(move |b| Ok(ServiceManager::new(b.get::<Executor>()?, services)));
    builder.singleton(move |b| {
        let executor = b.get::<Executor>()?;
        let audit = executor.audit().clone();
        Ok(CronManager::new(CronTable::user(executor), &owner)?
            .enabled(cron)
            .audit(audit))
    });
    builder.singleton(|b| Ok(SystemdManager::new(b.get::<ServiceManager>()?)));
    builder.singleton(move |b| {
        let audit = b.get::<Executor>()?.audit().clone();
        Ok(SystemFilesystem::new(policy.clone()).enabled(enabled).audit(audit))
    });
    builder.singleton(move |b| Ok(permissions.clone().audit(b.get::<Executor>()?.audit().clone())));
    Ok(())
}

/// The application's folder, absolute, and the name its crontab block and
/// systemd units go by.
#[derive(Clone, Debug)]
pub struct SystemRoot {
    pub root: PathBuf,
    pub owner: String,
}
