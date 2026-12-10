//! Commands, processes, the crontab, systemd units and services.
//!
//! This binary is its own probe: run as `system probe <what> ...` it is the
//! program under test, so the tests need nothing installed and mean the same
//! on Windows and Linux. Run any other way, it runs the tests.

use std::future::Future;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use lynx_core::{Config, Hooks};
use lynx_system::{
    Audit, AuditRecord, Command, CommandPolicy, CronChange, CronJob, CronManager, CronTable, Executor,
    ExecutorSettings, FileKind, FilesystemPolicy, Outcome, PermissionManager, Rule, SCHEDULE_RUN, SYSTEM_AUDIT,
    ServiceAction, ServiceManager, ServicePolicy, ServiceStatus, SystemError, SystemFilesystem, SystemInfo,
    SystemSettings, SystemdManager, SystemdUnits, owner_for, quote, schedule_run_job, service_unit,
};

type Test = fn() -> Pin<Box<dyn Future<Output = ()>>>;

macro_rules! tests {
    ($($name:ident),* $(,)?) => {
        [$((stringify!($name), (|| Box::pin($name()) as Pin<Box<dyn Future<Output = ()>>>) as Test)),*]
    };
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.get(1).map(String::as_str) == Some("probe") {
        probe(&args[2..]);
        return;
    }
    let filter = args.iter().skip(1).find(|a| !a.starts_with('-')).cloned();
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let all = tests![
        arguments_reach_the_program_apart_and_unchanged,
        the_environment_is_small_unless_given,
        input_and_working_directory_are_used,
        a_failed_command_is_a_result,
        a_command_past_its_timeout_is_killed,
        inside_a_web_request_a_command_is_cut_short,
        output_past_the_limit_is_dropped_and_said,
        what_cannot_run_is_refused_before_anything_starts,
        the_allowlist_is_exact,
        too_many_at_once_are_refused,
        a_started_process_can_be_waited_on_or_stopped,
        every_run_and_refusal_is_audited_without_values,
        a_cron_line_is_quoted_for_sh_and_cron,
        what_cron_cannot_honour_is_refused,
        the_crontab_block_is_ours_and_the_rest_is_kept,
        a_hand_edited_or_broken_block_is_refused,
        service_names_and_policies,
        a_service_change_needs_the_policy_first,
        systemd_units_are_generated_and_owned,
        systemd_refuses_without_systemd_or_root,
        the_machine_is_read_from_proc,
        settings_are_checked_naming_the_key,
        the_filesystem_policy_keeps_paths_inside_its_roots,
        files_change_only_inside_the_policy_and_are_audited,
        links_are_followed_and_checked,
        permission_changes_are_bounded_twice,
    ];
    let mut failed = 0;
    let mut ran = 0;
    for (name, test) in all {
        if filter.as_ref().is_some_and(|f| !name.contains(f.as_str())) {
            continue;
        }
        ran += 1;
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| runtime.block_on(test())));
        match outcome {
            Ok(()) => println!("test {name} ... ok"),
            Err(_) => {
                failed += 1;
                println!("test {name} ... FAILED");
            }
        }
    }
    println!(
        "\ntest result: {}. {} passed; {failed} failed",
        if failed == 0 { "ok" } else { "FAILED" },
        ran - failed
    );
    if failed > 0 {
        std::process::exit(101);
    }
}

fn probe(args: &[String]) {
    let rest = &args[1..];
    let mut out = std::io::stdout();
    match args[0].as_str() {
        "args" => println!("{}", serde_json::to_string(rest).unwrap()),
        "env" => {
            let mut names: Vec<String> = std::env::vars().map(|(k, _)| k).collect();
            names.sort();
            println!("{}", serde_json::to_string(&names).unwrap());
        }
        "stdin" => {
            let mut input = Vec::new();
            std::io::stdin().read_to_end(&mut input).unwrap();
            out.write_all(&input).unwrap();
        }
        "pwd" => print!("{}", std::env::current_dir().unwrap().display()),
        "fail" => {
            eprint!("oops");
            std::process::exit(rest[0].parse().unwrap());
        }
        "sleep" => std::thread::sleep(Duration::from_secs(rest[0].parse().unwrap())),
        "flood" => {
            let bytes: usize = rest[0].parse().unwrap();
            out.write_all(&vec![b'x'; bytes]).unwrap();
        }
        other => panic!("no probe {other}"),
    }
}

fn me() -> String {
    std::env::current_exe().unwrap().to_string_lossy().into_owned()
}

fn probe_command(what: &str) -> Command {
    Command::new(me()).args(["probe", what])
}

fn executor(settings: ExecutorSettings) -> Executor {
    Executor::new(settings, Audit::none()).unwrap()
}

fn plain() -> Executor {
    executor(ExecutorSettings::default())
}

