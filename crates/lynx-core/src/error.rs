use std::fmt;

/// One error type for the engine, so callers can handle framework failures as a group.
#[derive(Debug)]
pub enum Error {
    /// The application could not be put together. Always found at boot.
    Boot(String),
    /// An HTTP failure whose message is safe to show a client.
    Http { status: u16, message: String },
    /// A 429: the caller may try again in `retry_after` seconds. `limit` is the
    /// number allowed, for the limits a client is told about.
    Throttled { retry_after: u64, limit: Option<u32> },
    /// Anything else. The message is logged, never sent to a client.
    Internal(String),
}

pub type Result<T, E = Error> = std::result::Result<T, E>;

impl Error {
    pub fn boot(message: impl Into<String>) -> Self {
        Self::Boot(message.into())
    }

    pub fn internal(message: impl fmt::Display) -> Self {
        Self::Internal(message.to_string())
    }

    pub fn http(status: u16, message: impl Into<String>) -> Self {
        Self::Http {
            status,
            message: message.into(),
        }
    }

    pub fn not_found() -> Self {
        Self::http(404, "Not Found")
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Boot(message) => write!(f, "boot failed: {message}"),
            Self::Http { status, message } => write!(f, "{status} {message}"),
            Self::Throttled { retry_after, .. } => write!(f, "429 retry after {retry_after}s"),
            Self::Internal(message) => f.write_str(message),
        }
    }
}

impl std::error::Error for Error {}
