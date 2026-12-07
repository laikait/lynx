//! Small tools that keep a multi-step change honest: an audit trail that commits
//! or rolls back with the change it describes, a webhook inbox that hands each
//! delivery to the queue exactly once, and CSV imports that run in the background,
//! reject bad rows into a report and carry on after a retry. As in LPHP.
//!
//! Optimistic locking is `Model::VERSION` in `lynx-database`; claiming a key once
//! is `Transaction::insert_unique` there; pushing a job inside a transaction is
//! `Queue::push_in`.

mod audit;
mod csv;
mod imports;
mod inbox;

pub use audit::{Audit, Change, Entry};
pub use csv::write_record as write_csv_record;
pub use imports::{
    Given as ImportGiven, Import, ImportSettings, Imports, RowHandler, RunImport, Status as ImportStatus,
};
pub use inbox::Inbox;

/// How long each table of this crate is kept, in days; 0 keeps it for ever.
/// `workflow.inbox_days` (30), `workflow.audit_days` (0), `workflow.imports_days` (0).
#[derive(Debug, Clone, Copy)]
pub struct Retention {
    pub inbox: u64,
    pub audit: u64,
    pub imports: u64,
}

impl Retention {
    pub fn from_config(config: &lynx_core::Config) -> Self {
        Self {
            inbox: config.u64("workflow.inbox_days", 30),
            audit: config.u64("workflow.audit_days", 0),
            imports: config.u64("workflow.imports_days", 0),
        }
    }
}

use lynx_migration::Migration;

pub const MIGRATION_NAME: &str = "2026_12_08_000000_create_workflow_tables";

pub const MIGRATION: Migration = Migration::new(|tables| {
    tables.create(audit::TABLE, |t| {
        t.id();
        // Random, for a link or a reference that does not count entries.
        t.string("reference").unique();
        t.string("actor");
        t.string("action");
        t.string("entity");
        t.string("entity_id");
        t.big_integer("occurred_at");
        t.text("before_data");
        t.text("after_data");
        t.index(&["entity", "entity_id", "occurred_at"]);
    });
    imports::migrate(tables);
    tables.create(inbox::TABLE, |t| {
        t.string("id").unique();
        t.string("source");
        t.big_integer("received_at");
    });
})
.reversible(|tables| {
    imports::unmigrate(tables);
    tables.drop(inbox::TABLE);
    tables.drop(audit::TABLE);
});
