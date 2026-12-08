//! The id a request is known by: in the `X-Request-Id` header of its response
//! and in every log line written while it is handled, so that what a user
//! quotes to support finds the lines that belong to it.

use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use http::HeaderMap;

/// The header the id is read from and sent back in.
pub const REQUEST_ID_HEADER: &str = "x-request-id";

/// Left in the context of every request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RequestId(Arc<str>);

impl RequestId {
    /// A new id: 24 hex characters, the first 8 the time in seconds, so that
    /// ids sort roughly by when they were made. LPHP's ids are made the same way.
    pub fn new() -> Self {
        let seconds = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
        let mut bytes = [0u8; 8];
        let random = match getrandom::fill(&mut bytes) {
            Ok(()) => u64::from_be_bytes(bytes),
            // Without randomness an id still has to be unique in this process.
            Err(_) => {
                static COUNTER: AtomicU64 = AtomicU64::new(0);
                COUNTER.fetch_add(1, Ordering::Relaxed)
            }
        };
        Self(format!("{:08x}{random:016x}", seconds as u32).into())
    }

    /// An id from outside, if it is fit to be one: 8 to 128 of letters, digits
    /// and `. _ : -`, beginning with a letter or digit. It ends up in every log
    /// line, so nothing else is taken.
    pub fn parse(text: &str) -> Option<Self> {
        let bytes = text.as_bytes();
        let fits = (8..=128).contains(&bytes.len())
            && bytes[0].is_ascii_alphanumeric()
            && bytes
                .iter()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'-'));
        fits.then(|| Self(text.into()))
    }

    /// The id a proxy sent, if it sent one usable one.
    pub(crate) fn sent(headers: &HeaderMap) -> Option<Self> {
        let mut values = headers.get_all(REQUEST_ID_HEADER).iter();
        let value = values.next()?;
        if values.next().is_some() {
            return None;
        }
        Self::parse(value.to_str().ok()?)
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl Default for RequestId {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Display for RequestId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_new_id_is_24_hex_characters_and_unique() {
        let (a, b) = (RequestId::new(), RequestId::new());
        assert_eq!(a.as_str().len(), 24);
        assert!(a.as_str().bytes().all(|b| b.is_ascii_hexdigit()));
        assert_ne!(a, b);
        assert!(RequestId::parse(a.as_str()).is_some());
    }

    #[test]
    fn only_a_plain_id_is_taken_from_outside() {
        assert!(RequestId::parse("lb-2f1c:9a.77_x").is_some());
        assert!(RequestId::parse("0123456789abcdef0123456789abcdef").is_some());
        for bad in [
            "short",
            "-leading-dash",
            "has space in it",
            "line\nbreak-here",
            "ünicode-id",
            &"a".repeat(129),
        ] {
            assert!(RequestId::parse(bad).is_none(), "{bad:?}");
        }
    }

    #[test]
    fn two_ids_in_one_request_are_neither() {
        let mut headers = HeaderMap::new();
        headers.append(REQUEST_ID_HEADER, "first-id-123".parse().unwrap());
        assert_eq!(RequestId::sent(&headers).unwrap().as_str(), "first-id-123");
        headers.append(REQUEST_ID_HEADER, "second-id-456".parse().unwrap());
        assert!(RequestId::sent(&headers).is_none());
    }
}
