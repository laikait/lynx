use lynx::{Migration, Tables};

pub fn migration() -> Migration {
    Migration::new(up).reversible(down)
}

fn up(tables: &mut Tables) {
    tables.create("account_role_definitions", |t| {
        t.id();
        t.string("role").unique();
        // Capability names, separated by commas.
        t.text("capabilities");
    });
    // Apart from `account_roles`, so that an assignment of a role kept here can
    // never be taken for one of a role a module declares.
    tables.create("account_database_roles", |t| {
        t.id();
        t.big_integer("account_id");
        t.string("role");
        t.unique(&["account_id", "role"]);
    });
}

fn down(tables: &mut Tables) {
    tables.drop("account_database_roles");
    tables.drop("account_role_definitions");
}
