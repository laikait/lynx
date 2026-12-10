//! `multipart/form-data` bodies: fields and files, as a browser sends a form with
//! an upload.

use bytes::Bytes;
use lynx_core::{Error, Result};

struct Part {
    name: String,
    file: Option<(String, String)>,
    content: Bytes,
}

/// A form with files. Each part is named; a file part also has a file name and a
/// media type.
///
/// ```ignore
/// client.post(url).multipart(
///     Multipart::new()
///         .text("title", "Report")
///         .file("upload", "report.pdf", "application/pdf", bytes),
/// )
/// ```
#[derive(Default)]
pub struct Multipart {
    parts: Vec<Part>,
}

// Quoted as browsers quote it: a quote and line breaks become escapes, so a name
// cannot end the header it is in.
fn quoted(text: &str) -> String {
    text.replace('"', "%22").replace('\r', "%0D").replace('\n', "%0A")
}

impl Multipart {
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn text(mut self, name: &str, value: &str) -> Self {
        self.parts.push(Part {
            name: name.to_owned(),
            file: None,
            content: Bytes::from(value.to_owned()),
        });
        self
    }

    /// `content_type` such as `application/pdf`; `application/octet-stream` when
    /// it is not known.
    #[must_use]
    pub fn file(mut self, name: &str, file_name: &str, content_type: &str, content: impl Into<Bytes>) -> Self {
        self.parts.push(Part {
            name: name.to_owned(),
            file: Some((file_name.to_owned(), content_type.to_owned())),
            content: content.into(),
        });
        self
    }

    /// The `Content-Type` with its boundary, and the body.
    pub(crate) fn encode(&self) -> Result<(String, Bytes)> {
        let boundary = loop {
            let mut random = [0u8; 16];
            getrandom::fill(&mut random).map_err(Error::internal)?;
            let hex: String = random.iter().map(|b| format!("{b:02x}")).collect();
            let boundary = format!("lynx-{hex}");
            // A boundary must not be in what it separates.
            if !self
                .parts
                .iter()
                .any(|part| contains(&part.content, boundary.as_bytes()))
            {
                break boundary;
            }
        };
        let mut body = Vec::new();
        for part in &self.parts {
            let media = part.file.as_ref().map(|(_, media)| media.as_str());
            if media.is_some_and(|m| m.chars().any(|c| c.is_control())) {
                return Err(Error::internal("a media type of a file part has a line break in it"));
            }
            body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
            let mut disposition = format!("Content-Disposition: form-data; name=\"{}\"", quoted(&part.name));
            if let Some((file_name, media)) = &part.file {
                disposition.push_str(&format!(
                    "; filename=\"{}\"\r\nContent-Type: {media}",
                    quoted(file_name)
                ));
            }
            body.extend_from_slice(disposition.as_bytes());
            body.extend_from_slice(b"\r\n\r\n");
            body.extend_from_slice(&part.content);
            body.extend_from_slice(b"\r\n");
        }
        body.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
        Ok((format!("multipart/form-data; boundary={boundary}"), Bytes::from(body)))
    }
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|window| window == needle)
}
