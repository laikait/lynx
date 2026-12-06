//! A request that is sent twice runs once. A client that timed out and tries
//! again with the same `Idempotency-Key` header is given the first answer back,
//! so a payment is not taken twice and an order is not placed twice.
//!
//! A route asks for it with `.idempotent()`. Without the header the request runs
//! as usual. With it:
//!
//! - the first request runs, and its answer is kept for `idempotency.ttl_hours`;
//! - the same key again, by the same caller, gets that answer with
//!   `Idempotency-Replayed: true`, and the handler does not run;
//! - the same key while the first request is still running is a 409;
//! - the same key for a different request (another route, query or body) is a 422;
//! - a request that failed (an error, or a 5xx) lets the key go, so retrying runs it again.
//!
//! A key belongs to whoever made it: the logged-in user, or the client's address
//! for a guest, so a key somebody else guessed returns nothing. The answer is stored
//! encrypted when there is a `security.key`, and never includes `Set-Cookie`.
//! `idempotency:prune` deletes what has expired.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use lynx_auth::Auth;
use lynx_core::{BoxFuture, Cipher, Config, Error, Result};
use lynx_database::{Connections, Database, Query};
use lynx_http::header::{HeaderName, HeaderValue, SET_COOKIE};
use lynx_http::{Begun, Idempotency, Request, Response};
use lynx_migration::Migration;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::sync::Arc;

const TABLE: &str = "idempotency_keys";
const HEADER: &str = "idempotency-key";
const REPLAYED: &str = "idempotency-replayed";
const LONGEST_KEY: usize = 255;
const PURPOSE: &str = "idempotency";

pub const MIGRATION_NAME: &str = "2026_12_07_000000_create_idempotency_keys";

pub const MIGRATION: Migration = Migration::new(|tables| {
    tables.create(TABLE, |t| {
        t.id();
        // A hash of the caller and the key: the key itself is not kept.
        t.string("token").unique();
        t.string("fingerprint");
        t.big_integer("status").nullable();
        t.text("response").nullable();
        t.big_integer("locked_until");
        t.big_integer("created_at");
        t.index(&["created_at"]);
    });
})
.reversible(|tables| tables.drop(TABLE));

#[derive(Debug, Clone)]
pub struct Settings {
    connection: Option<String>,
    ttl: Duration,
    lock: Duration,
    largest: usize,
}

impl Settings {
    pub fn from_config(config: &Config) -> Self {
        Self {
            connection: config
                .str("idempotency.connection")
                .filter(|c| !c.is_empty())
                .map(str::to_owned),
            ttl: Duration::from_secs(config.u64("idempotency.ttl_hours", 24).clamp(1, 24 * 365) * 3600),
            lock: Duration::from_secs(config.u64("idempotency.lock_seconds", 60).clamp(1, 86_400)),
            largest: usize::try_from(config.u64("idempotency.max_body_kb", 1024).clamp(1, 1_048_576) * 1024)
                .unwrap_or(usize::MAX),
        }
    }
}

// The row of a key, as it is read back.
#[derive(Deserialize)]
struct Kept {
    id: i64,
    fingerprint: String,
    status: Option<i64>,
    response: Option<String>,
    locked_until: i64,
    created_at: i64,
}

// What of a response is kept: its headers and body.
#[derive(Serialize, Deserialize)]
struct Stored {
    headers: Vec<(String, String)>,
    body: String,
}

pub struct Keys {
    settings: Settings,
    connections: Arc<Connections>,
    auth: Arc<Auth>,
    // Without an application key the answer is kept as it is.
    cipher: Option<Arc<dyn Cipher>>,
}

fn now() -> i64 {
    let since = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
    i64::try_from(since.as_secs()).unwrap_or(i64::MAX)
}

