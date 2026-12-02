//! The limits on password guessing, as LPHP has them. Only failures count.

use std::net::IpAddr;

use lynx_core::{Config, Error, Result};
use lynx_security::{Limit, RateLimiter, client_key};

/// `auth.throttle.*`.
#[derive(Clone, Copy)]
pub struct Throttle {
    /// One address guessing one account. The right password clears it.
    per_login_ip: Limit,
    /// One address trying a list of accounts.
    per_ip: Limit,
    /// Many addresses guessing one account. Loose, because somebody could use it
    /// to lock another person out.
    per_login: Limit,
}

impl Throttle {
    /// `None` when turned off. A limit that cannot be read stops the boot, rather
    /// than leaving logins unlimited.
    pub fn from_config(config: &Config) -> Result<Option<Self>> {
        if !config.bool("auth.throttle.enabled", true) {
            return Ok(None);
        }
        let limit = |name: &str, default: &str| {
            let key = format!("auth.throttle.{name}");
            let text = match config.get(&key) {
                None => default,
                Some(value) => value
                    .as_str()
                    .ok_or_else(|| Error::boot(format!("{key} must be a string such as \"{default}\"")))?,
            };
            Limit::parse(text).map_err(|e| Error::boot(format!("{key}: {e}")))
        };
        Ok(Some(Self {
            per_login_ip: limit("per_login_ip", "5/15m")?,
            per_ip: limit("per_ip", "30/15m")?,
            per_login: limit("per_login", "100/1h")?,
        }))
    }

    // Without a client address, as in a command, only the per-login limit applies.
    pub(crate) fn keys(&self, login: &str, address: Option<IpAddr>) -> Keys {
        let who = login.trim().to_lowercase();
        let mut keys = vec![("per_login", format!("login:{who}"), self.per_login)];
        if address.is_some() {
            let from = client_key(address);
            // The address goes first: it cannot hold the separator, a login can.
            keys.push(("per_login_ip", format!("login-pair:{from}|{who}"), self.per_login_ip));
            keys.push(("per_ip", format!("login-ip:{from}"), self.per_ip));
        }
        Keys(keys)
    }
}

// The counters one login attempt touches: limit name, key, limit.
pub(crate) struct Keys(Vec<(&'static str, String, Limit)>);

impl Keys {
    pub(crate) fn limits(&self) -> Vec<(&str, Limit)> {
        self.0.iter().map(|(_, key, limit)| (key.as_str(), *limit)).collect()
    }

    pub(crate) fn name(&self, index: usize) -> &'static str {
        self.0[index].0
    }

    pub(crate) fn succeeded(&self, limiter: &RateLimiter) {
        for (name, key, _) in &self.0 {
            if *name == "per_login_ip" {
                limiter.clear(key);
            } else {
                limiter.give_back(key);
            }
        }
    }

    pub(crate) fn give_back(&self, limiter: &RateLimiter) {
        for (_, key, _) in &self.0 {
            limiter.give_back(key);
        }
    }
}
