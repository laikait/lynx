//! What a handler holds: the data as this request sees it, and what it changed.

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex, MutexGuard};

use lynx_core::{Error, Result};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value};

#[derive(Clone)]
pub(crate) enum Change {
    Set(String, Value),
    Forget(String),
}

#[derive(Clone, Default)]
pub(crate) struct State {
    /// The id of the stored record, if there is one.
    pub(crate) id: Option<String>,
    /// Stored data with this request's changes on top.
    pub(crate) data: Map<String, Value>,
    pub(crate) changes: Vec<Change>,
    /// Discard what is stored before applying the changes.
    pub(crate) cleared: bool,
    /// Flashed by the previous request: dropped when this one is saved.
    pub(crate) expiring: BTreeSet<String>,
    /// Flashed by this request: kept for one more.
    pub(crate) flashing: BTreeSet<String>,
    /// Set by `regenerate`: whether the old id should lead to the new one.
    pub(crate) renew: Option<bool>,
    pub(crate) invalidated: bool,
    /// The browser has to be told the id, because a grace period was followed.
    pub(crate) resend: bool,
}

fn writable(key: &str) -> Result<()> {
    if key.starts_with('_') {
        return Err(Error::internal(format!("session key \"{key}\" is reserved")));
    }
    Ok(())
}

/// One request's session. Clones are the same session.
#[derive(Clone)]
pub struct Session(Arc<Mutex<State>>);

impl Session {
    pub(crate) fn new(state: State) -> Self {
        Self(Arc::new(Mutex::new(state)))
    }

    pub(crate) fn state(&self) -> MutexGuard<'_, State> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Absent also when the stored value is not a `T`.
    pub fn get<T: DeserializeOwned>(&self, key: &str) -> Option<T> {
        let value = self.state().data.get(key).cloned()?;
        serde_json::from_value(value).ok()
    }

    pub fn has(&self, key: &str) -> bool {
        self.state().data.contains_key(key)
    }

    /// For the engine: reads a key application code cannot write.
    #[doc(hidden)]
    pub fn reserved<T: DeserializeOwned>(&self, key: &str) -> Option<T> {
        self.get(key)
    }

    /// For the engine: writes a key beginning with `_`.
    #[doc(hidden)]
    pub fn set_reserved(&self, key: &str, value: impl Serialize) -> Result<()> {
        self.put(key, serde_json::to_value(value).map_err(Error::internal)?);
        Ok(())
    }

    /// For the engine: forgets a key application code cannot write.
    #[doc(hidden)]
    pub fn forget_reserved(&self, key: &str) {
        let mut state = self.state();
        state.data.remove(key);
        state.changes.push(Change::Forget(key.to_owned()));
    }

    /// Keep an id here and load the object it names: stored objects go stale.
    /// Keys beginning with `_` are the engine's, so that a key taken from user
    /// input cannot say who is logged in.
    pub fn set(&self, key: &str, value: impl Serialize) -> Result<()> {
        writable(key)?;
        self.put(key, serde_json::to_value(value).map_err(Error::internal)?);
        Ok(())
    }

    fn put(&self, key: &str, value: Value) {
        let mut state = self.state();
        state.expiring.remove(key);
        state.flashing.remove(key);
        state.data.insert(key.to_owned(), value.clone());
        state.changes.push(Change::Set(key.to_owned(), value));
    }

    /// Reserved keys are left as they are.
    pub fn forget(&self, key: &str) {
        if writable(key).is_err() {
            return;
        }
        let mut state = self.state();
        state.flashing.remove(key);
        state.data.remove(key);
        state.changes.push(Change::Forget(key.to_owned()));
    }

    /// For this request and the next.
    pub fn flash(&self, key: &str, value: impl Serialize) -> Result<()> {
        self.set(key, value)?;
        self.state().flashing.insert(key.to_owned());
        Ok(())
    }

    /// For this request only; stored nowhere.
    pub fn now(&self, key: &str, value: impl Serialize) -> Result<()> {
        writable(key)?;
        let value = serde_json::to_value(value).map_err(Error::internal)?;
        self.state().data.insert(key.to_owned(), value);
        Ok(())
    }

    /// Keeps everything flashed to this request for one more.
    pub fn reflash(&self) {
        let mut state = self.state();
        let kept = std::mem::take(&mut state.expiring);
        state.flashing.extend(kept);
    }

    /// Keeps some of it for one more.
    pub fn keep(&self, key: &str) {
        let mut state = self.state();
        if state.expiring.remove(key) {
            state.flashing.insert(key.to_owned());
        }
    }

    /// Discards everything, including what this request never read.
    pub fn clear(&self) {
        let mut state = self.state();
        state.data.clear();
        state.changes.clear();
        state.expiring.clear();
        state.flashing.clear();
        state.cleared = true;
    }

    /// Same data, new id. Requests already in flight with the old id follow it
    /// for the grace period. Do not use this when privileges change.
    pub fn regenerate(&self) {
        self.state().renew.get_or_insert(true);
    }

    /// Same data, new id, and the old id stops working at once. Call this on login
    /// or any other change of privilege, so a planted id gains nothing.
    pub fn regenerate_for_privilege_change(&self) {
        self.state().renew = Some(false);
    }

    /// No data, new id: for logout.
    pub fn invalidate(&self) {
        self.clear();
        let mut state = self.state();
        state.invalidated = true;
        state.renew = None;
    }
}
