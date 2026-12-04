//! `multipart/form-data`, which is how a browser sends files.

use std::fmt;

use bytes::Bytes;
use lynx_core::{Error, Result};
use memchr::memmem;

// More fields than any form has, and few enough to look through repeatedly.
const MOST_PARTS: usize = 1000;
// The headers of one part: a disposition and a type.
const LONGEST_HEADERS: usize = 8 * 1024;

/// A file sent with a form. Everything but its contents is what the client said,
/// so none of it is proof of anything.
#[derive(Clone)]
pub struct UploadedFile {
    name: String,
    media_type: Option<String>,
    content: Bytes,
}

impl UploadedFile {
    /// For tests and commands: requests make their own.
    pub fn new(name: &str, media_type: Option<&str>, content: impl Into<Bytes>) -> Self {
        Self {
            name: name.to_owned(),
            media_type: media_type.map(str::to_owned),
            content: content.into(),
        }
    }

    /// The name the client gave, with any directories removed. It is still the
    /// client's text: never store a file under it.
    pub fn client_name(&self) -> String {
        let name = self.name.replace('\0', "");
        // Both separators, whatever the system, before taking the last part.
        match name.rsplit(['/', '\\']).next() {
            Some("." | "..") | None => String::new(),
            Some(last) => last.to_owned(),
        }
    }

    /// [`UploadedFile::client_name`] made fit to show: no control characters
    /// and none that reorder text, at most `max` characters.
    pub fn display_name(&self, max: usize) -> String {
        let reorders = |c: char| matches!(c, '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}');
        self.client_name()
            .chars()
            .filter(|c| !c.is_control() && !reorders(*c))
            .take(max.max(1))
            .collect()
    }

    /// What follows the last dot of the name, in lower case. `""` if no dot.
    pub fn extension(&self) -> String {
        self.client_name()
            .rsplit_once('.')
            .map(|(_, extension)| extension.to_ascii_lowercase())
            .unwrap_or_default()
    }

    /// The media type the client claimed.
    pub fn client_media_type(&self) -> Option<&str> {
        self.media_type.as_deref()
    }

    pub fn size(&self) -> u64 {
        self.content.len() as u64
    }

    pub fn bytes(&self) -> &Bytes {
        &self.content
    }
}

// The contents are somebody's file, and do not belong in a log.
impl fmt::Debug for UploadedFile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("UploadedFile")
            .field("size", &self.content.len())
            .finish_non_exhaustive()
    }
}

// One field of the form: text, or a file.
pub(crate) enum Part {
    Text(String, Bytes),
    File(String, UploadedFile),
}

// The parts of a body, in order. Contents are slices of it, not copies.
pub(crate) fn parse(content_type: &str, body: &Bytes) -> Result<Vec<Part>> {
    let refused = || Error::http(400, "The body is not valid multipart.");

    let boundary = parameters(content_type)
        .find(|(key, _)| key.eq_ignore_ascii_case("boundary"))
        .map(|(_, value)| value)
        .filter(|b| !b.is_empty() && b.len() <= 70)
        .ok_or_else(refused)?;
    let delimiter = format!("\r\n--{boundary}");
    let finder = memmem::Finder::new(delimiter.as_bytes());

    // The first delimiter may open the body, with no line break before it.
    let mut at = match body.starts_with(&delimiter.as_bytes()[2..]) {
        true => delimiter.len() - 2,
        false => finder.find(body).ok_or_else(refused)? + delimiter.len(),
    };
    let mut parts = Vec::new();
    for _ in 0..=MOST_PARTS {
        let rest = &body[at..];
        if rest.starts_with(b"--") {
            return Ok(parts);
        }
        let padding = rest.iter().take_while(|b| matches!(b, b' ' | b'\t')).count();
        if !rest[padding..].starts_with(b"\r\n") {
            return Err(refused());
        }
        let headers = at + padding + 2;
        let window = &body[headers..body.len().min(headers + LONGEST_HEADERS)];
        let length = memmem::find(window, b"\r\n\r\n").ok_or_else(refused)?;
        let content = headers + length + 4;
        let size = finder.find(&body[content..]).ok_or_else(refused)?;
        let found = part(
            &String::from_utf8_lossy(&window[..length]),
            body.slice(content..content + size),
        )
        .ok_or_else(refused)?;
        parts.extend(found);
        at = content + size + delimiter.len();
    }
    Err(Error::http(400, "The form has too many fields."))
}

// None if the headers do not name a field; Some(None) for a file input in which
// no file was chosen, which a browser still sends.
fn part(headers: &str, content: Bytes) -> Option<Option<Part>> {
    let header = |wanted: &str| {
        headers.split("\r\n").find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case(wanted).then(|| value.trim())
        })
    };
    let disposition = header("content-disposition")?;
    let kind = disposition.split(';').next()?.trim();
    if !kind.eq_ignore_ascii_case("form-data") {
        return None;
    }
    let value = |wanted: &str| {
        parameters(disposition)
            .find(|(key, _)| key.eq_ignore_ascii_case(wanted))
            .map(|(_, value)| unescape(value))
    };
    let field = value("name")?;
    Some(match value("filename") {
        None => Some(Part::Text(field, content)),
        Some(name) if name.is_empty() => None,
        Some(name) => {
            let file = UploadedFile {
                name,
                media_type: header("content-type").map(str::to_owned),
                content,
            };
            Some(Part::File(field, file))
        }
    })
}