fn folder(name: &str) -> PathBuf {
    let path = std::env::temp_dir().join(format!("lynx-system-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&path);
    std::fs::create_dir_all(&path).unwrap();
    path
}

fn json_lines(bytes: &[u8]) -> Vec<String> {
    serde_json::from_slice(bytes).unwrap()
}

async fn arguments_reach_the_program_apart_and_unchanged() {
    let hostile = [
        "a b",
        "it's",
        "\"quoted\"",
        "; rm -rf /",
        "$(id)",
        "`id`",
        "%PATH%",
        "--",
        "",
        "naïve",
    ];
    let result = plain().run(&probe_command("args").args(hostile)).await.unwrap();
    assert!(result.successful(), "{:?} {}", result, result.stderr_text());
    assert_eq!(json_lines(&result.stdout), hostile);
}

async fn the_environment_is_small_unless_given() {
    let result = plain().run(&probe_command("env")).await.unwrap();
    let names = json_lines(&result.stdout);
    let inherited: Vec<&str> = lynx_system::INHERITED_ENVIRONMENT
        .iter()
        .chain(&lynx_system::INHERITED_ON_WINDOWS)
        .copied()
        .collect();
    // CARGO_*, RUST_*, TEMP folders of this process and the rest stay here.
    for name in &names {
        assert!(
            inherited.iter().any(|i| i.eq_ignore_ascii_case(name)),
            "{name} reached the child"
        );
    }
    let given = plain()
        .run(&probe_command("env").env_clear().env("ONLY_THIS", "1"))
        .await
        .unwrap();
    assert_eq!(json_lines(&given.stdout), ["ONLY_THIS"]);
}

async fn input_and_working_directory_are_used() {
    let input = plain()
        .run(&probe_command("stdin").stdin("line one\nline two"))
        .await
        .unwrap();
    assert_eq!(input.stdout, b"line one\nline two");

    let here = folder("pwd");
    let result = plain().run(&probe_command("pwd").current_dir(&here)).await.unwrap();
    let reported = PathBuf::from(result.stdout_text());
    assert_eq!(reported.canonicalize().unwrap(), here.canonicalize().unwrap());
}

async fn a_failed_command_is_a_result() {
    let result = plain().run(&probe_command("fail").arg("3")).await.unwrap();
    assert_eq!(result.exit_code, Some(3));
    assert!(result.failed() && !result.timed_out);
    assert_eq!(result.stderr, b"oops");
    let failure = result.or_fail().unwrap_err();
    assert_eq!(failure, SystemError::Failed("the command exited with 3".into()));
}

async fn a_command_past_its_timeout_is_killed() {
    let command = probe_command("sleep").arg("30").timeout(Duration::from_millis(300));
    let result = plain().run(&command).await.unwrap();
    assert!(result.timed_out);
    assert_eq!(result.exit_code, None);
    assert!(result.duration < Duration::from_secs(10), "{:?}", result.duration);
    assert!(matches!(result.or_fail(), Err(SystemError::Failed(m)) if m.contains("timeout")));
}

async fn inside_a_web_request_a_command_is_cut_short() {
    let capped = executor(ExecutorSettings {
        http_timeout: Some(Duration::from_millis(300)),
        grace: Duration::from_millis(200),
        ..ExecutorSettings::default()
    });
    // It asks for a minute; a visitor is waiting.
    let command = probe_command("sleep").arg("30").timeout(Duration::from_secs(60));
    let result = lynx_core::serving(capped.run(&command)).await.unwrap();
    assert!(result.timed_out);
    assert!(result.duration < Duration::from_secs(10), "{:?}", result.duration);
    // So is one started there.
    let started = lynx_core::serving(capped.start(&command)).await.unwrap();
    let result = started.wait().await.unwrap();
    assert!(result.timed_out, "{result:?}");

    // Outside a web request its own timeout holds.
    let quick = probe_command("sleep").arg("0").timeout(Duration::from_secs(60));
    assert!(capped.run(&quick).await.unwrap().successful());
    let uncapped = executor(ExecutorSettings {
        http_timeout: None,
        ..ExecutorSettings::default()
    });
    let short = probe_command("sleep").arg("1").timeout(Duration::from_secs(30));
    assert!(lynx_core::serving(uncapped.run(&short)).await.unwrap().successful());
}

async fn output_past_the_limit_is_dropped_and_said() {
    let result = plain()
        .run(&probe_command("flood").arg("300000").max_output(1000))
        .await
        .unwrap();
    assert!(result.successful());
    assert_eq!(result.stdout.len(), 1000);
    assert!(result.truncated);

    let defaults = executor(ExecutorSettings {
        max_output: 10,
        ..ExecutorSettings::default()
    });
    let result = defaults.run(&probe_command("flood").arg("10")).await.unwrap();
    assert_eq!((result.stdout.len(), result.truncated), (10, false));
}

async fn what_cannot_run_is_refused_before_anything_starts() {
    let run = |command: Command| async move { plain().run(&command).await.unwrap_err() };
    for shell in [
        "sh",
        "bash",
        "/bin/bash",
        "C:\\Windows\\System32\\cmd.exe",
        "powershell.exe",
        "PWSH",
    ] {
        assert!(
            matches!(run(Command::new(shell).arg("-c")).await, SystemError::Refused(_)),
            "{shell}"
        );
    }
    for invalid in ["", "bin/tool", "./tool", "rsync -a", "a\0b"] {
        assert!(
            matches!(run(Command::new(invalid)).await, SystemError::Invalid(_)),
            "{invalid:?}"
        );
    }
    let invalid = |c: Command| async move { matches!(run(c).await, SystemError::Invalid(_)) };
    assert!(invalid(probe_command("args").arg("nul\0byte")).await);
    assert!(invalid(probe_command("args").current_dir("relative")).await);
    assert!(invalid(probe_command("args").env("BAD=NAME", "1")).await);
    assert!(invalid(probe_command("args").timeout(Duration::ZERO)).await);
    assert!(invalid(probe_command("args").max_output(0)).await);
    assert!(invalid(Command::bash("relative.sh")).await);
    assert!(invalid(Command::bash(folder("bash").join("x.sh")).env("BASH_ENV", "/tmp/x")).await);

    assert!(matches!(
        run(Command::new("no-such-program-anywhere")).await,
        SystemError::NotFound(_)
    ));
    assert!(matches!(
        run(probe_command("args").current_dir(folder("gone").join("missing"))).await,
        SystemError::NotFound(_)
    ));
    // Scripts are off unless switched on, whatever the script.
    let script = folder("script").join("hello.sh");
    std::fs::write(&script, "echo hi\n").unwrap();
    assert!(matches!(run(Command::bash(&script)).await, SystemError::Refused(m) if m.contains("system.shell")));

    let off = executor(ExecutorSettings {
        enabled: false,
        ..ExecutorSettings::default()
    });
    assert_eq!(
        off.run(&probe_command("args")).await.unwrap_err(),
        SystemError::Disabled
    );
}

async fn the_allowlist_is_exact() {
    let only_lowercase = Rule::new().arguments("probe|args|[a-z]+").unwrap();
    let here = folder("allowed");
    let policy = CommandPolicy::allowlist()
        .program_with(me(), only_lowercase.directories([here.clone()]).unwrap())
        .unwrap();
    let allowlisted = executor(ExecutorSettings {
        policy: Some(policy),
        ..ExecutorSettings::default()
    });
    let ok = probe_command("args").arg("abc").current_dir(&here);
    assert!(allowlisted.run(&ok).await.unwrap().successful());

    let refused = |c: Command| {
        let allowlisted = &allowlisted;
        async move { matches!(allowlisted.run(&c).await, Err(SystemError::Refused(_))) }
    };
    assert!(refused(probe_command("args").arg("a b").current_dir(&here)).await);
    assert!(refused(probe_command("args").arg("abc")).await, "no folder given");
    assert!(refused(probe_command("args").arg("abc").current_dir(folder("elsewhere"))).await);
    // A program it does not name.
    let cargo = std::env::var("CARGO").expect("run by cargo");
    assert!(refused(Command::new(cargo).arg("--version")).await);

    // An empty allowlist allows nothing; no allowlist allows anything on PATH.
    let nothing = executor(ExecutorSettings {
        policy: Some(CommandPolicy::allowlist()),
        ..ExecutorSettings::default()
    });
    assert!(matches!(
        nothing.run(&probe_command("args")).await,
        Err(SystemError::Refused(_))
    ));
    assert!(CommandPolicy::allowlist().program("relative/tool").is_err());
    assert!(Rule::new().arguments("(").is_err());
}

async fn too_many_at_once_are_refused() {
    let one = executor(ExecutorSettings {
        max_concurrent: Some(1),
        ..ExecutorSettings::default()
    });
    let mut sleeping = one.start(&probe_command("sleep").arg("30")).await.unwrap();
    let busy = one.run(&probe_command("args")).await.unwrap_err();
    assert!(matches!(busy, SystemError::Refused(m) if m.contains("max_concurrent")));
    sleeping.terminate().await;
    drop(sleeping);
    assert!(one.run(&probe_command("args")).await.unwrap().successful());
}

async fn a_started_process_can_be_waited_on_or_stopped() {
    let executor = plain();
    let process = executor.start(&probe_command("args").arg("x")).await.unwrap();
    assert!(process.pid().is_some());
    let result = process.wait().await.unwrap();
    assert!(result.successful());
    assert_eq!(json_lines(&result.stdout), ["x"]);

    let mut sleeping = executor.start(&probe_command("sleep").arg("30")).await.unwrap();
    assert!(sleeping.is_running());
    sleeping.terminate().await;
    assert!(!sleeping.is_running());
    let result = sleeping.wait().await.unwrap();
    assert_eq!(result.exit_code, None);
    assert!(!result.timed_out);

    let timed = executor
        .start(&probe_command("sleep").arg("30").timeout(Duration::from_millis(200)))
        .await
        .unwrap();
    let result = timed.wait().await.unwrap();
    assert!(result.timed_out && result.exit_code.is_none());
}

async fn every_run_and_refusal_is_audited_without_values() {
    let seen: Arc<Mutex<Vec<AuditRecord>>> = Arc::default();
    let mut hooks = Hooks::default();
    let into = seen.clone();
    hooks
        .on(SYSTEM_AUDIT, 0, "Test", move |_, record: &AuditRecord| {
            into.lock().unwrap().push(record.clone());
            Ok(())
        })
        .unwrap();
    let audited = Executor::new(
        ExecutorSettings {
            policy: Some(CommandPolicy::allowlist().program(me()).unwrap()),
            ..ExecutorSettings::default()
        },
        Audit::new(Some(Arc::new(hooks)), true),
    )
    .unwrap();
    let secret = "hunter2-very-secret";
    audited
        .run(&probe_command("args").arg(secret).env("TOKEN", secret))
        .await
        .unwrap();
    audited.run(&probe_command("fail").arg("4")).await.unwrap();
    let cargo = std::env::var("CARGO").unwrap();
    audited.run(&Command::new(cargo).arg(secret)).await.unwrap_err();

    let seen = seen.lock().unwrap().clone();
    let events: Vec<(&str, Outcome)> = seen.iter().map(|r| (r.event.as_str(), r.outcome)).collect();
    assert_eq!(
        events,
        [
            ("system.command.started", Outcome::Started),
            ("system.command.completed", Outcome::Succeeded),
            ("system.command.started", Outcome::Started),
            ("system.command.failed", Outcome::Failed),
            ("system.command.refused", Outcome::Refused),
        ]
    );
    assert_eq!(seen[1].context["arguments"], 3);
    assert_eq!(seen[1].context["environment"], "TOKEN");
    assert_eq!(seen[3].context["exit_code"], 4);
    let everything = serde_json::to_string(&seen).unwrap();
    assert!(!everything.contains(secret), "{everything}");
}

fn job(command: Command) -> Result<CronJob, SystemError> {
    CronJob::new("app.backup", "0  3 * * *", command, None)
}

fn absolute(path: &str) -> String {
    // An absolute path on this platform, for jobs that never run.
    match cfg!(windows) {
        true => format!("C:{path}"),
        false => path.to_owned(),
    }
}

async fn a_cron_line_is_quoted_for_sh_and_cron() {
    assert_eq!(quote("plain"), "'plain'");
    assert_eq!(quote("it's"), "'it'\\''s'");
    assert_eq!(quote("50%"), "'50\\%'");

    let command = Command::new(absolute("/srv/app/bin/app"))
        .args(["export", "--name=it's 100%", "$(reboot)"])
        .current_dir(absolute("/srv/app"));
    let job = CronJob::new(
        "app.export",
        "0  3 * * *",
        command,
        Some(absolute("/var/log/app.log").into()),
    )
    .unwrap();
    assert_eq!(job.schedule(), "0 3 * * *");
    let expected = format!(
        "0 3 * * * cd '{}' && '{}' 'export' '--name=it'\\''s 100\\%' '$(reboot)' >> '{}' 2>&1",
        absolute("/srv/app"),
        absolute("/srv/app/bin/app"),
        absolute("/var/log/app.log")
    );
    assert_eq!(job.line(), expected);

    let base = PathBuf::from(absolute("/srv/shop"));
    let run = schedule_run_job(&base, Path::new(&absolute("/srv/shop/bin/shop")), None).unwrap();
    assert_eq!(run.id(), SCHEDULE_RUN);
    assert_eq!(
        run.line(),
        format!(
            "* * * * * cd '{}' && '{}' 'schedule:run' > /dev/null 2>&1",
            absolute("/srv/shop"),
            absolute("/srv/shop/bin/shop")
        )
    );
    assert!(schedule_run_job(Path::new("relative"), Path::new(&absolute("/bin/app")), None).is_err());

    let owner = owner_for(Path::new(&absolute("/srv/My Shop!")));
    assert!(owner.starts_with("my-shop-"), "{owner}");
    assert_eq!(owner, owner_for(Path::new(&absolute("/srv/My Shop!"))));
    assert_ne!(owner, owner_for(Path::new(&absolute("/home/me/My Shop!"))));
}

async fn what_cron_cannot_honour_is_refused() {
    let program = || Command::new(absolute("/srv/app/bin/app"));
    assert!(job(program()).is_ok());
    for command in [
        program().env("A", "1"),
        program().stdin("x"),
        program().timeout(Duration::from_secs(1)),
        program().max_output(1),
        program().arg("two\nlines"),
        Command::new("app"),
        Command::bash(absolute("/srv/app/x.sh")),
        Command::new(absolute("/bin/sh")),
    ] {
        assert!(job(command.clone()).is_err(), "{command:?}");
    }
    assert!(CronJob::new("Bad Id", "* * * * *", program(), None).is_err());
    assert!(CronJob::new("app.x", "* * *", program(), None).is_err());
    assert!(CronJob::new("app.x", "61 * * * *", program(), None).is_err());
    assert!(CronJob::new("app.x", "* * * * *", program(), Some("relative.log".into())).is_err());
    assert!(CronJob::new("app.x", "* * * * *", program(), Some(absolute("/var/../etc/x").into())).is_err());
    assert!(CronManager::new(CronTable::memory(""), "Not An Owner").is_err());
}

const SOMEBODY: &str = "MAILTO=me@example.test\n# my own backups\n30 2 * * * /usr/local/bin/backup  --all\n";

async fn the_crontab_block_is_ours_and_the_rest_is_kept() {
    let table = CronTable::memory(SOMEBODY);
    let shop = CronManager::new(table.clone(), "shop-1a2b3c4d").unwrap();
    let blog = CronManager::new(table.clone(), "blog-99999999").unwrap();
    let schedule =
        |bin: &str| schedule_run_job(Path::new(&absolute("/srv/shop")), Path::new(&absolute(bin)), None).unwrap();

    assert_eq!(
        shop.install(&schedule("/srv/shop/app")).await.unwrap(),
        CronChange::Created
    );
    assert_eq!(
        shop.install(&schedule("/srv/shop/app")).await.unwrap(),
        CronChange::Unchanged
    );
    assert_eq!(
        blog.install(&schedule("/srv/blog/app")).await.unwrap(),
        CronChange::Created
    );
    let text = table.read().await.unwrap();
    assert!(text.starts_with(SOMEBODY), "{text}");
    assert!(text.contains("# BEGIN LYNX CRON shop-1a2b3c4d -- managed"));
    assert!(text.contains("# END LYNX CRON blog-99999999"));

    assert_eq!(
        shop.install(&schedule("/srv/shop/app2")).await.unwrap(),
        CronChange::Updated
    );
    let jobs = shop.jobs().await.unwrap();
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0].command().program(), absolute("/srv/shop/app2"));
    assert_eq!(
        blog.jobs().await.unwrap()[0].command().program(),
        absolute("/srv/blog/app")
    );

    assert!(!shop.remove("no.such").await.unwrap());
    assert!(shop.remove(SCHEDULE_RUN).await.unwrap());
    assert!(shop.job(SCHEDULE_RUN).await.unwrap().is_none());
    assert_eq!(blog.uninstall().await.unwrap(), 1);
    assert_eq!(blog.uninstall().await.unwrap(), 0);
    // Back to exactly what it was.
    assert_eq!(table.read().await.unwrap(), SOMEBODY);

    let off = CronManager::new(CronTable::memory(""), "shop").unwrap().enabled(false);
    assert!(matches!(off.jobs().await, Err(SystemError::Refused(m)) if m.contains("system.cron.enabled")));
}

