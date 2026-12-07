//! Releases on this machine: a `lynx-vX.Y.Z.tar.gz`, or the folder it unpacks to.
//!
//! The archive is what `git archive --prefix=lynx/ | gzip` makes: a ustar
//! file, with pax headers for long names. Only that much of tar is read --
//! regular files and folders. A link, a device or any other entry stops the
//! unpacking, as does a name that would land outside the work folder.

use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use flate2::read::GzDecoder;
use sha2::{Digest, Sha256};

use crate::error::{UpdateError, UpdateResult};
use crate::manifest::{Manifest, hex};
use crate::{Release, Version};

/// The most an archive may unpack to, and the most entries it may hold: a
/// release is a few tens of megabytes, and a bigger archive is not one.
pub const MAX_UNPACKED: u64 = 1 << 30;
pub const MAX_ENTRIES: usize = 200_000;

/// A release already on this machine, for a server without internet access,
/// or one downloaded and checked by hand. When `<archive>.sha256` sits next
/// to the archive, the archive is checked against it before it is unpacked.
#[derive(Debug, Clone)]
pub struct ArchiveSource {
    path: PathBuf,
}

impl ArchiveSource {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The version of the release here.
    pub fn latest(&self) -> UpdateResult<Version> {
        Ok(self.manifest_here()?.version)
    }

    /// The release, unpacked under `work` unless it is a folder already.
    pub fn fetch(&self, version: Version, work: &Path) -> UpdateResult<Release> {
        let release = match self.path.is_dir() {
            true => Release::open(&self.path)?,
            false => {
                let checksum = sibling(&self.path, ".sha256");
                if checksum.is_file() {
                    let text = fs::read_to_string(&checksum)
                        .map_err(|_| UpdateError::new(format!("{} cannot be read", checksum.display())))?;
                    verify_file(&self.path, &text)?;
                }
                Release::open(&unpack(&self.path, work)?)?
            }
        };
        match release.manifest.version == version {
            true => Ok(release),
            false => Err(UpdateError::version_mismatch(
                &version.to_string(),
                &release.manifest.version.to_string(),
            )),
        }
    }

    /// The manifest of `version`, if that is the release here.
    pub fn manifest(&self, version: Version) -> Option<Manifest> {
        self.manifest_here().ok().filter(|m| m.version == version)
    }

    pub fn describe(&self) -> String {
        self.path
            .file_name()
            .map_or_else(|| self.path.display().to_string(), |n| n.to_string_lossy().into_owned())
    }

    fn manifest_here(&self) -> UpdateResult<Manifest> {
        let name = self.path.display().to_string();
        if self.path.is_dir() {
            return Ok(Release::open(&self.path)?.manifest);
        }
        let file = fs::File::open(&self.path).map_err(|_| UpdateError::not_a_release(&name))?;
        let mut found = None;
        read_tar(file, &mut |path, mut contents| {
            let top = path == Manifest::FILE;
            let nested = path.split_once('/').is_some_and(|(_, rest)| rest == Manifest::FILE);
            if found.is_none() && (top || nested) {
                found = Some(contents.read_all()?);
            }
            Ok(())
        })
        .map_err(|e| match e.kind() {
            io::ErrorKind::InvalidData => UpdateError::new(format!("{name}: {e}")),
            _ => UpdateError::not_a_release(&name),
        })?;
        let json = found.ok_or_else(|| UpdateError::not_a_release(&name))?;
        Manifest::from_json(&String::from_utf8_lossy(&json), &name)
    }
}

/// `<path><suffix>`: `lynx-v1.0.0.tar.gz.sha256`.
pub(crate) fn sibling(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}

/// Check bytes against `sha256sum` output: `<hex>  <name>`.
pub fn verify(bytes: &[u8], checksum: &str, name: &str) -> UpdateResult<()> {
    let expected = checksum.trim().get(..64).unwrap_or("").to_ascii_lowercase();
    let actual = hex(&Sha256::digest(bytes));
    match expected.len() == 64 && expected == actual {
        true => Ok(()),
        false => Err(UpdateError::checksum(name)),
    }
}

