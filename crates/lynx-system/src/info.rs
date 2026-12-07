use std::path::{Path, PathBuf};
use std::time::Duration;

/// Memory, in bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Memory {
    pub total: u64,
    pub available: u64,
}

/// The machine this runs on, read from the standard library and `/proc`.
/// Nothing is run, and a value the machine does not publish is `None` rather
/// than a zero.
#[derive(Clone, Debug)]
pub struct SystemInfo {
    root: PathBuf,
}

impl Default for SystemInfo {
    fn default() -> Self {
        Self::new()
    }
}

impl SystemInfo {
    pub fn new() -> Self {
        Self { root: "/".into() }
    }

    /// Reads `/proc` and `/etc` under `root` instead: for tests.
    pub fn at(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    /// `PRETTY_NAME` from /etc/os-release, or the operating system's name.
    pub fn os(&self) -> String {
        let release = self.read("etc/os-release").unwrap_or_default();
        let pretty = release.lines().find_map(|line| line.strip_prefix("PRETTY_NAME="));
        let pretty = pretty.map(|p| p.trim().trim_matches(['"', '\'']).to_owned());
        pretty
            .filter(|p| !p.is_empty())
            .unwrap_or_else(|| std::env::consts::OS.to_owned())
    }

    /// "unix" or "windows".
    pub fn family(&self) -> &'static str {
        std::env::consts::FAMILY
    }

    pub fn architecture(&self) -> &'static str {
        std::env::consts::ARCH
    }

    pub fn kernel(&self) -> Option<String> {
        self.read("proc/sys/kernel/osrelease").map(|k| k.trim().to_owned())
    }

    pub fn hostname(&self) -> Option<String> {
        let name = self
            .read("proc/sys/kernel/hostname")
            .or_else(|| std::env::var("HOSTNAME").ok())
            .or_else(|| std::env::var("COMPUTERNAME").ok());
        name.map(|n| n.trim().to_owned()).filter(|n| !n.is_empty())
    }

    /// The processors this process may use.
    pub fn cpus(&self) -> Option<usize> {
        std::thread::available_parallelism().ok().map(Into::into)
    }

    pub fn memory(&self) -> Option<Memory> {
        let meminfo = self.read("proc/meminfo")?;
        let field = |name: &str| -> Option<u64> {
            let line = meminfo.lines().find_map(|l| l.strip_prefix(name))?;
            let kib = line.trim().strip_suffix("kB")?.trim().parse::<u64>().ok()?;
            kib.checked_mul(1024)
        };
        Some(Memory {
            total: field("MemTotal:")?,
            available: field("MemAvailable:")?,
        })
    }

    /// Over 1, 5 and 15 minutes.
    pub fn load_average(&self) -> Option<[f64; 3]> {
        let loadavg = self.read("proc/loadavg")?;
        let mut fields = loadavg.split_whitespace().map(str::parse::<f64>);
        Some([fields.next()?.ok()?, fields.next()?.ok()?, fields.next()?.ok()?])
    }

    pub fn uptime(&self) -> Option<Duration> {
        let uptime = self.read("proc/uptime")?;
        let seconds: f64 = uptime.split_whitespace().next()?.parse().ok()?;
        (seconds.is_finite() && seconds >= 0.0).then(|| Duration::from_secs_f64(seconds))
    }

    /// Where a program would be found on the default `PATH` a command gets.
    pub fn binary(&self, name: &str) -> Option<PathBuf> {
        crate::executor::locate(name)
    }

    fn read(&self, path: &str) -> Option<String> {
        std::fs::read_to_string(self.root.join(Path::new(path))).ok()
    }
}