async fn a_hand_edited_or_broken_block_is_refused() {
    let table = CronTable::memory("");
    let shop = CronManager::new(table.clone(), "shop").unwrap();
    let job = schedule_run_job(
        Path::new(&absolute("/srv/shop")),
        Path::new(&absolute("/srv/shop/app")),
        None,
    )
    .unwrap();
    shop.install(&job).await.unwrap();
    let good = table.read().await.unwrap();

    let edited = good.replace("'schedule:run' >", "'schedule:run' '--force' >");
    let broken = [
        (edited, "edited by hand"),
        (format!("{good}{good}"), "more than once"),
        (good.replace("# END LYNX CRON shop\n", ""), "never ends"),
        (good.replace("# lynx-job", "# something"), "did not write"),
        (format!("# END LYNX CRON shop\n{good}"), "before it begins"),
    ];
    for (text, why) in broken {
        table.write(&text).await.unwrap();
        let refusal = shop.install(&job).await.unwrap_err();
        assert!(
            matches!(&refusal, SystemError::Refused(m) if m.contains(why)),
            "{why}: {refusal}"
        );
        // Nothing was written.
        assert_eq!(table.read().await.unwrap(), text);
    }
}

async fn service_names_and_policies() {
    assert_eq!(service_unit("nginx").unwrap(), "nginx.service");
    assert_eq!(service_unit("nginx.service").unwrap(), "nginx.service");
    assert_eq!(service_unit("php8.3-fpm").unwrap(), "php8.3-fpm.service");
    for bad in [
        "",
        "-H host",
        "poweroff.target",
        "x.socket",
        "a b",
        "../x",
        "nginx;reboot",
    ] {
        assert!(service_unit(bad).is_err(), "{bad}");
    }
    let policy = ServicePolicy::none()
        .allow("nginx", &[ServiceAction::Reload, ServiceAction::Restart])
        .unwrap();
    assert!(policy.permits("nginx.service", ServiceAction::Restart));
    assert!(!policy.permits("nginx", ServiceAction::Stop));
    assert!(!policy.permits("ssh", ServiceAction::Restart));
    assert!(
        ServicePolicy::none()
            .allow("x.target", &[ServiceAction::Start])
            .is_err()
    );

    let status = ServiceStatus::from_show(
        "nginx.service",
        "LoadState=loaded\nActiveState=active\nSubState=running\nUnitFileState=enabled\n",
    );
    assert!(status.exists() && status.is_active() && status.is_enabled() && !status.is_failed());
    assert!(!ServiceStatus::from_show("x.service", "LoadState=not-found\n").exists());
}

