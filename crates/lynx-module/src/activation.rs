//! Which installed modules run: `modules.disabled`, opt-in modules, and the
//! switches `module:enable` and `module:disable` keep in the runtime folder.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use lynx_core::{Config, Error, Result};

use crate::context::ModuleContext;
use crate::resolve::{Declared, SHARED, order};

pub(crate) type Declare = fn(&mut ModuleContext);

// Owns what the engine itself declares; no module may take the name.
pub(crate) const ENGINE: &str = "Engine";

/// The file the switches are kept in, below the runtime folder.
pub const ACTIVATION_FILE: &str = "module-activation.json";

#[derive(Clone, Copy)]
pub(crate) struct Installed {
    pub id: &'static str,
    pub declare: Declare,
    pub opt_in: bool,
}

/// Whether each installed module runs, and the switches that change it.
pub struct Activation {
    modules: Vec<Installed>,
    // Each module's state from the configuration alone.
    configured: Vec<bool>,
    // None when there is no runtime folder or `modules.runtime` is false.
    file: Option<PathBuf>,
    switches: BTreeMap<String, bool>,
}

impl Activation {
    pub(crate) fn load(modules: Vec<Installed>, config: &Config, runtime: Option<&Path>) -> Result<Self> {
        let disabled = config.strings("modules.disabled");
        check_ids(&modules, &disabled)?;
        // Without a switch: `modules.disabled` first, then an opt-in module's own flag.
        let configured = modules
            .iter()
            .map(|m| {
                !disabled.iter().any(|d| d == m.id) && (!m.opt_in || config.bool(&format!("{}.enabled", m.id), false))
            })
            .collect();
        let file = runtime
            .filter(|_| config.bool("modules.runtime", true))
            .map(|folder| folder.join(ACTIVATION_FILE));
        let mut activation = Self {
            modules,
            configured,
            file,
            switches: BTreeMap::new(),
        };
        activation.switches = activation.read()?;
        Ok(activation)
    }

    // A switch for a module that is no longer installed is left alone and does nothing.
    fn read(&self) -> Result<BTreeMap<String, bool>> {
        let Some(file) = &self.file else {
            return Ok(BTreeMap::new());
        };
        let text = match std::fs::read_to_string(file) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
            Err(e) => return Err(Error::boot(format!("{}: {e}", file.display()))),
        };
        let switches: BTreeMap<String, bool> = serde_json::from_str(&text).map_err(|e| {
            Error::boot(format!(
                "{}: {e}; it holds {{\"Module\": true or false}}, and deleting it removes every switch",
                file.display()
            ))
        })?;
        if switches.get(SHARED) == Some(&false) {
            return Err(Error::boot(format!("{}: Shared cannot be disabled", file.display())));
        }
        Ok(switches)
    }

    fn state(&self, index: usize, switches: &BTreeMap<String, bool>) -> bool {
        let module = &self.modules[index];
        switches.get(module.id).copied().unwrap_or(self.configured[index])
    }

    pub(crate) fn installed(&self) -> impl Iterator<Item = (Installed, bool)> + '_ {
        (0..self.modules.len()).map(|i| (self.modules[i], self.state(i, &self.switches)))
    }

    /// The ids of the modules that do not run.
    pub(crate) fn inactive(&self) -> Vec<String> {
        self.installed()
            .filter(|(_, active)| !active)
            .map(|(m, _)| m.id.to_owned())
            .collect()
    }

    /// The switch for `id`, if there is one: it overrides the configuration.
    pub fn switch(&self, id: &str) -> Option<bool> {
        self.switches.get(id).copied()
    }

    /// Turns `id` on or off from the next boot, once the modules that would run
    /// still resolve: enable what a module requires first, and disable what
    /// requires a module first. Says what was done, and whether anything changed.
    pub fn set(&self, id: &str, on: bool) -> Result<(String, bool)> {
        let Some(module) = self.modules.iter().find(|m| m.id == id) else {
            let near = self.modules.iter().find(|m| m.id.eq_ignore_ascii_case(id));
            let hint = near.map(|m| format!(" Did you mean {}?", m.id)).unwrap_or_default();
            return Err(Error::internal(format!(
                "Module \"{}\" is not installed: module:list shows the installed modules.{hint}",
                id.escape_debug()
            )));
        };
        if module.id == SHARED {
            return match on {
                true => Ok(("Shared is always enabled.".to_owned(), false)),
                false => Err(Error::internal("Shared cannot be disabled")),
            };
        }
        let Some(file) = &self.file else {
            return Err(Error::internal(
                "module:enable and module:disable need the runtime folder and modules.runtime = true",
            ));
        };
        // From the file as it is now, not as it was at boot.
        let mut switches = self.read()?;
        switches.insert(module.id.to_owned(), on);
        self.check(&switches)
            .map_err(|e| Error::internal(format!("cannot {} {}: {e}", verb(on), module.id)))?;
        write(file, &switches)?;
        Ok((
            format!("{} {}.", if on { "Enabled" } else { "Disabled" }, module.id),
            true,
        ))
    }

    // The resolution the boot would do with these switches.
    fn check(&self, switches: &BTreeMap<String, bool>) -> Result<()> {
        let mut contexts = Vec::new();
        let mut inactive = Vec::new();
        for (index, module) in self.modules.iter().enumerate() {
            if self.state(index, switches) {
                let mut context = ModuleContext::new(module.id);
                (module.declare)(&mut context);
                contexts.push(context);
            } else {
                inactive.push(module.id.to_owned());
            }
        }
        let declared: Vec<Declared<'_>> = contexts
            .iter()
            .map(|c| Declared {
                id: c.id,
                version: &c.version,
                requires: &c.requires,
            })
            .collect();
        order(&declared, &inactive).map(|_| ()).map_err(|e| match e {
            Error::Boot(message) => Error::internal(message),
            other => other,
        })
    }
}

fn verb(on: bool) -> &'static str {
    if on { "enable" } else { "disable" }
}

// Written whole and then renamed: a boot never reads half a file.
fn write(file: &Path, switches: &BTreeMap<String, bool>) -> Result<()> {
    let io = |e: std::io::Error| Error::internal(format!("{}: {e}", file.display()));
    if let Some(directory) = file.parent() {
        std::fs::create_dir_all(directory).map_err(io)?;
    }
    let temporary = file.with_extension(format!("json.{}", std::process::id()));
    let text = serde_json::to_string_pretty(switches).map_err(Error::internal)?;
    std::fs::write(&temporary, text + "\n").map_err(io)?;
    std::fs::rename(&temporary, file).map_err(|e| {
        let _ = std::fs::remove_file(&temporary);
        io(e)
    })
}

fn check_ids(modules: &[Installed], disabled: &[String]) -> Result<()> {
    for (index, module) in modules.iter().enumerate() {
        let id = module.id;
        let valid = id.starts_with(|c: char| c.is_ascii_uppercase())
            && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
        if !valid || id == ENGINE {
            return Err(Error::boot(format!("\"{id}\" is not a module name")));
        }
        if modules[..index].iter().any(|other| other.id == id) {
            return Err(Error::boot(format!("module {id} is installed twice")));
        }
        if id == SHARED && module.opt_in {
            return Err(Error::boot("Shared cannot be opt-in"));
        }
    }
    for name in disabled {
        if name == SHARED {
            return Err(Error::boot("Shared cannot be disabled"));
        }
        if !modules.iter().any(|m| m.id == name) {
            return Err(Error::boot(format!("cannot disable {name}: it is not installed")));
        }
    }
    Ok(())
}
