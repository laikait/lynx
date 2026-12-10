//! The `system:*` commands: the machine, the crontab, systemd units and services.
//!
//! The console asks for no identity, since its user has a shell. What it does
//! not have is a way around the application's own policies: `system.services`
//! and the command allowlist apply here as they do to a module, and the
//! changes are audited the same way.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use lynx_console::{Commands, Input};
use lynx_core::{Error, Result};
use lynx_module::SystemRoot;
use lynx_system::{
    CronChange, CronManager, Executor, SCHEDULE_RUN, SYSTEMD_DIRECTORY, ServiceManager, SystemError, SystemInfo,
    SystemdManager, SystemdUnits, disk_space, schedule_run_job, service_unit,
};

const ENGINE: &str = "Engine";

pub(crate) fn commands(commands: &mut Commands) -> Result<()> {
    commands
        .add(
            "system:info",
            ENGINE,
            |_: Input, root: Arc<SystemRoot>, executor: Arc<Executor>| async move {
                // Through the executor, so its allowlist and audit apply; a
                // refusal is shown as unknown.
                let disk = disk_space(&executor, &root.root).await.ok().flatten();
                info(&root.root, disk);
                Ok(())
            },
        )?
        .describe("Show the machine this runs on: system, memory, disk, load.");

    cron(commands)?;
    systemd(commands)?;

    commands
        .add(
            "system:service:status",
            ENGINE,
            |input: Input, services: Arc<ServiceManager>| async move {
                let status = services.status(input.required("service")?).await?;
                if !status.exists() {
                    return Err(Error::internal(format!("systemd knows no unit named {}", status.unit)));
                }
                let at_boot = if status.unit_file_state.is_empty() {
                    "-"
                } else {
                    &status.unit_file_state
                };
                println!("Unit      {}", status.unit);
                println!("Loaded    {}", status.load_state);
                println!("Active    {} ({})", status.active_state, status.sub_state);
                println!("At boot   {at_boot}");
                // Exits 1 when it is not running, for deployment scripts.
                match status.is_active() {
                    true => Ok(()),
                    false => Err(Error::internal(format!("{} is not active", status.unit))),
                }
            },
        )?
        .describe("Whether a systemd service is running; exits 1 when it is not.")
        .argument("service", true);

    commands
        .add(
            "system:service:restart",
            ENGINE,
            |input: Input, services: Arc<ServiceManager>| async move {
                let service = input.required("service")?;
                services.restart(service).await?;
                println!("restarted {}", service_unit(service)?);
                Ok(())
            },
        )?
        .describe("Restart a systemd service that system.services allows restarting.")
        .argument("service", true);

    Ok(())
}

fn info(root: &Path, disk: Option<lynx_system::Disk>) {
    let info = SystemInfo::new();
    let unknown = || "unknown".to_owned();
    let memory = info.memory().map_or_else(unknown, |m| {
        format!("{} available of {}", bytes(m.available), bytes(m.total))
    });
    let load = info
        .load_average()
        .map_or_else(unknown, |l| format!("{:.2}, {:.2}, {:.2}", l[0], l[1], l[2]));
    let rows = [
        ("Operating system", format!("{} ({})", info.os(), info.family())),
        ("Kernel", info.kernel().unwrap_or_else(unknown)),
        ("Architecture", info.architecture().to_owned()),
        ("Hostname", info.hostname().unwrap_or_else(unknown)),
        ("LYNX", env!("CARGO_PKG_VERSION").to_owned()),
        ("CPUs", info.cpus().map_or_else(unknown, |n| n.to_string())),
        ("Memory", memory),
        ("Load (1, 5, 15 min)", load),
        (
            "Disk",
            disk.map_or_else(unknown, |d| {
                format!("{} available of {}", bytes(d.available), bytes(d.total))
            }),
        ),
        ("Uptime", info.uptime().map_or_else(unknown, duration)),
        ("Application", root.display().to_string()),
    ];
    for (name, value) in rows {
        println!("{name:<20} {value}");
    }
}

fn bytes(bytes: u64) -> String {
    for (unit, size) in [("GiB", 1u64 << 30), ("MiB", 1 << 20), ("KiB", 1 << 10)] {
        if bytes >= size {
            return format!("{:.1} {unit}", bytes as f64 / size as f64);
        }
    }
    format!("{bytes} B")
}

