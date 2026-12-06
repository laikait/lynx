//! What an uploaded file has to be before anything is done with it.

use std::fs;
use std::io::{self, Write as _};
use std::path::Path;

use lynx_core::{Error, Invalid, Result};
use lynx_http::UploadedFile;
use lynx_storage::Disk;

use crate::key::random;

const DEFAULT_BYTES: u64 = 4 * 1024 * 1024;
// A 5000x5000 photo passes. A small file that opens to gigabytes does not.
const DEFAULT_PIXELS: u64 = 25_000_000;
// Refused anywhere in a name: "avatar.php.jpg" ends in .jpg and some web
// servers still run it.
const EXECUTABLE: &[&str] = &[
    "php", "php3", "php4", "php5", "php7", "php8", "phtml", "phar", "phps", "cgi", "pl", "py", "rb", "sh", "bash",
    "exe", "com", "bat", "cmd", "jsp", "asp", "aspx", "htaccess", "htpasswd",
];

/// What one place in an application accepts. Nothing is applied by itself: an
/// avatar and a spreadsheet import want different rules.
///
/// ```ignore
/// let policy = UploadPolicy::images().max_bytes(512 * 1024);
/// let name = policy.store(&file, "storage/avatars").await?;
/// ```
#[derive(Debug, Clone)]
pub struct UploadPolicy {
    extensions: Vec<String>,
    max_bytes: u64,
    max_pixels: u64,
}

impl UploadPolicy {
    /// Files with one of these extensions, written without the dot, of at most
    /// 4 MiB. For `jpg`, `jpeg`, `png`, `gif`, `webp`, `pdf`, `txt` and `csv`
    /// the contents must also be what the name says. **Others are taken at
    /// their word.**
    pub fn new(extensions: &[&str]) -> Self {
        Self {
            extensions: extensions.iter().map(|e| e.to_ascii_lowercase()).collect(),
            max_bytes: DEFAULT_BYTES,
            max_pixels: DEFAULT_PIXELS,
        }
    }

    /// JPEG, PNG, GIF and WebP, of at most 25 million pixels.
    pub fn images() -> Self {
        Self::new(&["jpg", "jpeg", "png", "gif", "webp"])
    }

    /// PDF, CSV and plain text.
    pub fn documents() -> Self {
        Self::new(&["pdf", "csv", "txt"])
    }

    pub fn max_bytes(mut self, bytes: u64) -> Self {
        self.max_bytes = bytes;
        self
    }

    /// The most width times height of an image.
    pub fn max_pixels(mut self, pixels: u64) -> Self {
        self.max_pixels = pixels;
        self
    }

    /// Everything wrong with the file, so that its sender need not find out one
    /// thing at a time. Empty if it is accepted. The messages do not repeat
    /// anything the client sent.
    pub fn check(&self, file: &UploadedFile) -> Vec<String> {
        let mut problems = Vec::new();
        let extension = file.extension();
        let allowed = self.extensions.contains(&extension);
        if !allowed {
            problems.push(format!(
                "This kind of file is not accepted here. Allowed: {}.",
                self.extensions.join(", ")
            ));
        }
        let name = file.client_name().to_ascii_lowercase();
        if name.split('.').skip(1).any(|part| EXECUTABLE.contains(&part.trim())) {
            problems.push("The file name has the extension of a program in it.".to_owned());
        }
        if file.size() > self.max_bytes {
            problems.push(format!(
                "The file is {}; the limit is {}.",
                readable(file.size()),
                readable(self.max_bytes)
            ));
        }
        if allowed {
            match contents_are(&extension, file.bytes()) {
                Some(false) => problems.push(format!("The contents are not those of a .{extension} file.")),
                // Only an accepted file is looked into further.
                _ if problems.is_empty() && is_image(&extension) => {
                    problems.extend(self.image_problem(file.bytes()));
                }
                _ => {}
            }
        }
        problems
    }