async fn a_service_change_needs_the_policy_first() {
    let seen: Arc<Mutex<Vec<AuditRecord>>> = Arc::default();
    let mut hooks = Hooks::default();
    let into = seen.clone();
    hooks
        .on(SYSTEM_AUDIT, 0, "Test", move |_, r: &AuditRecord| {
            into.lock().unwrap().push(r.clone());
            Ok(())
        })
        .unwrap();
    let executor =
        Arc::new(Executor::new(ExecutorSettings::default(), Audit::new(Some(Arc::new(hooks)), false)).unwrap());
    let policy = ServicePolicy::none().allow("nginx", &[ServiceAction::Reload]).unwrap();
    let services = ServiceManager::new(executor, policy).systemctl("no-such-systemctl");

    assert!(matches!(
        services.restart("-H evil").await,
        Err(SystemError::Invalid(_))
    ));
    let refused = services.restart("nginx").await.unwrap_err();
    assert!(
        matches!(&refused, SystemError::Refused(m) if m.contains("system.services")),
        "{refused}"
    );
    assert!(matches!(services.stop("ssh").await, Err(SystemError::Refused(_))));
    let seen = seen.lock().unwrap().clone();
    assert_eq!(seen.len(), 2);
    assert_eq!(seen[0].event, "system.service.refused");
    assert_eq!(seen[0].target.as_deref(), Some("nginx.service"));
    assert_eq!(seen[0].context["action"], "restart");

    // Allowed: what happens next is the platform's.
    let allowed = services.reload("nginx").await.unwrap_err();
    match cfg!(windows) {
        true => assert!(matches!(allowed, SystemError::Unsupported(_))),
        false => assert!(matches!(allowed, SystemError::NotFound(_))),
    }
}

