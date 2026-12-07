//! The kinds of transfer there are. Transfers offers `workspace-records`; a module
//! of the application adds its own with a filter on [`TRANSFER_TYPES`].

use std::sync::Arc;

use lynx::{BoxFuture, Database, Error, HookKey, Identity, ImportGiven, RequestContext, Result};
use module_workspaces::{TenantScope, Workspaces};

/// The filter a module adds its transfer types with:
///
/// ```ignore
/// m.filters(|f| {
///     f.add(TRANSFER_TYPES, 10, |_, catalog: Catalog| {
///         Ok(catalog
///             .import("contacts", Scope::Account, "crm.contacts")
///             .export("contacts", Scope::Account, |job| Box::pin(contacts(job))))
///     })
/// });
/// ```
pub const TRANSFER_TYPES: HookKey<Catalog> = HookKey::new("transfers.types");

/// Whose data a type moves: the account's own, or one workspace's.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scope {
    /// Needs `transfers.use`, unless `Transfers.allow_authenticated` is on.
    Account,
    /// Needs a membership whose role grants `workspace.transfers`, and
    /// `workspace.read` as well for an export.
    Workspace,
}

impl Scope {
    pub(crate) fn of(workspace: Option<&TenantScope>) -> Self {
        if workspace.is_some() {
            Self::Workspace
        } else {
            Self::Account
        }
    }
}

/// What an export is handed when its job runs: the account it runs for, loaded
/// again, and the workspace scope, checked again, for a workspace type.
pub struct Exporting {
    pub ctx: RequestContext,
    pub db: Database,
    pub actor: Identity,
    pub workspace: Option<TenantScope>,
}

/// The rows of an export: the header first. Each cell is written as text, and a
/// cell that starts like a formula is made text for a spreadsheet.
pub type ExportRows = Arc<dyn Fn(Exporting) -> BoxFuture<'static, Result<Vec<Vec<String>>>> + Send + Sync>;

/// What each row of an import is handed, as its `given`: the account the
/// transfer runs for, loaded again, and the workspace scope, checked again.
pub struct Transferring {
    pub ctx: RequestContext,
    pub actor: Identity,
    pub workspace: Option<TenantScope>,
    pub(crate) workspaces: Arc<Workspaces>,
}

impl Transferring {
    /// The transfer an import row belongs to. An error for an import that was not
    /// started by Transfers.
    pub fn of(given: ImportGiven) -> Result<Arc<Self>> {
        given
            .and_then(|given| given.downcast::<Self>().ok())
            .ok_or_else(|| Error::internal("this import runs only as a transfer"))
    }

    /// The workspace, for a workspace type.
    pub fn workspace(&self) -> Result<&TenantScope> {
        self.workspace
            .as_ref()
            .ok_or_else(|| Error::internal("this import runs only for a workspace"))
    }
}

pub(crate) struct ImportType {
    pub(crate) name: String,
    pub(crate) scope: Scope,
    pub(crate) kind: &'static str,
}

pub(crate) struct ExportType {
    pub(crate) name: String,
    pub(crate) scope: Scope,
    pub(crate) rows: ExportRows,
}

/// The transfer types, built afresh by [`TRANSFER_TYPES`] each time one is looked up.
#[derive(Default)]
pub struct Catalog {
    pub(crate) imports: Vec<ImportType>,
    pub(crate) exports: Vec<ExportType>,
}

impl Catalog {
    /// An import type: `name` in URLs, rows handled by the import a module
    /// declared as `kind`, with `Import::given` so that it gets a [`Transferring`].
    pub fn import(mut self, name: &str, scope: Scope, kind: &'static str) -> Self {
        self.imports.push(ImportType {
            name: name.to_owned(),
            scope,
            kind,
        });
        self
    }

    /// An export type: `name` in URLs, its rows made by `rows`.
    pub fn export<F>(mut self, name: &str, scope: Scope, rows: F) -> Self
    where
        F: Fn(Exporting) -> BoxFuture<'static, Result<Vec<Vec<String>>>> + Send + Sync + 'static,
    {
        self.exports.push(ExportType {
            name: name.to_owned(),
            scope,
            rows: Arc::new(rows),
        });
        self
    }

    pub(crate) fn import_named(&self, name: &str, scope: Scope) -> Option<&ImportType> {
        self.imports
            .iter()
            .find(|t| t.name == name && t.scope == scope && valid_name(&t.name))
    }

    pub(crate) fn export_named(&self, name: &str, scope: Scope) -> Option<&ExportType> {
        self.exports
            .iter()
            .find(|t| t.name == name && t.scope == scope && valid_name(&t.name))
    }

    /// The names of the types of one scope, each once, sorted.
    pub(crate) fn names(&self, scope: Scope) -> (Vec<String>, Vec<String>) {
        let pick = |names: Vec<&String>| {
            let mut names: Vec<String> = names.into_iter().filter(|n| valid_name(n)).cloned().collect();
            names.sort();
            names.dedup();
            names
        };
        (
            pick(
                self.imports
                    .iter()
                    .filter(|t| t.scope == scope)
                    .map(|t| &t.name)
                    .collect(),
            ),
            pick(
                self.exports
                    .iter()
                    .filter(|t| t.scope == scope)
                    .map(|t| &t.name)
                    .collect(),
            ),
        )
    }
}

/// A type name is a short slug: it is part of a URL.
pub(crate) fn valid_name(name: &str) -> bool {
    name.len() <= 64
        && name.starts_with(|c: char| c.is_ascii_lowercase() || c.is_ascii_digit())
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
}
