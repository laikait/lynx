use lynx::{Migration, Tables};

pub fn migration() -> Migration {
    Migration::new(up).reversible(down)
}

fn up(tables: &mut Tables) {
    // What the token may do, separated by commas. Empty for a token with all its account's access.
    tables.alter("account_tokens", |t| {
        t.text("scopes").nullable();
    });
}

fn down(tables: &mut Tables) {
    tables.alter("account_tokens", |t| {
        t.drop_column("scopes");
    });
}