fn units() -> SystemdUnits {
    SystemdUnits::new(
        Path::new(&absolute("/srv/my shop")),
        "shop-1a2b3c4d",
        Path::new(&absolute("/srv/my shop/bin/50%")),
        "www-data",
        Some("www-data"),
    )
    .unwrap()
}

async fn systemd_units_are_generated_and_owned() {
    let units = units();
    let files = units.files().unwrap();
    let names: Vec<&str> = files.iter().map(|f| f.name.as_str()).collect();
    assert_eq!(
        names,
        [
            "shop-1a2b3c4d-worker@.service",
            "shop-1a2b3c4d-scheduler.service",
            "shop-1a2b3c4d-scheduler.timer"
        ]
    );
    let worker = &files[0].contents;
    let base = absolute("/srv/my shop").replace('\\', "\\\\");
    assert!(worker.contains(&format!("WorkingDirectory=\"{base}\"\n")), "{worker}");
    assert!(
        worker.contains(&format!(
            "ExecStart=\"{base}/bin/50%%\" queue:work --queue=%i --max-jobs=1000 --max-time=3600 --memory=256\n"
        )),
        "{worker}"
    );
    assert!(worker.contains("User=www-data\nGroup=www-data\n"));
    assert!(worker.contains("Restart=always\n"));
    assert!(worker.contains("NoNewPrivileges=yes\n"));
    assert!(files[1].contents.contains("Type=oneshot\n"));
    assert!(files[1].contents.contains("schedule:run\n"));
    assert!(files[2].contents.contains("OnCalendar=*-*-* *:*:00\n"));
    assert!(files[2].contents.contains("Unit=shop-1a2b3c4d-scheduler.service\n"));

    assert_eq!(units.worker("billing").unwrap(), "shop-1a2b3c4d-worker@billing.service");
    assert!(units.worker("bad queue").is_err());
    assert!(units.owns("shop-1a2b3c4d-scheduler.timer"));
    assert!(units.owns("shop-1a2b3c4d-worker@default.service"));
    assert!(!units.owns("nginx.service"));
    assert!(!units.owns("shop-1a2b3c4d-worker@x y.service"));
    assert!(!units.owns("other-worker@default.service"));

    let base = PathBuf::from(absolute("/srv/shop"));
    let program = PathBuf::from(absolute("/srv/shop/app"));
    assert!(SystemdUnits::new(&base, "shop", &program, "Bad User", None).is_err());
    assert!(SystemdUnits::new(&base, "shop@x", &program, "www", None).is_err());
    assert!(SystemdUnits::new(Path::new("relative"), "shop", &program, "www", None).is_err());
    let broken = SystemdUnits::new(
        Path::new(&absolute("/srv/a\nExecStartPre=/bin/x")),
        "shop",
        &program,
        "www",
        None,
    );
    assert!(broken.unwrap().files().is_err(), "a line break in a unit file");
}

async fn systemd_refuses_without_systemd_or_root() {
    let executor = Arc::new(plain());
    let services = Arc::new(ServiceManager::new(executor, ServicePolicy::none()));
    let directory = folder("systemd");
    let manager = |runtime: Option<PathBuf>, root: bool| {
        SystemdManager::new(services.clone())
            .directory(&directory)
            .runtime_directory(runtime)
            .privileged(Some(root))
    };
    let units = units();
    let queues = ["default".to_owned()];

    let without = manager(Some(directory.join("not-running")), true);
    assert!(matches!(
        without.install(&units, &queues, true).await,
        Err(SystemError::Unsupported(_))
    ));
    let unprivileged = manager(None, false);
    assert!(matches!(unprivileged.remove(&units).await, Err(SystemError::Refused(m)) if m.contains("root")));

    // A bad queue is found before anything is written.
    let usable = manager(None, true);
    let bad = ["bad queue".to_owned()];
    assert!(matches!(
        usable.install(&units, &bad, true).await,
        Err(SystemError::Invalid(_))
    ));
    assert_eq!(std::fs::read_dir(&directory).unwrap().count(), 0);

    // What `enable` left behind, found by name.
    for (wants, name) in [
        ("timers.target.wants", "shop-1a2b3c4d-scheduler.timer"),
        ("multi-user.target.wants", "shop-1a2b3c4d-worker@default.service"),
        ("multi-user.target.wants", "shop-1a2b3c4d-worker@billing.service"),
        ("multi-user.target.wants", "nginx.service"),
        ("multi-user.target.wants", "blog-1-worker@default.service"),
    ] {
        std::fs::create_dir_all(directory.join(wants)).unwrap();
        std::fs::write(directory.join(wants).join(name), "").unwrap();
    }
    assert_eq!(
        usable.enabled(&units),
        [
            "shop-1a2b3c4d-scheduler.timer",
            "shop-1a2b3c4d-worker@billing.service",
            "shop-1a2b3c4d-worker@default.service",
        ]
    );
    assert!(!usable.has_scheduler(&units));
}

