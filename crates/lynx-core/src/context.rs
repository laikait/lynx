use std::any::{Any, TypeId};
use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

/// Everything that varies from one request (or command) to the next.
///
/// Shared services are never allowed to remember a request: it goes here. The
/// handle is cheap to clone and every clone sees the same values.
#[derive(Clone)]
pub struct RequestContext(Arc<Inner>);

struct Inner {
    id: u64,
    client: OnceLock<IpAddr>,
    values: Mutex<HashMap<TypeId, Arc<dyn Any + Send + Sync>>>,
    depth: Mutex<Vec<(&'static str, usize)>>,
}

static NEXT_ID: AtomicU64 = AtomicU64::new(1);

impl Default for RequestContext {
    fn default() -> Self {
        Self::new()
    }
}

impl RequestContext {
    pub fn new() -> Self {
        Self(Arc::new(Inner {
            id: NEXT_ID.fetch_add(1, Ordering::Relaxed),
            client: OnceLock::new(),
            values: Mutex::default(),
            depth: Mutex::default(),
        }))
    }

    /// Unique within this process.
    pub fn id(&self) -> u64 {
        self.0.id
    }

    /// The address the request came from. `None` outside HTTP, such as in a command.
    pub fn client_ip(&self) -> Option<IpAddr> {
        self.0.client.get().copied()
    }

    /// For the HTTP layer. The first call decides.
    pub fn set_client_ip(&self, address: IpAddr) {
        let _ = self.0.client.set(address);
    }

    /// Stores one value per type, replacing any earlier one.
    pub fn insert<T: Send + Sync + 'static>(&self, value: T) {
        let mut values = self.0.values.lock().unwrap_or_else(|e| e.into_inner());
        values.insert(TypeId::of::<T>(), Arc::new(value));
    }

    /// The value of that type, made first if there is none. `make` must not use the context.
    pub fn get_or_insert_with<T: Send + Sync + 'static>(&self, make: impl FnOnce() -> T) -> Arc<T> {
        let mut values = self.0.values.lock().unwrap_or_else(|e| e.into_inner());
        let value = values.entry(TypeId::of::<T>()).or_insert_with(|| Arc::new(make()));
        value.clone().downcast::<T>().expect("keyed by TypeId")
    }

    pub fn get<T: Send + Sync + 'static>(&self) -> Option<Arc<T>> {
        let values = self.0.values.lock().unwrap_or_else(|e| e.into_inner());
        values
            .get(&TypeId::of::<T>())
            .cloned()
            .and_then(|v| v.downcast::<T>().ok())
    }

    /// Counts one more level of `name`; returns false past `limit`.
    pub(crate) fn enter(&self, name: &'static str, limit: usize) -> bool {
        let mut depth = self.0.depth.lock().unwrap_or_else(|e| e.into_inner());
        match depth.iter_mut().find(|(n, _)| *n == name) {
            Some((_, level)) if *level >= limit => false,
            Some((_, level)) => {
                *level += 1;
                true
            }
            None => {
                depth.push((name, 1));
                true
            }
        }
    }

    pub(crate) fn leave(&self, name: &'static str) {
        let mut depth = self.0.depth.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((_, level)) = depth.iter_mut().find(|(n, _)| *n == name) {
            *level = level.saturating_sub(1);
        }
    }
}
