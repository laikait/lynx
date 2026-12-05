//! An email before it is sent, and the MIME it becomes.

use std::fmt;

use lettre::Address;
use lettre::message::header::{ContentType, HeaderName, HeaderValue};
use lettre::message::{Attachment, Mailbox, Message, MultiPart, SinglePart};
use lynx_core::{Error, Result};
use lynx_queue::Job;
use serde::{Deserialize, Serialize};

// The addresses, the subject and the structure have methods of their own, which
// check what goes in them. `header` does not, so it may not touch them.
const RESERVED: &[&str] = &[
    "from",
    "sender",
    "to",
    "cc",
    "bcc",
    "reply-to",
    "subject",
    "date",
    "message-id",
    "mime-version",
    "return-path",
];

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Contact {
    address: String,
    name: Option<String>,
}

#[derive(Clone, Serialize, Deserialize)]
struct File {
    name: String,
    media_type: String,
    #[serde(with = "encoded")]
    content: Vec<u8>,
}

// As text, where a list of numbers would be several times the size.
mod encoded {
    use base64::Engine as _;
    use base64::engine::general_purpose::STANDARD;
    use serde::de::Error as _;
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(bytes: &[u8], to: S) -> Result<S::Ok, S::Error> {
        to.serialize_str(&STANDARD.encode(bytes))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(from: D) -> Result<Vec<u8>, D::Error> {
        STANDARD.decode(String::deserialize(from)?).map_err(D::Error::custom)
    }
}

/// An email. Nothing is checked until it is sent.
///
/// ```ignore
/// let mail = Mail::new()
///     .to("ana@example.com")
///     .subject("Your receipt")
///     .view("@Shop/emails/receipt", &receipt);
/// mailer.send(&ctx, mail).await?;
/// ```
///
/// A mail is also a [`Job`]: `queue.push(&ctx, &mail)` sends it later.
#[derive(Clone, Default, Serialize, Deserialize)]
#[must_use]
pub struct Mail {
    pub(crate) from: Option<Contact>,
    to: Vec<Contact>,
    cc: Vec<Contact>,
    bcc: Vec<Contact>,
    reply_to: Vec<Contact>,
    subject: String,
    pub(crate) text: Option<String>,
    pub(crate) html: Option<String>,
    // The template and its data, until it is rendered.
    pub(crate) view: Option<(String, serde_json::Value)>,
    files: Vec<File>,
    headers: Vec<(String, String)>,
    // The first mistake made while building.
    invalid: Option<String>,
}

impl Job for Mail {
    const NAME: &'static str = "mail.send";

    fn check(&self) -> Result<()> {
        match &self.invalid {
            Some(problem) => Err(refused(problem)),
            None => Ok(()),
        }
    }
}

// Who it is for and what it says do not belong in a log by accident.
impl fmt::Debug for Mail {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Mail")
            .field("recipients", &self.recipients().len())
            .finish_non_exhaustive()
    }
}

fn contact(address: &str, name: Option<&str>) -> Contact {
    Contact {
        address: address.to_owned(),
        name: name.map(str::to_owned),
    }
}

impl Mail {
    pub fn new() -> Self {
        Self::default()
    }

    /// Without it, `mail.from.address`.
    pub fn from(mut self, address: &str) -> Self {
        self.from = Some(contact(address, None));
        self
    }

    pub fn from_named(mut self, address: &str, name: &str) -> Self {
        self.from = Some(contact(address, Some(name)));
        self
    }

    /// One bare address. Call again for another.
    pub fn to(mut self, address: &str) -> Self {
        self.to.push(contact(address, None));
        self
    }

    /// The name is only ever a name: it cannot add an address.
    pub fn to_named(mut self, address: &str, name: &str) -> Self {
        self.to.push(contact(address, Some(name)));
        self
    }

    pub fn cc(mut self, address: &str) -> Self {
        self.cc.push(contact(address, None));
        self
    }

    /// Receives it without being named in it.
    pub fn bcc(mut self, address: &str) -> Self {
        self.bcc.push(contact(address, None));
        self
    }

    pub fn reply_to(mut self, address: &str) -> Self {
        self.reply_to.push(contact(address, None));
        self
    }

    pub fn subject(mut self, subject: impl Into<String>) -> Self {
        self.subject = subject.into();
        self
    }

    /// The plain text. Give both this and [`Mail::html`], and the reader's
    /// program chooses.
    pub fn text(mut self, text: impl Into<String>) -> Self {
        self.text = Some(text.into());
        self
    }

    pub fn html(mut self, html: impl Into<String>) -> Self {
        self.html = Some(html.into());
        self
    }

    /// Renders the template `name` as the HTML when sent, and `name.txt` as the
    /// plain text if there is one. It replaces what [`Mail::html`] set.
    pub fn view(mut self, name: &str, data: impl Serialize) -> Self {
        match serde_json::to_value(data) {
            Ok(data) => self.view = Some((name.to_owned(), data)),
            Err(error) => self.refuse(format!("the data of {name} cannot be used: {error}")),
        }
        self
    }

