use std::future::Future;
use std::sync::Arc;

use lynx_auth::{TokenProvider, UserProvider};
use lynx_console::{Command, Commands, Input};
use lynx_core::{Binder, Filters, HookKey, Hooks, Inject, RequestContext, Result, ServiceBuilder, Services, binder};
use lynx_http::{Request, Response};
use lynx_migration::{Migration, Seeder};
use lynx_queue::{Handler, Job};
use lynx_routing::Route;
use lynx_schedule::ScheduleCollector;
use lynx_template::{SlotData, TemplateHelpers};
use serde_json::{Map, Value};

/// A route handler still waiting for its services.
pub type HandlerBinder = Binder<Request, Result<Response>>;

/// Gets the declared user provider out of the services.
pub(crate) type Users = fn(&mut ServiceBuilder) -> Result<Arc<dyn UserProvider>>;

fn users<P: UserProvider>(builder: &mut ServiceBuilder) -> Result<Arc<dyn UserProvider>> {
    Ok(builder.get::<P>()?)
}

/// Gets the declared token provider out of the services.
pub(crate) type Tokens = fn(&mut ServiceBuilder) -> Result<Arc<dyn TokenProvider>>;

fn tokens<P: TokenProvider>(builder: &mut ServiceBuilder) -> Result<Arc<dyn TokenProvider>> {
    Ok(builder.get::<P>()?)
}

pub(crate) struct SlotDeclaration {
    pub(crate) slot: String,
    pub(crate) template: String,
    pub(crate) priority: i32,
    pub(crate) data: Option<SlotData>,
}

