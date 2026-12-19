use std::fs;
use std::io::{self, Read as _, Seek as _, Write as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use bytes::Bytes;
use lynx_core::{BoxFuture, Error, Result};

use crate::{CHUNK, DEFAULT_MAX_BYTES, Driver, MAX_LISTED, Sink, Source, clean};

static PARTS: AtomicU64 = AtomicU64::new(0);

/// Files in a folder. Nothing written leaves the folder: a path cannot climb
/// out of it (see [`crate::Disk`]), and a link inside it that leads out is
/// refused when read, never followed when written.
pub struct LocalDriver {
    root: PathBuf,
    max_bytes: u64,
}

impl LocalDriver {
    /// The folder is made when something is first written. One that is there and
    /// is not a folder is an error now.
    pub fn new(root: impl Into<PathBuf>) -> Result<Self> {
        let root = root.into();
        if root.exists() && !root.is_dir() {
            return Err(Error::boot(format!("{} is there, and is not a folder", root.display())));
        }
        Ok(Self {
            root,
            max_bytes: DEFAULT_MAX_BYTES,
        })
    }

    /// The largest file `get` reads into memory.
    pub fn with_max_bytes(mut self, bytes: u64) -> Self {
        self.max_bytes = bytes;
        self
    }

    // The file of this path as the system names it, if it is there and inside
    // the folder.
    fn existing(&self, path: &str) -> io::Result<Option<PathBuf>> {
        let Some(root) = canonical(&self.root)? else {
            return Ok(None);
        };
        let Some(found) = canonical(&self.root.join(path))? else {
            return Ok(None);
        };
        if found.starts_with(&root) {
            Ok(Some(found))
        } else {
            Err(io::Error::other("a link leads out of the disk"))
        }
    }

    // The folder the file goes in, made one name at a time, so that no link on
    // the way can lead the write elsewhere.
    fn parent(&self, path: &str) -> io::Result<(PathBuf, String)> {
        fs::create_dir_all(&self.root)?;
        let mut folder = fs::canonicalize(&self.root)?;
        let parts: Vec<&str> = path.split('/').collect();
        let (name, folders) = parts.split_last().ok_or_else(|| io::Error::other("empty path"))?;
        for part in folders {
            folder.push(part);
            match fs::symlink_metadata(&folder) {
                Ok(meta) if meta.file_type().is_symlink() => return Err(io::Error::other("a link is in the way")),
                Ok(meta) if meta.is_dir() => {}
                Ok(_) => return Err(io::Error::other("a file is where a folder should be")),
                Err(error) if error.kind() == io::ErrorKind::NotFound => match fs::create_dir(&folder) {
                    Err(error) if error.kind() != io::ErrorKind::AlreadyExists => return Err(error),
                    _ => {}
                },
                Err(error) => return Err(error),
            }
        }
        Ok((folder, (*name).to_owned()))
    }
}

// A file open for reading: the same file to the end, even if a new one is moved
// over its name meanwhile.
struct FileSource {
    file: Option<fs::File>,
    size: u64,
    left: u64,
}

impl Source for FileSource {
    fn size(&self) -> u64 {
        self.size
    }

    fn next(&mut self) -> BoxFuture<'_, Result<Option<Bytes>>> {
        Box::pin(async move {
            if self.left == 0 {
                return Ok(None);
            }
            let mut file = self
                .file
                .take()
                .ok_or_else(|| Error::internal("storage: the file could not be read on"))?;
            let want = usize::try_from(self.left).map_or(CHUNK, |left| left.min(CHUNK));
            let (file, read) = blocking(move || {
                let mut piece = vec![0; want];
                let mut have = 0;
                while have < want {
                    match file.read(&mut piece[have..]) {
                        Ok(0) => break,
                        Ok(n) => have += n,
                        Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                        Err(error) => return Err(failed("could not read the file", &error)),
                    }
                }
                piece.truncate(have);
                Ok((file, piece))
            })
            .await?;
            if read.len() != want {
                return Err(Error::internal("storage: the file got shorter while it was read"));
            }
            self.left -= want as u64;
            self.file = Some(file);
            Ok(Some(Bytes::from(read)))
        })
    }

    fn range(&mut self, start: u64, end: u64) -> BoxFuture<'_, Result<()>> {
        Box::pin(async move {
            let mut file = self
                .file
                .take()
                .ok_or_else(|| Error::internal("storage: the file could not be read on"))?;
            let file = blocking(move || {
                file.seek(io::SeekFrom::Start(start))
                    .map(|_| file)
                    .map_err(|e| failed("could not read the file", &e))
            })
            .await?;
            self.left = end - start;
            self.file = Some(file);
            Ok(())
        })
    }
}