// The `key=value` pairs after the first `;`. A quoted value ends at the next
// quote: browsers write a quote inside one as %22, and a backslash as itself.
fn parameters(header: &str) -> impl Iterator<Item = (&str, &str)> {
    let mut rest = header.split_once(';').map_or("", |(_, rest)| rest);
    std::iter::from_fn(move || {
        let (key, after) = rest.split_once('=')?;
        let after = after.trim_start();
        let (value, next) = match after.strip_prefix('"') {
            Some(quoted) => {
                let (value, next) = quoted.split_once('"')?;
                (value, next.split_once(';').map_or("", |(_, next)| next))
            }
            None => {
                let (value, next) = after.split_once(';').unwrap_or((after, ""));
                (value.trim_end(), next)
            }
        };
        rest = next;
        // A parameter with no value before this one is left out.
        let key = key.rsplit(';').next().unwrap_or(key).trim();
        Some((key, value))
    })
}

// The three characters a browser escapes in a name.
fn unescape(name: &str) -> String {
    name.replace("%22", "\"").replace("%0D", "\r").replace("%0A", "\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    const KIND: &str = "multipart/form-data; boundary=XX";

    fn parsed(body: &str) -> Result<Vec<Part>> {
        parse(KIND, &Bytes::copy_from_slice(body.as_bytes()))
    }

    fn field(name: &str, rest: &str, content: &str) -> String {
        format!("--XX\r\nContent-Disposition: form-data; name=\"{name}\"{rest}\r\n\r\n{content}\r\n")
    }

    #[test]
    fn fields_and_files_are_read_with_their_contents_whole() {
        let body = format!(
            "ignored\r\n{}{}{}{}--XX--\r\nignored",
            field("title", "", "a\r\nb --XX"),
            field(
                "photo",
                "; filename=\"C:\\pics\\a%22; b.PNG\"\r\nContent-Type: image/png",
                "\0\r\n\r\n"
            ),
            field("none", "; filename=\"\"\r\nContent-Type: application/octet-stream", ""),
            field("empty", "", ""),
        );

        let parts = parsed(&body).unwrap();

        let [
            Part::Text(title, text),
            Part::File(photo, file),
            Part::Text(empty, nothing),
        ] = &parts[..]
        else {
            panic!("{} parts", parts.len());
        };
        assert_eq!((title.as_str(), &text[..]), ("title", &b"a\r\nb --XX"[..]));
        assert_eq!((photo.as_str(), &file.bytes()[..]), ("photo", &b"\0\r\n\r\n"[..]));
        assert_eq!(file.client_name(), "a\"; b.PNG");
        assert_eq!(file.extension(), "png");
        assert_eq!(file.client_media_type(), Some("image/png"));
        assert_eq!((empty.as_str(), nothing.len()), ("empty", 0));
        assert!(parsed("--XX--").unwrap().is_empty());
    }

    #[test]
    fn what_is_not_multipart_is_refused() {
        let whole = field("a", "", "1");
        let long = format!("; x=\"{}\"", "a".repeat(LONGEST_HEADERS));
        for body in [
            "",
            "nothing",
            "--XX",
            "--XXjunk\r\n",
            // Cut short.
            whole.as_str(),
            "--XX\r\n\r\ncontent\r\n--XX--",
            "--XX\r\nContent-Type: text/plain\r\n\r\n1\r\n--XX--",
            "--XX\r\nContent-Disposition: attachment; name=\"a\"\r\n\r\n1\r\n--XX--",
            "--XX\r\nContent-Disposition: form-data\r\n\r\n1\r\n--XX--",
            &format!("{}--XX--", field("a", &long, "1")),
        ] {
            assert!(parsed(body).is_err(), "{body:?}");
        }
        let many = field("a", "", "1").repeat(MOST_PARTS);
        assert_eq!(parsed(&format!("{many}--XX--")).unwrap().len(), MOST_PARTS);
        assert!(parsed(&format!("{many}{whole}--XX--")).is_err());
        for kind in ["multipart/form-data", "multipart/form-data; boundary="] {
            assert!(parse(kind, &Bytes::from_static(b"----")).is_err());
        }
    }

    #[test]
    fn a_name_cannot_carry_a_path_or_disguise_itself() {
        let named = |name: &str| UploadedFile::new(name, None, "");
        assert_eq!(named("../../etc/passwd").client_name(), "passwd");
        assert_eq!(named("..\\..\\boot.ini").client_name(), "boot.ini");
        assert_eq!(named("a/..").client_name(), "");
        assert_eq!(named("a.php\0.jpg").client_name(), "a.php.jpg");
        assert_eq!(named("photo\u{202E}gpj.exe\n").display_name(120), "photogpj.exe");
        assert_eq!(named("héllo.txt").display_name(3), "hél");
        assert_eq!(named("README").extension(), "");
    }
}
