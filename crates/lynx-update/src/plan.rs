use std::collections::BTreeMap;
use std::fmt;

use crate::Version;

/// Why a framework file cannot be updated without losing something.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Conflict {
    /// Edited here, and the release changes it too.
    Edited,
    /// Deleted here, and the release changes it.
    DeletedHere,
    /// New in the release, and a different file is already at its path.
    InTheWay,
    /// Edited here, and the release removes it.
    RemovedButEdited,
}

impl fmt::Display for Conflict {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Edited => "edited here",
            Self::DeletedHere => "deleted here, changed by the release",
            Self::InTheWay => "a different file is already here",
            Self::RemovedButEdited => "edited here, removed by the release",
        })
    }
}

/// What an update would do, decided before anything is written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdatePlan {
    pub from: Version,
    pub to: Version,
    /// Framework files to replace.
    pub update: Vec<String>,
    /// Framework files to create.
    pub add: Vec<String>,
    /// Framework files the release dropped.
    pub delete: Vec<String>,
    /// Framework files that cannot be written safely, and why.
    pub conflicts: BTreeMap<String, Conflict>,
    /// New seed files to create.
    pub seed_add: Vec<String>,
    /// Seed files whose shipped copy changed: written as `<path>.dist`.
    pub seed_changed: Vec<String>,
    /// The merged `Cargo.toml`, or `None` when it does not change.
    pub cargo: Option<String>,
    pub cargo_notes: Vec<String>,
}

impl UpdatePlan {
    pub fn has_conflicts(&self) -> bool {
        !self.conflicts.is_empty()
    }

    /// Whether applying it would change no file but framework.json.
    pub fn is_empty(&self) -> bool {
        self.update.is_empty()
            && self.add.is_empty()
            && self.delete.is_empty()
            && self.conflicts.is_empty()
            && self.seed_add.is_empty()
            && self.seed_changed.is_empty()
            && self.cargo.is_none()
    }
}
