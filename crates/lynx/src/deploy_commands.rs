//! The `deploy:*` commands: pack a build on the build machine, put it in
//! place on the server, and take it out again.
//!
//! Programs are run directly, not through the policy-checked `Executor`: the
//! only programs run are the new build itself (`deploy:probe` and `migrate`),
//! by whoever has a shell on the server. Services go through the
//! `ServiceManager`, so `system.services` has to allow stopping and starting
//! each one named, and those changes are audited as any other.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant};

use lynx_client::Client;
use lynx_console::{Commands, Input};
use lynx_core::{Error, Result};
use lynx_module::SystemRoot;
use lynx_system::{ServiceAction, ServiceManager, service_unit};
use lynx_update::{DEPLOY, DeployOptions, Deployer, Host, Installed, UpdateError, UpdateResult, VERSION, make_bundle};

const ENGINE: &str = "Engine";

/// What a program run during a deploy may print that is kept for a message.
const KEPT_OUTPUT: usize = 64 * 1024;

pub(crate) fn commands(commands: &mut Commands) -> Result<()> {
    commands
        .add(
            "deploy:bundle",
            ENGINE,
            |input: Input, root: Arc<SystemRoot>| async move { bundle(&input, &root.root) },
        )?
        .describe("Pack a release build with templates/ and public/ to install on a server.")
        .option("binary", None, None)
        .about("The release build to pack (default: target/release/app)")
        .option("out", None, None)
        .about("Where to write the bundle (default: system/deploy/bundles/)")
        .option("label", None, None)
        .about("A name for this build, kept in the bundle");

    commands
        .add(
            "deploy:install",
            ENGINE,
            |input: Input, root: Arc<SystemRoot>, services: Arc<ServiceManager>, client: Arc<Client>| async move {
                install(&input, &root.root, services, client).await
            },
        )?
        .describe("Put a bundle in place: check it, run it once, back up, swap, migrate, restart.")
        .argument("bundle", true)
        .about("The .tar.gz from deploy:bundle, with its .sha256 beside it")
        .option("restart", None, None)
        .about("Services to stop and start again, separated by commas")
        .option("health", None, None)
        .about("A URL that must answer 2xx after the restart")
        .option("keep", None, Some("3"))
        .about("Backups of earlier programs to keep")
        .option("binary", None, None)
        .about("The program to replace (default: the one running)")
        .flag("no-migrate", None)
        .about("Leave the database as it is");

    commands
        .add(
            "deploy:rollback",
            ENGINE,
            |input: Input, root: Arc<SystemRoot>, services: Arc<ServiceManager>, client: Arc<Client>| async move {
                rollback(&input, &root.root, services, client).await
            },
        )?
        .describe("Put the program from before the last deploy:install back.")
        .option("restart", None, None)
        .about("Services to stop and start again, separated by commas")
        .option("health", None, None)
        .about("A URL that must answer 2xx after the restart")
        .option("binary", None, None)
        .about("The program to replace (default: the one running)");

    commands
        .add(
            "deploy:status",
            ENGINE,
            |input: Input, root: Arc<SystemRoot>| async move { status(&deployer(&input, &root.root)?) },
        )?
        .describe("Show the bundle in place and the backups of earlier programs.")
        .option("binary", None, None)
        .about("The program to replace (default: the one running)");

    commands
        .add("deploy:probe", ENGINE, |_: Input| async move {
            // One JSON line, read by deploy:install from the program it is about
            // to put in place: that it starts here, with these settings.
            let probe = serde_json::json!({
                "framework": VERSION,
                "os": std::env::consts::OS,
                "arch": std::env::consts::ARCH,
            });
            println!("{probe}");
            Ok(())
        })?
        .describe("Print what this program is, for deploy:install.");

    Ok(())
}

fn given<'a>(input: &'a Input, name: &str) -> Option<&'a str> {
    input.value(name).filter(|v| !v.is_empty())
}

fn absolute(base: &Path, path: &str) -> PathBuf {
    let path = Path::new(path);
    match path.is_absolute() {
        true => path.to_path_buf(),
        false => base.join(path),
    }
}

