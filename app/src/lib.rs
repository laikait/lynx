//! Which modules this application has. Adding one is a dependency and a line here.

use lynx::Engine;

pub fn install(engine: Engine) -> Engine {
    engine
        .module("Shared", module_shared::module)
        .module("Notes", module_notes::module)
        .module("Accounts", module_accounts::module)
        // Off until config/Workspaces.toml says enabled = true, or module:enable.
        .opt_in("Workspaces", module_workspaces::module)
        // Needs Workspaces on as well.
        .opt_in("Transfers", module_transfers::module)
}