fn duration(uptime: Duration) -> String {
    let s = uptime.as_secs();
    format!("{}d {:02}h {:02}m", s / 86400, s % 86400 / 3600, s % 3600 / 60)
}

/// The program the cron line and units run: `--binary`, or this one.
fn binary(input: &Input) -> Result<PathBuf> {
    let path = match input.value("binary").filter(|b| !b.is_empty()) {
        Some(given) => PathBuf::from(given),
        None => std::env::current_exe().map_err(|e| Error::internal(format!("this program's path: {e}")))?,
    };
    match path.is_absolute() {
        true => Ok(path),
        false => Err(Error::internal("--binary is an absolute path")),
    }
}

fn cron(commands: &mut Commands) -> Result<()> {
    commands
        .add(
            "system:cron:install",
            ENGINE,
            |input: Input, cron: Arc<CronManager>, root: Arc<SystemRoot>| async move {
                let log = input.value("log").filter(|l| !l.is_empty()).map(PathBuf::from);
                let job = schedule_run_job(&root.root, &binary(&input)?, log)?;
                match cron.install(&job).await? {
                    CronChange::Created => println!("installed the schedule:run line"),
                    CronChange::Updated => println!("updated the schedule:run line"),
                    CronChange::Unchanged => println!("the schedule:run line is already installed"),
                }
                println!("{}", job.line());
                Ok(())
            },
        )?
        .describe("Install the crontab line that runs schedule:run every minute, on this machine only.")
        .option("binary", None, None)
        .option("log", None, None);

    commands
        .add(
            "system:cron:list",
            ENGINE,
            |_: Input, cron: Arc<CronManager>| async move {
                let jobs = cron.jobs().await?;
                if jobs.is_empty() {
                    println!("this application has no jobs in the crontab: system:cron:install adds schedule:run");
                }
                for job in jobs {
                    let program = job.command().program();
                    let program = program.rsplit(['/', '\\']).next().unwrap_or(program);
                    let log = job.log().map_or("discarded".into(), |l| l.display().to_string());
                    println!("{:<28} {:<16} {:<20} {log}", job.id(), job.schedule(), program);
                }
                Ok(())
            },
        )?
        .describe("List this application's jobs in the crontab, and nothing else in it.");

    commands
        .add(
            "system:cron:remove",
            ENGINE,
            |input: Input, cron: Arc<CronManager>| async move {
                if input.flag("all") {
                    println!("removed {} job(s) this application owned", cron.uninstall().await?);
                    return Ok(());
                }
                let id = input.required("id")?;
                match cron.remove(id).await? {
                    true => println!("removed {id}"),
                    false => {
                        return Err(Error::internal(format!(
                            "this application has no job \"{id}\" in the crontab"
                        )));
                    }
                }
                Ok(())
            },
        )?
        .describe("Remove this application's crontab line, or all of its lines with --all.")
        .option("id", None, Some(SCHEDULE_RUN))
        .flag("all", None);

    Ok(())
}

fn units(input: &Input, root: &SystemRoot) -> Result<SystemdUnits> {
    Ok(SystemdUnits::for_deployment(
        &root.root,
        &root.owner,
        &binary(input)?,
        input.value("user"),
        input.value("group"),
    )?)
}

/// "default", or the comma-separated `--queue` list.
fn queues(input: &Input) -> Vec<String> {
    let mut queues: Vec<String> = Vec::new();
    for queue in input.value("queue").unwrap_or_default().split(',').map(str::trim) {
        if !queue.is_empty() && !queues.iter().any(|q| q == queue) {
            queues.push(queue.to_owned());
        }
    }
    if queues.is_empty() {
        queues.push("default".into());
    }
    queues
}

