//! The ids that tie log lines together. A request has a [`RequestId`]; work a
//! request caused, such as the jobs it queued and the jobs those queued, shares
//! its [`CorrelationId`], so that "what did that request lead to" can be found
//! in the log by one value.

use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

// 24 hex characters, the first 8 the time in seconds, so that ids sort roughly
// by when they were made. LPHP's ids are made the same way.
fn new_id() -> Arc<str> {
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
    format!("{:08x}{random:016x}", seconds as u32).into()
}

// 8 to 128 of letters, digits and `. _ : -`, beginning with a letter or digit.
// An id ends up in every log line, so nothing else is taken from outside.
fn fits(text: &str) -> bool {
    let bytes = text.as_bytes();
    (8..=128).contains(&bytes.len())
        && bytes[0].is_ascii_alphanumeric()
        && bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'-'))
}

macro_rules! id {
    ($(#[$doc:meta])* $name:ident) => {
        $(#[$doc])*
        #[derive(Debug, Clone, PartialEq, Eq, Hash)]
        pub struct $name(Arc<str>);

        impl $name {
            /// A new id: 24 hex characters, the first 8 the time in seconds.
            pub fn new() -> Self {
                Self(new_id())
            }

            /// An id from outside, if it is fit to be one: 8 to 128 of letters,
            /// digits and `. _ : -`, beginning with a letter or digit.
            pub fn parse(text: &str) -> Option<Self> {
                fits(text).then(|| Self(text.into()))
            }

            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl Default for $name {
            fn default() -> Self {
                Self::new()
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&self.0)
            }
        }
    };
}

id! {
    /// The id of one HTTP request, left in its context.
    RequestId
}

id! {
    /// The id shared by a request and the work it caused. A request's is its own
    /// id unless a trusted proxy sent one; a job's is the one it was queued with.
    CorrelationId
}

impl From<&RequestId> for CorrelationId {
    fn from(id: &RequestId) -> Self {
        Self(id.0.clone())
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
        assert!(CorrelationId::parse("lb-2f1c:9a.77_x").is_some());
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
}