async fn the_machine_is_read_from_proc() {
    let root = folder("proc");
    std::fs::create_dir_all(root.join("proc/sys/kernel")).unwrap();
    std::fs::create_dir_all(root.join("etc")).unwrap();
    std::fs::write(
        root.join("etc/os-release"),
        "NAME=Debian\nPRETTY_NAME=\"Debian GNU/Linux 13 (trixie)\"\n",
    )
    .unwrap();
    std::fs::write(root.join("proc/sys/kernel/osrelease"), "6.12.0-1-amd64\n").unwrap();
    std::fs::write(
        root.join("proc/meminfo"),
        "MemTotal:       16384000 kB\nMemFree: 1 kB\nMemAvailable:    8192000 kB\n",
    )
    .unwrap();
    std::fs::write(root.join("proc/loadavg"), "0.52 0.48 0.30 1/234 5678\n").unwrap();
    std::fs::write(root.join("proc/uptime"), "93784.21 1000.00\n").unwrap();

    let info = SystemInfo::at(&root);
    assert_eq!(info.os(), "Debian GNU/Linux 13 (trixie)");
    assert_eq!(info.kernel().as_deref(), Some("6.12.0-1-amd64"));
    let memory = info.memory().unwrap();
    assert_eq!((memory.total, memory.available), (16384000 * 1024, 8192000 * 1024));
    assert_eq!(info.load_average(), Some([0.52, 0.48, 0.30]));
    assert_eq!(info.uptime().unwrap().as_secs(), 93784);
    assert!(info.cpus().unwrap() >= 1);

    // A machine that publishes none of it says so.
    let bare = SystemInfo::at(folder("bare"));
    assert_eq!(
        (bare.memory(), bare.load_average(), bare.uptime(), bare.kernel()),
        (None, None, None, None)
    );
    assert_eq!(bare.os(), std::env::consts::OS);
}

async fn settings_are_checked_naming_the_key() {
    let defaults = SystemSettings::from_config(&Config::default()).unwrap();
    assert!(defaults.executor.enabled && !defaults.executor.shell);
    assert!(defaults.executor.policy.is_none());
    assert!(defaults.services.allowed().is_empty());
    assert!(defaults.cron && defaults.audit && defaults.owner.is_none());

    let with = |pairs: &[(&str, serde_json::Value)]| {
        let mut config = Config::default();
        for (key, value) in pairs {
            config.set(key, value.clone());
        }
        SystemSettings::from_config(&config).map_err(|e| e.to_string())
    };
    let set = with(&[
        ("system.services", serde_json::json!({"nginx": ["reload", "restart"]})),
        ("system.commands.allowed", serde_json::json!([])),
        ("system.execution.default_timeout", serde_json::json!(2.5)),
        ("system.cron.owner", serde_json::json!("shop")),
    ])
    .unwrap();
    assert!(set.services.permits("nginx", ServiceAction::Reload));
    assert!(set.executor.policy.is_some(), "an empty list is an allowlist");
    assert_eq!(set.executor.timeout, Duration::from_millis(2500));
    assert_eq!(defaults.executor.http_timeout, Some(Duration::from_secs(10)));
    assert_eq!(defaults.executor.grace, Duration::from_secs(1));
    let off = with(&[
        ("system.execution.http_timeout", serde_json::json!(0)),
        ("system.execution.grace", serde_json::json!(0)),
    ])
    .unwrap();
    assert_eq!((off.executor.http_timeout, off.executor.grace), (None, Duration::ZERO));
    assert_eq!(set.owner.as_deref(), Some("shop"));
    assert_eq!(defaults.filesystem.roots().count(), 0, "no directory unless listed");
    assert!(defaults.owners.is_empty() && defaults.groups.is_empty());
    let files = with(&[
        (
            "system.filesystem.read",
            serde_json::json!([absolute("/var/log/nginx")]),
        ),
        ("system.filesystem.write", serde_json::json!([absolute("/srv/backups")])),
        ("system.permissions.groups", serde_json::json!(["www-data"])),
    ])
    .unwrap();
    let roots: Vec<bool> = files.filesystem.roots().map(|(_, writable)| writable).collect();
    assert_eq!(roots, [false, true]);
    assert_eq!(files.groups, ["www-data"]);

    for (key, value) in [
        ("system.enabled", serde_json::json!("yes")),
        ("system.execution.default_timeout", serde_json::json!(0)),
        ("system.execution.max_output", serde_json::json!(0)),
        ("system.execution.http_timeout", serde_json::json!(-1)),
        ("system.execution.grace", serde_json::json!(600)),
        ("system.execution.max_concurrent", serde_json::json!(-1)),
        ("system.shell.binary", serde_json::json!("sh")),
        ("system.commands.allowed", serde_json::json!(["relative/tool"])),
        ("system.commands.scripts", serde_json::json!("not a list")),
        ("system.services", serde_json::json!({"nginx": ["explode"]})),
        ("system.services", serde_json::json!({"poweroff.target": ["start"]})),
        ("system.filesystem.write", serde_json::json!([absolute("/")])),
        ("system.filesystem.read", serde_json::json!(["relative/logs"])),
        ("system.filesystem.write", serde_json::json!([absolute("/srv/../etc")])),
        ("system.permissions.owners", serde_json::json!(["Root!"])),
        ("system.permissions.groups", serde_json::json!("www-data")),
    ] {
        let error = with(&[(key, value)]).unwrap_err();
        let named = key.split('.').take(2).collect::<Vec<_>>().join(".");
        assert!(error.contains(&named), "{key}: {error}");
    }
}

