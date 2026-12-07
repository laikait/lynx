//! The `framework:*` commands: update this application's copy of the
//! framework, undo that, and build the manifest a release ships with.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use lynx_client::Client;
use lynx_console::{Commands, Input};
use lynx_core::{Error, Result};
use lynx_module::SystemRoot;
use lynx_update::{
    ArchiveSource, GithubSource, Manifest, Role, Source, UpdateError, UpdatePlan, Updater, VERSION, Version,
    check_target, upgrade_notes, work_folder,
};

const ENGINE: &str = "Engine";

pub(crate) fn commands(commands: &mut Commands) -> Result<()> {
    commands
        .add(
            "framework:update",
            ENGINE,
            |input: Input, root: Arc<SystemRoot>, client: Arc<Client>| async move {
                update(&input, &root.root, &client).await
            },
        )?
        .describe("Update this application's copy of the framework to a newer release.")
        .flag("check", None)
        .option("to", None, None)
        .option("from", None, None)
        .flag("dry-run", None)
        .flag("force", None)
        .flag("major", None)
        .option("baseline", None, None);

    commands
        .add(
            "framework:rollback",
            ENGINE,
            |_: Input, root: Arc<SystemRoot>| async move {
                let rolled = Updater::new(&root.root).rollback(None)?;
                println!("Rolled the framework back from {} to {}.", rolled.from, rolled.to);
                println!("Restored from {}.", rolled.backup);
                println!("Build it again (cargo build); Cargo brings Cargo.lock up to date.");
                Ok(())
            },
        )?
        .describe("Undo the last framework:update from the backup it made.");

    commands
        .add(
            "framework:manifest",
            ENGINE,
            |input: Input, root: Arc<SystemRoot>| async move { manifest(&input, &root.root) },
        )?
        .describe("Build framework.json for a release: every file, its hash and whose it is.")
        .option("from", None, None)
        .option("release", None, None)
        .option("write", None, None);

    Ok(())
}

fn given<'a>(input: &'a Input, name: &str) -> Option<&'a str> {
    input.value(name).filter(|v| !v.is_empty())
}

fn version(text: &str, option: &str) -> Result<Version> {
    Version::parse(text).ok_or_else(|| Error::internal(format!("--{option} is a version like 1.2.3, not \"{text}\"")))
}

async fn update(input: &Input, base: &Path, client: &Client) -> Result<()> {
    let updater = Updater::new(base);
    let installed = updater.installed()?;
    let current = match &installed {
        Some(manifest) => manifest.version,
        None => Version::parse(VERSION).ok_or_else(|| Error::internal("this build names no framework version"))?,
    };
    let source = match given(input, "from") {
        Some(path) => Source::Archive(ArchiveSource::new(path)),
        None => Source::Github(GithubSource::new(client)),
    };
    let target = match given(input, "to") {
        Some(to) => version(to, "to")?,
        None => source.latest().await?,
    };

    if input.flag("check") {
        println!("Installed  {current}");
        println!("Available  {target} ({})", source.describe());
        match target > current {
            true => println!(
                "\nUpdate with: cargo run -p app -- framework:update{}",
                if target.major > current.major { " --major" } else { "" }
            ),
            false => println!("\nThe framework is up to date."),
        }
        return Ok(());
    }
    if target == current {
        println!("The framework is already at {current}.");
        return Ok(());
    }
    let force = input.flag("force");
    check_target(current, target, force, input.flag("major"))?;

    let old = match installed {
        Some(manifest) => manifest,
        None => baseline(input, current, &source, client).await?,
    };
    let work = work_folder(base);
    println!("Fetching {target} from {}...", source.describe());
    let release = source.fetch(target, &work).await?;
    let plan = updater.plan(&old, &release)?;
    describe(&plan, &release.root);

    if input.flag("dry-run") {
        println!("\nDry run: nothing was changed.");
        return Ok(());
    }
    if plan.has_conflicts() && !force {
        println!(
            "\nCompare each with the release's copy above, move your change into a module if you can, and run this again."
        );
        println!("--force replaces them with the release's; your copies go into the backup.");
        return Err(Error::internal(format!(
            "{} framework file(s) were changed here, so nothing was updated",
            plan.conflicts.len()
        )));
    }

    let backup = updater.apply(&plan, &release, force)?;
    let notes = fs::read_to_string(release.path("UPGRADING.md"))
        .map(|markdown| upgrade_notes(&markdown, current, target))
        .unwrap_or_default();
    let _ = fs::remove_dir_all(&work);

    println!("\nUpdated the framework from {current} to {target}.");
    println!("Backup: {backup} (undo with framework:rollback)");
    for section in notes {
        println!("\n{section}");
    }
    println!("\nNext:");
    if plan.cargo.is_some() {
        println!("  cargo build                          Cargo.toml changed; Cargo brings Cargo.lock up to date");
    } else {
        println!("  cargo build");
    }
    println!("  cargo run -p app -- migrate          if a module or the framework added migrations");
    println!("  cargo test --workspace");
    println!("  git diff                             review, then commit framework.json with the rest");
    Ok(())
}

