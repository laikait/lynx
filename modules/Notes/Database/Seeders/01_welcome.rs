use lynx::{Query, Result, Transaction};

pub async fn run(db: &mut Transaction) -> Result<()> {
    let title = "Welcome to LYNX";
    let existing = Query::table("notes").filter("title", "=", title).first(db).await?;
    if existing.is_none() {
        Query::table("notes").insert(db, vec![("title", title.into())]).await?;
    }
    Ok(())
}
