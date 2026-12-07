use lynx::{ForeignAction, Migration, Tables};

pub fn migration() -> Migration {
    Migration::new(up).reversible(down)
}

fn up(tables: &mut Tables) {
    tables.create("workspaces", |t| {
        // 32 random hex digits: an id cannot be guessed from another.
        t.string("id").unique();
        t.string("name");
        t.big_integer("created_at");
    });
    tables.create("workspace_members", |t| {
        t.string("workspace_id");
        t.foreign("workspace_id")
            .references_column("workspaces", "id")
            .on_delete(ForeignAction::Cascade);
        t.string("user_id").index();
        t.string("role");
        t.unique(&["workspace_id", "user_id"]);
    });
    tables.create("workspace_invites", |t| {
        // Of the token, which is not stored.
        t.string("fingerprint").unique();
        t.string("workspace_id");
        t.foreign("workspace_id")
            .references_column("workspaces", "id")
            .on_delete(ForeignAction::Cascade);
        t.string("email");
        t.string("role");
        t.big_integer("expires_at");
        t.big_integer("used_at").nullable();
    });
    tables.create("workspace_records", |t| {
        t.string("workspace_id");
        t.foreign("workspace_id")
            .references_column("workspaces", "id")
            .on_delete(ForeignAction::Cascade);
        t.string("id");
        t.text("value");
        t.unique(&["workspace_id", "id"]);
    });
}

fn down(tables: &mut Tables) {
    tables.drop("workspace_records");
    tables.drop("workspace_invites");
    tables.drop("workspace_members");
    tables.drop("workspaces");
}
