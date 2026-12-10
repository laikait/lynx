use lynx::{Migration, Tables};

pub fn migration() -> Migration {
    Migration::new(up).reversible(down)
}

fn up(tables: &mut Tables) {
    // Which account a person on another site is. The provider's own id for them,
    // never their email address, which they can change.
    tables.create("account_social_links", |t| {
        t.id();
        t.big_integer("account_id");
        t.string("provider");
        t.string("subject");
        t.big_integer("created_at");
        t.unique(&["provider", "subject"]);
        t.index(&["account_id"]);
    });
}

fn down(tables: &mut Tables) {
    tables.drop("account_social_links");
}