pub(crate) fn verify_file(path: &Path, checksum: &str) -> UpdateResult<()> {
    let name = path
        .file_name()
        .map_or_else(String::new, |n| n.to_string_lossy().into_owned());
    let actual = crate::manifest::hash_file(path).map_err(|_| UpdateError::not_a_release(&name))?;
    let expected = checksum.trim().get(..64).unwrap_or("").to_ascii_lowercase();
    match expected == actual {
        true => Ok(()),
        false => Err(UpdateError::checksum(&name)),
    }
}

/// Unpack a release archive under `work`, and return the folder holding its
/// framework.json: `work` itself, or the one folder `--prefix` put it in.
///
/// Every name is checked before its file is written, and nothing is written
/// outside `work`.
pub fn unpack(archive: &Path, work: &Path) -> UpdateResult<PathBuf> {
    let name = archive.display().to_string();
    extract(archive, work)?;
    if work.join(Manifest::FILE).is_file() {
        return Ok(work.to_path_buf());
    }
    let folders: Vec<PathBuf> = fs::read_dir(work)
        .map_err(|e| UpdateError::unwritable(&work.display().to_string(), e))?
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .collect();
    match folders.as_slice() {
        [only] if only.join(Manifest::FILE).is_file() => Ok(only.clone()),
        _ => Err(UpdateError::not_a_release(&name)),
    }
}

/// Unpack any archive this module reads into `work`, with the same checks as
/// [`unpack`], whatever it holds.
pub fn extract(archive: &Path, work: &Path) -> UpdateResult<()> {
    let name = archive.display().to_string();
    let file = fs::File::open(archive).map_err(|_| UpdateError::not_a_release(&name))?;
    fs::create_dir_all(work).map_err(|e| UpdateError::unwritable(&work.display().to_string(), e))?;
    read_tar(file, &mut |path, mut contents| {
        let target = work.join(path);
        if contents.is_dir {
            return fs::create_dir_all(&target);
        }
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)?;
        }
        let mut out = fs::File::create(&target)?;
        io::copy(&mut contents, &mut out)?;
        Ok(())
    })
    .map_err(|e| match e.kind() {
        io::ErrorKind::InvalidData => UpdateError::new(format!("{name}: {e}")),
        _ => UpdateError::unwritable(&work.display().to_string(), e),
    })
}

/// What goes into an archive [`pack`] writes.
pub enum Packed {
    /// A file on disk, and whether it is a program.
    File(PathBuf, bool),
    Bytes(Vec<u8>),
}

/// Write a gzipped tar that [`extract`] reads: regular files only, with a pax
/// header for a name longer than ustar holds. It is written beside `out` and
/// renamed into place, so a half-written archive never has the name.
pub fn pack(entries: &[(String, Packed)], out: &Path) -> UpdateResult<()> {
    let target = out.display().to_string();
    if let Some(parent) = out.parent() {
        fs::create_dir_all(parent).map_err(|e| UpdateError::unwritable(&target, e))?;
    }
    let temporary = sibling(out, ".lynx-update");
    let written = (|| -> io::Result<()> {
        let file = fs::File::create(&temporary)?;
        let mut gz = flate2::write::GzEncoder::new(io::BufWriter::new(file), flate2::Compression::default());
        for (path, entry) in entries {
            if !safe(path) {
                return Err(invalid(format!("\"{path}\" cannot be a name in an archive")));
            }
            let (size, mode) = match entry {
                Packed::File(source, program) => (fs::metadata(source)?.len(), if *program { 0o755 } else { 0o644 }),
                Packed::Bytes(bytes) => (bytes.len() as u64, 0o644),
            };
            if path.len() > 100 {
                let record = pax_record("path", path);
                write_header(&mut gz, "PaxHeader", record.len() as u64, 0o644, b'x')?;
                write_padded(&mut gz, &mut record.as_slice())?;
            }
            let short: String = path.chars().take(100).collect();
            write_header(&mut gz, &short, size, mode, b'0')?;
            match entry {
                Packed::File(source, _) => {
                    let copied = write_padded(&mut gz, &mut fs::File::open(source)?)?;
                    if copied != size {
                        return Err(io::Error::other(format!(
                            "{} changed while it was packed",
                            source.display()
                        )));
                    }
                }
                Packed::Bytes(bytes) => {
                    write_padded(&mut gz, &mut bytes.as_slice())?;
                }
            }
        }
        gz.write_all(&[0; 1024])?;
        let mut buffered = gz.finish()?;
        buffered.flush()?;
        buffered.get_ref().sync_all()?;
        drop(buffered);
        fs::rename(&temporary, out)
    })();
    if let Err(e) = written {
        let _ = fs::remove_file(&temporary);
        return Err(UpdateError::unwritable(&target, e));
    }
    Ok(())
}