    /// [`UploadPolicy::check`] of every file of a field, and a limit on how
    /// many. Each message begins with the file's name, for showing.
    pub fn check_all(&self, files: &[UploadedFile], most: usize) -> Vec<String> {
        if files.len() > most {
            return vec![format!("{} files were sent; the limit is {most}.", files.len())];
        }
        files
            .iter()
            .flat_map(|file| {
                let name = file.display_name(120);
                self.check(file)
                    .into_iter()
                    .map(move |problem| format!("{name}: {problem}"))
            })
            .collect()
    }

    // Reads the size from the image's header; the picture is not decoded.
    fn image_problem(&self, content: &[u8]) -> Option<String> {
        let Ok(size) = imagesize::blob_size(content) else {
            return Some("The image cannot be read.".to_owned());
        };
        let (width, height) = (size.width as u64, size.height as u64);
        (width.saturating_mul(height) > self.max_pixels).then(|| {
            format!(
                "The image is {width}x{height} pixels; the limit is {} pixels.",
                self.max_pixels
            )
        })
    }

    /// Writes the file into `directory`, making it if need be, under a new
    /// random name with the file's extension, and returns that name. The
    /// client's name is never used: keep it in a column if it is wanted.
    ///
    /// The file is checked first, and refused with [`Error::Invalid`] under
    /// `file`. A reader never finds it half written.
    pub async fn store(&self, file: &UploadedFile, directory: impl AsRef<Path>) -> Result<String> {
        let name = self.accepted_name(file)?;

        let directory = directory.as_ref().to_owned();
        let content = file.bytes().clone();
        let stored = name.clone();
        tokio::task::spawn_blocking(move || write(&directory, &stored, &content))
            .await
            .map_err(Error::internal)?
            .map_err(|error| Error::internal(format!("an upload could not be stored: {error}")))?;
        Ok(name)
    }

    /// The same, onto a disk: the file is checked, given a new random name, and
    /// kept under `directory` (`""` for the top of the disk). Returns its path
    /// on the disk, which is what to keep in a column and to give the disk
    /// again.
    pub async fn store_on(&self, file: &UploadedFile, disk: &Disk, directory: &str) -> Result<String> {
        let name = self.accepted_name(file)?;
        let path = match directory.trim_matches('/') {
            "" => name,
            directory => format!("{directory}/{name}"),
        };
        disk.put(&path, file.bytes().clone()).await?;
        Ok(path)
    }

    // The new name of an accepted file; the refusal of one that is not.
    fn accepted_name(&self, file: &UploadedFile) -> Result<String> {
        let mut invalid = Invalid::default();
        for problem in self.check(file) {
            invalid.add("file", problem);
        }
        if !invalid.is_empty() {
            return Err(Error::Invalid(invalid));
        }
        let random: String = random::<16>()?.iter().map(|b| format!("{b:02x}")).collect();
        // Safe as one part of a path: an allowed extension could still be odd.
        if !file.extension().bytes().all(|b| b.is_ascii_alphanumeric()) {
            return Err(Error::internal("an upload extension must be letters and digits"));
        }
        Ok(format!("{random}.{}", file.extension()))
    }
}

// Beside where it will be, then moved there in one step.
fn write(directory: &Path, name: &str, content: &[u8]) -> io::Result<()> {
    fs::create_dir_all(directory)?;
    let partial = directory.join(format!(".{name}.part"));
    let written = fs::File::create_new(&partial)
        .and_then(|mut file| file.write_all(content).and_then(|()| file.sync_all()))
        .and_then(|()| fs::rename(&partial, directory.join(name)));
    if written.is_err() {
        let _ = fs::remove_file(&partial);
    }
    written
}

fn is_image(extension: &str) -> bool {
    matches!(extension, "jpg" | "jpeg" | "png" | "gif" | "webp")
}

// Whether the contents are those the extension says: None if there is no telling.
// This looks at how a file begins, not at all of it.
fn contents_are(extension: &str, content: &[u8]) -> Option<bool> {
    Some(match extension {
        "jpg" | "jpeg" => content.starts_with(&[0xff, 0xd8, 0xff]),
        "png" => content.starts_with(b"\x89PNG\r\n\x1a\n"),
        "gif" => content.starts_with(b"GIF87a") || content.starts_with(b"GIF89a"),
        "webp" => content.starts_with(b"RIFF") && content.get(8..12) == Some(b"WEBP"),
        "pdf" => content.starts_with(b"%PDF-"),
        // Text has no control characters but those that lay it out.
        "txt" | "csv" => content
            .iter()
            .all(|b| !b.is_ascii_control() || matches!(b, b'\t' | b'\n' | b'\r' | 0x0c)),
        _ => return None,
    })
}