type Deferred<T> = Vec<Box<dyn FnOnce(&mut T) -> Result<()>>>;
type Routes = Vec<Box<dyn FnOnce(&mut RouteCollector)>>;
type CommandDeclarations = Vec<Box<dyn FnOnce(&mut CommandCollector) -> Result<()>>>;
type ScheduleDeclarations = Vec<Box<dyn FnOnce(&mut ScheduleCollector<'_>)>>;
type HookDeclarations = Vec<Box<dyn FnOnce(&mut HookCollector) -> Result<()>>>;
type FilterDeclarations = Vec<Box<dyn FnOnce(&mut FilterCollector) -> Result<()>>>;
type TemplateDeclarations = Vec<Box<dyn FnOnce(&mut TemplateHelpers)>>;
type BootCallbacks = Vec<Box<dyn FnOnce(&Services) -> Result<()>>>;

/// A module's files, gathered at build time by `lynx-build`.
#[derive(Default)]
pub struct Embedded {
    pub migrations: Vec<(&'static str, Migration)>,
    pub seeders: Vec<(&'static str, Seeder)>,
    pub templates: Vec<(&'static str, &'static str)>,
    /// `(language, TOML text)`: `Lang/en.toml` is `("en", ...)`.
    pub translations: Vec<(&'static str, &'static str)>,
    pub assets: Vec<(&'static str, &'static [u8])>,
}

/// Everything a module declares. Nothing takes effect until the engine registers it.
pub struct ModuleContext {
    pub(crate) id: &'static str,
    pub(crate) version: String,
    pub(crate) requires: Vec<(String, String)>,
    pub(crate) config: Map<String, Value>,
    pub(crate) embedded: Embedded,
    pub(crate) services: Deferred<ServiceBuilder>,
    pub(crate) users: Option<Users>,
    pub(crate) tokens: Option<Tokens>,
    pub(crate) capabilities: Vec<(String, String)>,
    pub(crate) roles: Vec<(String, Vec<String>, Vec<String>)>,
    pub(crate) routes: Routes,
    pub(crate) commands: CommandDeclarations,
    pub(crate) jobs: Vec<Handler>,
    pub(crate) imports: Vec<lynx_workflow::Import>,
    pub(crate) mcp: lynx_mcp::Declared,
    pub(crate) schedules: ScheduleDeclarations,
    pub(crate) slots: Vec<SlotDeclaration>,
    pub(crate) hooks: HookDeclarations,
    pub(crate) filters: FilterDeclarations,
    pub(crate) templates: TemplateDeclarations,
    pub(crate) boot: BootCallbacks,
}

impl ModuleContext {
    pub(crate) fn new(id: &'static str) -> Self {
        Self {
            id,
            version: "0.1.0".to_owned(),
            requires: Vec::new(),
            config: Map::new(),
            embedded: Embedded::default(),
            services: Vec::new(),
            users: None,
            tokens: None,
            capabilities: Vec::new(),
            roles: Vec::new(),
            routes: Vec::new(),
            commands: Vec::new(),
            jobs: Vec::new(),
            imports: Vec::new(),
            mcp: lynx_mcp::Declared::default(),
            schedules: Vec::new(),
            slots: Vec::new(),
            hooks: Vec::new(),
            filters: Vec::new(),
            templates: Vec::new(),
            boot: Vec::new(),
        }
    }

    pub fn id(&self) -> &'static str {
        self.id
    }

    pub fn version(&mut self, version: &str) -> &mut Self {
        self.version = version.to_owned();
        self
    }

    /// `constraint` is `*`, an exact `1.2.3`, `^1.2` or `~1.2`.
    pub fn requires(&mut self, module: &str, constraint: &str) -> &mut Self {
        self.requires.push((module.to_owned(), constraint.to_owned()));
        self
    }

    /// A default, read as `<Module>.<key>`. Configuration overrides it.
    pub fn config(&mut self, key: &str, value: impl Into<Value>) -> &mut Self {
        self.config.insert(key.to_owned(), value.into());
        self
    }

    pub fn embedded(&mut self, embedded: Embedded) -> &mut Self {
        self.embedded = embedded;
        self
    }

    pub fn services(&mut self, declare: impl FnOnce(&mut ServiceBuilder) + 'static) -> &mut Self {
        self.services.push(Box::new(|builder| {
            declare(builder);
            Ok(())
        }));
        self
    }

    /// Says that the service `P` is where the application's users are. Only one
    /// module may.
    pub fn user_provider<P: UserProvider>(&mut self) -> &mut Self {
        self.users = Some(users::<P>);
        self
    }

    /// Says that the service `P` knows the application's API tokens, which makes
    /// `Authorization: Bearer` identify a request. Only one module may.
    pub fn token_provider<P: TokenProvider>(&mut self) -> &mut Self {
        self.tokens = Some(tokens::<P>);
        self
    }

    /// Declares something that can be allowed, such as `invoice.void`.
    pub fn capability(&mut self, name: &str, description: &str) -> &mut Self {
        self.capabilities.push((name.to_owned(), description.to_owned()));
        self
    }

    /// Declares a role. `grants` are capabilities, `invoice.*` or `*`; the role
    /// also gets everything the roles in `inherits` grant.
    pub fn role(&mut self, name: &str, grants: &[&str], inherits: &[&str]) -> &mut Self {
        let owned = |names: &[&str]| names.iter().map(|n| (*n).to_owned()).collect();
        self.roles.push((name.to_owned(), owned(grants), owned(inherits)));
        self
    }

    pub fn routes(&mut self, declare: impl FnOnce(&mut RouteCollector) + 'static) -> &mut Self {
        self.routes.push(Box::new(declare));
        self
    }

    pub fn commands(&mut self, declare: impl FnOnce(&mut CommandCollector) -> Result<()> + 'static) -> &mut Self {
        self.commands.push(Box::new(declare));
        self
    }

    /// Says what runs a [`Job`] of this module. The handler takes the job, then
    /// any services as `Arc<Service>`; an error means try again later.
    pub fn job<J: Job, Args>(&mut self, handler: impl Inject<J, Result<()>, Args>) -> &mut Self {
        self.jobs.push(Handler::new(self.id, handler));
        self
    }

    /// Declares a kind of CSV import this module can run. Start one with
    /// `Imports::start`; see `lynx_workflow::Import`.
    pub fn import(&mut self, import: lynx_workflow::Import) -> &mut Self {
        self.imports.push(import);
        self
    }

    /// Offers a tool to MCP clients. See `lynx_mcp`.
    pub fn mcp_tool(&mut self, tool: lynx_mcp::Tool) -> &mut Self {
        self.mcp.tools.push(tool.owned_by(self.id));
        self
    }

    /// Offers a resource to MCP clients.
    pub fn mcp_resource(&mut self, resource: lynx_mcp::Resource) -> &mut Self {
        self.mcp.resources.push(resource.owned_by(self.id));
        self
    }

    /// Offers a prompt to MCP clients.
    pub fn mcp_prompt(&mut self, prompt: lynx_mcp::Prompt) -> &mut Self {
        self.mcp.prompts.push(prompt.owned_by(self.id));
        self
    }

    /// Declares work that runs at set times, when `schedule:run` is called.
    pub fn schedules(&mut self, declare: impl FnOnce(&mut ScheduleCollector<'_>) + 'static) -> &mut Self {
        self.schedules.push(Box::new(declare));
        self
    }

    /// Prints `template` where a layout says `{{ slot("name") }}`.
    pub fn slot(&mut self, slot: &str, template: &str, priority: i32) -> &mut Self {
        self.add_slot(slot, template, priority, None)
    }

    /// A slot partial with data of its own, so it works on any module's page.
    /// `data` takes the request context and any services, and what it returns is
    /// the partial's context. It runs only when a page prints the slot.
    pub fn slot_with<Args>(
        &mut self,
        slot: &str,
        template: &str,
        priority: i32,
        data: impl Inject<RequestContext, Result<Value>, Args>,
    ) -> &mut Self {
        self.add_slot(slot, template, priority, Some(binder(data)))
    }

    fn add_slot(&mut self, slot: &str, template: &str, priority: i32, data: Option<SlotData>) -> &mut Self {
        self.slots.push(SlotDeclaration {
            slot: slot.to_owned(),
            template: template.to_owned(),
            priority,
            data,
        });
        self
    }

    pub fn hooks(&mut self, declare: impl FnOnce(&mut HookCollector) -> Result<()> + 'static) -> &mut Self {
        self.hooks.push(Box::new(declare));
        self
    }

    pub fn filters(&mut self, declare: impl FnOnce(&mut FilterCollector) -> Result<()> + 'static) -> &mut Self {
        self.filters.push(Box::new(declare));
        self
    }

    /// Filters and functions every template can call: `{{ total|money }}`,
    /// `{{ greeting(user.name) }}`. Their output is escaped unless declared `safe()`.
    pub fn templates(&mut self, declare: impl FnOnce(&mut TemplateHelpers) + 'static) -> &mut Self {
        self.templates.push(Box::new(declare));
        self
    }

    /// Runs once every module has registered.
    pub fn on_boot(&mut self, run: impl FnOnce(&Services) -> Result<()> + 'static) -> &mut Self {
        self.boot.push(Box::new(run));
        self
    }
}

pub struct RouteCollector<'a> {
    pub(crate) module: &'static str,
    pub(crate) routes: &'a mut Vec<Route<HandlerBinder>>,
}

macro_rules! verbs {
    ($($name:ident => $method:literal),*) => {$(
        /// The handler takes the request, then any services as `Arc<Service>`.
        pub fn $name<Args>(
            &mut self,
            path: &str,
            handler: impl Inject<Request, Result<Response>, Args>,
        ) -> &mut Route<HandlerBinder> {
            self.add($method, path, handler)
        }
    )*};
}

impl RouteCollector<'_> {
    verbs!(get => "GET", post => "POST", put => "PUT", patch => "PATCH", delete => "DELETE");

    fn add<Args>(
        &mut self,
        method: &'static str,
        path: &str,
        handler: impl Inject<Request, Result<Response>, Args>,
    ) -> &mut Route<HandlerBinder> {
        self.routes.push(Route::new(method, path, self.module, binder(handler)));
        self.routes.last_mut().expect("just pushed")
    }
}

pub struct CommandCollector<'a> {
    pub(crate) module: &'static str,
    pub(crate) commands: &'a mut Commands,
}

