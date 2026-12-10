//! Receiving webhooks: is this really from Stripe, and have we seen it before?
//! And sending them: see [`WebhookSender`].
//!
//! ```ignore
//! // config/webhooks.toml:  [sources.stripe]   (the secret is in WEBHOOK_STRIPE_SECRET)
//! r.post("/webhooks/stripe", stripe).without_csrf();
//!
//! async fn stripe(request: Request, webhooks: Arc<Webhooks>, queue: Arc<Queue>) -> Result<Response> {
//!     let delivery = webhooks.receive("stripe", &request).await?; // 400 unless Stripe signed it
//!     if !delivery.duplicate {
//!         queue.push(HandleStripeEvent { payload: delivery.payload }).await?;
//!     }
//!     Ok(Response::text("")) // at once: the work is queued
//! }
//! ```

mod log;
mod outgoing;

pub use log::{ATTEMPTS_MIGRATION, ATTEMPTS_MIGRATION_NAME, ATTEMPTS_TABLE, Attempt, WebhookLog, outcome};
pub use outgoing::{Endpoint, Outgoing, Refused, SendSettings, WEBHOOK_REFUSED, WebhookSender};

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use bytes::Bytes;
use hmac::{Hmac, Mac};
use lynx_cache::Cache;
use lynx_core::{Config, Error, Result};
use lynx_http::Request;
use sha2::{Digest, Sha256, Sha512};
use subtle::ConstantTimeEq;

const DEFAULT_TOLERANCE: u64 = 300;
const DEFAULT_REMEMBER: u64 = 86_400;

/// A delivery whose signature checked out.
#[derive(Debug, Clone)]
pub struct Delivery {
    pub source: String,
    /// What the sender calls this delivery, if it says.
    pub id: Option<String>,
    /// What the sender says happened (`push`, `invoice.paid`), if it says.
    pub kind: Option<String>,
    /// The body as JSON; `null` when it is not.
    pub payload: serde_json::Value,
    /// The body as it came: what was signed.
    pub body: Bytes,
    /// This delivery was received before. Answer 200 so the sender stops
    /// trying, and do nothing else.
    pub duplicate: bool,
    key: String,
}