// A file being written beside its place. It is moved there by `finish`, and
// removed if the sink goes away before.
struct FileSink {
    file: Option<fs::File>,
    partial: PathBuf,
    target: PathBuf,
    done: bool,
}

impl Sink for FileSink {
    fn write(&mut self, chunk: Bytes) -> BoxFuture<'_, Result<()>> {
        Box::pin(async move {
            let mut file = self
                .file
                .take()
                .ok_or_else(|| Error::internal("storage: the file could not be written on"))?;
            let file = blocking(move || {
                file.write_all(&chunk)
                    .map(|()| file)
                    .map_err(|e| failed("could not write the file", &e))
            })
            .await?;
            self.file = Some(file);
            Ok(())
        })
    }

    fn finish(mut self: Box<Self>) -> BoxFuture<'static, Result<()>> {
        Box::pin(async move {
            let file = self
                .file
                .take()
                .ok_or_else(|| Error::internal("storage: the file could not be written on"))?;
            let (partial, target) = (self.partial.clone(), self.target.clone());
            blocking(move || {
                file.sync_all()
                    .and_then(|()| fs::rename(&partial, &target))
                    .map_err(|e| failed("could not write the file", &e))
            })
            .await?;
            self.done = true;
            Ok(())
        })
    }

    fn abort(self: Box<Self>) -> BoxFuture<'static, Result<()>> {
        Box::pin(async { Ok(()) })
    }
}

impl Drop for FileSink {
    fn drop(&mut self) {
        if !self.done {
            self.file = None;
            let _ = fs::remove_file(&self.partial);
        }
    }
}

fn canonical(path: &Path) -> io::Result<Option<PathBuf>> {
    match fs::canonicalize(path) {
        Ok(found) => Ok(Some(found)),
        Err(error) if matches!(error.kind(), io::ErrorKind::NotFound | io::ErrorKind::NotADirectory) => Ok(None),
        Err(error) => Err(error),
    }
}

fn failed(what: &str, error: &io::Error) -> Error {
    Error::internal(format!("storage: {what}: {error}"))
}

async fn blocking<T: Send + 'static>(work: impl FnOnce() -> Result<T> + Send + 'static) -> Result<T> {
    tokio::task::spawn_blocking(work).await.map_err(Error::internal)?
}

impl Driver for LocalDriver {
    fn local(&self) -> bool {
        true
    }

    fn streams(&self) -> bool {
        true
    }

    fn open<'a>(&'a self, path: &'a str) -> BoxFuture<'a, Result<Option<Box<dyn Source>>>> {
        Box::pin(async move {
            let found = self.existing(path).map_err(|e| failed("could not read the file", &e))?;
            blocking(move || {
                let Some(found) = found else { return Ok(None) };
                let file = fs::File::open(&found).map_err(|e| failed("could not read the file", &e))?;
                let meta = file.metadata().map_err(|e| failed("could not read the file", &e))?;
                if !meta.is_file() {
                    return Ok(None);
                }
                let source: Box<dyn Source> = Box::new(FileSource {
                    file: Some(file),
                    size: meta.len(),
                    left: meta.len(),
                });
                Ok(Some(source))
            })
            .await
        })
    }

    fn create<'a>(&'a self, path: &'a str) -> BoxFuture<'a, Result<Box<dyn Sink>>> {
        Box::pin(async move {
            let (folder, name) = self.parent(path).map_err(|e| failed("could not make the folder", &e))?;
            blocking(move || {
                let target = folder.join(&name);
                if fs::symlink_metadata(&target).is_ok_and(|meta| meta.is_dir()) {
                    return Err(Error::internal("storage: a folder is where the file should be"));
                }
                let partial = folder.join(format!(
                    ".upload.{}.{}.part",
                    std::process::id(),
                    PARTS.fetch_add(1, Ordering::Relaxed)
                ));
                let file = fs::File::create_new(&partial).map_err(|e| failed("could not write the file", &e))?;
                let sink: Box<dyn Sink> = Box::new(FileSink {
                    file: Some(file),
                    partial,
                    target,
                    done: false,
                });
                Ok(sink)
            })
            .await
        })
    }

    fn describe(&self) -> String {
        format!("folder {}", self.root.display())
    }