impl CommandCollector<'_> {
    /// The handler takes the input, then any services as `Arc<Service>`.
    pub fn add<Args>(&mut self, name: &str, handler: impl Inject<Input, Result<()>, Args>) -> Result<&mut Command> {
        self.commands.add(name, self.module, handler)
    }
}

/// Listeners are tagged with the declaring module. Lower priority runs first.
pub struct HookCollector<'a> {
    pub(crate) module: &'static str,
    pub(crate) hooks: &'a mut Hooks,
}

impl HookCollector<'_> {
    pub fn on<P, F>(&mut self, key: HookKey<P>, priority: i32, listener: F) -> Result<()>
    where
        P: Send + Sync + 'static,
        F: Fn(&RequestContext, &P) -> Result<()> + Send + Sync + 'static,
    {
        self.hooks.on(key, priority, self.module, listener)
    }

    pub fn on_async<P, F, Fut>(&mut self, key: HookKey<P>, priority: i32, listener: F) -> Result<()>
    where
        P: Send + Sync + 'static,
        F: Fn(RequestContext, P) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<()>> + Send + 'static,
    {
        self.hooks.on_async(key, priority, self.module, listener)
    }
}

pub struct FilterCollector<'a> {
    pub(crate) module: &'static str,
    pub(crate) filters: &'a mut Filters,
}

impl FilterCollector<'_> {
    pub fn add<V, F>(&mut self, key: HookKey<V>, priority: i32, listener: F) -> Result<()>
    where
        V: Send + 'static,
        F: Fn(&RequestContext, V) -> Result<V> + Send + Sync + 'static,
    {
        self.filters.add(key, priority, self.module, listener)
    }

    pub fn add_async<V, F, Fut>(&mut self, key: HookKey<V>, priority: i32, listener: F) -> Result<()>
    where
        V: Send + 'static,
        F: Fn(RequestContext, V) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<V>> + Send + 'static,
    {
        self.filters.add_async(key, priority, self.module, listener)
    }
}
