use std::collections::BTreeMap;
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
    /// Data from outside that does not have the shape asked for. A 400, and the
    /// client is told what is wrong with it.
    Invalid(Invalid),
    /// A row that had to be unique was there already. A 409; the message is
    /// logged, never sent to a client.
    Duplicate(String),
    /// A row was changed, or deleted, by somebody else after it was read, and a
    /// write that would have overwritten that was refused. A 409: the client is
    /// told to reload and try again. The message is logged.
    Stale(String),
    /// A deadlock, a serialization failure, or a row lock not got in time
    /// (as with `NOWAIT`): running the transaction again from the start can
    /// succeed. Retried by
    /// `Database::transaction` when it was given retries. The message is
    /// logged, never sent to a client.
    Conflict(String),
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
            Self::Invalid(problems) => problems.fmt(f),
            Self::Duplicate(message) | Self::Stale(message) | Self::Conflict(message) | Self::Internal(message) => {
                f.write_str(message)
            }
        }
    }
}

impl std::error::Error for Error {}

/// What is wrong with some data, by the path of each field, such as
/// `contacts.2.email`. The messages are safe to show whoever sent it, and never
/// repeat what was sent.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Invalid(BTreeMap<String, Vec<String>>);

impl Invalid {
    pub fn add(&mut self, field: &str, message: impl Into<String>) {
        self.0.entry(field.to_owned()).or_default().push(message.into());
    }

    pub fn fields(&self) -> &BTreeMap<String, Vec<String>> {
        &self.0
    }

    /// The number of messages.
    pub fn len(&self) -> usize {
        self.0.values().map(Vec::len).sum()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

/// One line: `age must be at least 18; name is required`.
impl fmt::Display for Invalid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut separator = "";
        for (field, messages) in &self.0 {
            for message in messages {
                f.write_str(separator)?;
                separator = "; ";
                // An empty path is the data as a whole.
                if !field.is_empty() {
                    write!(f, "{field} ")?;
                }
                f.write_str(message)?;
            }
        }
        Ok(())
    }
}
