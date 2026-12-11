//! Sending webhooks: a signed `POST` to an address somebody gave, queued, and
//! tried again while the receiver is down.
//!
//! ```ignore
//! let endpoint = Endpoint::new(hook.url, hook.secret).keyed(hook.id.to_string());
//! sender.send(&request.ctx, &endpoint, "invoice.paid", &json!({ "invoice": 7 })).await?;
//! ```
//!
//! The format is Standard Webhooks (what Svix, Resend and Clerk send, and what
//! [`crate::Webhooks`] checks as `standard`): a JSON body `{type, timestamp,
//! data}` and the headers `webhook-id`, `webhook-timestamp` and
//! `webhook-signature`. The id stays the same on every attempt, so a receiver
//! can tell a retry from a new message; the timestamp and signature are made
//! anew, so a retry an hour later is not refused as stale.

use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use http::Uri;
use lynx_client::Client;
use lynx_core::{Config, Error, HookKey, Hooks, RequestContext, RequestId, Result};
use lynx_queue::{Job, Queue};
use serde::{Deserialize, Serialize};

use crate::log::{Attempt, WebhookLog, outcome};
use crate::standard_signature;

/// After a receiver answered with a status that says trying again will not help
/// (a 4xx other than 408 and 429). The message is not sent again: a listener
/// may switch the endpoint off, especially on a 410.
pub const WEBHOOK_REFUSED: HookKey<Refused> = HookKey::new("webhook.refused");

/// Where a webhook goes and the secret it is signed with: `whsec_` and base64,
/// as Standard Webhooks gives them out, or any text.
#[derive(Debug, Clone, Default)]
pub struct Endpoint {
    pub url: String,
    pub secret: String,
    /// Whose endpoint this is, such as the id of a subscription: each attempt
    /// is logged under it, for [`WebhookLog::for_endpoint`]. Up to 191
    /// characters.
    pub key: Option<String>,
}

impl Endpoint {
    pub fn new(url: impl Into<String>, secret: impl Into<String>) -> Self {
        Self {
            url: url.into(),
            secret: secret.into(),
            key: None,
        }
    }

    /// Logs its attempts under `key`.
    #[must_use]
    pub fn keyed(mut self, key: impl Into<String>) -> Self {
        self.key = Some(key.into());
        self
    }
}

/// What [`WEBHOOK_REFUSED`] is told.
#[derive(Debug, Clone)]
pub struct Refused {
    /// The message's `webhook-id`.
    pub id: String,
    pub url: String,
    pub status: u16,
}

/// The queued message. Its data, secret included, is sealed in the `jobs`
/// table when the application has a key.
#[derive(Serialize, Deserialize)]
pub struct Outgoing {
    id: String,
    url: String,
    secret: String,
    body: String,
    // Not in jobs queued before the log was built.
    #[serde(default)]
    key: Option<String>,
    #[serde(default)]
    event: String,
}

impl Job for Outgoing {
    const NAME: &'static str = "lynx.webhook";
}

/// `webhooks.outgoing.*`.
#[derive(Debug, Clone)]
pub struct SendSettings {
    /// How long one attempt may take.
    pub timeout: Duration,
    /// The largest body, so that a mistake does not fill the queue.
    pub max_body: usize,
    /// Plain `http://` addresses; refused in production unless allowed.
    pub allow_http: bool,
    /// Addresses on this machine or a private network, for development. Never
    /// in production: a webhook address is chosen by whoever registers it.
    pub allow_private: bool,
    /// Whether each attempt is written to the `webhook_attempts` table.
    pub log: bool,
    /// How many days attempts are kept; 0 keeps them.
    pub log_days: u32,
    /// How many times a webhook is tried while the receiver does not answer,
    /// in place of `queue.tries`.
    pub tries: u32,
}

impl SendSettings {
    pub fn from_config(config: &Config) -> Result<Self> {
        let production = config.str("app.env").unwrap_or("production") == "production";
        let allow_private = config.bool("webhooks.outgoing.allow_private", false);
        if production && allow_private {
            return Err(Error::boot(
                "webhooks.outgoing.allow_private is for development: in production anybody who registers an address could reach this machine's network",
            ));
        }
        Ok(Self {
            timeout: Duration::from_secs(config.u64("webhooks.outgoing.timeout", 10).max(1)),
            max_body: usize::try_from(config.u64("webhooks.outgoing.max_body", 256 * 1024)).unwrap_or(usize::MAX),
            allow_http: !production || config.bool("webhooks.outgoing.allow_http", false),
            allow_private,
            log: config.bool("webhooks.outgoing.log", true),
            log_days: u32::try_from(config.u64("webhooks.outgoing.log_days", 30)).unwrap_or(u32::MAX),
            tries: u32::try_from(config.u64("webhooks.outgoing.tries", 8).clamp(1, 1000)).unwrap_or(8),
        })
    }
}