fn bundle(input: &Input, base: &Path) -> Result<()> {
    let program = match given(input, "binary") {
        Some(path) => absolute(base, path),
        None => {
            let target = std::env::var_os("CARGO_TARGET_DIR").map_or_else(|| base.join("target"), PathBuf::from);
            target
                .join("release")
                .join(format!("app{}", std::env::consts::EXE_SUFFIX))
        }
    };
    if !program.is_file() {
        return Err(Error::internal(format!(
            "{} is not there: build it with cargo build --release --locked -p app, or name it with --binary",
            program.display()
        )));
    }
    let label = given(input, "label");
    let out = match given(input, "out") {
        Some(path) => absolute(base, path),
        None => {
            let name = label.map_or_else(
                || jiff::Timestamp::now().strftime("%Y%m%d-%H%M%S").to_string(),
                str::to_owned,
            );
            base.join(DEPLOY).join("bundles").join(format!("app-{name}.tar.gz"))
        }
    };
    let made = make_bundle(base, &program, label, &out)?;
    println!("Bundled {} and {} file(s):", made.binary, made.files.len() - 1);
    if made.folders.is_empty() {
        println!("  no templates/ or public/");
    }
    for folder in &made.folders {
        let count = made
            .files
            .keys()
            .filter(|p| p.starts_with(&format!("{folder}/")))
            .count();
        println!("  {folder}/  {count} file(s)");
    }
    println!();
    println!("  {}", out.display());
    println!("  {}.sha256", out.display());
    println!();
    println!("Copy both to the server, then run there, from the application's folder:");
    println!("  ./app deploy:install <bundle> --restart=<service,...> --health=http://127.0.0.1:8080/health");
    println!("config/ and system/ are the server's and are not in it.");
    Ok(())
}

fn deployer(input: &Input, base: &Path) -> Result<Deployer> {
    let program = match given(input, "binary") {
        Some(path) => absolute(base, path),
        None => {
            std::env::current_exe().map_err(|e| Error::internal(format!("this program cannot find itself: {e}")))?
        }
    };
    Ok(Deployer::new(base, program))
}

