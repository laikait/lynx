use lynx::{Migration, Tables};

pub fn migration() -> Migration {
    Migration::new(up).reversible(down)
}

fn up(tables: &mut Tables) {
    tables.create("account_tokens", |t| {
        t.id();
        t.big_integer("account_id").index();
        t.string("name");
        // Of the token, which is not stored.
        t.string("fingerprint").unique();
        t.big_integer("created_at");
        // Empty for a token that does not expire.
        t.big_integer("expires_at").nullable();
    });
}

fn down(tables: &mut Tables) {
    tables.drop("account_tokens");
}