/// A folder with a root to write, a root to read and a place outside both.
fn roots(name: &str) -> (PathBuf, FilesystemPolicy) {
    let base = folder(name);
    for dir in ["write", "read", "outside"] {
        std::fs::create_dir_all(base.join(dir)).unwrap();
    }
    let policy = FilesystemPolicy::none()
        .allow_write(&text(&base.join("write")))
        .unwrap()
        .allow_read(&text(&base.join("read")))
        .unwrap();
    (base, policy)
}

fn text(path: &Path) -> String {
    path.to_str().unwrap().to_owned()
}

fn audited(seen: &Arc<Mutex<Vec<AuditRecord>>>) -> Audit {
    let mut hooks = Hooks::default();
    let into = seen.clone();
    hooks
        .on(SYSTEM_AUDIT, 0, "Test", move |_, record: &AuditRecord| {
            into.lock().unwrap().push(record.clone());
            Ok(())
        })
        .unwrap();
    Audit::new(Some(Arc::new(hooks)), false)
}

async fn the_filesystem_policy_keeps_paths_inside_its_roots() {
    let (base, policy) = roots("policy");
    let inside = text(&base.join("write").join("a").join("b.txt"));
    let resolved = policy.resolve(&inside, true, true).unwrap();
    assert!(
        resolved.ends_with("write/a/b.txt") || resolved.ends_with("write\\a\\b.txt"),
        "{resolved:?}"
    );
    assert!(policy.resolve(&text(&base.join("read").join("x")), false, true).is_ok());

    let refusals = [
        (text(&base.join("read").join("x")), true),
        (text(&base.join("outside").join("x")), false),
        (text(&base), false),
    ];
    for (path, writing) in refusals {
        let error = policy.resolve(&path, writing, true).unwrap_err();
        assert!(matches!(error, SystemError::Refused(_)), "{path}: {error}");
    }
    let sneaky = format!("{}/../outside/x", text(&base.join("write")));
    assert!(matches!(
        policy.resolve(&sneaky, false, true),
        Err(SystemError::Invalid(_))
    ));
    assert!(matches!(
        policy.resolve("write/x", false, true),
        Err(SystemError::Invalid(_))
    ));
    // A root that is only read can also be written when another allows it.
    let both = policy.clone().allow_write(&text(&base.join("read"))).unwrap();
    assert!(both.resolve(&text(&base.join("read").join("x")), true, true).is_ok());
    if cfg!(windows) {
        let shouted = text(&base.join("WRITE").join("x"));
        assert!(
            policy.resolve(&shouted, true, true).is_ok(),
            "case is ignored on Windows"
        );
    }
    assert!(policy.is_root(&policy.resolve(&text(&base.join("write")), true, true).unwrap()));
}

async fn files_change_only_inside_the_policy_and_are_audited() {
    let (base, policy) = roots("files");
    let seen: Arc<Mutex<Vec<AuditRecord>>> = Arc::default();
    let files = SystemFilesystem::new(policy.clone()).audit(audited(&seen));
    let write = base.join("write");
    let at = |path: &str| format!("{}/{path}", text(&write));

    files.create_directory(&at("2026/09"), 0o750, true).await.unwrap();
    files.create_directory(&at("2026/09"), 0o750, false).await.unwrap();
    let secret = "the contents are never audited";
    files.write(&at("2026/09/manifest.json"), secret, false).await.unwrap();
    let again = files.write(&at("2026/09/manifest.json"), "other", false).await;
    assert!(matches!(again, Err(SystemError::Failed(_))), "{again:?}");
    files.write(&at("2026/09/manifest.json"), "{}", true).await.unwrap();
    assert_eq!(
        std::fs::read_to_string(write.join("2026/09/manifest.json")).unwrap(),
        "{}"
    );
    let missing = files.write(&at("nowhere/x.txt"), "x", false).await;
    assert!(matches!(missing, Err(SystemError::NotFound(_))), "{missing:?}");

    let info = files.inspect(&at("2026/09/manifest.json")).await.unwrap();
    assert_eq!((info.kind, info.size), (FileKind::File, 2));
    assert!(info.modified.is_some());
    assert_eq!(info.mode().is_some(), cfg!(unix));
    assert!(files.inspect(&at("2026")).await.unwrap().is_directory());
    assert!(files.exists(&at("2026/09")).await.unwrap());
    assert!(!files.exists(&at("2027")).await.unwrap());

    files
        .copy(&at("2026/09/manifest.json"), &at("2026/copy.json"), false)
        .await
        .unwrap();
    files
        .rename(&at("2026/copy.json"), &at("2026/moved.json"), false)
        .await
        .unwrap();
    assert_eq!(files.list(&at("2026")).await.unwrap(), ["09", "moved.json"]);
    let onto_directory = files.copy(&at("2026/moved.json"), &at("2026/09"), true).await;
    assert!(
        matches!(onto_directory, Err(SystemError::Failed(_))),
        "a directory is never replaced"
    );
    assert!(files.list(&at("2026/moved.json")).await.is_err());

    let read = format!("{}/notes.txt", text(&base.join("read")));
    let error = files.write(&read, "x", false).await.unwrap_err();
    assert!(matches!(error, SystemError::Refused(_)), "{error}");
    let outside = format!("{}/x.txt", text(&base.join("outside")));
    assert!(matches!(
        files.write(&outside, "x", false).await,
        Err(SystemError::Refused(_))
    ));
    assert!(!base.join("outside").join("x.txt").exists());

    let full = files.delete(&at("2026"), false).await;
    assert!(matches!(full, Err(SystemError::Failed(_))), "{full:?}");
    files.delete(&at("2026"), true).await.unwrap();
    assert!(!write.join("2026").exists());
    let root = files.delete(&text(&write), true).await;
    assert!(matches!(root, Err(SystemError::Refused(_))), "{root:?}");
    assert!(write.exists());
    let leftovers: Vec<_> = std::fs::read_dir(&write).unwrap().collect();
    assert!(leftovers.is_empty(), "no temporary file is left behind");

    let off = SystemFilesystem::new(policy).enabled(false);
    assert_eq!(off.exists(&at("x")).await, Err(SystemError::Disabled));
    assert_eq!(off.write(&at("x"), "x", false).await, Err(SystemError::Disabled));

    let seen = seen.lock().unwrap().clone();
    let events: Vec<&str> = seen.iter().map(|r| r.event.as_str()).collect();
    assert_eq!(
        events,
        [
            "system.filesystem.changed",
            "system.filesystem.changed",
            "system.filesystem.changed",
            "system.filesystem.failed",
            "system.filesystem.changed",
            "system.filesystem.failed",
            "system.filesystem.changed",
            "system.filesystem.changed",
            "system.filesystem.failed",
            "system.filesystem.refused",
            "system.filesystem.refused",
            "system.filesystem.failed",
            "system.filesystem.changed",
            "system.filesystem.refused",
        ]
    );
    assert_eq!(seen[2].context["bytes"], secret.len());
    assert_eq!(seen[2].context["operation"], "write");
    assert_eq!(seen[6].context["operation"], "copy");
    assert_eq!(seen[7].context["operation"], "move");
    assert!(seen[7].context["source"].as_str().unwrap().ends_with("copy.json"));
    assert_eq!(seen[12].context["recursive"], true);
    let everything = serde_json::to_string(&seen).unwrap();
    assert!(!everything.contains(secret), "{everything}");
    let _ = std::fs::remove_dir_all(base);
}