impl Delivery {
    /// What names this delivery for good: the same for every send of it, and
    /// not the same for another. Safe to store.
    pub fn key(&self) -> &str {
        &self.key
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Algorithm {
    Sha256,
    Sha512,
}

enum Format {
    Stripe,
    Github,
    Shopify,
    Standard,
    Hmac {
        header: String,
        algorithm: Algorithm,
        base64: bool,
        prefix: String,
        id_header: Option<String>,
        kind_header: Option<String>,
    },
}

struct Source {
    format: Format,
    secrets: Vec<String>,
    tolerance: u64,
    remember: u64,
}

/// The sources that may send us webhooks, and what is known of the deliveries
/// seen.
///
/// The signature is over the raw body, which is why this reads
/// [`Request::body`] and never a parsed form, and it is compared in constant
/// time. A source may have several secrets, for changing one without a gap.
///
/// Replays are refused twice over. Where the format signs a timestamp
/// (stripe, standard) a delivery older or newer than `tolerance` is a 400.
/// And every delivery is remembered for a day with the cache's atomic `add`,
/// so the second one comes back as a duplicate. That needs a cache that keeps
/// things: with the `null` store, boot fails rather than accepting every
/// delivery as new.
pub struct Webhooks {
    sources: BTreeMap<String, Source>,
    cache: Cache,
    clock: Arc<dyn Fn() -> u64 + Send + Sync>,
}

impl Webhooks {
    /// The sources of `config/webhooks.toml`, with their secrets from the
    /// environment: `WEBHOOK_<NAME>_SECRET`, several separated by commas while
    /// one is being replaced.
    pub fn from_config(config: &Config, cache: Cache) -> Result<Self> {
        Self::from_config_with(config, cache, |name| std::env::var(name).ok())
    }

    pub fn from_config_with(config: &Config, cache: Cache, env: impl Fn(&str) -> Option<String>) -> Result<Self> {
        let names: Vec<String> = config
            .get("webhooks.sources")
            .and_then(serde_json::Value::as_object)
            .map(|sources| sources.keys().cloned().collect())
            .unwrap_or_default();
        if !names.is_empty() && !cache.remembers() {
            return Err(Error::boot(
                "webhooks.sources are set, but cache.store is \"null\": without a cache nothing tells a replayed delivery from a new one",
            ));
        }
        let mut sources = BTreeMap::new();
        for name in names {
            let valid = !name.is_empty()
                && name
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'-'));
            if !valid {
                return Err(Error::boot(format!(
                    "webhooks.sources.{name}: a name is lowercase letters, digits, - and _"
                )));
            }
            let key = |setting: &str| format!("webhooks.sources.{name}.{setting}");
            let text = |setting: &str| config.str(&key(setting)).map(str::to_owned);
            let variable = format!("WEBHOOK_{}_SECRET", name.to_ascii_uppercase().replace('-', "_"));
            let mut secrets: Vec<String> = env(&variable)
                .map(|value| value.split(',').map(|s| s.trim().to_owned()).collect())
                .unwrap_or_default();
            if secrets.iter().all(String::is_empty) {
                secrets = config.strings(&key("secret"));
                if secrets.is_empty() {
                    secrets.extend(text("secret"));
                }
            }
            secrets.retain(|s| !s.is_empty());
            if secrets.is_empty() {
                return Err(Error::boot(format!(
                    "webhooks.sources.{name} has no secret: set {variable}"
                )));
            }
            let format_name = text("format").unwrap_or_else(|| name.clone());
            let format = match format_name.as_str() {
                "stripe" => Format::Stripe,
                "github" => Format::Github,
                "shopify" => Format::Shopify,
                "standard" => Format::Standard,
                "hmac" => Format::Hmac {
                    header: text("header").unwrap_or_else(|| "X-Signature".to_owned()),
                    algorithm: match text("algorithm").as_deref().unwrap_or("sha256") {
                        "sha256" => Algorithm::Sha256,
                        "sha512" => Algorithm::Sha512,
                        other => {
                            return Err(Error::boot(format!(
                                "{} is \"{other}\": it can be sha256 or sha512",
                                key("algorithm")
                            )));
                        }
                    },
                    base64: match text("encoding").as_deref().unwrap_or("hex") {
                        "hex" => false,
                        "base64" => true,
                        other => {
                            return Err(Error::boot(format!(
                                "{} is \"{other}\": it can be hex or base64",
                                key("encoding")
                            )));
                        }
                    },
                    prefix: text("prefix").unwrap_or_default(),
                    id_header: text("id_header"),
                    kind_header: text("kind_header"),
                },
                other => {
                    return Err(Error::boot(format!(
                        "{} is \"{other}\": it can be stripe, github, shopify, standard or hmac{}",
                        key("format"),
                        if config.str(&key("format")).is_none() {
                            " (a source named for none of them says which)"
                        } else {
                            ""
                        }
                    )));
                }
            };
            sources.insert(
                name.clone(),
                Source {
                    format,
                    secrets,
                    tolerance: config.u64(&key("tolerance"), DEFAULT_TOLERANCE),
                    remember: config.u64(&key("remember"), DEFAULT_REMEMBER).max(1),
                },
            );
        }
        Ok(Self {
            sources,
            cache: cache.namespace("webhooks")?,
            clock: Arc::new(unix_time),
        })
    }

    /// For tests: what time it is, in seconds since 1970.
    #[must_use]
    pub fn with_clock(mut self, clock: impl Fn() -> u64 + Send + Sync + 'static) -> Self {
        self.clock = Arc::new(clock);
        self
    }

    /// The names of the sources, for a person looking at the configuration.
    pub fn sources(&self) -> Vec<&str> {
        self.sources.keys().map(String::as_str).collect()
    }

    /// Checks the signature and says whether this delivery came before.
    ///
    /// A 400 for a signature that does not match, a missing or stale
    /// timestamp. The delivery is remembered from here on: if queuing the work
    /// fails, [`Webhooks::release`] it, so the sender's retry is processed.
    pub async fn receive(&self, source: &str, request: &Request) -> Result<Delivery> {
        let mut delivery = self.verify(source, request)?;
        let remember = self.source(source)?.remember;
        delivery.duplicate = !self.cache.add(&delivery.key, &1, remember).await?;
        Ok(delivery)
    }

