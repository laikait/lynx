use std::fs::{self, File, OpenOptions};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use crate::Writer;
use crate::record::{Record, day_of};

/// How a line is written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    /// `2026-12-06T10:00:00Z info [app] message key="value"`
    Text,
    /// One JSON object a line.
    Json,
}

impl Format {
    fn render(self, record: &Record) -> String {
        match self {
            Self::Text => record.line(),
            Self::Json => record.json(),
        }
    }
}

/// The process's standard error: what a terminal, a container or a service
/// manager collects.
pub struct StderrWriter {
    format: Format,
}

impl StderrWriter {
    pub fn new(format: Format) -> Self {
        Self { format }
    }
}

impl Writer for StderrWriter {
    fn describe(&self) -> String {
        format!("stderr ({})", if self.format == Format::Json { "json" } else { "text" })
    }

    fn write(&self, record: &Record) -> Result<(), String> {
        let mut line = self.format.render(record);
        line.push('\n');
        // One call, so that lines of two threads do not mix.
        std::io::stderr()
            .lock()
            .write_all(line.as_bytes())
            .map_err(|e| e.to_string())
    }
}

/// One file a day, `<prefix>-<date>.log` by UTC, appended to. Files older than
/// `retention_days` are deleted when a new day's file is opened (0 keeps all).
pub struct FileWriter {
    directory: PathBuf,
    prefix: String,
    retention_days: u32,
    format: Format,
    state: Mutex<Open>,
}

#[derive(Default)]
struct Open {
    day: String,
    file: Option<File>,
}

impl FileWriter {
    pub fn new(directory: impl Into<PathBuf>, prefix: &str, retention_days: u32, format: Format) -> Self {
        Self {
            directory: directory.into(),
            prefix: prefix.to_owned(),
            retention_days,
            format,
            state: Mutex::new(Open::default()),
        }
    }

    pub fn directory(&self) -> &Path {
        &self.directory
    }

    fn path(&self, day: &str) -> PathBuf {
        self.directory.join(format!("{}-{day}.log", self.prefix))
    }

    /// Deletes the files older than the days kept, and returns how many.
    pub fn prune(&self, now: i64) -> usize {
        if self.retention_days == 0 {
            return 0;
        }
        let cutoff = day_of(now - i64::from(self.retention_days) * 86_400);
        let Ok(entries) = fs::read_dir(&self.directory) else {
            return 0;
        };
        let mut deleted = 0;
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let day = name
                .strip_prefix(&format!("{}-", self.prefix))
                .and_then(|rest| rest.strip_suffix(".log"));
            // Only a file this writer made: a date, and a file.
            if let Some(day) = day
                && is_day(day)
                && day < cutoff.as_str()
                && entry.file_type().is_ok_and(|kind| kind.is_file())
                && fs::remove_file(entry.path()).is_ok()
            {
                deleted += 1;
            }
        }
        deleted
    }
}

fn is_day(text: &str) -> bool {
    let bytes = text.as_bytes();
    bytes.len() == 10
        && bytes.iter().enumerate().all(|(i, b)| {
            if matches!(i, 4 | 7) {
                *b == b'-'
            } else {
                b.is_ascii_digit()
            }
        })
}

impl Writer for FileWriter {
    fn describe(&self) -> String {
        format!("file {}", self.path("<date>").display())
    }

    fn write(&self, record: &Record) -> Result<(), String> {
        let mut state = self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let day = record.day();
        if state.file.is_none() || state.day != day {
            fs::create_dir_all(&self.directory).map_err(|e| format!("{}: {e}", self.directory.display()))?;
            let path = self.path(&day);
            let file = OpenOptions::new()
                .create(true)
                .append(true)
                .open(&path)
                .map_err(|e| format!("{}: {e}", path.display()))?;
            state.file = Some(file);
            state.day = day;
            self.prune(record.unix);
        }
        let mut line = self.format.render(record);
        line.push('\n');
        let file = state.file.as_mut().ok_or("no file")?;
        // A single write, in append mode: whole lines even with other processes.
        file.write_all(line.as_bytes()).map_err(|e| {
            // Opened again next time: the file may have been moved away.
            state.file = None;
            e.to_string()
        })
    }
}