fn systemd(commands: &mut Commands) -> Result<()> {
    commands
        .add(
            "system:systemd:generate",
            ENGINE,
            |input: Input, root: Arc<SystemRoot>| async move {
                let units = units(&input, &root)?;
                let workers: Vec<String> = queues(&input)
                    .iter()
                    .map(|q| units.worker(q))
                    .collect::<Result<_, _>>()?;
                let source = match input.value("write").filter(|w| !w.is_empty()) {
                    Some(folder) => {
                        std::fs::create_dir_all(folder).map_err(|e| Error::internal(format!("{folder}: {e}")))?;
                        for file in units.files()? {
                            let path = Path::new(folder).join(&file.name);
                            std::fs::write(&path, &file.contents)
                                .map_err(|e| Error::internal(format!("{}: {e}", path.display())))?;
                            println!("wrote {}", path.display());
                        }
                        Some(format!("{}/{}-*", folder.trim_end_matches('/'), units.prefix()))
                    }
                    None => {
                        for file in units.files()? {
                            println!("# {}/{}", SYSTEMD_DIRECTORY, file.name);
                            print!("{}", file.contents);
                            println!();
                        }
                        None
                    }
                };
                let directory = SYSTEMD_DIRECTORY;
                println!("To install them, as root:");
                println!();
                match source {
                    Some(source) => println!("  cp {source} {directory}/"),
                    None => println!("  save each file above under {directory}/ (or run again with --write=DIR)"),
                }
                println!("  systemctl daemon-reload");
                println!(
                    "  systemctl enable --now {} {}",
                    units.scheduler_timer(),
                    workers.join(" ")
                );
                println!();
                println!("or run system:systemd:install, which does all of it.");
                println!("The timer replaces the schedule:run cron line: keep one of the two, on one machine.");
                Ok(())
            },
        )?
        .describe("Print the queue worker and scheduler units, or write them to a folder; changes nothing.")
        .option("user", None, None)
        .option("group", None, None)
        .option("binary", None, None)
        .option("queue", None, None)
        .option("write", None, None);

    commands
        .add(
            "system:systemd:install",
            ENGINE,
            |input: Input, root: Arc<SystemRoot>, systemd: Arc<SystemdManager>, cron: Arc<CronManager>| async move {
                let units = units(&input, &root)?;
                let scheduler = !input.flag("no-scheduler");
                // Both would run every task. Without cron management there is
                // no line to clash with.
                let previous = match scheduler {
                    true => match cron.job(SCHEDULE_RUN).await {
                        Ok(job) => job,
                        Err(SystemError::Unsupported(_)) => None,
                        Err(SystemError::Refused(why)) if why.contains("system.cron.enabled") => None,
                        Err(error) => return Err(error.into()),
                    },
                    false => None,
                };
                if previous.is_some() {
                    if !input.flag("replace-cron") {
                        return Err(Error::internal(
                            "the schedule:run cron line is installed, so every task would run twice: \
                             --replace-cron removes it and uses the timer, --no-scheduler installs the workers only",
                        ));
                    }
                    cron.remove(SCHEDULE_RUN).await?;
                    println!("removed the schedule:run cron line");
                }
                let installed = match systemd.install(&units, &queues(&input), scheduler).await {
                    Ok(installed) => installed,
                    Err(failure) => {
                        if let Some(job) = previous {
                            cron.install(&job).await.map_err(|restore| {
                                Error::internal(format!(
                                    "{failure}; and the cron line could not be put back ({restore}): \
                                     run system:cron:install"
                                ))
                            })?;
                            println!("put the schedule:run cron line back");
                        }
                        return Err(failure.into());
                    }
                };
                let directory = systemd.unit_directory().display().to_string();
                for name in &installed.written {
                    println!("wrote {directory}/{name}");
                }
                for name in &installed.unchanged {
                    println!("unchanged {name}");
                }
                println!("enabled and started: {}", installed.enabled.join(", "));
                println!("check them with: systemctl list-units '{}-*'", units.prefix());
                Ok(())
            },
        )?
        .describe("As root: write the worker and scheduler units, reload systemd, and start them.")
        .option("user", None, None)
        .option("group", None, None)
        .option("binary", None, None)
        .option("queue", None, None)
        .flag("replace-cron", None)
        .flag("no-scheduler", None);

    commands
        .add(
            "system:systemd:remove",
            ENGINE,
            |_: Input, root: Arc<SystemRoot>, systemd: Arc<SystemdManager>| async move {
                // The account and program do not matter for finding files by name.
                let units = SystemdUnits::new(&root.root, &root.owner, &root.root, "nobody", None)?;
                let removed = systemd.remove(&units).await?;
                if removed.disabled.is_empty() && removed.deleted.is_empty() {
                    println!("this application has no systemd units installed");
                    return Ok(());
                }
                if !removed.disabled.is_empty() {
                    println!("stopped and disabled: {}", removed.disabled.join(", "));
                }
                let directory = systemd.unit_directory().display().to_string();
                for name in &removed.deleted {
                    println!("deleted {directory}/{name}");
                }
                println!(
                    "removed: system:cron:install puts the schedule:run line back if the scheduler is still wanted"
                );
                Ok(())
            },
        )?
        .describe("As root: stop, disable and delete this application's systemd units.");

    Ok(())
}

