use lynx::{Migration, Tables};

pub fn migration() -> Migration {
    Migration::new(up).reversible(down)
}

fn up(tables: &mut Tables) {
    // Present only while two-factor login is on for the account.
    tables.create("account_two_factor", |t| {
        t.id();
        t.big_integer("account_id").unique();
        // The authenticator secret, encrypted.
        t.text("secret");
        // The last time step a code was taken for: that code and older ones are over.
        t.big_integer("last_step").nullable();
        t.big_integer("created_at");
    });
    // Each works once. What is kept is a hash, so that the table makes no codes.
    tables.create("account_recovery_codes", |t| {
        t.id();
        t.big_integer("account_id");
        t.string("code_hash");
        t.unique(&["account_id", "code_hash"]);
    });
}

fn down(tables: &mut Tables) {
    tables.drop("account_recovery_codes");
    tables.drop("account_two_factor");
}
