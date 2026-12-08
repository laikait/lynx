//! Logs written to the database through a booted application.

use lynx::{Config, Connections, Engine, Logs, Migrator, Query};
use tracing_subscriber_probe::with_logs;

// The layer, installed for the length of one closure.
mod tracing_subscriber_probe {
    use lynx::Logs;

    pub async fn with_logs<F: std::future::Future<Output = ()>>(logs: &Logs, work: F) {
        use tracing::instrument::WithSubscriber as _;
        use tracing_subscriber::layer::SubscriberExt as _;
        let subscriber = tracing_subscriber::registry().with(logs.layer());
        work.with_subscriber(subscriber).await;
    }
}

fn settings(extra: &[(&str, &str)]) -> Config {
    let mut config = Config::default();
    config.set("database.connections.default.url", "sqlite::memory:");
    config.set("logging.writers", vec!["database"]);
    config.set("logging.level", "info");
    for (key, value) in extra {
        config.set(key, *value);
    }
    config
}

#[tokio::test]
async fn records_reach_the_logs_table_in_the_background_and_secrets_do_not() {
    let config = settings(&[]);
    let booted = Engine::new(config.clone(), "no-such-directory").boot().unwrap();
    let connections = booted.services.get::<Connections>().unwrap();
    let database = connections.get(None).unwrap();
    Migrator::new(database.clone(), &booted.migrations)
        .migrate()
        .await
        .unwrap();

    let logs = Logs::new();
    logs.configure(&lynx::LogSettings::from_config(&config, None).unwrap());
    logs.attach_database(connections.clone()).unwrap();
    with_logs(&logs, async {
        tracing::debug!(target: "app", "too fine for this level");
        tracing::warn!(target: "audit", user = 7, password = "hunter2", "role changed\nforged line");
        tracing::info!(target: "app", "second");
    })
    .await;
    logs.flush().await;

    let mut db = connections.get(None).unwrap();
    let rows = Query::table("logs")
        .select(&["level_name", "channel", "message", "context"])
        .order_by("id")
        .get(&mut db)
        .await
        .unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].text("level_name").unwrap(), "warn");
    assert_eq!(rows[0].text("channel").unwrap(), "audit");
    assert_eq!(rows[0].text("message").unwrap(), "role changed\nforged line");
    let context = rows[0].text("context").unwrap();
    assert!(
        context.contains(r#""user":7"#) && !context.contains("hunter2"),
        "{context}"
    );
    assert_eq!(rows[1].text("message").unwrap(), "second");
    let status = logs.status();
    assert_eq!((status.written, status.dropped), (2, 0));
    assert!(status.failures.is_empty(), "{:?}", status.failures);
    logs.shutdown().await;
}

#[tokio::test]
async fn without_the_table_the_writer_gives_up_and_says_so() {
    let config = settings(&[]);
    let booted = Engine::new(config.clone(), "no-such-directory").boot().unwrap();
    let connections = booted.services.get::<Connections>().unwrap();
    let logs = Logs::new();
    logs.configure(&lynx::LogSettings::from_config(&config, None).unwrap());
    logs.attach_database(connections).unwrap();
    with_logs(&logs, async {
        for i in 0..8 {
            tracing::warn!(target: "app", i, "no table to write to");
            logs.flush().await;
        }
    })
    .await;
    let status = logs.status();
    assert!(status.writers.iter().any(|(_, working)| !working), "{status:?}");
    assert!(
        status.failures.iter().any(|f| f.contains("stopped")),
        "{:?}",
        status.failures
    );
    assert!(status.dropped >= 5);
}

#[tokio::test]
async fn a_slow_statement_is_logged_with_its_sql_and_without_its_values() {
    let mut config = settings(&[]);
    config.set("database.slow_query_ms", 5);
    let booted = Engine::new(config.clone(), "no-such-directory").boot().unwrap();
    let connections = booted.services.get::<Connections>().unwrap();
    let mut database = connections.get(None).unwrap();
    Migrator::new(database.clone(), &booted.migrations)
        .migrate()
        .await
        .unwrap();

    let logs = Logs::new();
    logs.configure(&lynx::LogSettings::from_config(&config, None).unwrap());
    logs.attach_database(connections.clone()).unwrap();
    let slow =
        "WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c WHERE x < ?) SELECT count(*) AS n FROM c";
    with_logs(&logs, async {
        use lynx::Executor as _;
        let rows = database.fetch(slow, vec![2_000_123.into()]).await.unwrap();
        assert_eq!(rows[0].int("n").unwrap(), 2_000_123);
        // In a transaction too.
        let mut tx = database.begin().await.unwrap();
        tx.fetch(slow, vec![2_000_123.into()]).await.unwrap();
        tx.rollback().await.unwrap();
        tracing::info!(target: "app", "after");
    })
    .await;
    logs.flush().await;

    let rows = Query::table("logs")
        .select(&["level_name", "channel", "message", "context"])
        .order_by("id")
        .get(&mut connections.get(None).unwrap())
        .await
        .unwrap();
    let slow_lines: Vec<_> = rows
        .iter()
        .filter(|row| row.text("message").unwrap() == "slow query")
        .collect();
    assert_eq!(slow_lines.len(), 2, "{rows:?}");
    for row in slow_lines {
        assert_eq!(row.text("level_name").unwrap(), "warn");
        assert_eq!(row.text("channel").unwrap(), "database");
        let context: serde_json::Value = serde_json::from_str(row.text("context").unwrap()).unwrap();
        assert_eq!(context["sql"], slow);
        assert_eq!(context["connection"], "default");
        assert!(context["ms"].as_u64().unwrap() >= 5, "{context}");
        assert!(
            !row.text("context").unwrap().contains("2000123"),
            "the bound value is never logged"
        );
    }
    // The log's own inserts are not timed.
    assert!(
        rows.iter()
            .all(|row| !row.text("context").unwrap_or("").contains("INSERT INTO"))
    );
    logs.shutdown().await;
}