/// The installed release's manifest, for an application without framework.json.
async fn baseline(input: &Input, version: Version, source: &Source, client: &Client) -> Result<Manifest> {
    if let Some(file) = given(input, "baseline") {
        return Ok(Manifest::read(Path::new(file))?);
    }
    if let Some(manifest) = source.manifest(version).await {
        return Ok(manifest);
    }
    // An archive given with --from may be the new release only: ask GitHub
    // for the installed one's.
    if let Source::Archive(_) = source
        && let Some(manifest) = GithubSource::new(client).manifest(version).await
    {
        return Ok(manifest);
    }
    Err(UpdateError::no_baseline(&version.to_string()).into())
}

fn describe(plan: &UpdatePlan, release: &Path) {
    println!("\nFramework {} to {}", plan.from, plan.to);
    let sections = [
        ("Replace", &plan.update),
        ("Add", &plan.add),
        ("Delete", &plan.delete),
        ("New in your app, modules, templates, lang or config", &plan.seed_add),
        (
            "Changed upstream; written beside yours as <file>.dist",
            &plan.seed_changed,
        ),
    ];
    for (title, paths) in sections {
        if paths.is_empty() {
            continue;
        }
        println!("\n{title} ({}):", paths.len());
        for path in paths {
            println!("  {path}");
        }
    }
    if plan.cargo.is_some() || !plan.cargo_notes.is_empty() {
        println!("\nCargo.toml: merged with the release's.");
        for note in &plan.cargo_notes {
            println!("  {note}");
        }
    }
    if plan.has_conflicts() {
        println!("\nChanged here ({}):", plan.conflicts.len());
        for (path, why) in &plan.conflicts {
            println!("  {path}  ({why})");
            println!("      diff -u {path} {}", release.join(path).display());
        }
    }
    if plan.is_empty() {
        println!("\nNo file changes: only framework.json is updated.");
    }
}

fn manifest(input: &Input, base: &Path) -> Result<()> {
    let root: PathBuf = given(input, "from").map_or_else(|| base.to_path_buf(), PathBuf::from);
    let version = match given(input, "release") {
        Some(release) => version(release, "release")?,
        None => Version::parse(VERSION).ok_or_else(|| Error::internal("this build names no framework version"))?,
    };
    let manifest = Manifest::build(&root, version)?;
    let Some(write) = given(input, "write") else {
        print!("{}", manifest.to_json());
        return Ok(());
    };
    fs::write(write, manifest.to_json()).map_err(|e| Error::internal(format!("{write} could not be written: {e}")))?;
    let count = |role: Role| manifest.files.values().filter(|e| e.role == role).count();
    println!(
        "Wrote {write}: {}, {} file(s) -- {} owned, {} seed, {} merged.",
        manifest.version,
        manifest.files.len(),
        count(Role::Owned),
        count(Role::Seed),
        count(Role::Merged)
    );
    Ok(())
}
