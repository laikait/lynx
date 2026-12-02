//! Hooks announce that something happened; filters transform a value.
//!
//! Listeners run lowest priority first, then in registration order. Both
//! registries are built during boot and are immutable afterwards.

use std::any::{Any, TypeId};
use std::collections::HashMap;
use std::future::Future;
use std::marker::PhantomData;
use std::sync::Arc;

use futures_util::future::BoxFuture;

use crate::{Error, RequestContext, Result};

pub const MAX_DEPTH: usize = 64;

/// A public extension point: its name, and the type that travels through it.
pub struct HookKey<T> {
    name: &'static str,
    payload: PhantomData<fn(T) -> T>,
}

impl<T> HookKey<T> {
    pub const fn new(name: &'static str) -> Self {
        Self {
            name,
            payload: PhantomData,
        }
    }

    pub const fn name(&self) -> &'static str {
        self.name
    }
}

impl<T> Clone for HookKey<T> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<T> Copy for HookKey<T> {}

struct Listener<L> {
    priority: i32,
    module: &'static str,
    call: L,
}

struct Chain {
    payload: TypeId,
    // Vec<Listener<L>> for the one L this payload type uses.
    listeners: Box<dyn Any + Send + Sync>,
}

#[derive(Default)]
struct Registry {
    chains: HashMap<&'static str, Chain>,
}

impl Registry {
    fn add<L: Send + Sync + 'static>(
        &mut self,
        name: &'static str,
        payload: TypeId,
        listener: Listener<L>,
    ) -> Result<()> {
        let chain = self.chains.entry(name).or_insert_with(|| Chain {
            payload,
            listeners: Box::new(Vec::<Listener<L>>::new()),
        });
        let mismatch = || {
            Error::boot(format!(
                "module \"{}\" listens to \"{name}\" with a different payload type",
                listener.module
            ))
        };
        if chain.payload != payload {
            return Err(mismatch());
        }
        let Some(list) = chain.listeners.downcast_mut::<Vec<Listener<L>>>() else {
            return Err(mismatch());
        };
        // Insert after every listener of the same or lower priority: stable order.
        let at = list.partition_point(|l| l.priority <= listener.priority);
        list.insert(at, listener);
        Ok(())
    }

    fn listeners<L: 'static>(&self, name: &str, payload: TypeId) -> Option<&Vec<Listener<L>>> {
        let chain = self.chains.get(name)?;
        if chain.payload != payload {
            return None;
        }
        chain.listeners.downcast_ref()
    }
}

type SyncHook<P> = Box<dyn Fn(&RequestContext, &P) -> Result<()> + Send + Sync>;
type AsyncHook<P> = Box<dyn Fn(RequestContext, P) -> BoxFuture<'static, Result<()>> + Send + Sync>;

enum HookFn<P> {
    Sync(SyncHook<P>),
    Async(AsyncHook<P>),
}

type SharedHook<P> = Arc<HookFn<P>>;

#[derive(Default)]
pub struct Hooks {
    registry: Registry,
}

impl Hooks {
    pub fn on<P, F>(&mut self, key: HookKey<P>, priority: i32, module: &'static str, listener: F) -> Result<()>
    where
        P: Send + Sync + 'static,
        F: Fn(&RequestContext, &P) -> Result<()> + Send + Sync + 'static,
    {
        self.add(key, priority, module, Arc::new(HookFn::Sync(Box::new(listener))))
    }

    pub fn on_async<P, F, Fut>(
        &mut self,
        key: HookKey<P>,
        priority: i32,
        module: &'static str,
        listener: F,
    ) -> Result<()>
    where
        P: Send + Sync + 'static,
        F: Fn(RequestContext, P) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<()>> + Send + 'static,
    {
        let boxed = move |ctx, payload| -> BoxFuture<'static, Result<()>> { Box::pin(listener(ctx, payload)) };
        self.add(key, priority, module, Arc::new(HookFn::Async(Box::new(boxed))))
    }

    fn add<P: 'static>(
        &mut self,
        key: HookKey<P>,
        priority: i32,
        module: &'static str,
        call: SharedHook<P>,
    ) -> Result<()> {
        self.registry
            .add(key.name, TypeId::of::<P>(), Listener { priority, module, call })
    }

    /// Lets a caller skip building a payload nobody will read.
    pub fn has<P: 'static>(&self, key: HookKey<P>) -> bool {
        self.registry
            .listeners::<SharedHook<P>>(key.name, TypeId::of::<P>())
            .is_some()
    }

    pub async fn fire<P: Clone + Send + Sync + 'static>(
        &self,
        key: HookKey<P>,
        ctx: &RequestContext,
        payload: &P,
    ) -> Result<()> {
        let Some(listeners) = self.registry.listeners::<SharedHook<P>>(key.name, TypeId::of::<P>()) else {
            return Ok(());
        };
        let _level = Level::enter(ctx, key.name)?;
        for listener in listeners {
            match &*listener.call {
                HookFn::Sync(call) => call(ctx, payload)?,
                HookFn::Async(call) => call(ctx.clone(), payload.clone()).await?,
            }
        }
        Ok(())
    }
}

