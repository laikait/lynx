//! Scheduled tasks through a booted application. That two runners do not both
//! run one is checked on every database in `databases.rs`.

use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use lynx::{
    Booted, CommandRunner, Config, Connections, Engine, Error, Job, Migrator, ModuleContext, RequestContext,
    SCHEDULE_FAILED, SCHEDULE_FINISHED, SCHEDULE_STARTED, ScheduleOutcome, ScheduleRun, Scheduler,
};
use serde::{Deserialize, Serialize};
use tokio::sync::Semaphore;

use ScheduleOutcome::{Failed, Queued, Ran, Skipped};

// What tasks and listeners did, and a door a slow task waits at.
struct Seen {
    done: Mutex<Vec<String>>,
    door: Semaphore,
}

impl Seen {
    fn add(&self, what: impl Into<String>) {
        self.done.lock().unwrap().push(what.into());
    }

    fn take(&self) -> Vec<String> {
        std::mem::take(&mut *self.done.lock().unwrap())
    }
}

#[derive(Serialize, Deserialize)]
struct Tidy(u32);

impl Job for Tidy {
    const NAME: &'static str = "probe.tidy";
}

fn probe(m: &mut ModuleContext) {
    m.services(|s| {
        s.singleton(|_| {
            Ok(Seen {
                done: Mutex::default(),
                door: Semaphore::new(0),
            })
        })
    });
    m.job(|job: Tidy, seen: Arc<Seen>| async move {
        seen.add(format!("tidy {}", job.0));
        Ok(())
    });
    m.schedules(|s| {
        s.call("probe.midnight", |_: RequestContext, seen: Arc<Seen>| async move {
            seen.add("midnight");
            Ok(())
        });
        s.job(Tidy(7)).every_minutes(15);
        s.command("report:send", &["--to", "ops"])
            .hourly()
            .describe("Hourly report");
        s.call("probe.dhaka", |_: RequestContext, seen: Arc<Seen>| async move {
            seen.add("dhaka");
            Ok(())
        })
        .daily_at("06:00")
        .timezone("Asia/Dhaka");
    });
}

fn troubled(m: &mut ModuleContext) {
    m.schedules(|s| {
        s.call("trouble.error", |_: RequestContext| async {
            Err(Error::internal("it did not work"))
        });
        s.call("trouble.panic", |_: RequestContext| async {
            if true {
                panic!("meant to");
            }
            Ok(())
        });
        s.command("broken", &[]);
        s.call("trouble.fine", |_: RequestContext, seen: Arc<Seen>| async move {
            seen.add("fine");
            Ok(())
        });
    });
    m.hooks(|h| {
        h.on(SCHEDULE_FAILED, 10, |_, run| {
            assert_eq!(run.outcome, Some(Failed));
            Err(Error::internal("a listener of its own"))
        })
    });
}

fn slow(m: &mut ModuleContext) {
    m.schedules(|s| {
        s.call("slow.alone", |_: RequestContext, seen: Arc<Seen>| async move {
            seen.add("alone");
            seen.door.acquire().await.map_err(Error::internal)?.forget();
            Ok(())
        });
        s.call("slow.together", |_: RequestContext, seen: Arc<Seen>| async move {
            seen.add("together");
            seen.door.acquire().await.map_err(Error::internal)?.forget();
            Ok(())
        })
        .allow_overlapping();
    });
}

async fn boot(extra: fn(&mut ModuleContext), settings: &[(&str, &str)]) -> Booted {
    boot_in(extra, settings, None).await
}

async fn boot_in(
    extra: fn(&mut ModuleContext),
    settings: &[(&str, &str)],
    storage: Option<&std::path::Path>,
) -> Booted {
    let mut config = Config::default();
    config.set("database.connections.default.url", "sqlite::memory:");
    for (key, value) in settings {
        config.set(key, *value);
    }
    let mut engine = Engine::new(config, "no-such-directory");
    if let Some(folder) = storage {
        engine = engine.storage(folder);
    }
    let booted = engine.module("Probe", probe).module("Extra", extra).boot().unwrap();
    let database = booted.services.get::<Connections>().unwrap().get(None).unwrap();
    Migrator::new(database, &booted.migrations).migrate().await.unwrap();
    booted
}

fn nothing(_: &mut ModuleContext) {}