fn write_header(out: &mut impl Write, name: &str, size: u64, mode: u32, kind: u8) -> io::Result<()> {
    let mut header = [0u8; 512];
    let name = name.as_bytes();
    header[..name.len().min(100)].copy_from_slice(&name[..name.len().min(100)]);
    header[100..108].copy_from_slice(format!("{mode:07o}\0").as_bytes());
    header[108..116].copy_from_slice(b"0000000\0");
    header[116..124].copy_from_slice(b"0000000\0");
    if size >= 8 << 30 {
        return Err(invalid("a file is too large for an archive"));
    }
    header[124..136].copy_from_slice(format!("{size:011o}\0").as_bytes());
    header[136..148].copy_from_slice(b"00000000000\0");
    header[156] = kind;
    header[257..263].copy_from_slice(b"ustar\0");
    header[263..265].copy_from_slice(b"00");
    header[148..156].copy_from_slice(b"        ");
    let sum: u64 = header.iter().map(|&b| u64::from(b)).sum();
    header[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
    out.write_all(&header)
}

/// Copy `from` and pad it to a whole block; the bytes copied.
fn write_padded(out: &mut impl Write, from: &mut impl Read) -> io::Result<u64> {
    let copied = io::copy(from, out)?;
    let rest = (512 - copied % 512) % 512;
    out.write_all(&vec![0; usize::try_from(rest).unwrap_or(0)])?;
    Ok(copied)
}

/// `<length> <key>=<value>\n`, where the length counts itself.
fn pax_record(key: &str, value: &str) -> Vec<u8> {
    let body = format!(" {key}={value}\n");
    let mut length = body.len() + 1;
    while length.to_string().len() + body.len() != length {
        length = length.to_string().len() + body.len();
    }
    format!("{length}{body}").into_bytes()
}

/// One entry's contents, read from the archive as it is consumed.
pub(crate) struct Contents<'a> {
    reader: &'a mut dyn Read,
    is_dir: bool,
}

impl Contents<'_> {
    fn read_all(&mut self) -> io::Result<Vec<u8>> {
        let mut bytes = Vec::new();
        self.reader.read_to_end(&mut bytes)?;
        Ok(bytes)
    }
}

impl Read for Contents<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.reader.read(buf)
    }
}

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}

