use std::sync::Arc;

use lynx_core::{HookKey, Hooks, RequestContext};
use serde::Serialize;

/// Every system change and refusal, as it happens. A listener that fails is
/// logged and does not undo the operation, which has already happened.
pub const SYSTEM_AUDIT: HookKey<AuditRecord> = HookKey::new("system.audit");

/// How an audited operation went.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Outcome {
    Started,
    Succeeded,
    Failed,
    Refused,
}

impl Outcome {
    pub fn name(self) -> &'static str {
        match self {
            Self::Started => "started",
            Self::Succeeded => "succeeded",
            Self::Failed => "failed",
            Self::Refused => "refused",
        }
    }
}

/// One audited event: `system.command.completed`, `system.cron.created`, ...
///
/// **Never a value.** A command is described by its program's name, how many
/// arguments it had and which variables it set; its arguments, environment,
/// input and output are not recorded, because any of them can be a secret.
#[derive(Debug, Clone, Serialize)]
pub struct AuditRecord {
    pub event: String,
    pub outcome: Outcome,
    pub target: Option<String>,
    pub context: serde_json::Map<String, serde_json::Value>,
}

/// Where audit records go: the `system.audit` hook, and the `audit` log
/// channel (info when done, error when it failed, warning when refused).
#[derive(Clone, Default)]
pub struct Audit {
    hooks: Option<Arc<Hooks>>,
    log: bool,
}

impl Audit {
    /// `log` writes each record to the `audit` channel as well.
    pub fn new(hooks: Option<Arc<Hooks>>, log: bool) -> Self {
        Self { hooks, log }
    }

    /// Records nowhere: for code that builds a manager by hand, such as a test.
    pub fn none() -> Self {
        Self::default()
    }

    pub(crate) async fn record(
        &self,
        event: &str,
        outcome: Outcome,
        target: Option<&str>,
        context: serde_json::Map<String, serde_json::Value>,
    ) {
        let record = AuditRecord {
            event: event.to_owned(),
            outcome,
            target: target.map(str::to_owned),
            context,
        };
        self.log(&record);
        if let Some(hooks) = self.hooks.as_ref().filter(|h| h.has(SYSTEM_AUDIT))
            && let Err(error) = hooks.fire(SYSTEM_AUDIT, &RequestContext::new(), &record).await
        {
            tracing::warn!(target: "audit", event = %record.event, "a system.audit listener failed: {error}");
        }
    }

    /// For where nothing can be awaited, such as a dropped process: the log
    /// line is written now, and the hook fired on the runtime when there is one.
    pub(crate) fn record_detached(
        &self,
        event: &str,
        outcome: Outcome,
        target: Option<&str>,
        context: serde_json::Map<String, serde_json::Value>,
    ) {
        let audit = self.clone();
        let (event, target) = (event.to_owned(), target.map(str::to_owned));
        match tokio::runtime::Handle::try_current() {
            Ok(runtime) => {
                runtime.spawn(async move { audit.record(&event, outcome, target.as_deref(), context).await });
            }
            Err(_) => audit.log(&AuditRecord {
                event,
                outcome,
                target,
                context,
            }),
        }
    }

    fn log(&self, record: &AuditRecord) {
        if !self.log {
            return;
        }
        let context = serde_json::Value::Object(record.context.clone()).to_string();
        let target = record.target.as_deref().unwrap_or("");
        match record.outcome {
            Outcome::Started | Outcome::Succeeded => {
                tracing::info!(target: "audit", event = %record.event, outcome = record.outcome.name(), subject = target, context = %context);
            }
            Outcome::Failed => {
                tracing::error!(target: "audit", event = %record.event, outcome = record.outcome.name(), subject = target, context = %context);
            }
            Outcome::Refused => {
                tracing::warn!(target: "audit", event = %record.event, outcome = record.outcome.name(), subject = target, context = %context);
            }
        }
    }
}

/// A JSON object, from pairs.
pub(crate) fn context<const N: usize>(
    pairs: [(&str, serde_json::Value); N],
) -> serde_json::Map<String, serde_json::Value> {
    pairs.into_iter().map(|(k, v)| (k.to_owned(), v)).collect()
}