    pub fn attach(mut self, name: &str, media_type: &str, content: impl Into<Vec<u8>>) -> Self {
        self.files.push(File {
            name: name.to_owned(),
            media_type: media_type.to_owned(),
            content: content.into(),
        });
        self
    }

    /// A header of your own, such as `List-Unsubscribe`.
    pub fn header(mut self, name: &str, value: &str) -> Self {
        self.headers.push((name.to_owned(), value.to_owned()));
        self
    }

    pub fn subject_line(&self) -> &str {
        &self.subject
    }

    /// Everyone it is delivered to: to, cc and bcc.
    pub fn recipients(&self) -> Vec<&str> {
        let all = self.to.iter().chain(&self.cc).chain(&self.bcc);
        all.map(|c| c.address.as_str()).collect()
    }

    pub fn text_body(&self) -> Option<&str> {
        self.text.as_deref()
    }

    pub fn html_body(&self) -> Option<&str> {
        self.html.as_deref()
    }

    fn refuse(&mut self, problem: String) {
        self.invalid.get_or_insert(problem);
    }

    // The message, and the bare address it is from.
    pub(crate) fn build(&self, message_id: impl FnOnce(&str) -> Result<String>) -> Result<(Message, String, String)> {
        if let Some(problem) = &self.invalid {
            return Err(refused(problem));
        }
        let from = self
            .from
            .as_ref()
            .ok_or_else(|| refused("it has no From address: set mail.from.address"))?;
        let from = mailbox(from)?;
        if self.recipients().is_empty() {
            return Err(refused("it has no recipient"));
        }
        let sender = from.email.to_string();
        let id = message_id(from.email.domain())?;
        let mut builder = Message::builder()
            .from(from)
            .message_id(Some(id.clone()))
            // A line break here would begin a header of the writer's choosing.
            .subject(line("the subject", &self.subject)?);
        for to in &self.to {
            builder = builder.to(mailbox(to)?);
        }
        for cc in &self.cc {
            builder = builder.cc(mailbox(cc)?);
        }
        for bcc in &self.bcc {
            builder = builder.bcc(mailbox(bcc)?);
        }
        for reply_to in &self.reply_to {
            builder = builder.reply_to(mailbox(reply_to)?);
        }
        for (name, value) in &self.headers {
            let lower = name.to_ascii_lowercase();
            let plain = !name.is_empty() && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-');
            if !plain || lower.starts_with("content-") || RESERVED.contains(&lower.as_str()) {
                return Err(refused(&format!("the header {name:?} cannot be set")));
            }
            let name = HeaderName::new_from_ascii(name.clone()).map_err(Error::internal)?;
            let value = line("a header", value)?.to_owned();
            builder = builder.raw_header(HeaderValue::new(name, value));
        }

        let body = match (&self.text, &self.html) {
            (Some(text), Some(html)) => Body::Many(MultiPart::alternative_plain_html(text.clone(), html.clone())),
            (Some(text), None) => Body::One(SinglePart::plain(text.clone())),
            (None, Some(html)) => Body::One(SinglePart::html(html.clone())),
            (None, None) => return Err(refused("it says nothing")),
        };
        let message = if self.files.is_empty() {
            match body {
                Body::One(part) => builder.singlepart(part),
                Body::Many(parts) => builder.multipart(parts),
            }
        } else {
            let mut mixed = match body {
                Body::One(part) => MultiPart::mixed().singlepart(part),
                Body::Many(parts) => MultiPart::mixed().multipart(parts),
            };
            for file in &self.files {
                let name = line("a file name", &file.name)?.to_owned();
                let media_type = ContentType::parse(&file.media_type)
                    .map_err(|_| refused(&format!("{:?} is not a media type", file.media_type)))?;
                mixed = mixed.singlepart(Attachment::new(name).body(file.content.clone(), media_type));
            }
            builder.multipart(mixed)
        };
        Ok((message.map_err(Error::internal)?, id, sender))
    }
}

enum Body {
    One(SinglePart),
    Many(MultiPart),
}

fn refused(why: &str) -> Error {
    Error::internal(format!("this mail cannot be sent: {why}"))
}

fn line<'a>(what: &str, value: &'a str) -> Result<&'a str> {
    if value.chars().any(char::is_control) {
        return Err(refused(&format!(
            "{what} has a line break or another control character"
        )));
    }
    Ok(value)
}

// The address is not repeated: it may have come from outside.
pub(crate) fn address(value: &str) -> Result<Address> {
    value.parse().map_err(|_| refused("an address is not valid"))
}

fn mailbox(contact: &Contact) -> Result<Mailbox> {
    let name = match &contact.name {
        Some(name) => Some(line("a name", name)?).filter(|n| !n.is_empty()),
        None => None,
    };
    Ok(Mailbox::new(name.map(str::to_owned), address(&contact.address)?))
}