    fn put<'a>(&'a self, path: &'a str, content: Bytes) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let (folder, name) = self.parent(path).map_err(|e| failed("could not make the folder", &e))?;
            blocking(move || {
                let target = folder.join(&name);
                if fs::symlink_metadata(&target).is_ok_and(|meta| meta.is_dir()) {
                    return Err(Error::internal("storage: a folder is where the file should be"));
                }
                // Beside where it will be, then moved there in one step.
                let partial = folder.join(format!(
                    ".upload.{}.{}.part",
                    std::process::id(),
                    PARTS.fetch_add(1, Ordering::Relaxed)
                ));
                let written = fs::File::create_new(&partial)
                    .and_then(|mut file| file.write_all(&content).and_then(|()| file.sync_all()))
                    .and_then(|()| fs::rename(&partial, &target));
                if written.is_err() {
                    let _ = fs::remove_file(&partial);
                }
                written.map_err(|e| failed("could not write the file", &e))
            })
            .await
        })
    }

    fn get<'a>(&'a self, path: &'a str) -> BoxFuture<'a, Result<Option<Bytes>>> {
        Box::pin(async move {
            let max = self.max_bytes;
            let found = self.existing(path).map_err(|e| failed("could not read the file", &e))?;
            blocking(move || {
                let Some(found) = found else { return Ok(None) };
                let meta = fs::metadata(&found).map_err(|e| failed("could not read the file", &e))?;
                if !meta.is_file() {
                    return Ok(None);
                }
                if meta.len() > max {
                    return Err(Error::internal(format!(
                        "storage: a file of {} bytes is more than the {max} a disk reads at once",
                        meta.len()
                    )));
                }
                fs::read(&found)
                    .map(|content| Some(Bytes::from(content)))
                    .map_err(|e| failed("could not read the file", &e))
            })
            .await
        })
    }

    fn size<'a>(&'a self, path: &'a str) -> BoxFuture<'a, Result<Option<u64>>> {
        Box::pin(async move {
            let found = self
                .existing(path)
                .map_err(|e| failed("could not look at the file", &e))?;
            blocking(move || {
                let Some(found) = found else { return Ok(None) };
                let meta = fs::metadata(&found).map_err(|e| failed("could not look at the file", &e))?;
                Ok(meta.is_file().then_some(meta.len()))
            })
            .await
        })
    }

    fn delete<'a>(&'a self, path: &'a str) -> BoxFuture<'a, Result<bool>> {
        Box::pin(async move {
            let (root, full) = (self.root.clone(), self.root.join(path));
            blocking(move || {
                let (Some(root), Some(parent)) = (
                    canonical(&root).map_err(|e| failed("could not delete", &e))?,
                    full.parent()
                        .map(canonical)
                        .transpose()
                        .map_err(|e| failed("could not delete", &e))?
                        .flatten(),
                ) else {
                    return Ok(false);
                };
                if !parent.starts_with(&root) {
                    return Err(Error::internal("storage: a link leads out of the disk"));
                }
                // The file itself, even if it is a link: what it leads to stays.
                let target = parent.join(full.file_name().unwrap_or_default());
                match fs::symlink_metadata(&target) {
                    Ok(meta) if !meta.is_dir() => fs::remove_file(&target)
                        .map(|()| true)
                        .map_err(|e| failed("could not delete", &e)),
                    Ok(_) => Ok(false),
                    Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
                    Err(error) => Err(failed("could not delete", &error)),
                }
            })
            .await
        })
    }

    fn list<'a>(&'a self, prefix: &'a str) -> BoxFuture<'a, Result<Vec<String>>> {
        Box::pin(async move {
            let start = match prefix {
                "" => canonical(&self.root).map_err(|e| failed("could not list", &e))?,
                _ => self.existing(prefix).map_err(|e| failed("could not list", &e))?,
            };
            let root = canonical(&self.root).map_err(|e| failed("could not list", &e))?;
            blocking(move || {
                let (Some(start), Some(root)) = (start, root) else {
                    return Ok(Vec::new());
                };
                let mut found = Vec::new();
                let mut pending = vec![start];
                while let Some(folder) = pending.pop() {
                    let Ok(entries) = fs::read_dir(&folder) else { continue };
                    for entry in entries.flatten() {
                        // The type of the entry itself: a link is neither followed nor listed.
                        let Ok(kind) = entry.file_type() else { continue };
                        if kind.is_dir() {
                            pending.push(entry.path());
                        } else if kind.is_file()
                            && let Ok(relative) = entry.path().strip_prefix(&root)
                        {
                            let parts: Option<Vec<&str>> = relative.iter().map(|part| part.to_str()).collect();
                            let Some(parts) = parts else { continue };
                            let path = parts.join("/");
                            // Partial files and dotfiles are not paths a disk would take.
                            if clean(&path, false).is_ok() {
                                found.push(path);
                                if found.len() > MAX_LISTED {
                                    return Err(Error::internal("too many files to list: ask for a longer prefix"));
                                }
                            }
                        }
                    }
                }
                found.sort();
                Ok(found)
            })
            .await
        })
    }

    fn shared(&self) -> bool {
        false
    }
}