/// Sends webhooks through the queue. Take `Arc<WebhookSender>`.
pub struct WebhookSender {
    settings: SendSettings,
    queue: Arc<Queue>,
    client: Client,
    hooks: Arc<Hooks>,
    log: Option<Arc<WebhookLog>>,
}

fn new_id() -> String {
    format!("msg_{}", RequestId::new())
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

// The host, for log lines: a path or query can hold a key.
fn host(url: &str) -> String {
    url.parse::<Uri>()
        .ok()
        .and_then(|uri| uri.host().map(str::to_owned))
        .unwrap_or_default()
}

impl WebhookSender {
    pub fn new(settings: SendSettings, queue: Arc<Queue>, client: &Client, hooks: Arc<Hooks>) -> Self {
        // The queue tries again, after a wait; the client does not.
        let mut client = client.timeout(settings.timeout).retry(0).no_redirects();
        if !settings.allow_private {
            client = client.public_only();
        }
        Self {
            settings,
            queue,
            client,
            hooks,
            log: None,
        }
    }

    /// Writes each attempt to `log`.
    #[must_use]
    pub fn with_log(mut self, log: Arc<WebhookLog>) -> Self {
        self.log = Some(log);
        self
    }

    /// Queues `data` for `endpoint` as an event of `kind` (`invoice.paid`), and
    /// returns the message's id. Under the `sync` queue it is sent now, once,
    /// and a failure is the caller's; the `database` queue tries again.
    pub async fn send<T: Serialize>(
        &self,
        ctx: &RequestContext,
        endpoint: &Endpoint,
        kind: &str,
        data: &T,
    ) -> Result<String> {
        let body = self.body(kind, data)?;
        self.queue_one(ctx, endpoint, new_id(), kind, &body).await
    }

    /// Queues the same event for each of `endpoints`, such as every endpoint
    /// subscribed to it. Each gets a message of its own, with its own id, tries
    /// and place in the log, so that one receiver being down does not hold up
    /// the rest. The answers are in the order of `endpoints`: an endpoint that
    /// is refused (a bad address, no secret) is an `Err` in its place and the
    /// others are still queued. The outer `Err` is for what is wrong with the
    /// event itself: no type, data that is not JSON, a body over `max_body`.
    pub async fn send_each<T: Serialize>(
        &self,
        ctx: &RequestContext,
        endpoints: &[Endpoint],
        kind: &str,
        data: &T,
    ) -> Result<Vec<Result<String>>> {
        let body = self.body(kind, data)?;
        let mut sent = Vec::with_capacity(endpoints.len());
        for endpoint in endpoints {
            sent.push(self.queue_one(ctx, endpoint, new_id(), kind, &body).await);
        }
        Ok(sent)
    }

    /// Sends a message again by hand, under the id it had: `id` is what
    /// [`send`](Self::send) returned, and what `webhook:attempts` and
    /// [`WebhookLog`] show. A receiver that keeps the ids it has seen can tell
    /// it is the same message; one that never got it takes it now. The caller
    /// gives the event again (nothing keeps a message's body), and its attempts
    /// are added to the message's own in the log, which continue the numbering.
    pub async fn send_again<T: Serialize>(
        &self,
        ctx: &RequestContext,
        endpoint: &Endpoint,
        id: &str,
        kind: &str,
        data: &T,
    ) -> Result<String> {
        if !id.starts_with("msg_") || id.len() > 100 || !id.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
            return Err(Error::internal("a webhook id looks like msg_..., as send returned it"));
        }
        let body = self.body(kind, data)?;
        self.queue_one(ctx, endpoint, id.to_owned(), kind, &body).await
    }

    // The JSON a message carries, made once for every endpoint it goes to.
    fn body<T: Serialize>(&self, kind: &str, data: &T) -> Result<String> {
        if kind.is_empty() {
            return Err(Error::internal("a webhook needs a type, such as invoice.paid"));
        }
        let timestamp = jiff::Timestamp::now().strftime("%Y-%m-%dT%H:%M:%SZ").to_string();
        let data = serde_json::to_value(data).map_err(|_| Error::internal("the webhook's data cannot be JSON"))?;
        let body = serde_json::json!({ "type": kind, "timestamp": timestamp, "data": data }).to_string();
        if body.len() > self.settings.max_body {
            return Err(Error::internal(format!(
                "the webhook is {} bytes, over webhooks.outgoing.max_body",
                body.len()
            )));
        }
        Ok(body)
    }

    async fn queue_one(
        &self,
        ctx: &RequestContext,
        endpoint: &Endpoint,
        id: String,
        kind: &str,
        body: &str,
    ) -> Result<String> {
        self.check(endpoint)?;
        let message = Outgoing {
            id: id.clone(),
            url: endpoint.url.clone(),
            secret: endpoint.secret.clone(),
            body: body.to_owned(),
            key: endpoint.key.clone(),
            event: kind.to_owned(),
        };
        self.queue.push(ctx, &message).await?;
        Ok(id)
    }

    // Refused where the mistake is, not by a worker later on.
    fn check(&self, endpoint: &Endpoint) -> Result<()> {
        if endpoint.secret.is_empty() {
            return Err(Error::internal("a webhook endpoint needs a secret to sign with"));
        }
        if endpoint
            .key
            .as_ref()
            .is_some_and(|key| key.is_empty() || key.chars().count() > 191)
        {
            return Err(Error::internal("a webhook endpoint's key is 1 to 191 characters"));
        }
        let uri: Uri = endpoint
            .url
            .parse()
            .map_err(|_| Error::internal("a webhook address is not a URL"))?;
        match uri.scheme_str() {
            Some("https") => {}
            Some("http") if self.settings.allow_http => {}
            Some("http") => {
                return Err(Error::internal(
                    "a webhook address must be https in production (webhooks.outgoing.allow_http)",
                ));
            }
            _ => return Err(Error::internal("a webhook address must be http or https")),
        }
        if uri.host().is_none_or(str::is_empty) || uri.authority().is_some_and(|a| a.as_str().contains('@')) {
            return Err(Error::internal("a webhook address needs a host, and no user in it"));
        }
        Ok(())
    }

    /// One attempt, as the worker makes it. An error is a failure that may
    /// pass (no answer, a 5xx, 408 or 429), for the queue to try again; a
    /// receiver that refuses is told to [`WEBHOOK_REFUSED`] and not tried again.
    pub async fn deliver(&self, message: Outgoing) -> Result<()> {
        let timestamp = now();
        let signature = standard_signature(&message.secret, &message.id, timestamp, message.body.as_bytes());
        let host = host(&message.url);
        let started = Instant::now();
        let sent = self
            .client
            .post(&message.url)
            .header("webhook-id", &message.id)
            .header("webhook-timestamp", &timestamp.to_string())
            .header("webhook-signature", &signature)
            .body(message.body.clone(), Some("application/json"))
            .send()
            .await;
        let mut attempt = Attempt {
            message_id: message.id.clone(),
            endpoint_key: message.key.clone(),
            event: message.event.clone(),
            host: host.clone(),
            attempt: 0,
            attempted_at: i64::try_from(timestamp).unwrap_or(i64::MAX),
            status: None,
            outcome: outcome::FAILED.to_owned(),
            error: None,
            milliseconds: i64::try_from(started.elapsed().as_millis()).unwrap_or(i64::MAX),
        };
        let answer = match sent {
            Ok(answer) => answer,
            Err(error) => {
                attempt.error = Some(error.to_string());
                self.record(attempt).await;
                return Err(error);
            }
        };
        let status = answer.status().as_u16();
        attempt.status = Some(i64::from(status));
        if answer.successful() {
            tracing::info!(webhook = %message.id, %host, status, "webhook delivered");
            attempt.outcome = outcome::DELIVERED.to_owned();
            self.record(attempt).await;
            return Ok(());
        }
        if matches!(status, 408 | 429) || answer.server_error() {
            self.record(attempt).await;
            return Err(Error::internal(format!("the receiver at {host} answered {status}")));
        }
        attempt.outcome = outcome::REFUSED.to_owned();
        self.record(attempt).await;
        tracing::warn!(webhook = %message.id, %host, status, "webhook refused, not sent again");
        let refused = Refused {
            id: message.id,
            url: message.url,
            status,
        };
        if let Err(error) = self.hooks.fire(WEBHOOK_REFUSED, &RequestContext::new(), &refused).await {
            tracing::error!(%error, "a webhook.refused listener failed");
        }
        Ok(())
    }
    // A log that cannot be written does not change what happened to the webhook.
    async fn record(&self, attempt: Attempt) {
        if let Some(log) = &self.log
            && let Err(error) = log.record(attempt).await
        {
            tracing::warn!(%error, "a webhook attempt could not be logged");
        }
    }
}