fn readable(bytes: u64) -> String {
    match bytes {
        0..1024 => format!("{bytes} bytes"),
        1024..1_048_576 => format!("{} KiB", bytes.div_ceil(1024)),
        _ => format!("{:.1} MiB", bytes as f64 / 1_048_576.0),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // The start of a PNG: its signature and the header saying how big it is.
    fn png(width: u32, height: u32) -> Vec<u8> {
        let mut bytes = b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR".to_vec();
        bytes.extend(width.to_be_bytes());
        bytes.extend(height.to_be_bytes());
        bytes.extend([8, 6, 0, 0, 0, 0, 0, 0, 0]);
        bytes
    }

    fn file(name: &str, content: &[u8]) -> UploadedFile {
        UploadedFile::new(name, Some("image/png"), content.to_vec())
    }

    #[test]
    fn name_size_contents_and_pixels_are_all_checked() {
        let images = UploadPolicy::images().max_bytes(100);
        assert!(images.check(&file("A.PNG", &png(10, 10))).is_empty());
        for (name, content) in [
            ("a.bmp", png(1, 1)),
            ("png", png(1, 1)),
            ("a.php.png", png(1, 1)),
            ("a.png", b"<?php echo 1;".to_vec()),
            // The media type the client claims counts for nothing.
            ("a.jpg", png(1, 1)),
            ("a.png", png(100_000, 100_000)),
            ("a.png", b"\x89PNG\r\n\x1a\n".to_vec()),
        ] {
            assert_eq!(images.check(&file(name, &content)).len(), 1, "{name}");
        }
        // Every problem at once.
        assert_eq!(images.check(&file("x.sh.gif", &[0; 200])).len(), 3);

        let documents = UploadPolicy::documents();
        assert!(documents.check(&file("a.csv", "a,é\r\n\t1,2\n".as_bytes())).is_empty());
        assert!(documents.check(&file("a.pdf", b"%PDF-1.7\n")).is_empty());
        assert!(!documents.check(&file("a.txt", b"MZ\x90\0\x03")).is_empty());
        // Nothing is known about this one, so only name and size are checked.
        assert!(
            UploadPolicy::new(&["ZIP"])
                .check(&file("a.zip", b"anything"))
                .is_empty()
        );

        let two = [file("a.png", &png(1, 1)), file("b.gif", b"no")];
        assert_eq!(images.check_all(&two, 1).len(), 1);
        assert!(images.check_all(&two, 2)[0].starts_with("b.gif: "));
    }

    #[tokio::test]
    async fn a_checked_file_is_kept_on_a_disk_under_a_new_name() {
        let disk = Disk::memory();
        let policy = UploadPolicy::images();
        let name = policy
            .store_on(&file("Me.PNG", &png(2, 2)), &disk, "/avatars/")
            .await
            .unwrap();
        assert!(name.starts_with("avatars/") && name.ends_with(".png") && name.len() == "avatars/".len() + 36);
        assert!(disk.exists(&name).await.unwrap());
        let top = policy.store_on(&file("a.png", &png(2, 2)), &disk, "").await.unwrap();
        assert!(!top.contains('/'));
        // Refused with the reasons, and nothing is kept.
        assert!(
            policy
                .store_on(&file("a.php.png", &png(2, 2)), &disk, "x")
                .await
                .is_err()
        );
        assert_eq!(disk.list("").await.unwrap().len(), 2);
    }

    #[test]
    fn sizes_are_written_for_people() {
        assert_eq!(readable(12), "12 bytes");
        assert_eq!(readable(1025), "2 KiB");
        assert_eq!(readable(DEFAULT_BYTES), "4.0 MiB");
    }
}
