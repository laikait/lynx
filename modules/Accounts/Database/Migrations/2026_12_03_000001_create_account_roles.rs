use lynx::{Migration, Tables};

pub fn migration() -> Migration {
    Migration::new(up).reversible(down)
}

fn up(tables: &mut Tables) {
    tables.create("account_roles", |t| {
        t.id();
        t.big_integer("account_id").index();
        t.string("role");
    });
}

fn down(tables: &mut Tables) {
    tables.drop("account_roles");
}
