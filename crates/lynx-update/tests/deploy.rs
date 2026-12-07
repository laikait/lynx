//! Deploying a build: bundles, installing one on a server, putting the
//! previous program back when a step fails, and rolling back.

use std::collections::BTreeMap;
use std::fs;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

use lynx_update::{
    Bundle, DeployOptions, Deployer, Host, Packed, UpdateError, UpdateResult, hash_file, make_bundle, pack,
};

// ---------------------------------------------------------------- helpers

struct Temp(PathBuf);

impl Temp {
    fn new(name: &str) -> Self {
        let mut random = [0u8; 6];
        getrandom::fill(&mut random).unwrap();
        let suffix: String = random.iter().map(|b| format!("{b:02x}")).collect();
        let path = std::env::temp_dir().join(format!("lynx-deploy-{name}-{suffix}"));
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for Temp {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn write(path: &Path, contents: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, contents).unwrap();
}

fn read(path: &Path) -> Option<String> {
    fs::read_to_string(path).ok()
}

/// A template name longer than a ustar header holds.
const DEEP: &str =
    "templates/emails/a-folder-with-a-rather-long-name/and-another-one-below-it/the-template-itself.html.twig";

/// A build of `label`: its program and templates, and the bundle made of them.
fn build(root: &Path, label: &str) -> PathBuf {
    let build = root.join(format!("build-{label}"));
    write(&build.join("target/app"), &format!("program {label}"));
    write(&build.join("templates/page.twig"), &format!("page {label}"));
    write(&build.join(DEEP), &format!("deep {label}"));
    write(&build.join("public/app.css"), &format!("css {label}"));
    let out = root.join(format!("app-{label}.tar.gz"));
    let bundle = make_bundle(&build, &build.join("target/app"), Some(label), &out).unwrap();
    assert_eq!(bundle.binary, "app");
    assert_eq!(bundle.folders, ["templates", "public"]);
    assert_eq!(bundle.files.len(), 4);
    out
}

/// A server running the program it was set up with, without `public/`.
fn server(root: &Path) -> PathBuf {
    let server = root.join("server");
    write(&server.join("app"), "program old");
    write(&server.join("templates/page.twig"), "page old");
    write(&server.join("templates/gone.twig"), "only in the old build");
    write(&server.join("config/app.toml"), "the server's settings");
    write(&server.join("system/app.db"), "the server's data");
    server
}

fn assert_old(server: &Path) {
    assert_eq!(read(&server.join("app")).as_deref(), Some("program old"));
    assert_eq!(read(&server.join("templates/page.twig")).as_deref(), Some("page old"));
    assert!(server.join("templates/gone.twig").is_file());
    assert!(!server.join("public").exists());
    assert_eq!(
        read(&server.join("config/app.toml")).as_deref(),
        Some("the server's settings")
    );
    assert_eq!(
        read(&server.join("system/app.db")).as_deref(),
        Some("the server's data")
    );
}

fn assert_new(server: &Path, label: &str) {
    assert_eq!(read(&server.join("app")), Some(format!("program {label}")));
    assert_eq!(read(&server.join("templates/page.twig")), Some(format!("page {label}")));
    assert_eq!(read(&server.join(DEEP)), Some(format!("deep {label}")));
    assert_eq!(read(&server.join("public/app.css")), Some(format!("css {label}")));
    assert!(!server.join("templates/gone.twig").exists());
    assert_eq!(
        read(&server.join("config/app.toml")).as_deref(),
        Some("the server's settings")
    );
    assert_eq!(
        read(&server.join("system/app.db")).as_deref(),
        Some("the server's data")
    );
}

/// Plays the operating system: records what it is asked, in order, and fails
/// what it is told to.
#[derive(Default)]
struct Fake {
    calls: Mutex<Vec<String>>,
    failing: Vec<&'static str>,
    refused: Vec<&'static str>,
    unhealthy: bool,
}

impl Fake {
    fn failing(failing: &[&'static str]) -> Self {
        Self {
            failing: failing.to_vec(),
            ..Self::default()
        }
    }

    fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }

    fn call(&self, call: String) -> UpdateResult<()> {
        let fails = self.failing.iter().any(|f| call.contains(f));
        self.calls.lock().unwrap().push(call.clone());
        match fails {
            true => Err(UpdateError::new(format!("{call} failed"))),
            false => Ok(()),
        }
    }
}

impl Host for Fake {
    fn may_control(&self, service: &str) -> UpdateResult<()> {
        match self.refused.contains(&service) {
            true => Err(UpdateError::new(format!("system.services does not allow {service}"))),
            false => Ok(()),
        }
    }

    fn run(
        &self,
        program: &Path,
        args: &[&str],
        _cwd: &Path,
        _within: Duration,
    ) -> impl Future<Output = UpdateResult<String>> + Send {
        // Which program ran is told by its contents.
        let which = read(program).unwrap_or_else(|| "nothing".to_owned());
        let result = self
            .call(format!("run {which} {}", args.join(" ")))
            .map(|()| match args {
                ["deploy:probe"] => "a log line\n{\"framework\":\"9.9.9\",\"os\":\"test\"}\n".to_owned(),
                _ => "migrated Shared:one\nmigrated Shared:two\n2 migration(s) run\n".to_owned(),
            });
        async move { result }
    }

    fn stop(&self, service: &str) -> impl Future<Output = UpdateResult<()>> + Send {
        let result = self.call(format!("stop {service}"));
        async move { result }
    }

    fn start(&self, service: &str) -> impl Future<Output = UpdateResult<()>> + Send {
        let result = self.call(format!("start {service}"));
        async move { result }
    }

    fn healthy(&self, url: &str, _within: Duration) -> impl Future<Output = bool> + Send {
        let _ = self.call(format!("ask {url}"));
        let healthy = !self.unhealthy;
        async move { healthy }
    }
}

fn options() -> DeployOptions {
    DeployOptions {
        services: vec!["web".to_owned(), "worker".to_owned()],
        health: Some("http://127.0.0.1:8080/health".to_owned()),
        ..DeployOptions::default()
    }
}

fn quiet() -> impl FnMut(&str) + Send {
    |_: &str| {}
}

// ---------------------------------------------------------------- tests

#[tokio::test]
async fn a_bundle_is_installed_in_order_and_rolled_back() {
    let temp = Temp::new("install");
    let archive = build(temp.path(), "r2");
    let server = server(temp.path());
    let deployer = Deployer::new(&server, server.join("app"));
    let host = Fake::default();
    let mut said = Vec::new();

    let deployed = deployer
        .install(&host, &archive, &options(), &mut |line: &str| {
            said.push(line.to_owned())
        })
        .await
        .unwrap();
    assert_new(&server, "r2");
    assert_eq!(
        host.calls(),
        [
            "run program r2 deploy:probe",
            "stop web",
            "stop worker",
            // The new program runs the migrations: they are compiled into it.
            "run program r2 migrate",
            "start web",
            "start worker",
            "ask http://127.0.0.1:8080/health",
        ]
    );
    assert_eq!(deployed.installed.framework, "9.9.9");
    assert_eq!(deployed.installed.bundle.label.as_deref(), Some("r2"));
    assert!(said.iter().any(|l| l == "migrate ran 2 migration(s)."), "{said:?}");
    assert_eq!(deployer.current().unwrap(), Some(deployed.installed.clone()));
    // The previous program and folders are kept, and nothing was left unpacked.
    let backup = server.join(&deployed.installed.backup);
    assert_eq!(read(&backup.join("program")).as_deref(), Some("program old"));
    assert!(backup.join("templates/gone.twig").is_file());
    let left: Vec<_> = fs::read_dir(server.join("system/deploy"))
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .filter(|n| n != ".lock")
        .collect();
    assert_eq!(left, ["current.json"]);

    let host = Fake::default();
    let rolled = deployer.rollback(&host, &options(), &mut quiet()).await.unwrap();
    assert_old(&server);
    assert_eq!(rolled.was.bundle.label.as_deref(), Some("r2"));
    assert!(rolled.now.is_none());
    assert_eq!(deployer.current().unwrap(), None);
    assert_eq!(
        host.calls(),
        [
            "stop web",
            "stop worker",
            "start web",
            "start worker",
            "ask http://127.0.0.1:8080/health"
        ]
    );
    let error = deployer.rollback(&host, &options(), &mut quiet()).await.unwrap_err();
    assert!(error.message().contains("no deploy to roll back"), "{error}");
}

#[tokio::test]
async fn deploys_stack_and_roll_back_one_at_a_time_keeping_a_few() {
    let temp = Temp::new("stack");
    let server = server(temp.path());
    let deployer = Deployer::new(&server, server.join("app"));
    let options = DeployOptions {
        keep: 2,
        ..DeployOptions::default()
    };
    let mut names = Vec::new();
    for label in ["r2", "r3", "r4"] {
        let archive = build(temp.path(), label);
        let deployed = deployer
            .install(&Fake::default(), &archive, &options, &mut quiet())
            .await
            .unwrap();
        assert_new(&server, label);
        names.push(deployed.installed.backup);
    }
    // The oldest backup, of the program from before any bundle, is gone.
    let kept: Vec<String> = deployer.backups().unwrap().into_iter().map(|b| b.name).collect();
    assert_eq!(kept, [names[2].clone(), names[1].clone()]);

    let rolled = deployer
        .rollback(&Fake::default(), &options, &mut quiet())
        .await
        .unwrap();
    assert_new(&server, "r3");
    assert_eq!(rolled.now.unwrap().bundle.label.as_deref(), Some("r3"));
    assert_eq!(deployer.current().unwrap().unwrap().bundle.label.as_deref(), Some("r3"));
    deployer
        .rollback(&Fake::default(), &options, &mut quiet())
        .await
        .unwrap();
    assert_new(&server, "r2");
    let error = deployer
        .rollback(&Fake::default(), &options, &mut quiet())
        .await
        .unwrap_err();
    assert!(error.message().contains("no deploy"), "{error}");
}

#[tokio::test]
async fn a_bundle_without_its_checksum_or_with_another_is_refused() {
    let temp = Temp::new("checksum");
    let archive = build(temp.path(), "r2");
    let server = server(temp.path());
    let deployer = Deployer::new(&server, server.join("app"));
    let sum = temp.path().join("app-r2.tar.gz.sha256");

    write(&sum, &format!("{}  app-r2.tar.gz\n", "0".repeat(64)));
    let host = Fake::default();
    let error = deployer
        .install(&host, &archive, &options(), &mut quiet())
        .await
        .unwrap_err();
    assert!(error.message().contains("checksum"), "{error}");
    fs::remove_file(&sum).unwrap();
    let error = deployer
        .install(&host, &archive, &options(), &mut quiet())
        .await
        .unwrap_err();
    assert!(error.message().contains(".sha256 is not beside"), "{error}");
    assert!(host.calls().is_empty());
    assert_old(&server);
}

/// An archive with a `.sha256` that matches, whatever its list says.
fn forged(root: &Path, list: &Bundle, files: &[(&str, &str)]) -> PathBuf {
    let out = root.join("forged.tar.gz");
    let mut entries = vec![("bundle.json".to_owned(), Packed::Bytes(list.to_json().into_bytes()))];
    for (path, contents) in files {
        entries.push(((*path).to_owned(), Packed::Bytes(contents.as_bytes().to_vec())));
    }
    pack(&entries, &out).unwrap();
    write(
        &root.join("forged.tar.gz.sha256"),
        &format!("{}  forged.tar.gz\n", hash_file(&out).unwrap()),
    );
    out
}

fn hash(text: &str) -> String {
    let temp = Temp::new("hash");
    let path = temp.path().join("file");
    fs::write(&path, text).unwrap();
    hash_file(&path).unwrap()
}

#[tokio::test]
async fn a_bundle_whose_files_differ_from_its_list_is_refused() {
    let temp = Temp::new("forged");
    let server = server(temp.path());
    let deployer = Deployer::new(&server, server.join("app"));
    let list = |files: &[(&str, &str)], folders: &[&str]| Bundle {
        format: Bundle::FORMAT,
        created: "2026-12-08T00:00:00Z".to_owned(),
        framework: "1.0.0".to_owned(),
        label: None,
        binary: "app".to_owned(),
        folders: folders.iter().map(|f| (*f).to_owned()).collect(),
        files: files
            .iter()
            .map(|(p, c)| ((*p).to_owned(), hash(c)))
            .collect::<BTreeMap<_, _>>(),
    };
    let good = [("app", "program new"), ("templates/page.twig", "page new")];

    type Case<'a> = (Bundle, Vec<(&'a str, &'a str)>, &'a str);
    let cases: Vec<Case> = vec![
        // A file changed after the list was made.
        (
            list(&good, &["templates"]),
            vec![("app", "program new"), ("templates/page.twig", "changed")],
            "checksum",
        ),
        // A file the list leaves out.
        (
            list(&good, &["templates"]),
            vec![
                ("app", "program new"),
                ("templates/page.twig", "page new"),
                ("templates/extra.twig", "x"),
            ],
            "does not list",
        ),
        // A listed file that is not there.
        (list(&good, &["templates"]), vec![("app", "program new")], "lacks"),
        // Settings never travel.
        (
            list(&[("app", "p"), ("config/app.toml", "x")], &["templates", "config"]),
            vec![("app", "p"), ("config/app.toml", "x")],
            "which a bundle cannot",
        ),
        (
            list(&[("app", "p"), ("config/app.toml", "x")], &["templates"]),
            vec![("app", "p"), ("config/app.toml", "x")],
            "outside what it carries",
        ),
    ];
    for (bundle, files, expected) in cases {
        let archive = forged(temp.path(), &bundle, &files);
        let host = Fake::default();
        let error = deployer
            .install(&host, &archive, &options(), &mut quiet())
            .await
            .unwrap_err();
        assert!(error.message().contains(expected), "{expected}: {error}");
        assert!(host.calls().is_empty(), "{expected}");
        assert_old(&server);
    }

    let mut outside = list(&good, &["templates"]);
    outside.binary = "../app".to_owned();
    assert!(Bundle::from_json(&outside.to_json()).is_err());
    let mut missing = list(&good, &["templates"]);
    missing.binary = "other".to_owned();
    assert!(Bundle::from_json(&missing.to_json()).is_err());
}

#[tokio::test]
async fn a_program_that_does_not_run_here_changes_nothing() {
    let temp = Temp::new("probe");
    let archive = build(temp.path(), "r2");
    let server = server(temp.path());
    let deployer = Deployer::new(&server, server.join("app"));
    let host = Fake::failing(&["deploy:probe"]);
    let error = deployer
        .install(&host, &archive, &options(), &mut quiet())
        .await
        .unwrap_err();
    assert!(error.message().contains("does not run here"), "{error}");
    assert_eq!(host.calls(), ["run program r2 deploy:probe"]);
    assert_old(&server);
    assert!(deployer.backups().unwrap().is_empty());

    // A service the host may not stop and start is refused before anything runs.
    let refused = Fake {
        refused: vec!["worker"],
        ..Fake::default()
    };
    let error = deployer
        .install(&refused, &archive, &options(), &mut quiet())
        .await
        .unwrap_err();
    assert!(error.message().contains("does not allow worker"), "{error}");
    assert!(refused.calls().is_empty());
    assert_old(&server);
}

#[tokio::test]
async fn failed_migrations_put_the_previous_program_back() {
    let temp = Temp::new("migrate");
    let archive = build(temp.path(), "r2");
    let server = server(temp.path());
    let deployer = Deployer::new(&server, server.join("app"));
    let host = Fake::failing(&["migrate"]);
    let error = deployer
        .install(&host, &archive, &options(), &mut quiet())
        .await
        .unwrap_err();
    assert!(
        error.message().contains("migrate failed") && error.message().contains("previous program is back"),
        "{error}"
    );
    assert_eq!(
        host.calls(),
        [
            "run program r2 deploy:probe",
            "stop web",
            "stop worker",
            "run program r2 migrate",
            "start web",
            "start worker",
        ]
    );
    assert_old(&server);
    assert!(deployer.backups().unwrap().is_empty());
    assert_eq!(deployer.current().unwrap(), None);
}

#[tokio::test]
async fn a_service_that_does_not_come_up_puts_the_previous_program_back() {
    let temp = Temp::new("health");
    let archive = build(temp.path(), "r2");
    let server = server(temp.path());
    let deployer = Deployer::new(&server, server.join("app"));

    let host = Fake {
        unhealthy: true,
        ..Fake::default()
    };
    let error = deployer
        .install(&host, &archive, &options(), &mut quiet())
        .await
        .unwrap_err();
    assert!(
        error.message().contains("did not answer") && error.message().contains("migrations it ran stay"),
        "{error}"
    );
    assert_eq!(
        host.calls()[3..],
        [
            "run program r2 migrate",
            "start web",
            "start worker",
            "ask http://127.0.0.1:8080/health",
            // The new program is stopped, the old one put back and started.
            "stop worker",
            "stop web",
            "start web",
            "start worker",
        ]
    );
    assert_old(&server);

    // The second service failing to start stops the first.
    let host = Fake::failing(&["start worker"]);
    let error = deployer
        .install(&host, &archive, &options(), &mut quiet())
        .await
        .unwrap_err();
    assert!(error.message().contains("worker did not start"), "{error}");
    assert_eq!(
        host.calls()[4..],
        ["start web", "start worker", "stop web", "start web", "start worker"]
    );
    assert_old(&server);
    assert!(deployer.backups().unwrap().is_empty());
}

#[tokio::test]
async fn a_service_that_does_not_stop_changes_nothing() {
    let temp = Temp::new("stop");
    let archive = build(temp.path(), "r2");
    let server = server(temp.path());
    let deployer = Deployer::new(&server, server.join("app"));
    let host = Fake::failing(&["stop worker"]);
    let error = deployer
        .install(&host, &archive, &options(), &mut quiet())
        .await
        .unwrap_err();
    assert!(error.message().contains("worker did not stop"), "{error}");
    assert_eq!(host.calls()[1..], ["stop web", "stop worker", "start web"]);
    assert_old(&server);
}

#[test]
fn a_bundle_carries_no_links() {
    #[cfg(unix)]
    {
        let temp = Temp::new("link");
        let build = temp.path();
        write(&build.join("target/app"), "program");
        write(&build.join("templates/page.twig"), "page");
        std::os::unix::fs::symlink("/etc/passwd", build.join("templates/passwd")).unwrap();
        let error = make_bundle(build, &build.join("target/app"), None, &build.join("out.tar.gz")).unwrap_err();
        assert!(error.message().contains("is a link"), "{error}");
    }
}
