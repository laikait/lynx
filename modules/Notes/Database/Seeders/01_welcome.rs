use lynx::{BoxFuture, Query, Result, Transaction};

pub fn run(db: &mut Transaction) -> BoxFuture<'_, Result<()>> {
    Box::pin(async move {
        let title = "Welcome to LYNX";
        let existing = Query::table("notes").filter("title", "=", title).first(db).await?;
        if existing.is_none() {
            Query::table("notes").insert(db, vec![("title", title.into())]).await?;
        }
        Ok(())
    })
}