fn scheduler(booted: &Booted) -> Arc<Scheduler> {
    booted.services.get::<Scheduler>().unwrap()
}

fn seen(booted: &Booted) -> Arc<Seen> {
    booted.services.get::<Seen>().unwrap()
}

// Stands in for the console: "broken" exits 1, and each says what it was.
fn commands(booted: &Booted) -> CommandRunner {
    let seen = seen(booted);
    Arc::new(move |line: Vec<String>| {
        seen.add(line.join(" "));
        let code = i32::from(line[0] == "broken");
        let output = format!(
            "this was {}
",
            line[0]
        );
        Box::pin(async move { lynx::CommandRan { code, output } })
    })
}

// 2026-12-07 00:00 UTC, a Monday.
fn monday() -> SystemTime {
    UNIX_EPOCH + Duration::from_secs(1_796_601_600)
}

fn minutes(count: u64) -> Duration {
    Duration::from_secs(count * 60)
}

fn outcomes(runs: &[ScheduleRun]) -> Vec<(&str, ScheduleOutcome)> {
    runs.iter().map(|r| (r.id.as_str(), r.outcome.unwrap())).collect()
}

#[tokio::test]
async fn what_is_due_runs_once_for_its_minute() {
    let booted = boot(nothing, &[]).await;
    let (scheduler, commands) = (scheduler(&booted), commands(&booted));

    // 00:00 UTC is 06:00 in Dhaka.
    let ran = scheduler.run(monday(), &commands).await.unwrap();
    assert_eq!(
        outcomes(&ran),
        [
            ("probe.midnight", Ran),
            ("probe.tidy", Ran),
            ("report:send", Ran),
            ("probe.dhaka", Ran),
        ]
    );
    assert_eq!(
        seen(&booted).take(),
        ["midnight", "tidy 7", "report:send --to ops", "dhaka"]
    );

    // A second runner in the same minute.
    let again = scheduler
        .run(monday() + Duration::from_secs(40), &commands)
        .await
        .unwrap();
    assert!(again.iter().all(|run| run.outcome == Some(Skipped)), "{again:?}");
    assert!(seen(&booted).take().is_empty());

    assert_eq!(scheduler.due(monday() + minutes(15)).unwrap(), ["probe.tidy"]);
    let later = scheduler.run(monday() + minutes(15), &commands).await.unwrap();
    assert_eq!(outcomes(&later), [("probe.tidy", Ran)]);
    assert!(
        scheduler
            .run(monday() + minutes(1), &commands)
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn a_scheduled_job_is_queued_where_there_is_a_queue() {
    let booted = boot(nothing, &[("queue.store", "database")]).await;
    let (scheduler, commands) = (scheduler(&booted), commands(&booted));

    let ran = scheduler.run_one("probe.tidy", monday(), false, &commands).await;

    assert_eq!(ran.unwrap().unwrap().outcome, Some(Queued));
    assert!(seen(&booted).take().is_empty());
}

#[tokio::test]
async fn one_task_can_be_run_and_forced() {
    let booted = boot(nothing, &[]).await;
    let (scheduler, commands) = (scheduler(&booted), commands(&booted));
    let at = monday() + minutes(1);
    let run = |force| scheduler.run_one("probe.midnight", at, force, &commands);

    assert!(run(false).await.unwrap().is_none());
    // Forcing asks no clock, so it may be done twice in a minute.
    assert_eq!(run(true).await.unwrap().unwrap().outcome, Some(Ran));
    assert_eq!(run(true).await.unwrap().unwrap().outcome, Some(Ran));
    assert_eq!(seen(&booted).take(), ["midnight", "midnight"]);
    assert!(scheduler.run_one("no.such", at, true, &commands).await.is_err());
}

#[tokio::test]
async fn a_task_that_fails_or_panics_does_not_stop_the_others() {
    let booted = boot(troubled, &[]).await;
    let (scheduler, commands) = (scheduler(&booted), commands(&booted));

    for round in [monday(), monday() + minutes(24 * 60)] {
        let ran = scheduler.run(round, &commands).await.unwrap();
        let troubled: Vec<_> = ran.iter().filter(|r| r.module == "Extra").collect();
        let told: Vec<_> = troubled
            .iter()
            .map(|r| (r.id.as_str(), r.outcome.unwrap(), r.message.as_str()))
            .collect();
        // The second day shows that none of them was left locked.
        assert_eq!(
            told,
            [
                ("trouble.error", Failed, "it did not work"),
                ("trouble.panic", Failed, "it panicked"),
                ("broken", Failed, "broken exited 1"),
                ("trouble.fine", Ran, ""),
            ]
        );
    }
    assert!(scheduler.running().await.unwrap().is_empty());
}

#[tokio::test]
async fn hooks_hear_of_each_task() {
    fn listener(m: &mut ModuleContext) {
        m.hooks(|h| {
            h.on_async(SCHEDULE_STARTED, 10, |_, run| async move {
                assert_eq!(run.outcome, None);
                Ok(())
            })?;
            h.on(SCHEDULE_FINISHED, 10, |_, run| {
                assert!(run.outcome.is_some());
                Err(Error::internal("a listener of its own"))
            })
        });
    }
    let booted = boot(listener, &[]).await;
    let commands = commands(&booted);

    let ran = scheduler(&booted).run(monday(), &commands).await.unwrap();

    assert!(ran.iter().all(|run| run.outcome == Some(Ran)), "{ran:?}");
}

async fn started(booted: &Booted, what: &str) {
    for _ in 0..500 {
        if seen(booted).done.lock().unwrap().iter().any(|d| d == what) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("{what} did not start");
}

#[tokio::test]
async fn a_task_that_is_still_running_is_not_started_again() {
    let booted = boot(slow, &[]).await;
    let (scheduler, commands) = (scheduler(&booted), commands(&booted));
    let force = |id: &'static str| {
        let (scheduler, commands) = (scheduler.clone(), commands.clone());
        tokio::spawn(async move {
            let run = scheduler.run_one(id, monday(), true, &commands).await;
            run.unwrap().unwrap()
        })
    };

    let first = force("slow.alone");
    started(&booted, "alone").await;
    assert_eq!(scheduler.running().await.unwrap(), ["slow.alone"]);
    let second = force("slow.alone").await.unwrap();
    assert_eq!(second.outcome, Some(Skipped));
    assert!(second.message.contains("still running"), "{}", second.message);
    // The next day's run is held back by it too.
    let next = scheduler
        .run_one("slow.alone", monday() + minutes(24 * 60), false, &commands)
        .await
        .unwrap();
    assert_eq!(next.unwrap().outcome, Some(Skipped));

    // Unlocked by hand, another may start; the first then finds the lock is no
    // longer its own and leaves it.
    assert!(scheduler.unlock("slow.alone").await.unwrap());
    assert!(!scheduler.unlock("slow.alone").await.unwrap());
    seen(&booted).take();
    let third = force("slow.alone");
    started(&booted, "alone").await;
    // The door lets in who came first.
    seen(&booted).door.add_permits(1);
    assert_eq!(first.await.unwrap().outcome, Some(Ran));
    assert_eq!(scheduler.running().await.unwrap(), ["slow.alone"]);
    seen(&booted).door.add_permits(1);
    assert_eq!(third.await.unwrap().outcome, Some(Ran));
    assert!(scheduler.running().await.unwrap().is_empty());

    seen(&booted).take();
    let (one, two) = (force("slow.together"), force("slow.together"));
    for _ in 0..500 {
        if seen(&booted).done.lock().unwrap().len() == 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(seen(&booted).take(), ["together", "together"]);
    seen(&booted).door.add_permits(2);
    assert_eq!(one.await.unwrap().outcome, Some(Ran));
    assert_eq!(two.await.unwrap().outcome, Some(Ran));
}

#[tokio::test]
async fn tasks_are_listed_with_their_next_time() {
    let booted = boot(nothing, &[]).await;
    let scheduler = scheduler(&booted);

    let listed: Vec<_> = scheduler
        .tasks()
        .into_iter()
        .map(|t| (t.id, t.expression, t.timezone, t.runs))
        .collect();
    let row = |a: &str, b: &str, c: &str, d: &str| (a.to_owned(), b.to_owned(), c.to_owned(), d.to_owned());
    assert_eq!(
        listed,
        [
            row("probe.midnight", "0 0 * * *", "UTC", "a function"),
            row("probe.tidy", "*/15 * * * *", "UTC", "job probe.tidy"),
            row("report:send", "0 * * * *", "UTC", "report:send --to ops"),
            row("probe.dhaka", "0 6 * * *", "Asia/Dhaka", "a function"),
        ]
    );
    let next = |id| scheduler.next_run(id, monday()).unwrap().unwrap();
    assert_eq!(next("probe.tidy"), "2026-12-07 00:15");
    assert_eq!(next("probe.dhaka"), "2026-12-08 06:00");
}

#[tokio::test]
async fn the_configured_time_zone_is_the_clock() {
    let booted = boot(nothing, &[("scheduler.timezone", "Asia/Dhaka")]).await;

    // Midnight in Dhaka is 18:00 UTC.
    let due = scheduler(&booted).due(monday() - minutes(6 * 60)).unwrap();

    assert_eq!(due, ["probe.midnight", "probe.tidy", "report:send"]);
}

#[test]
fn a_wrong_declaration_stops_the_boot() {
    #[derive(Serialize, Deserialize)]
    struct Undeclared;
    impl Job for Undeclared {
        const NAME: &'static str = "probe.undeclared";
    }
    fn expression(m: &mut ModuleContext) {
        m.schedules(|s| {
            s.command("a", &[]).cron("* * *");
        });
    }
    fn time(m: &mut ModuleContext) {
        m.schedules(|s| {
            s.command("a", &[]).daily_at("midnight");
        });
    }
    fn hour(m: &mut ModuleContext) {
        m.schedules(|s| {
            s.command("a", &[]).daily_at("24:00");
        });
    }
    fn uneven(m: &mut ModuleContext) {
        m.schedules(|s| {
            s.command("a", &[]).every_minutes(7);
        });
    }
    fn zone(m: &mut ModuleContext) {
        m.schedules(|s| {
            s.command("a", &[]).timezone("Mars/Olympus");
        });
    }
    fn twice(m: &mut ModuleContext) {
        m.schedules(|s| {
            s.command("a", &[]);
            s.command("a", &["--more"]).hourly();
        });
    }
    fn named(m: &mut ModuleContext) {
        m.schedules(|s| {
            s.command("a", &[]).id("Not An Id");
        });
    }
    fn itself(m: &mut ModuleContext) {
        m.schedules(|s| {
            s.command("schedule:run", &[]);
        });
    }
    fn undeclared(m: &mut ModuleContext) {
        m.schedules(|s| {
            s.job(Undeclared);
        });
    }
    let boot = |declare: fn(&mut ModuleContext), config: Config| {
        Engine::new(config, "no-such-directory").module("Wrong", declare).boot()
    };

    let wrong = [expression, time, hour, uneven, zone, twice, named, itself, undeclared];
    for (number, declare) in wrong.into_iter().enumerate() {
        let problem = boot(declare, Config::default()).err();
        let problem = problem.unwrap_or_else(|| panic!("number {number} booted")).to_string();
        assert!(problem.contains("Wrong"), "{problem}");
    }
    let mut config = Config::default();
    config.set("scheduler.timezone", "Mars/Olympus");
    assert!(boot(nothing, config).is_err());
}

fn conditional(m: &mut ModuleContext) {
    m.schedules(|s| {
        s.call("when.yes", |_: RequestContext, seen: Arc<Seen>| async move {
            seen.add("yes");
            Ok(())
        })
        .when(|_: RequestContext, seen: Arc<Seen>| async move {
            seen.add("asked");
            Ok(true)
        });
        s.call("when.no", |_: RequestContext, seen: Arc<Seen>| async move {
            seen.add("no");
            Ok(())
        })
        .when(|_: RequestContext| async { Ok(false) });
        s.call("when.broken", |_: RequestContext| async { Ok(()) })
            .when(|_: RequestContext| async { Err(Error::internal("no primary")) });
    });
}

#[tokio::test]
async fn a_condition_decides_whether_a_task_runs() {
    let booted = boot(conditional, &[]).await;
    let (scheduler, commands) = (scheduler(&booted), commands(&booted));
    let run = async |id| scheduler.run_one(id, monday(), true, &commands).await.unwrap().unwrap();

    let yes = run("when.yes").await;
    let no = run("when.no").await;
    let broken = run("when.broken").await;

    assert_eq!(yes.outcome, Some(Ran));
    assert_eq!(no.outcome, Some(Skipped));
    assert!(no.message.contains("condition"), "{}", no.message);
    assert_eq!(broken.outcome, Some(Failed));
    assert!(broken.message.contains("no primary"), "{}", broken.message);
    assert_eq!(seen(&booted).take(), ["asked", "yes"]);
    let conditional: Vec<String> = scheduler
        .tasks()
        .into_iter()
        .filter(|t| t.conditional)
        .map(|t| t.id)
        .collect();
    assert_eq!(conditional, ["when.yes", "when.no", "when.broken"]);
}

#[tokio::test]
async fn what_a_command_printed_is_kept_with_its_run() {
    let booted = boot(troubled, &[]).await;
    let (scheduler, commands) = (scheduler(&booted), commands(&booted));

    let report = scheduler
        .run_one("report:send", monday(), true, &commands)
        .await
        .unwrap()
        .unwrap();
    let broken = scheduler
        .run_one("broken", monday(), true, &commands)
        .await
        .unwrap()
        .unwrap();
    let call = scheduler
        .run_one("trouble.fine", monday(), true, &commands)
        .await
        .unwrap()
        .unwrap();

    assert_eq!(
        (report.outcome, report.output.as_str()),
        (Some(Ran), "this was report:send\n")
    );
    assert_eq!(
        (broken.outcome, broken.output.as_str()),
        (Some(Failed), "this was broken\n")
    );
    assert_eq!(broken.message, "broken exited 1");
    assert!(call.output.is_empty());
}

#[tokio::test]
async fn locks_in_a_file_are_shared_by_every_runner_of_the_machine() {
    let folder = std::path::PathBuf::from(format!("E:/ClaudeTemp/lynx/tmp/schedule-file-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&folder);
    let settings = [("scheduler.store", "file")];
    // Two processes, each with its own database in memory and nothing shared but the file.
    let (early, late) = (
        boot_in(nothing, &settings, Some(&folder)).await,
        boot_in(nothing, &settings, Some(&folder)).await,
    );
    // A minute is taken by one runner only.
    let ran = scheduler(&early).run(monday(), &commands(&early)).await.unwrap();
    assert!(ran.iter().any(|run| run.outcome == Some(Ran)), "{ran:?}");
    let again = scheduler(&late)
        .run(monday() + Duration::from_secs(40), &commands(&late))
        .await
        .unwrap();
    assert!(again.iter().all(|run| run.outcome == Some(Skipped)), "{again:?}");

    let first = boot_in(slow, &settings, Some(&folder)).await;
    let second = boot_in(slow, &settings, Some(&folder)).await;
    let (one, two) = (scheduler(&first), scheduler(&second));
    let (commands_one, commands_two) = (commands(&first), commands(&second));

    // A task one is running is locked for the other.
    seen(&first).take();
    let running = {
        let (one, commands) = (one.clone(), commands_one.clone());
        tokio::spawn(async move {
            one.run_one("slow.alone", monday(), true, &commands)
                .await
                .unwrap()
                .unwrap()
        })
    };
    started(&first, "alone").await;
    assert_eq!(two.running().await.unwrap(), ["slow.alone"]);
    let refused = two
        .run_one("slow.alone", monday(), true, &commands_two)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(refused.outcome, Some(Skipped));
    assert!(refused.message.contains("still running"), "{}", refused.message);

    // Taken away by hand, it is free; the first, ending, finds the lock is not its own.
    assert!(two.unlock("slow.alone").await.unwrap());
    assert!(!two.unlock("slow.alone").await.unwrap());
    assert!(one.running().await.unwrap().is_empty());
    seen(&first).door.add_permits(1);
    assert_eq!(running.await.unwrap().outcome, Some(Ran));
    assert!(folder.join("scheduler/locks.json").is_file());
    assert!(!folder.join("scheduler/locks.lock").exists());

    let _ = std::fs::remove_dir_all(&folder);
}

#[test]
fn a_lock_file_needs_a_place_below_the_storage_folder_and_a_known_store() {
    let mut config = Config::default();
    config.set("scheduler.store", "file");
    let error = Engine::new(config, "no-such-directory").boot().err().unwrap();
    assert!(error.to_string().contains("storage folder"), "{error}");

    let mut config = Config::default();
    config.set("scheduler.store", "redis");
    assert!(Engine::new(config, "no-such-directory").boot().is_err());
}