type SyncFilter<V> = Box<dyn Fn(&RequestContext, V) -> Result<V> + Send + Sync>;
type AsyncFilter<V> = Box<dyn Fn(RequestContext, V) -> BoxFuture<'static, Result<V>> + Send + Sync>;

enum FilterFn<V> {
    Sync(SyncFilter<V>),
    Async(AsyncFilter<V>),
}

type SharedFilter<V> = Arc<FilterFn<V>>;

#[derive(Default)]
pub struct Filters {
    registry: Registry,
}

impl Filters {
    pub fn add<V, F>(&mut self, key: HookKey<V>, priority: i32, module: &'static str, listener: F) -> Result<()>
    where
        V: Send + 'static,
        F: Fn(&RequestContext, V) -> Result<V> + Send + Sync + 'static,
    {
        self.push(key, priority, module, Arc::new(FilterFn::Sync(Box::new(listener))))
    }

    pub fn add_async<V, F, Fut>(
        &mut self,
        key: HookKey<V>,
        priority: i32,
        module: &'static str,
        listener: F,
    ) -> Result<()>
    where
        V: Send + 'static,
        F: Fn(RequestContext, V) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<V>> + Send + 'static,
    {
        let boxed = move |ctx, value| -> BoxFuture<'static, Result<V>> { Box::pin(listener(ctx, value)) };
        self.push(key, priority, module, Arc::new(FilterFn::Async(Box::new(boxed))))
    }

    fn push<V: 'static>(
        &mut self,
        key: HookKey<V>,
        priority: i32,
        module: &'static str,
        call: SharedFilter<V>,
    ) -> Result<()> {
        self.registry
            .add(key.name, TypeId::of::<V>(), Listener { priority, module, call })
    }

    pub fn has<V: 'static>(&self, key: HookKey<V>) -> bool {
        self.registry
            .listeners::<SharedFilter<V>>(key.name, TypeId::of::<V>())
            .is_some()
    }

    pub async fn apply<V: Send + 'static>(&self, key: HookKey<V>, ctx: &RequestContext, mut value: V) -> Result<V> {
        let Some(listeners) = self.registry.listeners::<SharedFilter<V>>(key.name, TypeId::of::<V>()) else {
            return Ok(value);
        };
        let _level = Level::enter(ctx, key.name)?;
        for listener in listeners {
            value = match &*listener.call {
                FilterFn::Sync(call) => call(ctx, value)?,
                FilterFn::Async(call) => call(ctx.clone(), value).await?,
            };
        }
        Ok(value)
    }
}

/// Releases the depth counter even if a listener fails or the future is dropped.
struct Level<'a> {
    ctx: &'a RequestContext,
    name: &'static str,
}

impl<'a> Level<'a> {
    fn enter(ctx: &'a RequestContext, name: &'static str) -> Result<Self> {
        if !ctx.enter(name, MAX_DEPTH) {
            return Err(Error::internal(format!(
                "\"{name}\" recursed more than {MAX_DEPTH} levels"
            )));
        }
        Ok(Self { ctx, name })
    }
}

impl Drop for Level<'_> {
    fn drop(&mut self) {
        self.ctx.leave(self.name);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TOTAL: HookKey<String> = HookKey::new("invoice.total");

    #[tokio::test]
    async fn lower_priority_runs_first_and_ties_keep_registration_order() {
        let mut filters = Filters::default();
        for (priority, mark) in [(20, "c"), (10, "a"), (10, "b")] {
            filters.add(TOTAL, priority, "Test", move |_, v| Ok(v + mark)).unwrap();
        }
        filters
            .add_async(TOTAL, 30, "Test", |_, v: String| async move { Ok(v + "d") })
            .unwrap();

        let value = filters
            .apply(TOTAL, &RequestContext::new(), String::new())
            .await
            .unwrap();

        assert_eq!(value, "abcd");
    }

    #[test]
    fn a_second_payload_type_under_one_name_is_refused() {
        const OTHER: HookKey<u32> = HookKey::new("invoice.total");
        let mut filters = Filters::default();
        filters.add(TOTAL, 10, "A", |_, v| Ok(v)).unwrap();

        assert!(filters.add(OTHER, 10, "B", |_, v| Ok(v)).is_err());
    }

    #[tokio::test]
    async fn runaway_recursion_stops_with_an_error() {
        let ctx = RequestContext::new();
        for _ in 0..MAX_DEPTH {
            assert!(ctx.enter("loop", MAX_DEPTH));
        }
        assert!(Level::enter(&ctx, "loop").is_err());
    }
}
