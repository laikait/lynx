use lynx::{Migration, Tables};

pub fn migration() -> Migration {
    Migration::new(up).reversible(down)
}

fn up(tables: &mut Tables) {
    // When the address was proven to be the owner's, in seconds since 1970.
    tables.alter("accounts", |t| {
        t.big_integer("verified_at").nullable();
    });
}

fn down(tables: &mut Tables) {
    tables.alter("accounts", |t| {
        t.drop_column("verified_at");
    });
}