/// Read a gzipped tar, calling `entry` with each file and folder's checked
/// relative path. Anything else in it is refused.
fn read_tar(file: fs::File, entry: &mut dyn FnMut(&str, Contents<'_>) -> io::Result<()>) -> io::Result<()> {
    let mut reader = GzDecoder::new(io::BufReader::new(file));
    let mut long_name: Option<String> = None;
    let mut total: u64 = 0;
    let mut count = 0usize;
    loop {
        let mut header = [0u8; 512];
        if !read_block(&mut reader, &mut header)? {
            return Err(invalid("the archive ends without its end marker"));
        }
        if header.iter().all(|&b| b == 0) {
            return Ok(());
        }
        check_sum(&header)?;
        let size = octal(&header[124..136]).ok_or_else(|| invalid("an entry has a malformed size"))?;
        let padded = size.div_ceil(512) * 512;
        total = total.saturating_add(size);
        count += 1;
        if total > MAX_UNPACKED || count > MAX_ENTRIES {
            return Err(invalid("the archive is larger than any release"));
        }
        let kind = header[156];
        match kind {
            // A pax header: its `path` names the next entry.
            b'x' | b'L' => {
                if size > 64 * 1024 {
                    return Err(invalid("an extended header is too large"));
                }
                let mut data = vec![0; usize::try_from(padded).map_err(|_| invalid("too large"))?];
                reader.read_exact(&mut data)?;
                data.truncate(usize::try_from(size).map_err(|_| invalid("too large"))?);
                long_name = match kind {
                    b'x' => pax_path(&data)?,
                    _ => Some(String::from_utf8_lossy(&data).trim_end_matches('\0').to_owned()),
                };
                continue;
            }
            // The global header git archive starts with: the commit id.
            b'g' => {
                io::copy(&mut (&mut reader).take(padded), &mut io::sink())?;
                continue;
            }
            b'0' | 0 | b'5' => {}
            _ => {
                return Err(invalid(
                    "the archive holds a link or a special file, which no release has",
                ));
            }
        }
        let path = match long_name.take() {
            Some(name) => name,
            None => ustar_name(&header),
        };
        let is_dir = kind == b'5';
        let path = path.trim_end_matches('/');
        if path.is_empty() || path == "." {
            io::copy(&mut (&mut reader).take(padded), &mut io::sink())?;
            continue;
        }
        if !safe(path) {
            return Err(invalid(format!("the archive names \"{path}\", outside the release")));
        }
        let mut limited = (&mut reader).take(size);
        entry(
            path,
            Contents {
                reader: &mut limited,
                is_dir,
            },
        )?;
        // Whatever the callback left unread, then the padding to the next header.
        io::copy(&mut limited, &mut io::sink())?;
        io::copy(&mut (&mut reader).take(padded - size), &mut io::sink())?;
    }
}

fn read_block(reader: &mut impl Read, block: &mut [u8; 512]) -> io::Result<bool> {
    let mut filled = 0;
    while filled < 512 {
        match reader.read(&mut block[filled..])? {
            0 if filled == 0 => return Ok(false),
            0 => return Err(invalid("the archive is cut short")),
            n => filled += n,
        }
    }
    Ok(true)
}

fn check_sum(header: &[u8; 512]) -> io::Result<()> {
    let stored = octal(&header[148..156]).ok_or_else(|| invalid("an entry has a malformed checksum"))?;
    let sum: u64 = header
        .iter()
        .enumerate()
        .map(|(i, &b)| {
            if (148..156).contains(&i) {
                u64::from(b' ')
            } else {
                u64::from(b)
            }
        })
        .sum();
    match sum == stored {
        true => Ok(()),
        false => Err(invalid("an entry's header is damaged")),
    }
}

fn octal(field: &[u8]) -> Option<u64> {
    let text = std::str::from_utf8(field).ok()?;
    let text = text.trim_matches(|c: char| c == '\0' || c == ' ');
    match text.is_empty() {
        true => Some(0),
        false => u64::from_str_radix(text, 8).ok(),
    }
}

fn field(bytes: &[u8]) -> String {
    let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
    String::from_utf8_lossy(&bytes[..end]).into_owned()
}

fn ustar_name(header: &[u8; 512]) -> String {
    let name = field(&header[0..100]);
    // Only a POSIX header has a prefix there; GNU tar keeps times in that space.
    let prefix = match &header[257..263] == b"ustar\0" {
        true => field(&header[345..500]),
        false => String::new(),
    };
    match prefix.is_empty() {
        true => name,
        false => format!("{prefix}/{name}"),
    }
}

/// The `path` record of a pax header: lines of `<length> <key>=<value>\n`.
fn pax_path(data: &[u8]) -> io::Result<Option<String>> {
    let mut rest = data;
    let mut path = None;
    while !rest.is_empty() {
        let space = rest
            .iter()
            .position(|&b| b == b' ')
            .ok_or_else(|| invalid("a pax header is malformed"))?;
        let length: usize = std::str::from_utf8(&rest[..space])
            .ok()
            .and_then(|l| l.parse().ok())
            .filter(|&l| l > space + 1 && l <= rest.len())
            .ok_or_else(|| invalid("a pax header is malformed"))?;
        let record = &rest[space + 1..length];
        let record = record.strip_suffix(b"\n").unwrap_or(record);
        if let Some(value) = record.strip_prefix(b"path=") {
            path = Some(String::from_utf8(value.to_vec()).map_err(|_| invalid("a name is not UTF-8"))?);
        }
        rest = &rest[length..];
    }
    Ok(path)
}

/// A name that stays inside the folder it is unpacked into.
fn safe(path: &str) -> bool {
    let bytes = path.as_bytes();
    let drive = bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':';
    !(path.starts_with('/')
        || drive
        || path.contains(['\\', '\0', ':'])
        || path.split('/').any(|s| s.is_empty() || s == "." || s == ".."))
}
