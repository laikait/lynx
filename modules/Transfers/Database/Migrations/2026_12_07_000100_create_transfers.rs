use lynx::{Migration, Tables};

pub fn migration() -> Migration {
    Migration::new(up).reversible(down)
}

fn up(tables: &mut Tables) {
    tables.create("transfers", |t| {
        // 32 random hex digits: an id cannot be guessed from another.
        t.string("id").unique();
        // The account that asked; only it sees the transfer.
        t.string("owner");
        t.string("workspace_id").nullable();
        // import or export
        t.string("kind");
        t.string("transfer_type");
        // uploading, queued, ready or blocked; past expires_at it is expired.
        t.string("state");
        t.string("disk");
        t.text("path").nullable();
        t.big_integer("import_id").nullable();
        t.big_integer("created_at");
        t.big_integer("expires_at");
        t.big_integer("cleaned_at").nullable();
        t.text("last_error").nullable();
        t.index(&["owner", "workspace_id", "created_at"]);
        t.index(&["expires_at", "cleaned_at"]);
    });
}

fn down(tables: &mut Tables) {
    tables.drop("transfers");
}
