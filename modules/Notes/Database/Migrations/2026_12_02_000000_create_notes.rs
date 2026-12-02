use lynx::{Migration, Tables};

pub fn migration() -> Migration {
    Migration::new(up).reversible(down)
}

fn up(tables: &mut Tables) {
    tables.create("notes", |t| {
        t.id();
        t.string("title").unique();
    });
}

fn down(tables: &mut Tables) {
    tables.drop("notes");
}
