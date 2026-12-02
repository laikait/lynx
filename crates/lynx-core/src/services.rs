//! Typed singletons, all built at boot, so a missing or circular dependency
//! stops the application instead of failing a request.

use std::any::{Any, TypeId, type_name};
use std::collections::HashMap;
use std::sync::Arc;

use crate::{Error, Result};

type Instance = Arc<dyn Any + Send + Sync>;
type Factory = Box<dyn FnOnce(&mut ServiceBuilder) -> Result<Instance> + Send>;

#[derive(Default)]
pub struct ServiceBuilder {
    built: HashMap<TypeId, Instance>,
    pending: HashMap<TypeId, (Factory, &'static str)>,
    order: Vec<TypeId>,
    building: Vec<&'static str>,
}

impl ServiceBuilder {
    pub fn instance<T: Send + Sync + 'static>(&mut self, value: T) {
        self.shared(Arc::new(value));
    }

    /// An instance something else already holds.
    pub fn shared<T: Send + Sync + 'static>(&mut self, value: Arc<T>) {
        self.pending.remove(&TypeId::of::<T>());
        self.built.insert(TypeId::of::<T>(), value);
    }

    /// A later registration for the same type replaces an earlier one.
    pub fn singleton<T, F>(&mut self, factory: F)
    where
        T: Send + Sync + 'static,
        F: FnOnce(&mut ServiceBuilder) -> Result<T> + Send + 'static,
    {
        let id = TypeId::of::<T>();
        self.built.remove(&id);
        let boxed: Factory = Box::new(move |builder| Ok(Arc::new(factory(builder)?) as Instance));
        self.pending.insert(id, (boxed, type_name::<T>()));
        self.order.push(id);
    }

    /// For factories: another service, built first if need be.
    pub fn get<T: Send + Sync + 'static>(&mut self) -> Result<Arc<T>> {
        let id = TypeId::of::<T>();
        self.build_id(id, type_name::<T>())?;
        Ok(self.built[&id].clone().downcast::<T>().expect("keyed by TypeId"))
    }

    fn build_id(&mut self, id: TypeId, name: &'static str) -> Result<()> {
        if self.built.contains_key(&id) {
            return Ok(());
        }
        if self.building.contains(&name) {
            return Err(Error::boot(format!(
                "circular services: {} -> {name}",
                self.building.join(" -> ")
            )));
        }
        let Some((factory, name)) = self.pending.remove(&id) else {
            return Err(Error::boot(format!("no service is registered for {name}")));
        };
        self.building.push(name);
        let instance = factory(self);
        self.building.pop();
        self.built.insert(id, instance?);
        Ok(())
    }

    pub fn build(mut self) -> Result<Services> {
        for id in std::mem::take(&mut self.order) {
            if let Some((_, name)) = self.pending.get(&id) {
                let name = *name;
                self.build_id(id, name)?;
            }
        }
        Ok(Services {
            built: Arc::new(self.built),
        })
    }
}

/// Immutable after boot; clones share the same instances.
#[derive(Clone, Default)]
pub struct Services {
    built: Arc<HashMap<TypeId, Instance>>,
}

impl Services {
    pub fn get<T: Send + Sync + 'static>(&self) -> Result<Arc<T>> {
        self.built
            .get(&TypeId::of::<T>())
            .cloned()
            .and_then(|v| v.downcast::<T>().ok())
            .ok_or_else(|| Error::internal(format!("no service is registered for {}", type_name::<T>())))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Repo(u8);
    struct Service(Arc<Repo>);

    #[test]
    fn dependencies_are_built_whatever_the_registration_order() {
        let mut builder = ServiceBuilder::default();
        builder.singleton(|b| Ok(Service(b.get::<Repo>()?)));
        builder.singleton(|_| Ok(Repo(7)));

        let services = builder.build().unwrap();

        assert_eq!(services.get::<Service>().unwrap().0.0, 7);
    }

    #[test]
    fn a_missing_dependency_fails_the_boot() {
        let mut builder = ServiceBuilder::default();
        builder.singleton(|b| Ok(Service(b.get::<Repo>()?)));

        assert!(matches!(builder.build(), Err(Error::Boot(_))));
    }
}
