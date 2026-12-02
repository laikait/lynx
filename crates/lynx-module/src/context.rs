use std::future::Future;
use std::sync::Arc;

use lynx_console::{Command, Commands, Input};
use lynx_core::{Filters, HookKey, Hooks, RequestContext, Result, ServiceBuilder, Services};
use lynx_http::{Handler, Request, Response};
use lynx_migration::{Migration, Seeder};
use lynx_routing::Route;
use serde_json::{Map, Value};

type Deferred<T> = Vec<Box<dyn FnOnce(&mut T) -> Result<()>>>;
type Routes = Vec<Box<dyn FnOnce(&mut RouteCollector)>>;
type CommandDeclarations = Vec<Box<dyn FnOnce(&mut CommandCollector) -> Result<()>>>;
type HookDeclarations = Vec<Box<dyn FnOnce(&mut HookCollector) -> Result<()>>>;
type FilterDeclarations = Vec<Box<dyn FnOnce(&mut FilterCollector) -> Result<()>>>;
type BootCallbacks = Vec<Box<dyn FnOnce(&Services) -> Result<()>>>;

/// A module's files, gathered at build time by `lynx-build`.
#[derive(Default)]
pub struct Embedded {
    pub migrations: Vec<(&'static str, Migration)>,
    pub seeders: Vec<(&'static str, Seeder)>,
    pub templates: Vec<(&'static str, &'static str)>,
}

/// Everything a module declares. Nothing takes effect until the engine registers it.
pub struct ModuleContext {
    pub(crate) id: &'static str,
    pub(crate) version: String,
    pub(crate) requires: Vec<(String, String)>,
    pub(crate) config: Map<String, Value>,
    pub(crate) embedded: Embedded,
    pub(crate) services: Deferred<ServiceBuilder>,
    pub(crate) routes: Routes,
    pub(crate) commands: CommandDeclarations,
    pub(crate) slots: Vec<(String, String, i32)>,
    pub(crate) hooks: HookDeclarations,
    pub(crate) filters: FilterDeclarations,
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
            routes: Vec::new(),
            commands: Vec::new(),
            slots: Vec::new(),
            hooks: Vec::new(),
            filters: Vec::new(),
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

    pub fn routes(&mut self, declare: impl FnOnce(&mut RouteCollector) + 'static) -> &mut Self {
        self.routes.push(Box::new(declare));
        self
    }

    pub fn commands(&mut self, declare: impl FnOnce(&mut CommandCollector) -> Result<()> + 'static) -> &mut Self {
        self.commands.push(Box::new(declare));
        self
    }

    /// Prints `template` where a layout says `{{ slot("name") }}`.
    pub fn slot(&mut self, slot: &str, template: &str, priority: i32) -> &mut Self {
        self.slots.push((slot.to_owned(), template.to_owned(), priority));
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

    /// Runs once every module has registered.
    pub fn on_boot(&mut self, run: impl FnOnce(&Services) -> Result<()> + 'static) -> &mut Self {
        self.boot.push(Box::new(run));
        self
    }
}

pub struct RouteCollector<'a> {
    pub(crate) module: &'static str,
    pub(crate) routes: &'a mut Vec<Route<Handler>>,
}

macro_rules! verbs {
    ($($name:ident => $method:literal),*) => {$(
        pub fn $name<F, Fut>(&mut self, path: &str, handler: F) -> &mut Route<Handler>
        where
            F: Fn(Request) -> Fut + Send + Sync + 'static,
            Fut: Future<Output = Result<Response>> + Send + 'static,
        {
            self.add($method, path, handler)
        }
    )*};
}

impl RouteCollector<'_> {
    verbs!(get => "GET", post => "POST", put => "PUT", patch => "PATCH", delete => "DELETE");

    fn add<F, Fut>(&mut self, method: &'static str, path: &str, handler: F) -> &mut Route<Handler>
    where
        F: Fn(Request) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<Response>> + Send + 'static,
    {
        let handler: Handler = Arc::new(move |request| Box::pin(handler(request)));
        self.routes.push(Route::new(method, path, self.module, handler));
        self.routes.last_mut().expect("just pushed")
    }
}

pub struct CommandCollector<'a> {
    pub(crate) module: &'static str,
    pub(crate) commands: &'a mut Commands,
}

impl CommandCollector<'_> {
    pub fn add<F, Fut>(&mut self, name: &str, handler: F) -> Result<&mut Command>
    where
        F: Fn(Input) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<()>> + Send + 'static,
    {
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
