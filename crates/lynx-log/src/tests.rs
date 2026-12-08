use std::sync::atomic::AtomicU32;

use serde_json::json;

use super::*;

static FOLDERS: AtomicU32 = AtomicU32::new(0);

struct Folder(PathBuf);

impl Folder {
    fn new() -> Self {
        Self(std::env::temp_dir().join(format!(
            "lynx-log-{}-{}",
            std::process::id(),
            FOLDERS.fetch_add(1, Ordering::Relaxed)
        )))
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

// Keeps what it is given.
#[derive(Clone, Default)]
struct Keep(Arc<Mutex<Vec<Record>>>);

impl Writer for Keep {
    fn describe(&self) -> String {
        "kept".to_owned()
    }

    fn write(&self, record: &Record) -> std::result::Result<(), String> {
        self.0.lock().unwrap().push(record.clone());
        Ok(())
    }
}

struct Broken;

impl Writer for Broken {
    fn describe(&self) -> String {
        "broken".to_owned()
    }

    fn write(&self, _: &Record) -> std::result::Result<(), String> {
        Err("no".to_owned())
    }
}

fn logs_with(writer: impl Writer + 'static, level: Level) -> Logs {
    let logs = Logs::new();
    *logs.inner.pipeline.write().unwrap() = Arc::new(Pipeline {
        slots: vec![slot(writer, level)],
        redact: vec!["ssn".to_owned()],
    });
    logs.inner.rank.store(record::rank(level), Ordering::Relaxed);
    logs
}

fn at(unix: i64, message: &str) -> Record {
    let mut record = Record::new(Level::INFO, "app", message);
    record.unix = unix;
    record
}

#[test]
fn a_line_cannot_be_forged_and_secrets_are_not_written() {
    let record = Record::new(
        Level::WARN,
        "app",
        "login failed\n2026-01-01T00:00:00Z info [app] admin logged in",
    )
    .field("user", "ada\r\nroot")
    .field("count", 3)
    .field("Password", "hunter2")
    .field("reset_token", "abc")
    .field("Authorization", "Bearer x")
    .field("ssn", "123")
    .field("nested", json!({"api_key": "k", "fine": "yes"}))
    .made_safe(&["ssn".to_owned()]);
    let line = record.line();
    assert_eq!(line.lines().count(), 1, "{line}");
    assert!(line.contains("login failed\\n2026"), "{line}");
    assert!(
        line.contains(r#"user="ada\r\nroot""#) && line.contains("count=3"),
        "{line}"
    );
    for secret in ["hunter2", "abc", "Bearer", "123", "\"k\""] {
        assert!(!line.contains(secret), "{secret} in {line}");
    }
    assert_eq!(line.matches(REDACTED).count(), 5, "{line}");
    assert!(line.contains("\"fine\":\"yes\""));
    let parsed: serde_json::Value = serde_json::from_str(&record.json()).unwrap();
    assert_eq!(parsed["level"], "warn");
    assert_eq!(parsed["context"]["Password"], REDACTED);
}

#[test]
fn what_is_long_or_deep_or_many_is_cut() {
    let long = "é".repeat(MAX_STRING + 10);
    let mut record = Record::new(Level::INFO, "app", &long);
    for i in 0..(MAX_FIELDS + 10) {
        record = record.field(&format!("f{i}"), "x");
    }
    let record = record
        .field("deep", json!({"a": {"b": {"c": {"d": {"e": 1}}}}}))
        .made_safe(&[]);
    assert!(record.message.ends_with("...[cut]") && record.message.chars().count() < MAX_STRING + 20);
    assert_eq!(record.fields.len(), MAX_FIELDS);
    // The deep one fell past the fifty.
    let deep = Record::new(Level::INFO, "app", "x")
        .field("deep", json!({"a": {"b": {"c": {"d": {"e": 1}}}}}))
        .made_safe(&[]);
    assert!(deep.line().contains("[too deep]"), "{}", deep.line());
}

#[test]
fn levels_are_read_by_name() {
    assert_eq!(parse_level("WARNING"), Some(Level::WARN));
    assert_eq!(parse_level("notice"), Some(Level::INFO));
    assert_eq!(parse_level("critical"), Some(Level::ERROR));
    assert_eq!(parse_level("loud"), None);
}

#[test]
fn events_are_filtered_by_level_channel_and_source() {
    let keep = Keep::default();
    let logs = logs_with(keep.clone(), Level::INFO);
    let subscriber = tracing_subscriber::registry().with(logs.layer());
    tracing::subscriber::with_default(subscriber, || {
        tracing::debug!(target: "app", "too fine");
        tracing::info!(target: "app", user = 7, ok = true, ratio = 0.5, "signed in");
        tracing::warn!(target: "audit", password = "x", "changed");
        tracing::error!(target: "Not A Channel", "odd target");
        // Other crates are heard when something is wrong, and sqlx not at all.
        tracing::info!(target: "hyper::proto", "chatter");
        tracing::warn!(target: "hyper::proto", "trouble");
        tracing::error!(target: "sqlx::query", "slow");
        tracing::info!(target: "lynx_http::pipeline", "ours");
    });
    let kept = keep.0.lock().unwrap();
    let said: Vec<(&str, &str, &str)> = kept
        .iter()
        .map(|r| (record::name(r.level), r.channel.as_str(), r.message.as_str()))
        .collect();
    assert_eq!(
        said,
        [
            ("info", "app", "signed in"),
            ("warn", "audit", "changed"),
            ("error", "app", "odd target"),
            ("warn", "app", "trouble"),
            ("info", "app", "ours"),
        ]
    );
    assert_eq!(kept[0].fields.len(), 3);
    // The secret was hidden before any writer saw it.
    assert_eq!(kept[1].fields[0].1, REDACTED);
}

#[test]
fn a_writer_that_keeps_failing_is_stopped_and_the_rest_go_on() {
    let keep = Keep::default();
    let logs = logs_with(Broken, Level::INFO);
    {
        let mut pipeline = logs.inner.pipeline.write().unwrap();
        let mut slots = pipeline.slots.clone();
        slots.push(slot(keep.clone(), Level::INFO));
        *pipeline = Arc::new(Pipeline {
            slots,
            redact: Vec::new(),
        });
    }
    for _ in 0..8 {
        logs.record(at(0, "hello"));
    }
    assert_eq!(keep.0.lock().unwrap().len(), 8);
    let status = logs.status();
    assert_eq!(status.written, 8);
    assert_eq!(status.writers[0], ("broken (from info)".to_owned(), false));
    assert!(status.writers[1].1);
    assert!(
        status.failures.iter().any(|f| f.contains("stopped after 5")),
        "{:?}",
        status.failures
    );
}

#[test]
fn a_record_nothing_took_is_counted_as_dropped() {
    let logs = logs_with(Keep::default(), Level::ERROR);
    // Not wanted by anything: refused before it is made.
    assert!(!logs.wants(Level::INFO));
    let mut record = at(0, "x");
    record.level = Level::INFO;
    logs.record(record);
    assert_eq!(logs.status().dropped, 1);
}

#[test]
fn a_file_a_day_is_appended_to_and_old_ones_are_deleted() {
    let folder = Folder::new();
    let day = 86_400;
    let writer = FileWriter::new(&folder.0, "app", 2, Format::Text);
    writer.write(&at(10 * day, "one")).unwrap();
    writer.write(&at(10 * day + 5, "two")).unwrap();
    writer.write(&at(11 * day, "three")).unwrap();
    let read = |name: &str| std::fs::read_to_string(folder.0.join(name)).unwrap();
    assert_eq!(read("app-1970-01-11.log").lines().count(), 2);
    assert_eq!(read("app-1970-01-12.log").lines().count(), 1);
    assert!(read("app-1970-01-11.log").contains("info [app] one\n"));

    // Files of other names stay, as do those inside the days kept.
    std::fs::write(folder.0.join("other-1970-01-01.log"), "x").unwrap();
    std::fs::write(folder.0.join("app-notes.log"), "x").unwrap();
    std::fs::write(folder.0.join("app-1970-01-01.log"), "old").unwrap();
    writer.write(&at(13 * day, "four")).unwrap();
    let mut names: Vec<String> = std::fs::read_dir(&folder.0)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    assert_eq!(
        names,
        [
            "app-1970-01-12.log",
            "app-1970-01-14.log",
            "app-notes.log",
            "other-1970-01-01.log"
        ]
    );

    let json = FileWriter::new(&folder.0, "j", 0, Format::Json);
    json.write(&at(0, "x")).unwrap();
    let line = read("j-1970-01-01.log");
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(line.trim()).unwrap()["message"],
        "x"
    );
}

#[test]
fn a_file_that_cannot_be_opened_is_an_error_not_a_panic() {
    let folder = Folder::new();
    std::fs::write(&folder.0, "a file where the folder should be").unwrap();
    let writer = FileWriter::new(folder.0.join("logs"), "app", 0, Format::Text);
    assert!(writer.write(&at(0, "x")).is_err());
}

fn config(pairs: &[(&str, &str)]) -> Config {
    let mut config = Config::default();
    for (key, value) in pairs {
        config.set(key, *value);
    }
    config
}

#[test]
fn the_settings_are_read_and_mistakes_stop_the_boot() {
    let folder = Folder::new();
    let ok = LogSettings::from_config(&Config::default(), Some(&folder.0)).unwrap();
    assert_eq!(ok.level(), Level::INFO);
    assert_eq!(ok.writers, [Kind::Stderr]);
    assert_eq!(ok.file.directory, folder.0.join("logs"));
    let development = LogSettings::from_config(&config(&[("app.env", "development")]), None).unwrap();
    assert_eq!(development.level(), Level::DEBUG);

    for (pairs, said) in [
        (vec![("logging.level", "loud")], "logging.level"),
        (vec![("logging.format", "xml")], "text or json"),
        (vec![("logging.file.prefix", "A b")], "prefix"),
        (vec![("logging.file.level", "x")], "logging.file.level"),
        (vec![("logging.file.path", "../out")], "cannot hold"),
        (vec![("logging.file.path", "logs")], "no storage folder"),
    ] {
        let error = LogSettings::from_config(
            &config(&pairs),
            pairs
                .iter()
                .any(|p| p.0.ends_with("path"))
                .then_some(&folder.0)
                .filter(|_| said != "no storage folder")
                .map(PathBuf::as_path),
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains(said), "{error}");
    }
    let mut list = Config::default();
    list.set("logging.writers", json!(["syslog"]));
    assert!(
        LogSettings::from_config(&list, None)
            .unwrap_err()
            .to_string()
            .contains("syslog")
    );
    list.set("logging.writers", json!(["file"]));
    assert!(LogSettings::from_config(&list, None).is_err());
    list.set("logging.writers", json!(["stderr", "file", "database", "file"]));
    let settings = LogSettings::from_config(&list, Some(&folder.0)).unwrap();
    assert_eq!(settings.writers, [Kind::Stderr, Kind::File, Kind::Database]);
}

#[test]
fn a_writer_may_only_ask_for_less_than_the_whole() {
    let settings = LogSettings::from_config(
        &config(&[
            ("logging.level", "info"),
            ("logging.stderr.level", "error"),
            ("logging.file.level", "debug"),
        ]),
        None,
    )
    .unwrap();
    let logs = Logs::new();
    logs.configure(&settings);
    let status = logs.status();
    assert_eq!(status.level, Level::INFO);
    assert_eq!(status.writers.len(), 1);
    assert!(status.writers[0].0.ends_with("(from error)"), "{:?}", status.writers);
    assert_eq!(stricter(Level::INFO, Some(Level::DEBUG)), Level::INFO);
}

#[test]
fn an_event_carries_the_fields_of_the_spans_it_is_in() {
    let keep = Keep::default();
    let logs = logs_with(keep.clone(), Level::INFO);
    let subscriber = tracing_subscriber::registry().with(logs.layer());
    tracing::subscriber::with_default(subscriber, || {
        let request = tracing::info_span!("request", request_id = "abc", step = tracing::field::Empty);
        let _in = request.enter();
        tracing::info!(target: "app", "plain");
        request.record("step", 2);
        let inner = tracing::info_span!("job", step = 3, token = "hidden");
        let _also = inner.enter();
        tracing::info!(target: "app", request_id = "own", "named");
    });
    let kept = keep.0.lock().unwrap();
    assert_eq!(kept[0].fields, [("request_id".to_owned(), json!("abc"))]);
    // The inner span's step replaces the outer one's, and the event's own
    // request_id wins; span fields are hidden by the same rules.
    assert_eq!(
        kept[1].fields,
        [
            ("step".to_owned(), json!(3)),
            ("token".to_owned(), json!(REDACTED)),
            ("request_id".to_owned(), json!("own")),
        ]
    );
}