fn secs(duration: Duration) -> i64 {
    i64::try_from(duration.as_secs()).unwrap_or(i64::MAX)
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn hash(parts: &[&[u8]]) -> String {
    let mut digest = Sha256::new();
    for part in parts {
        digest.update((part.len() as u64).to_be_bytes());
        digest.update(part);
    }
    hex(&digest.finalize())
}

fn invalid() -> Error {
    Error::http(400, "The Idempotency-Key is not valid.")
}

impl Keys {
    pub fn new(
        settings: Settings,
        connections: Arc<Connections>,
        auth: Arc<Auth>,
        cipher: Option<Arc<dyn Cipher>>,
    ) -> Self {
        Self {
            settings,
            connections,
            auth,
            cipher,
        }
    }

    fn database(&self) -> Result<Database> {
        self.connections.get(self.settings.connection.as_deref())
    }

    /// The key the client sent, if it sent one.
    fn key(request: &Request) -> Result<Option<&str>> {
        let mut values = request.headers.get_all(HEADER).iter();
        let Some(first) = values.next() else {
            return Ok(None);
        };
        if values.next().is_some() {
            return Err(invalid());
        }
        let key = first.to_str().map_err(|_| invalid())?.trim();
        let printable = key.bytes().all(|b| (0x20..=0x7e).contains(&b));
        if key.is_empty() || key.len() > LONGEST_KEY || !printable {
            return Err(invalid());
        }
        Ok(Some(key))
    }

    // Whose key it is.
    async fn owner(&self, request: &Request) -> Result<String> {
        let identity = self.auth.identity(&request.ctx).await?;
        if !identity.is_guest() {
            return Ok(format!("user:{}", identity.id));
        }
        Ok(match request.ctx.client_ip() {
            Some(address) => format!("guest:{address}"),
            None => "guest".to_owned(),
        })
    }

    async fn begin_at(&self, request: &Request, now: i64) -> Result<Begun> {
        let Some(key) = Self::key(request)? else {
            return Ok(Begun::Run(None));
        };
        let owner = self.owner(request).await?;
        let token = hash(&[b"idempotency", owner.as_bytes(), key.as_bytes()]);
        let fingerprint = hash(&[
            request.method.as_str().as_bytes(),
            request.path.as_bytes(),
            request.query.as_deref().unwrap_or("").as_bytes(),
            &request.body,
        ]);
        let mut db = self.database()?;
        let lock = now.saturating_add(secs(self.settings.lock));
        // Twice: a row that was there may be gone by the time it is read.
        for _ in 0..2 {
            let row = vec![
                ("token", token.as_str().into()),
                ("fingerprint", fingerprint.as_str().into()),
                ("locked_until", lock.into()),
                ("created_at", now.into()),
            ];
            match Query::table(TABLE).insert_id(&mut db, row).await {
                Ok(id) => return Ok(Begun::Run(Some(id))),
                Err(Error::Duplicate(_)) => {}
                Err(error) => return Err(error),
            }
            let Some(kept): Option<Kept> = Query::table(TABLE)
                .filter("token", "=", token.as_str())
                .first_as(&mut db)
                .await?
            else {
                continue;
            };
            if kept.created_at.saturating_add(secs(self.settings.ttl)) <= now {
                Query::table(TABLE)
                    .filter("id", "=", kept.id)
                    .filter("created_at", "=", kept.created_at)
                    .delete(&mut db)
                    .await?;
                continue;
            }
            if kept.fingerprint != fingerprint {
                return Err(Error::http(
                    422,
                    "This Idempotency-Key was already used for a different request.",
                ));
            }
            if let (Some(status), Some(text)) = (kept.status, &kept.response) {
                match self.replay(status, text) {
                    Some(response) => return Ok(Begun::Replay(response)),
                    // Cannot be read, as after the key was changed: as if never kept.
                    None => {
                        Query::table(TABLE).filter("id", "=", kept.id).delete(&mut db).await?;
                        continue;
                    }
                }
            }
            if kept.locked_until > now {
                return Err(busy());
            }
            // The request that held it never finished. One of the retries takes over.
            let taken = Query::table(TABLE)
                .filter("id", "=", kept.id)
                .filter("locked_until", "=", kept.locked_until)
                .update(&mut db, vec![("locked_until", lock.into())])
                .await?;
            return match taken {
                1 => Ok(Begun::Run(Some(kept.id))),
                _ => Err(busy()),
            };
        }
        Err(busy())
    }

    fn replay(&self, status: i64, text: &str) -> Option<Response> {
        let json = match &self.cipher {
            Some(cipher) => cipher.open(text, PURPOSE)?,
            None => text.to_owned(),
        };
        let stored: Stored = serde_json::from_str(&json).ok()?;
        let body = BASE64.decode(stored.body).ok()?;
        let mut response = Response::new(u16::try_from(status).ok()?.try_into().ok()?, body);
        for (name, value) in stored.headers {
            response.headers.append(
                HeaderName::from_bytes(name.as_bytes()).ok()?,
                HeaderValue::from_str(&value).ok()?,
            );
        }
        response
            .headers
            .insert(HeaderName::from_static(REPLAYED), HeaderValue::from_static("true"));
        Some(response)
    }

    // What is kept of a response, sealed if there is a key.
    fn pack(&self, response: &Response) -> Result<Option<String>> {
        if response.body.len() > self.settings.largest {
            return Ok(None);
        }
        let mut headers = Vec::new();
        for (name, value) in &response.headers {
            // A cookie is for the browser that got it, not for whoever retries.
            if name == SET_COOKIE || name == "content-length" || name == "date" {
                continue;
            }
            let Ok(value) = value.to_str() else {
                continue;
            };
            headers.push((name.as_str().to_owned(), value.to_owned()));
        }
        let stored = Stored {
            headers,
            body: BASE64.encode(&response.body),
        };
        let json = serde_json::to_string(&stored).map_err(Error::internal)?;
        Ok(Some(match &self.cipher {
            Some(cipher) => cipher.seal(&json, PURPOSE)?,
            None => json,
        }))
    }

    async fn finish_with(&self, ticket: i64, outcome: &Result<Response>) -> Result<()> {
        let mut db = self.database()?;
        let keep = match outcome {
            Ok(response) if response.status.as_u16() < 500 => self
                .pack(response)?
                .map(|packed| (i64::from(response.status.as_u16()), packed)),
            _ => None,
        };
        let query = Query::table(TABLE).filter("id", "=", ticket);
        match keep {
            Some((status, packed)) => {
                query
                    .update(&mut db, vec![("status", status.into()), ("response", packed.into())])
                    .await?;
            }
            None => {
                query.delete(&mut db).await?;
            }
        }
        Ok(())
    }

    /// Deletes the keys that have expired, and says how many.
    pub async fn prune(&self) -> Result<u64> {
        let cutoff = now().saturating_sub(secs(self.settings.ttl));
        Query::table(TABLE)
            .filter("created_at", "<=", cutoff)
            .delete(&mut self.database()?)
            .await
    }
}

fn busy() -> Error {
    Error::http(409, "A request with this Idempotency-Key is still being handled.")
}

impl Idempotency for Keys {
    fn begin<'a>(&'a self, request: &'a Request) -> BoxFuture<'a, Result<Begun>> {
        Box::pin(self.begin_at(request, now()))
    }

    fn finish<'a>(&'a self, ticket: i64, outcome: &'a Result<Response>) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            // The request has been handled; a key that cannot be kept only means
            // that a retry runs it again once the lock lapses.
            if let Err(error) = self.finish_with(ticket, outcome).await {
                tracing::error!(%error, "an idempotency key could not be kept");
            }
        })
    }
}