    /// Checks the signature only, for a caller that keeps track of deliveries
    /// itself, in the transaction that does the work.
    pub fn verify(&self, source: &str, request: &Request) -> Result<Delivery> {
        let settings = self.source(source)?;
        let body = &request.body;
        let (id, kind, signed_id) = match &settings.format {
            Format::Stripe => self.stripe(request, settings)?,
            Format::Github => github(request, settings)?,
            Format::Shopify => shopify(request, settings)?,
            Format::Standard => self.standard(request, settings)?,
            Format::Hmac {
                header,
                algorithm,
                base64,
                prefix,
                id_header,
                kind_header,
            } => {
                let expected = |secret: &str| {
                    let mac = mac(*algorithm, secret.as_bytes(), &[body]);
                    format!("{prefix}{}", encode(&mac, *base64))
                };
                assert_signed(&settings.secrets, expected, &[header_text(request, header)], !*base64)?;
                (
                    id_header.as_deref().and_then(|h| header_text(request, h)),
                    kind_header.as_deref().and_then(|h| header_text(request, h)),
                    false,
                )
            }
        };
        let payload = serde_json::from_slice(body).unwrap_or(serde_json::Value::Null);
        // A header nobody signed cannot tell a replay from a delivery: whoever
        // captured the body can send it again under another id. So where the id
        // is not part of what was signed, the body is the identity.
        let identity = match (&id, signed_id) {
            (Some(id), true) => format!("id:{id}"),
            _ => format!("body:{}", hex(&Sha256::digest(body))),
        };
        Ok(Delivery {
            source: source.to_owned(),
            id,
            kind,
            payload,
            body: body.clone(),
            duplicate: false,
            key: format!("{source}.{}", hex(&Sha256::digest(identity.as_bytes()))),
        })
    }

    /// Forgets that this delivery was received, for when the work it asked for
    /// could not be queued: the sender's retry is then a new delivery.
    pub async fn release(&self, delivery: &Delivery) -> Result<()> {
        self.cache.delete(&delivery.key).await.map(drop)
    }

    fn source(&self, name: &str) -> Result<&Source> {
        self.sources.get(name).ok_or_else(|| {
            Error::internal(format!(
                "there is no webhook source \"{name}\": the ones configured are {:?}",
                self.sources()
            ))
        })
    }

    fn stripe(&self, request: &Request, source: &Source) -> Result<(Option<String>, Option<String>, bool)> {
        let header = header_text(request, "stripe-signature").unwrap_or_default();
        let (mut timestamp, mut given) = (None, Vec::new());
        for part in header.split(',') {
            match part.trim().split_once('=') {
                Some(("t", value)) => timestamp = Some(value.to_owned()),
                Some(("v1", value)) => given.push(Some(value.to_owned())),
                _ => {}
            }
        }
        let timestamp = self.fresh(timestamp.as_deref(), source.tolerance)?;
        let expected = |secret: &str| {
            hex(&mac(
                Algorithm::Sha256,
                secret.as_bytes(),
                &[timestamp.as_bytes(), b".", &request.body],
            ))
        };
        assert_signed(&source.secrets, expected, &given, true)?;
        let (id, kind) = json_id_and_kind(&request.body);
        Ok((id, kind, true))
    }

    fn standard(&self, request: &Request, source: &Source) -> Result<(Option<String>, Option<String>, bool)> {
        let id = header_text(request, "webhook-id").unwrap_or_default();
        let timestamp = self.fresh(header_text(request, "webhook-timestamp").as_deref(), source.tolerance)?;
        let given: Vec<Option<String>> = header_text(request, "webhook-signature")
            .unwrap_or_default()
            .split(' ')
            .filter_map(|s| s.strip_prefix("v1,").map(|s| Some(s.to_owned())))
            .collect();
        let expected = |secret: &str| {
            let encoded = secret.strip_prefix("whsec_").unwrap_or(secret);
            let key = BASE64.decode(encoded).unwrap_or_else(|_| secret.as_bytes().to_vec());
            BASE64.encode(mac(
                Algorithm::Sha256,
                &key,
                &[id.as_bytes(), b".", timestamp.as_bytes(), b".", &request.body],
            ))
        };
        assert_signed(&source.secrets, expected, &given, false)?;
        let (_, kind) = json_id_and_kind(&request.body);
        Ok(((!id.is_empty()).then_some(id), kind, true))
    }

    /// The timestamp, if it is a number within `tolerance` of now.
    fn fresh(&self, timestamp: Option<&str>, tolerance: u64) -> Result<String> {
        let stale = || Error::http(400, "The webhook timestamp is missing or outside the tolerance.");
        let timestamp = timestamp
            .filter(|t| !t.is_empty() && t.bytes().all(|b| b.is_ascii_digit()))
            .ok_or_else(stale)?;
        let sent: u64 = timestamp.parse().map_err(|_| stale())?;
        if (self.clock)().abs_diff(sent) > tolerance {
            return Err(stale());
        }
        Ok(timestamp.to_owned())
    }
}

