//! Remembering the browsers that have logged in to an account, so that strangers
//! filling the account's login limit do not shut its owner out. LPHP has no such
//! thing.
//!
//! The cookie logs nobody in and says nothing but "this browser once knew the
//! password of that login". It is signed, and bound to the login without naming
//! it. It cannot be withdrawn from one browser: whoever holds a copy gets the
//! guesses a known device is allowed until it expires or the key changes.

use std::time::{SystemTime, UNIX_EPOCH};

use hmac::{Hmac, Mac};
use lynx_core::{Config, RequestContext, Result};
use lynx_http::{Cookie, Cookies, Response, header};
use sha2::Sha256;

use crate::key::{mac, random};

const COOKIE: &str = "known-device";
// What a signature is bound to, so it is never valid as anything else.
const PURPOSE: &[u8] = b"known-device\0";
const LIFETIME: u64 = 90 * 86400;
const ID_BYTES: usize = 16;

// A token to hand the browser with the response.
struct Remember(String);

/// The known-device service. It does nothing without `security.key`, or when
/// `auth.throttle.known_devices` is false.
pub struct KnownDevices {
    key: Option<Hmac<Sha256>>,
    /// The cookie without its value.
    cookie: Cookie,
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

// As the login throttle names an account.
fn normalised(login: &str) -> String {
    login.trim().to_lowercase()
}

impl KnownDevices {
    pub fn from_config(config: &Config) -> Result<Self> {
        let wanted = config.bool("auth.throttle.enabled", true) && config.bool("auth.throttle.known_devices", true);
        let key = config
            .str("security.key")
            .filter(|k| wanted && !k.is_empty())
            .map(mac)
            .transpose()?;
        // Follows the session cookie: both depend on HTTPS.
        let secure = config.bool("session.cookie.secure", true);
        let name = if secure {
            format!("__Host-{COOKIE}")
        } else {
            COOKIE.to_owned()
        };
        let mut cookie = Cookie::new(name, "");
        cookie.secure = secure;
        cookie.max_age = Some(LIFETIME);
        Ok(Self { key, cookie })
    }

    pub fn cookie_name(&self) -> &str {
        &self.cookie.name
    }

    /// The id of this browser, if it holds a valid token for `login`.
    pub fn presented(&self, ctx: &RequestContext, login: &str) -> Option<String> {
        let cookies = ctx.get::<Cookies>()?;
        self.read(cookies.get(&self.cookie.name)?, login, now())
    }

    /// Asks for this browser to be remembered for `login`, which it has just
    /// shown the password of. A browser already known keeps its id.
    pub fn remember(&self, ctx: &RequestContext, login: &str) -> Result<()> {
        if self.key.is_none() {
            return Ok(());
        }
        let id = match self.presented(ctx, login) {
            Some(id) => id,
            None => random::<ID_BYTES>()?.iter().map(|b| format!("{b:02x}")).collect(),
        };
        if let Some(token) = self.issue(&id, login, now().saturating_add(LIFETIME)) {
            ctx.insert(Remember(token));
        }
        Ok(())
    }

    /// Hands the browser its token. The engine calls this.
    pub fn commit(&self, ctx: &RequestContext, mut response: Response) -> Result<Response> {
        let Some(remember) = ctx.get::<Remember>() else {
            return Ok(response);
        };
        if response.status.is_server_error() {
            return Ok(response);
        }
        // The token is for one browser.
        response
            .headers
            .entry(header::CACHE_CONTROL)
            .or_insert(header::HeaderValue::from_static("no-store"));
        let mut cookie = self.cookie.clone();
        cookie.value = remember.0.clone();
        response.with_cookie(&cookie)
    }

    fn signature(&self, id: &str, expires: u64, login: &str) -> Option<Hmac<Sha256>> {
        let mut mac = self.key.clone()?;
        mac.update(PURPOSE);
        // The login goes last: it is the one part that may hold the separator.
        mac.update(format!("{id}\0{expires}\0{}", normalised(login)).as_bytes());
        Some(mac)
    }

    // `id.expires.signature`.
    fn issue(&self, id: &str, login: &str, expires: u64) -> Option<String> {
        let signature = self.signature(id, expires, login)?.finalize().into_bytes();
        let signature: String = signature.iter().map(|b| format!("{b:02x}")).collect();
        Some(format!("{id}.{expires}.{signature}"))
    }

    // Only a token exactly as `issue` writes it: compared whole, and in constant
    // time as far as the signature goes.
    fn read(&self, token: &str, login: &str, at: u64) -> Option<String> {
        let mut parts = token.split('.');
        let (id, expires, signature, None) = (parts.next()?, parts.next()?, parts.next()?, parts.next()) else {
            return None;
        };
        let plain = id.len() == ID_BYTES * 2 && id.bytes().all(|b| b.is_ascii_hexdigit());
        let expires: u64 = expires.parse().ok().filter(|_| plain)?;
        if expires <= at {
            return None;
        }
        let signature = crate::csrf::unhex(signature)?;
        self.signature(id, expires, login)?
            .verify_slice(&signature)
            .ok()
            .map(|()| id.to_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::generate_key;

    fn devices(settings: &[(&str, serde_json::Value)]) -> KnownDevices {
        let mut config = Config::default();
        config.set("security.key", generate_key().unwrap());
        for (key, value) in settings {
            config.set(key, value.clone());
        }
        KnownDevices::from_config(&config).unwrap()
    }

    #[test]
    fn a_token_holds_for_its_login_until_it_expires() {
        let devices_here = devices(&[]);
        let id = "0123456789abcdef0123456789abcdef";
        let token = devices_here.issue(id, " Ada@Example.test", 1000).unwrap();
        let read = |token: &str, login: &str, at| devices_here.read(token, login, at);

        assert_eq!(read(&token, "ada@example.test", 999).as_deref(), Some(id));
        assert_eq!(read(&token, "ada@example.test", 1000), None);
        assert_eq!(read(&token, "bob@example.test", 999), None);
        assert_eq!(devices(&[]).read(&token, "ada@example.test", 999), None, "another key");
        assert!(
            !token.to_lowercase().contains("ada@example"),
            "the login is not in the token"
        );

        // Any change at all, and anything that is no token.
        for at in 0..token.len() {
            assert_eq!(read(&token[..at], "ada@example.test", 999), None, "cut at {at}");
            let mut changed = token.clone().into_bytes();
            changed[at] = if changed[at] == b'1' { b'2' } else { b'1' };
            let changed = String::from_utf8(changed).unwrap();
            assert_eq!(read(&changed, "ada@example.test", 999), None, "{changed}");
        }
        for bad in ["", "..", "a.b.c", "é.1.00", &format!("{token}.x")] {
            assert_eq!(read(bad, "ada@example.test", 999), None, "{bad}");
        }
    }

    #[test]
    fn nothing_is_issued_without_a_key_or_when_turned_off() {
        let none = KnownDevices::from_config(&Config::default()).unwrap();
        for devices in [
            none,
            devices(&[("auth.throttle.known_devices", false.into())]),
            devices(&[("auth.throttle.enabled", false.into())]),
        ] {
            assert_eq!(devices.issue("id", "ada", 1000), None);
        }
        assert_eq!(devices(&[]).cookie_name(), "__Host-known-device");
        let plain = devices(&[("session.cookie.secure", false.into())]);
        assert_eq!(plain.cookie_name(), "known-device");
    }
}