fn options(input: &Input) -> Result<DeployOptions> {
    let mut options = DeployOptions {
        services: given(input, "restart")
            .map(|list| {
                list.split(',')
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default(),
        migrate: !input.flag("no-migrate"),
        health: given(input, "health").map(str::to_owned),
        ..DeployOptions::default()
    };
    if let Some(keep) = given(input, "keep") {
        options.keep = keep
            .parse()
            .ok()
            .filter(|n| *n > 0)
            .ok_or_else(|| Error::internal("--keep is how many backups to keep, 1 or more"))?;
    }
    Ok(options)
}

async fn install(input: &Input, base: &Path, services: Arc<ServiceManager>, client: Arc<Client>) -> Result<()> {
    let deployer = deployer(input, base)?;
    let options = options(input)?;
    let archive = absolute(base, input.required("bundle")?);
    let host = SystemHost::new(base, services, client);
    if let Some(uid) = host.run_as {
        println!("The new program runs as uid {}, the owner of system/.", uid.0);
    }
    if options.services.is_empty() {
        println!("No --restart: nothing is stopped, and running services keep the old program until restarted.");
    }
    let deployed = deployer
        .install(&host, &archive, &options, &mut |line: &str| println!("{line}"))
        .await?;
    println!();
    println!(
        "Installed {}, framework {}.",
        describe(&deployed.installed),
        deployed.installed.framework
    );
    for pruned in &deployed.pruned {
        println!("Deleted the older backup {pruned}.");
    }
    println!("deploy:rollback puts the previous program back; the migrations stay.");
    Ok(())
}

async fn rollback(input: &Input, base: &Path, services: Arc<ServiceManager>, client: Arc<Client>) -> Result<()> {
    let deployer = deployer(input, base)?;
    let options = options(input)?;
    let host = SystemHost::new(base, services, client);
    let rolled = deployer
        .rollback(&host, &options, &mut |line: &str| println!("{line}"))
        .await?;
    let now = rolled
        .now
        .as_ref()
        .map_or_else(|| "the program from before any bundle".to_owned(), describe);
    println!();
    println!("Took {} out; {now} is in place.", describe(&rolled.was));
    println!("Migrations it ran stay. If the older program needs them undone, run migrate:rollback");
    println!("with the newer program first; it is in {}/undone.", rolled.backup);
    Ok(())
}

fn describe(installed: &Installed) -> String {
    match &installed.bundle.label {
        Some(label) => format!("\"{label}\" (packed {})", installed.bundle.created),
        None => format!("the bundle packed {}", installed.bundle.created),
    }
}

fn status(deployer: &Deployer) -> Result<()> {
    match deployer.current()? {
        Some(current) => {
            println!("In place   {}", describe(&current));
            println!("Framework  {}", current.framework);
            println!("Installed  {}", current.installed);
            println!("Files      {}", current.bundle.files.len());
        }
        None => println!("In place   no bundle has been installed with deploy:install"),
    }
    println!("Program    {}", deployer.program().display());
    let backups = deployer.backups()?;
    if backups.is_empty() {
        println!("Backups    none");
    }
    for (i, backup) in backups.iter().enumerate() {
        let label = if i == 0 { "Backups" } else { "" };
        let state = match backup.rolled_back {
            true => " (rolled back)",
            false => "",
        };
        println!("{label:<10} {}{state}", backup.name);
    }
    Ok(())
}

/// Runs the new program as a child, and services through the
/// `ServiceManager`.
struct SystemHost {
    services: Arc<ServiceManager>,
    client: Client,
    /// The user and group the new program runs as, when this runs as root:
    /// the owner of `system/`, so that what migrate writes there (a SQLite
    /// journal, say) stays the application's.
    run_as: Option<(u32, u32)>,
}

impl SystemHost {
    fn new(base: &Path, services: Arc<ServiceManager>, client: Arc<Client>) -> Self {
        Self {
            services,
            client: client.timeout(Duration::from_secs(5)).retry(0),
            run_as: run_as(base),
        }
    }
}

#[cfg(target_os = "linux")]
fn run_as(base: &Path) -> Option<(u32, u32)> {
    use std::os::unix::fs::MetadataExt;
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    let effective: u32 = status
        .lines()
        .find_map(|l| l.strip_prefix("Uid:"))?
        .split_whitespace()
        .nth(1)?
        .parse()
        .ok()?;
    let owner = std::fs::metadata(base.join("system")).ok()?;
    (effective == 0 && owner.uid() != 0).then(|| (owner.uid(), owner.gid()))
}

#[cfg(not(target_os = "linux"))]
fn run_as(_: &Path) -> Option<(u32, u32)> {
    None
}

fn failed(message: String) -> UpdateError {
    UpdateError::new(message)
}

/// The end of what a program printed, which is where its error is.
fn tail(bytes: &[u8]) -> String {
    let start = bytes.len().saturating_sub(KEPT_OUTPUT);
    String::from_utf8_lossy(&bytes[start..]).trim().to_owned()
}

impl Host for SystemHost {
    fn may_control(&self, service: &str) -> UpdateResult<()> {
        let unit = service_unit(service).map_err(|e| failed(e.to_string()))?;
        let policy = self.services.policy();
        for action in [ServiceAction::Stop, ServiceAction::Start] {
            if !policy.permits(service, action) {
                return Err(failed(format!(
                    "system.services does not allow {} on {unit}; deploy:install --restart needs stop and start",
                    action.name()
                )));
            }
        }
        Ok(())
    }

    async fn run(&self, program: &Path, args: &[&str], cwd: &Path, within: Duration) -> UpdateResult<String> {
        let mut command = tokio::process::Command::new(program);
        command
            .args(args)
            .current_dir(cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        #[cfg(unix)]
        if let Some((uid, gid)) = self.run_as {
            command.uid(uid).gid(gid);
        }
        let what = format!("{} {}", program.display(), args.join(" "));
        let child = command
            .spawn()
            .map_err(|e| failed(format!("{what} could not be started: {e}")))?;
        let output = tokio::time::timeout(within, child.wait_with_output())
            .await
            .map_err(|_| {
                failed(format!(
                    "{what} did not finish within {} s and was stopped",
                    within.as_secs()
                ))
            })?
            .map_err(|e| failed(format!("{what} could not be read: {e}")))?;
        if output.status.success() {
            return Ok(String::from_utf8_lossy(&output.stdout).into_owned());
        }
        let printed = match output.stderr.is_empty() {
            true => tail(&output.stdout),
            false => tail(&output.stderr),
        };
        Err(failed(format!("{what} exited with {}: {printed}", output.status)))
    }

    async fn stop(&self, service: &str) -> UpdateResult<()> {
        self.services.stop(service).await.map_err(|e| failed(e.to_string()))
    }

    async fn start(&self, service: &str) -> UpdateResult<()> {
        self.services.start(service).await.map_err(|e| failed(e.to_string()))
    }

    async fn healthy(&self, url: &str, within: Duration) -> bool {
        let until = Instant::now() + within;
        loop {
            if let Ok(response) = self.client.get(url).send().await
                && response.status().is_success()
            {
                return true;
            }
            if Instant::now() >= until {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    }
}