fn github(request: &Request, source: &Source) -> Result<(Option<String>, Option<String>, bool)> {
    let expected = |secret: &str| {
        format!(
            "sha256={}",
            hex(&mac(Algorithm::Sha256, secret.as_bytes(), &[&request.body]))
        )
    };
    assert_signed(
        &source.secrets,
        expected,
        &[header_text(request, "x-hub-signature-256")],
        true,
    )?;
    Ok((
        header_text(request, "x-github-delivery"),
        header_text(request, "x-github-event"),
        false,
    ))
}

fn shopify(request: &Request, source: &Source) -> Result<(Option<String>, Option<String>, bool)> {
    let expected = |secret: &str| BASE64.encode(mac(Algorithm::Sha256, secret.as_bytes(), &[&request.body]));
    assert_signed(
        &source.secrets,
        expected,
        &[header_text(request, "x-shopify-hmac-sha256")],
        false,
    )?;
    Ok((
        header_text(request, "x-shopify-webhook-id").or_else(|| header_text(request, "x-shopify-event-id")),
        header_text(request, "x-shopify-topic"),
        false,
    ))
}

/// Some secret makes some given signature, compared in constant time.
fn assert_signed(
    secrets: &[String],
    expected: impl Fn(&str) -> String,
    given: &[Option<String>],
    ignore_case: bool,
) -> Result<()> {
    let fold = |text: String| if ignore_case { text.to_ascii_lowercase() } else { text };
    let mut matched = false;
    for secret in secrets {
        let signature = fold(expected(secret));
        for candidate in given.iter().flatten().filter(|c| !c.is_empty()) {
            // Every pair is compared, whichever matched first.
            matched |= bool::from(signature.as_bytes().ct_eq(fold(candidate.clone()).as_bytes()));
        }
    }
    if matched {
        Ok(())
    } else {
        Err(Error::http(400, "The webhook signature does not match."))
    }
}

fn mac(algorithm: Algorithm, key: &[u8], parts: &[&[u8]]) -> Vec<u8> {
    fn run<M: Mac + hmac::digest::KeyInit>(key: &[u8], parts: &[&[u8]]) -> Vec<u8> {
        let mut mac = <M as Mac>::new_from_slice(key).expect("HMAC takes a key of any length");
        for part in parts {
            mac.update(part);
        }
        mac.finalize().into_bytes().to_vec()
    }
    match algorithm {
        Algorithm::Sha256 => run::<Hmac<Sha256>>(key, parts),
        Algorithm::Sha512 => run::<Hmac<Sha512>>(key, parts),
    }
}

fn encode(bytes: &[u8], base64: bool) -> String {
    if base64 { BASE64.encode(bytes) } else { hex(bytes) }
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    bytes.iter().fold(String::with_capacity(bytes.len() * 2), |mut out, b| {
        let _ = write!(out, "{b:02x}");
        out
    })
}

fn header_text(request: &Request, name: &str) -> Option<String> {
    request.headers.get(name)?.to_str().ok().map(str::to_owned)
}

fn json_id_and_kind(body: &[u8]) -> (Option<String>, Option<String>) {
    let Ok(serde_json::Value::Object(map)) = serde_json::from_slice(body) else {
        return (None, None);
    };
    let text = |key: &str| map.get(key).and_then(|v| v.as_str()).map(str::to_owned);
    (text("id"), text("type"))
}

fn unix_time() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// The signature of the Standard Webhooks format (as Svix, Resend and Clerk
/// send): for a test of a receiver, or to send a webhook of your own. The
/// secret is `whsec_` and base64, or any text.
pub fn standard_signature(secret: &str, id: &str, timestamp: u64, body: &[u8]) -> String {
    let encoded = secret.strip_prefix("whsec_").unwrap_or(secret);
    let key = BASE64.decode(encoded).unwrap_or_else(|_| secret.as_bytes().to_vec());
    let timestamp = timestamp.to_string();
    format!(
        "v1,{}",
        BASE64.encode(mac(
            Algorithm::Sha256,
            &key,
            &[id.as_bytes(), b".", timestamp.as_bytes(), b".", body]
        ))
    )
}

#[cfg(test)]
mod tests;