#[cfg(test)]
mod tests {
    use lynx_core::Config;
    use lynx_module::Engine;
    use lynx_system::{CronManager, Executor, ServiceManager, SystemdManager, owner_for};

    use super::*;

    fn folder(name: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!("lynx-system-commands-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        path
    }

    fn boot(root: &Path, settings: &[(&str, serde_json::Value)]) -> Result<(Commands, lynx_core::Services)> {
        let mut config = Config::default();
        for (key, value) in settings {
            config.set(key, value.clone());
        }
        let booted = Engine::new(config, root.join("templates")).root(root).boot()?;
        let mut commands = Commands::default();
        super::commands(&mut commands)?;
        commands.check(&booted.services)?;
        Ok((commands, booted.services))
    }

    async fn run(commands: &Commands, services: &lynx_core::Services, line: &[&str]) -> i32 {
        let args: Vec<String> = line.iter().map(|s| (*s).to_owned()).collect();
        commands.dispatch(&args, services.clone()).await
    }

    #[tokio::test]
    async fn the_engine_offers_the_system_and_its_commands() {
        let root = folder("boot");
        let (commands, services) = boot(&root, &[]).unwrap();
        for present in [
            services.get::<Executor>().map(drop),
            services.get::<ServiceManager>().map(drop),
            services.get::<CronManager>().map(drop),
            services.get::<SystemdManager>().map(drop),
            services.get::<lynx_system::SystemFilesystem>().map(drop),
            services.get::<lynx_system::PermissionManager>().map(drop),
        ] {
            present.unwrap();
        }
        let system = services.get::<SystemRoot>().unwrap();
        assert_eq!(system.owner, owner_for(&root));
        assert_eq!(services.get::<CronManager>().unwrap().owner(), system.owner);

        assert_eq!(run(&commands, &services, &["system:info"]).await, 0);
        // Not in system.services, so refused whatever the platform.
        assert_eq!(run(&commands, &services, &["system:service:restart", "nginx"]).await, 1);

        let out = root.join("units");
        let binary = root.join("bin").join("app");
        let line = [
            "system:systemd:generate",
            "--user=www",
            "--queue=default, billing,default",
            &format!("--binary={}", binary.display()),
            &format!("--write={}", out.display()),
        ];
        assert_eq!(run(&commands, &services, &line).await, 0);
        let mut written: Vec<String> = std::fs::read_dir(&out)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        written.sort();
        let prefix = &system.owner;
        assert_eq!(
            written,
            [
                format!("{prefix}-scheduler.service"),
                format!("{prefix}-scheduler.timer"),
                format!("{prefix}-worker@.service"),
            ]
        );
        assert_eq!(
            run(&commands, &services, &["system:systemd:generate", "--binary=relative"]).await,
            1
        );
    }

    #[test]
    fn a_wrong_system_setting_stops_the_boot() {
        let root = folder("wrong");
        for (key, value, named) in [
            (
                "system.services",
                serde_json::json!({"nginx": ["explode"]}),
                "system.services.nginx",
            ),
            (
                "system.cron.owner",
                serde_json::json!("Not An Owner"),
                "system.cron.owner",
            ),
            ("system.shell.binary", serde_json::json!("zsh"), "system.shell.binary"),
        ] {
            let error = boot(&root, &[(key, value)]).map(drop).unwrap_err().to_string();
            assert!(error.contains(named), "{key}: {error}");
        }
        let owned = boot(&root, &[("system.cron.owner", serde_json::json!("shop"))]).unwrap();
        assert_eq!(owned.1.get::<SystemRoot>().unwrap().owner, "shop");
    }
}
