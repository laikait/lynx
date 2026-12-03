use lynx::{Migration, Tables};

pub fn migration() -> Migration {
    Migration::new(up).reversible(down)
}

fn up(tables: &mut Tables) {
    tables.create("accounts", |t| {
        t.id();
        t.string("email").unique();
        t.string("name");
        t.string("password_hash");
        t.boolean("active").default_value(true);
        t.string("revision");
        t.big_integer("created_at");
    });
}

fn down(tables: &mut Tables) {
    tables.drop("accounts");
}
