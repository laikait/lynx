//! Reading the `Cookie` header and writing `Set-Cookie`.

use std::fmt;

use http::header::{COOKIE, HeaderMap};
use lynx_core::{Cipher, Error, Result};

/// The cookies a request arrived with. The pipeline puts them in the request
/// context, so code that only has the context can read them.
#[derive(Default)]
pub struct Cookies(Vec<(String, String)>);

impl Cookies {
    pub fn parse(headers: &HeaderMap) -> Self {
        let pairs = headers
            .get_all(COOKIE)
            .iter()
            .filter_map(|header| header.to_str().ok())
            .flat_map(|header| header.split(';'))
            .filter_map(|pair| pair.split_once('='))
            .map(|(name, value)| (name.trim().to_owned(), value.trim().to_owned()));
        Self(pairs.collect())
    }

    /// The first cookie of that name.
    pub fn get(&self, name: &str) -> Option<&str> {
        self.0.iter().find(|(n, _)| n == name).map(|(_, v)| v.as_str())
    }

    /// A cookie made by [`Cookie::encrypted`], decrypted. `None` when it is
    /// missing, was changed, was copied from another cookie, or was made
    /// with a key this application no longer has.
    pub fn decrypted(&self, cipher: &(impl Cipher + ?Sized), name: &str) -> Option<String> {
        let value = self.get(name).filter(|value| !value.is_empty())?;
        cipher.open(value, &purpose(name))
    }
}

/// What an encrypted cookie's value is bound to: its name, so that a value
/// cannot be moved from one cookie to another.
fn purpose(name: &str) -> String {
    format!("cookie.{name}")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SameSite {
    Strict,
    Lax,
    None,
}

/// A cookie to send. `Secure`, `HttpOnly`, `SameSite=Lax` and `Path=/` unless changed.
#[derive(Clone)]
pub struct Cookie {
    pub name: String,
    pub value: String,
    pub path: String,
    pub domain: Option<String>,
    /// Seconds. Absent means until the browser closes; zero removes the cookie.
    pub max_age: Option<u64>,
    pub secure: bool,
    pub http_only: bool,
    pub same_site: SameSite,
}

// Without the value, which for the session cookie is the way into the session.
impl fmt::Debug for Cookie {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Cookie")
            .field("name", &self.name)
            .field("path", &self.path)
            .field("domain", &self.domain)
            .field("max_age", &self.max_age)
            .field("secure", &self.secure)
            .field("http_only", &self.http_only)
            .field("same_site", &self.same_site)
            .finish_non_exhaustive()
    }
}

impl Cookie {
    pub fn new(name: impl Into<String>, value: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            value: value.into(),
            path: "/".to_owned(),
            domain: None,
            max_age: None,
            secure: true,
            http_only: true,
            same_site: SameSite::Lax,
        }
    }

    /// A cookie whose value the browser can neither read nor change. Read it
    /// back with [`Cookies::decrypted`] or `Request::decrypted_cookie`.
    ///
    /// It is the value that is protected, not the cookie: a browser can still
    /// delete it, or send back an older value it kept until that expires. An
    /// expiry inside the value is the caller's to add when that matters.
    /// Fails without `security.key`, rather than sending the value as it is.
    pub fn encrypted(cipher: &(impl Cipher + ?Sized), name: impl Into<String>, value: &str) -> Result<Self> {
        let name = name.into();
        let sealed = cipher.seal(value, &purpose(&name))?;
        Ok(Self::new(name, sealed))
    }

    /// The header value. Refuses anything that could add an attribute or a header.
    pub(crate) fn header(&self) -> Result<String> {
        let token = |c: char| c.is_ascii_graphic() && !"()<>@,;:\\\"/[]?={}".contains(c);
        let value = |c: char| c.is_ascii_graphic() && !"\",;\\".contains(c);
        let attribute = |c: char| (c == ' ' || c.is_ascii_graphic()) && c != ';';
        let valid = !self.name.is_empty()
            && self.name.chars().all(token)
            && self.value.chars().all(value)
            && self.path.chars().all(attribute)
            && self.domain.iter().all(|d| d.chars().all(attribute));
        if !valid {
            return Err(Error::internal(format!(
                "cookie \"{}\" has a character that is not allowed",
                self.name.escape_debug()
            )));
        }

        let mut header = format!("{}={}; Path={}", self.name, self.value, self.path);
        if let Some(domain) = &self.domain {
            header.push_str(&format!("; Domain={domain}"));
        }
        if let Some(max_age) = self.max_age {
            header.push_str(&format!("; Max-Age={max_age}"));
        }
        if self.secure {
            header.push_str("; Secure");
        }
        if self.http_only {
            header.push_str("; HttpOnly");
        }
        header.push_str(match self.same_site {
            SameSite::Strict => "; SameSite=Strict",
            SameSite::Lax => "; SameSite=Lax",
            SameSite::None => "; SameSite=None",
        });
        Ok(header)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_output_leaves_the_value_out() {
        let shown = format!("{:?}", Cookie::new("session", "hunter2"));
        assert!(shown.contains("session") && !shown.contains("hunter2"), "{shown}");
    }

    #[test]
    fn safe_by_default_and_closed_to_injection() {
        assert_eq!(
            Cookie::new("session", "abc").header().unwrap(),
            "session=abc; Path=/; Secure; HttpOnly; SameSite=Lax"
        );
        for (name, value) in [
            ("a b", "v"),
            ("a", "v; Domain=evil"),
            ("a", "v\r\nSet-Cookie: x=1"),
            ("", "v"),
        ] {
            assert!(Cookie::new(name, value).header().is_err(), "{name:?} {value:?}");
        }
    }
}