#[cfg(not(unix))]
async fn links_are_followed_and_checked() {
    // Making a symbolic link on Windows needs a privilege a test cannot count on.
}

#[cfg(unix)]
async fn links_are_followed_and_checked() {
    use std::os::unix::fs::symlink;

    let (base, policy) = roots("links");
    let files = SystemFilesystem::new(policy.clone());
    let (write, outside) = (base.join("write"), base.join("outside"));
    std::fs::write(outside.join("secret.txt"), "keep").unwrap();
    symlink(&outside, write.join("escape")).unwrap();
    symlink(base.join("missing"), write.join("dangling")).unwrap();

    let through = format!("{}/escape/secret.txt", text(&write));
    assert!(matches!(
        files.write(&through, "x", true).await,
        Err(SystemError::Refused(_))
    ));
    assert!(matches!(files.inspect(&through).await, Err(SystemError::Refused(_))));
    let dangling = format!("{}/dangling/x", text(&write));
    assert!(matches!(
        files.write(&dangling, "x", false).await,
        Err(SystemError::Refused(_))
    ));

    // Deleting removes the link, never what it points at.
    std::fs::create_dir(write.join("tree")).unwrap();
    symlink(&outside, write.join("tree").join("escape")).unwrap();
    files.delete(&format!("{}/tree", text(&write)), true).await.unwrap();
    files.delete(&format!("{}/escape", text(&write)), false).await.unwrap();
    assert_eq!(std::fs::read_to_string(outside.join("secret.txt")).unwrap(), "keep");
    assert!(!write.join("escape").exists() && !write.join("tree").exists());
    let _ = std::fs::remove_dir_all(base);
}

async fn permission_changes_are_bounded_twice() {
    let (base, policy) = roots("permissions");
    let invalid = PermissionManager::new(policy.clone(), ["Root!"], Vec::<String>::new());
    assert!(matches!(invalid, Err(SystemError::Invalid(_))));

    let seen: Arc<Mutex<Vec<AuditRecord>>> = Arc::default();
    let accounts = base.join("etc");
    std::fs::create_dir(&accounts).unwrap();
    let permissions = PermissionManager::new(policy.clone(), ["me", "ghost"], ["staff"])
        .unwrap()
        .accounts_in(&accounts)
        .audit(audited(&seen));
    let file = base.join("write").join("file.txt");
    std::fs::write(&file, "x").unwrap();
    let path = text(&file);

    let refusals = [
        permissions.chmod(&path, 0o4755).await,
        permissions.chmod(&path, 0o777).await,
        permissions.chown(&path, "root").await,
        permissions.chgrp(&path, "wheel").await,
        permissions
            .chmod(&format!("{}/x", text(&base.join("read"))), 0o640)
            .await,
        permissions
            .chmod(&format!("{}/x", text(&base.join("outside"))), 0o640)
            .await,
    ];
    for refusal in refusals {
        assert!(
            matches!(refusal, Err(SystemError::Invalid(_) | SystemError::Refused(_))),
            "{refusal:?}"
        );
    }

    #[cfg(not(unix))]
    {
        let error = permissions.chmod(&path, 0o640).await.unwrap_err();
        assert!(matches!(error, SystemError::Unsupported(_)), "{error}");
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let metadata = std::fs::metadata(&file).unwrap();
        std::fs::write(
            accounts.join("passwd"),
            format!("me:x:{}:{}::/:/bin/sh\n", metadata.uid(), metadata.gid()),
        )
        .unwrap();
        std::fs::write(accounts.join("group"), format!("staff:x:{}:\n", metadata.gid())).unwrap();
        permissions.chmod(&path, 0o640).await.unwrap();
        assert_eq!(std::fs::metadata(&file).unwrap().mode() & 0o777, 0o640);
        // Giving a file to its own owner and group needs no privilege.
        permissions.chown(&path, "me").await.unwrap();
        permissions.chgrp(&path, "staff").await.unwrap();
        let ghost = permissions.chown(&path, "ghost").await;
        assert!(
            matches!(ghost, Err(SystemError::NotFound(_))),
            "listed, but not on this machine"
        );
    }

    let off = PermissionManager::new(policy, ["me"], Vec::<String>::new())
        .unwrap()
        .enabled(false);
    assert_eq!(off.chmod(&path, 0o640).await, Err(SystemError::Disabled));

    let seen = seen.lock().unwrap().clone();
    let refused = seen
        .iter()
        .take(6)
        .all(|r| r.event == "system.permission.refused" && r.outcome == Outcome::Refused);
    assert!(refused, "{seen:?}");
    assert_eq!(seen[0].context["mode"], "4755");
    assert_eq!(seen[2].context["user"], "root");
    let _ = std::fs::remove_dir_all(base);
}
