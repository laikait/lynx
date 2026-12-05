//! Sending email. Which way it goes is `mail.transport`'s business, not the
//! caller's: `log` (the default, which sends nothing), `smtp` or `memory`.

mod message;

use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use lettre::transport::smtp::authentication::Credentials;
use lettre::{AsyncSmtpTransport, AsyncTransport, Tokio1Executor};
use lynx_core::{Config, Error, Filters, HookKey, Hooks, RequestContext, Result};
use lynx_template::Views;

pub use message::Mail;

/// Every mail about to be sent, with its view already rendered. Return it,
/// changed or not, or `None` to not send it: a staging server, an address that
/// unsubscribed.
pub const MAIL_MESSAGE: HookKey<Option<Mail>> = HookKey::new("mail.message");
/// After the transport accepted a mail.
pub const MAIL_SENT: HookKey<Sent> = HookKey::new("mail.sent");

/// What was sent, to whom.
#[derive(Debug, Clone)]
pub struct Sent {
    pub message_id: String,
    pub recipients: Vec<String>,
    pub subject: String,
}

/// A mail kept by the `memory` transport, for tests to look at.
#[derive(Debug, Clone)]
pub struct Outgoing {
    pub message_id: String,
    pub from: String,
    pub recipients: Vec<String>,
    pub subject: String,
    pub text: Option<String>,
    pub html: Option<String>,
    /// The message as it would go over the wire.
    pub raw: String,
}

#[derive(Debug, Clone)]
enum Transport {
    Log,
    Memory,
    Smtp {
        client: Box<AsyncSmtpTransport<Tokio1Executor>>,
        server: String,
        timeout: Duration,
    },
}

/// What `config/mail.toml` says. Read at boot, so that a mistake stops it there.
#[derive(Debug, Clone)]
pub struct MailSettings {
    transport: Transport,
    from: Option<(String, String)>,
    // Whether a mail that is only logged is logged with what it says.
    whole: bool,
}

impl MailSettings {
    pub fn from_config(config: &Config) -> Result<Self> {
        let transport = match config.str("mail.transport").unwrap_or("log") {
            "log" => Transport::Log,
            "memory" => Transport::Memory,
            "smtp" => smtp(config)?,
            other => {
                return Err(Error::boot(format!(
                    "mail.transport is \"{other}\": it can be log, smtp or memory"
                )));
            }
        };
        let name = config.str("mail.from.name").unwrap_or_default();
        let from = match config.str("mail.from.address").filter(|a| !a.is_empty()) {
            Some(address) => {
                message::address(address).map_err(|_| Error::boot("mail.from.address is not an address"))?;
                Some((address.to_owned(), name.to_owned()))
            }
            None => None,
        };
        Ok(Self {
            transport,
            from,
            // Links in a mail let their holder in, so a production log gets none.
            whole: config.str("app.env").unwrap_or("production") != "production",
        })
    }
}

// `tls` is STARTTLS and refuses a server without it, `ssl` is TLS from the first
// byte, `none` is in the clear.
fn smtp(config: &Config) -> Result<Transport> {
    let host = config.str("mail.smtp.host").unwrap_or("127.0.0.1");
    let encryption = config.str("mail.smtp.encryption").unwrap_or("tls");
    let username = config.str("mail.smtp.username").filter(|u| !u.is_empty());
    let password = config.str("mail.smtp.password").unwrap_or_default();
    let unusable = |e| Error::boot(format!("mail.smtp cannot be used: {e}"));

    let (mut client, usual_port) = match encryption {
        "tls" => (
            AsyncSmtpTransport::<Tokio1Executor>::starttls_relay(host).map_err(unusable)?,
            587,
        ),
        "ssl" => (
            AsyncSmtpTransport::<Tokio1Executor>::relay(host).map_err(unusable)?,
            465,
        ),
        "none" => {
            let here = host.eq_ignore_ascii_case("localhost")
                || host.parse().is_ok_and(|ip: std::net::IpAddr| ip.is_loopback());
            if username.is_some() && !here {
                return Err(Error::boot(
                    "mail.smtp.encryption is \"none\": a password would cross the network readable by anyone",
                ));
            }
            (AsyncSmtpTransport::<Tokio1Executor>::builder_dangerous(host), 25)
        }
        other => {
            return Err(Error::boot(format!(
                "mail.smtp.encryption is \"{other}\": it can be tls, ssl or none"
            )));
        }
    };
    let port = config.u64("mail.smtp.port", usual_port);
    let port = u16::try_from(port).map_err(|_| Error::boot("mail.smtp.port is not a port"))?;
    let timeout = Duration::from_secs(config.u64("mail.smtp.timeout", 30).max(1));
    if let Some(username) = username {
        if password.is_empty() {
            return Err(Error::boot(
                "mail.smtp.username is set without a password: set MAIL_PASSWORD",
            ));
        }
        client = client.credentials(Credentials::new(username.to_owned(), password.to_owned()));
    }
    Ok(Transport::Smtp {
        client: Box::new(client.port(port).timeout(Some(timeout)).build()),
        server: format!("{host}:{port} ({encryption})"),
        timeout,
    })
}

/// Sends email. [`Mailer::send`] waits for the mail server; to send later, push
/// the [`Mail`] to the queue.
pub struct Mailer {
    settings: MailSettings,
    views: Arc<Views>,
    hooks: Arc<Hooks>,
    filters: Arc<Filters>,
    kept: Mutex<Vec<Outgoing>>,
}

impl Mailer {
    pub fn new(settings: MailSettings, views: Arc<Views>, hooks: Arc<Hooks>, filters: Arc<Filters>) -> Self {
        Self {
            settings,
            views,
            hooks,
            filters,
            kept: Mutex::default(),
        }
    }

    /// Where mail goes, for showing to whoever runs the application.
    pub fn describe(&self) -> String {
        match &self.settings.transport {
            Transport::Log => "log (nothing is sent)".to_owned(),
            Transport::Memory => "memory (nothing is sent)".to_owned(),
            Transport::Smtp { server, .. } => format!("smtp {server}"),
        }
    }

    /// What the `memory` transport has been given, oldest first.
    pub fn kept(&self) -> Vec<Outgoing> {
        self.kept.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }

    /// Returns the Message-ID, or `None` if a `mail.message` filter said not to
    /// send it.
    pub async fn send(&self, ctx: &RequestContext, mut mail: Mail) -> Result<Option<String>> {
        if let Some((name, data)) = mail.view.take() {
            // A context of its own: a mail reads the same wherever it is sent
            // from, and rendering it changes nothing about the request.
            let rendering = RequestContext::new();
            mail.html = Some(self.views.render(&rendering, &name, &data).await?);
            let plain = format!("{name}.txt");
            if self.views.exists(&plain)? {
                mail.text = Some(self.views.render(&rendering, &plain, &data).await?);
            }
        }
        if mail.from.is_none()
            && let Some((address, name)) = &self.settings.from
        {
            mail = mail.from_named(address, name);
        }
        let Some(mail) = self.filters.apply(MAIL_MESSAGE, ctx, Some(mail)).await? else {
            return Ok(None);
        };

        let (message, message_id, from) = mail.build(message_id)?;
        let sent = Sent {
            message_id,
            recipients: mail.recipients().into_iter().map(str::to_owned).collect(),
            subject: mail.subject_line().to_owned(),
        };
        match &self.settings.transport {
            Transport::Log => self.log(&mail, &sent),
            Transport::Memory => {
                let outgoing = Outgoing {
                    message_id: sent.message_id.clone(),
                    from,
                    recipients: sent.recipients.clone(),
                    subject: sent.subject.clone(),
                    text: mail.text.clone(),
                    html: mail.html.clone(),
                    raw: String::from_utf8_lossy(&message.formatted()).into_owned(),
                };
                self.kept.lock().unwrap_or_else(PoisonError::into_inner).push(outgoing);
            }
            Transport::Smtp { client, timeout, .. } => {
                // The whole exchange, so that a server answering slowly ends too.
                tokio::time::timeout(*timeout, client.send(message))
                    .await
                    .map_err(|_| Error::internal("mail could not be sent: the server took too long"))?
                    .map_err(|e| Error::internal(format!("mail could not be sent: {e}")))?;
            }
        }
        self.hooks.fire(MAIL_SENT, ctx, &sent).await?;
        Ok(Some(sent.message_id))
    }

    fn log(&self, mail: &Mail, sent: &Sent) {
        let to = sent.recipients.join(", ");
        if self.settings.whole {
            tracing::info!(
                %to,
                subject = %sent.subject,
                "mail not sent (mail.transport is log):\n{}",
                mail.text_body().or(mail.html_body()).unwrap_or_default()
            );
        } else {
            tracing::warn!(%to, subject = %sent.subject, "mail not sent: mail.transport is log");
        }
    }
}

fn message_id(domain: &str) -> Result<String> {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).map_err(Error::internal)?;
    let unique: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    Ok(format!("<{unique}@{domain}>"))
}

#[cfg(test)]
mod tests;
