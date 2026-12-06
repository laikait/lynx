//! Models: structs of your own that know their table, and remember how their
//! row was loaded so that only what changed is written back.
//!
//! A model has no `save` of its own and loads nothing by itself. A repository
//! calls [`find`], [`store`] and [`delete`], and loads related rows with a query
//! of its own, matching them up with [`index_by`] or [`group_by`].
//!
//! Fields named in [`Model::ENCRYPTED`] are plain text in the model and tokens
//! in the database, encrypted for `<table>.<column>:<id>`, so that a token
//! copied to another row does not decrypt. Only these functions do that: a
//! [`Query`] reads and writes what is stored.

use std::collections::HashMap;
use std::fmt;
use std::hash::Hash;
use std::ops::{Deref, DerefMut};

use lynx_core::{Error, Result};
use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::write::columns;
use crate::{Executor, Query, Row, Value};

const ID: &str = "id";

/// A struct stored as one row of a table with an integer `id` column. Its
/// fields, as `serde` names them, are the columns; `#[serde(skip)]` leaves one
/// out. A row is read straight into the fields, past any constructor.
pub trait Model: Serialize + DeserializeOwned + Send {
    const TABLE: &'static str;

    /// The columns [`find`] and [`load`] read: every field's, `id` included. A
    /// query that selects columns of its own keeps them.
    ///
    /// Left empty, all of the table is read with `*`, which on SQLite and
    /// PostgreSQL is not kept prepared and so is slower each time.
    const COLUMNS: &'static [&'static str] = &[];

    /// Columns to keep encrypted. Each must be text or `NULL`; none can be
    /// searched, sorted or made unique, as no two encryptions are alike.
    const ENCRYPTED: &'static [&'static str] = &[];

    /// The integer column that counts how often a row was written, to catch two
    /// people editing the same row. [`store`] and [`delete`] then change the row
    /// only if it still has the version it was loaded with, and answer
    /// [`Error::Stale`] if somebody got there first. [`Model::version_mut`] must
    /// give the field. Add the column with `t.big_integer("version")`; a row
    /// that is inserted starts at 1.
    const VERSION: Option<&'static str> = None;

    /// The field holding `id`: `None` until the model is stored.
    fn id_mut(&mut self) -> &mut Option<i64>;

    /// The field of [`Model::VERSION`]. Only [`store`] changes it.
    fn version_mut(&mut self) -> Option<&mut i64> {
        None
    }
}

/// A model and the columns it was last known to have in the database. Used like
/// the model itself.
///
/// There is one per load, not one per row: two copies of a row do not see each
/// other's changes, and the last to write a column wins.
///
/// Its debug output is the table and id: the fields of a loaded model are
/// decrypted. Format `&*model` to see them.
pub struct Tracked<M> {
    model: M,
    // `None` for a model that has not been stored.
    stored: Option<Vec<(String, Value)>>,
}

impl<M: Model> Tracked<M> {
    /// A model with no row yet: [`store`] inserts it.
    pub fn new(model: M) -> Self {
        Self { model, stored: None }
    }

    /// A model just read from its row with a query of your own. One with
    /// encrypted fields was read as stored, so it is refused: use [`load`].
    pub fn loaded(model: M) -> Result<Self> {
        if !M::ENCRYPTED.is_empty() {
            return Err(Error::internal(format!(
                "a {} model has encrypted fields: read it with load",
                M::TABLE
            )));
        }
        Self::wrap(model)
    }

    // A model whose fields hold what the row means.
    fn wrap(mut model: M) -> Result<Self> {
        if model.id_mut().is_none() {
            return Err(Error::internal("a loaded model has no id"));
        }
        let stored = Some(columns(&model)?);
        Ok(Self { model, stored })
    }

    pub fn is_new(&self) -> bool {
        self.stored.is_none()
    }

    /// The columns [`store`] would write: those that differ from the row, or all
    /// of them for a new model.
    pub fn changes(&self) -> Result<Vec<(String, Value)>> {
        Ok(self.difference(columns(&self.model)?)?.0)
    }

    pub fn into_inner(self) -> M {
        self.model
    }

    // What to write, and all the columns as they are now.
    #[allow(clippy::type_complexity)]
    fn difference(&self, now: Vec<(String, Value)>) -> Result<(Vec<(String, Value)>, Vec<(String, Value)>)> {
        let Some(stored) = &self.stored else {
            // No id yet means the database chooses one.
            let all = now.iter().filter(|(c, v)| c != ID || *v != Value::Null);
            return Ok((all.cloned().collect(), now));
        };
        let find =
            |columns: &[(String, Value)], name: &str| columns.iter().find(|(c, _)| c == name).map(|(_, v)| v.clone());
        // A field that `skip_serializing_if` now leaves out would be a change
        // silently lost.
        if let Some((name, _)) = stored.iter().find(|(c, _)| find(&now, c).is_none()) {
            return Err(Error::internal(format!(
                "the field \"{name}\" of a {} model is no longer serialised",
                M::TABLE
            )));
        }
        let changed: Vec<_> = now
            .iter()
            .filter(|(c, v)| find(stored, c).as_ref() != Some(v))
            .cloned()
            .collect();
        if changed.iter().any(|(c, _)| c == ID) {
            return Err(Error::internal(format!(
                "the id of a stored {} model was changed",
                M::TABLE
            )));
        }
        Ok((changed, now))
    }

    // The version the row had when it was read.
    fn stored_version(&self) -> Option<i64> {
        let column = M::VERSION?;
        self.stored.as_ref()?.iter().find_map(|(c, v)| match v {
            Value::Int(version) if c == column => Some(*version),
            _ => None,
        })
    }

    fn stored_id(&self) -> Option<i64> {
        self.stored.as_ref()?.iter().find_map(|(c, v)| match v {
            Value::Int(id) if c == ID => Some(*id),
            _ => None,
        })
    }
}

impl<M: Model> fmt::Debug for Tracked<M> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Tracked")
            .field("table", &M::TABLE)
            .field("id", &self.stored_id())
            .finish_non_exhaustive()
    }
}

impl<M> Deref for Tracked<M> {
    type Target = M;

    fn deref(&self) -> &M {
        &self.model
    }
}

impl<M> DerefMut for Tracked<M> {
    fn deref_mut(&mut self) -> &mut M {
        &mut self.model
    }
}

/// The model with this id.
pub async fn find<M: Model>(on: &mut dyn Executor, id: i64) -> Result<Option<Tracked<M>>> {
    let query = Query::table(M::TABLE).filter(ID, "=", id);
    Ok(load(on, query.limit(1)).await?.into_iter().next())
}

/// The models a query of the model's own table matches, tracked and decrypted.
pub async fn load<M: Model>(on: &mut dyn Executor, mut query: Query) -> Result<Vec<Tracked<M>>> {
    let named = !M::COLUMNS.is_empty() && query.selects_every_column();
    if named {
        query = query.select(M::COLUMNS);
    }
    let mut rows = query.get(on).await?;
    for row in &mut rows {
        open::<M>(on, row)?;
    }
    let models = rows.iter().map(|row| Tracked::wrap(row.read()?));
    let models: Vec<Tracked<M>> = models.collect::<Result<_>>()?;
    if named {
        check_named(&models)?;
    }
    Ok(models)
}

// An `Option` field that `COLUMNS` leaves out would read as `None` whatever the
// row holds.
fn check_named<M: Model>(models: &[Tracked<M>]) -> Result<()> {
    let fields = models.iter().flat_map(|m| m.stored.iter().flatten());
    for (field, _) in fields {
        if !M::COLUMNS.contains(&field.as_str()) {
            return Err(Error::internal(format!(
                "COLUMNS of a {} model does not name its field \"{field}\"",
                M::TABLE
            )));
        }
    }
    Ok(())
}

/// Inserts a new model, filling in its id, or writes the columns that changed.
/// `false` means nothing had changed. A row that has gone is not found.
///
/// If the transaction this ran in is rolled back, load the model again.
pub async fn store<M: Model>(on: &mut dyn Executor, tracked: &mut Tracked<M>) -> Result<bool> {
    check_version::<M>(tracked)?;
    if M::VERSION.is_some()
        && tracked.is_new()
        && let Some(version) = tracked.model.version_mut()
    {
        *version = 1;
    }
    let now = columns(&tracked.model)?;
    check_encrypted::<M>(&now)?;
    let (mut changed, mut now) = tracked.difference(now)?;
    if changed.is_empty() {
        if tracked.is_new() {
            return Err(Error::internal("a model with no columns cannot be stored"));
        }
        return Ok(false);
    }
    if let Some(id) = tracked.stored_id() {
        seal::<M>(on, &mut changed, Some(id))?;
        let mut row = Query::table(M::TABLE).filter(ID, "=", id);
        if let (Some(column), Some(version)) = (M::VERSION, tracked.stored_version()) {
            // Only if nobody has written it since it was read; then it is one more.
            row = row.filter(column, "=", version);
            changed.retain(|(c, _)| c != column);
            changed.push((column.to_owned(), Value::Int(version + 1)));
            now.retain(|(c, _)| c != column);
            now.push((column.to_owned(), Value::Int(version + 1)));
            if row.update(on, borrowed(&changed)).await? == 0 {
                return Err(gone_or_stale::<M>(on, id).await?);
            }
            if let Some(field) = tracked.model.version_mut() {
                *field = version + 1;
            }
        } else if row.update(on, borrowed(&changed)).await? == 0 {
            return Err(Error::not_found());
        }
    } else {
        let id = insert::<M>(on, changed).await?;
        *tracked.model.id_mut() = Some(id);
        now.retain(|(c, _)| c != ID);
        now.push((ID.to_owned(), Value::Int(id)));
    }
    tracked.stored = Some(now);
    Ok(true)
}

/// [`store`], writing every encrypted column again even if unchanged, so that
/// it is under the current key. Run it over every row before removing a key from
/// `security.previous_keys`.
pub async fn reseal<M: Model>(on: &mut dyn Executor, tracked: &mut Tracked<M>) -> Result<bool> {
    if let Some(stored) = &mut tracked.stored {
        stored.retain(|(c, _)| !M::ENCRYPTED.contains(&c.as_str()));
    }
    store(on, tracked).await
}

/// Deletes the row the model was loaded from. `false` means it had already gone.
pub async fn delete<M: Model>(on: &mut dyn Executor, tracked: Tracked<M>) -> Result<bool> {
    let id = tracked
        .stored_id()
        .ok_or_else(|| Error::internal("a model that was never stored cannot be deleted"))?;
    let mut row = Query::table(M::TABLE).filter(ID, "=", id);
    if let (Some(column), Some(version)) = (M::VERSION, tracked.stored_version()) {
        row = row.filter(column, "=", version);
        if row.delete(on).await? > 0 {
            return Ok(true);
        }
        return match gone_or_stale::<M>(on, id).await? {
            Error::Stale(message) => Err(Error::Stale(message)),
            _ => Ok(false),
        };
    }
    Ok(row.delete(on).await? > 0)
}

// A write that changed no row: the row has gone, or it has another version.
async fn gone_or_stale<M: Model>(on: &mut dyn Executor, id: i64) -> Result<Error> {
    let there = Query::table(M::TABLE).filter(ID, "=", id).exists(on).await?;
    Ok(match there {
        true => Error::Stale(format!(
            "a {} row was changed by somebody else since it was read",
            M::TABLE
        )),
        false => Error::not_found(),
    })
}

// A model that names a version column must be able to give the field, and a
// stored one must not have had its version changed by hand.
fn check_version<M: Model>(tracked: &mut Tracked<M>) -> Result<()> {
    let Some(column) = M::VERSION else {
        return Ok(());
    };
    let stored = tracked.stored_version();
    let Some(field) = tracked.model.version_mut() else {
        return Err(Error::internal(format!(
            "the model {} names \"{column}\" as its version and gives no version_mut",
            M::TABLE
        )));
    };
    match (tracked.stored.is_some(), stored) {
        (true, None) => Err(Error::internal(format!(
            "the version column \"{}.{column}\" was not read",
            M::TABLE
        ))),
        (true, Some(version)) if *field != version => Err(Error::internal(format!(
            "the version of a stored {} model was changed",
            M::TABLE
        ))),
        _ => Ok(()),
    }
}

// A token names its row, and the database may choose the id only on insert.
// Such a row is written first with tokens for no id, which never decrypt, and
// then again for its id, both in one transaction.
async fn insert<M: Model>(on: &mut dyn Executor, mut row: Vec<(String, Value)>) -> Result<i64> {
    let chosen = row.iter().find_map(|(c, v)| match v {
        Value::Int(id) if c == ID => Some(*id),
        _ => None,
    });
    let again: Vec<_> = row
        .iter()
        .filter(|(c, v)| chosen.is_none() && M::ENCRYPTED.contains(&c.as_str()) && *v != Value::Null)
        .cloned()
        .collect();
    seal::<M>(on, &mut row, chosen)?;
    if again.is_empty() {
        return Query::table(M::TABLE).insert_id(on, borrowed(&row)).await;
    }
    let own = match on.begin_own() {
        Some(begin) => Some(begin.await?),
        None => None,
    };
    let Some(mut transaction) = own else {
        return insert_then_seal::<M>(on, row, again).await;
    };
    let id = insert_then_seal::<M>(&mut transaction, row, again).await?;
    transaction.commit().await?;
    Ok(id)
}

async fn insert_then_seal<M: Model>(
    on: &mut dyn Executor,
    row: Vec<(String, Value)>,
    mut again: Vec<(String, Value)>,
) -> Result<i64> {
    let id = Query::table(M::TABLE).insert_id(on, borrowed(&row)).await?;
    seal::<M>(on, &mut again, Some(id))?;
    let inserted = Query::table(M::TABLE).filter(ID, "=", id);
    inserted.update(on, borrowed(&again)).await?;
    Ok(id)
}

fn borrowed(row: &[(String, Value)]) -> Vec<(&str, Value)> {
    row.iter().map(|(c, v)| (c.as_str(), v.clone())).collect()
}

// A name that matches no field would leave the field meant stored as it is.
fn check_encrypted<M: Model>(columns: &[(String, Value)]) -> Result<()> {
    for name in M::ENCRYPTED {
        let value = columns.iter().find(|(c, _)| c == name).map(|(_, v)| v);
        if *name == ID || !matches!(value, Some(Value::Text(_) | Value::Null)) {
            return Err(unfit::<M>(name, "is not a text field of the model"));
        }
    }
    Ok(())
}

fn seal<M: Model>(on: &dyn Executor, changed: &mut [(String, Value)], id: Option<i64>) -> Result<()> {
    for (column, value) in changed {
        if let Value::Text(text) = value
            && M::ENCRYPTED.contains(&column.as_str())
        {
            let cipher = on
                .cipher()
                .ok_or_else(|| unfit::<M>(column, "has no cipher to encrypt it"))?;
            *text = cipher.seal(text, &purpose::<M>(column, id))?;
        }
    }
    Ok(())
}

// Anything that does not decrypt is an error, never a quiet `None`: another
// key, a changed token, or plain text from before the field was encrypted.
fn open<M: Model>(on: &dyn Executor, row: &mut Row) -> Result<()> {
    if M::ENCRYPTED.is_empty() {
        return Ok(());
    }
    let id = row.int(ID)?;
    for name in M::ENCRYPTED {
        let at = row.columns.iter().position(|c| c == name);
        let at = at.ok_or_else(|| unfit::<M>(name, "was not read"))?;
        match &row.values[at] {
            Value::Null => {}
            Value::Text(token) => {
                let cipher = on
                    .cipher()
                    .ok_or_else(|| unfit::<M>(name, "has no cipher to decrypt it"))?;
                let value = cipher.open(token, &purpose::<M>(name, Some(id)));
                row.values[at] = Value::Text(value.ok_or_else(|| unfit::<M>(name, "does not decrypt"))?);
            }
            _ => return Err(unfit::<M>(name, "does not decrypt")),
        }
    }
    Ok(())
}

// A token is good in the one column of the one row it was made for.
fn purpose<M: Model>(column: &str, id: Option<i64>) -> String {
    let id = id.map_or_else(String::new, |id| id.to_string());
    format!("{}.{column}:{id}", M::TABLE)
}

// Names the column and never the value.
fn unfit<M: Model>(column: &str, problem: &str) -> Error {
    Error::internal(format!("the encrypted column \"{}.{column}\" {problem}", M::TABLE))
}

/// Items by a key each has its own of, for a relation to one.
pub fn index_by<K: Eq + Hash, T>(items: impl IntoIterator<Item = T>, key: impl Fn(&T) -> K) -> HashMap<K, T> {
    items.into_iter().map(|item| (key(&item), item)).collect()
}

/// Items gathered by a shared key, in the order given, for a relation to many.
pub fn group_by<K: Eq + Hash, T>(items: impl IntoIterator<Item = T>, key: impl Fn(&T) -> K) -> HashMap<K, Vec<T>> {
    let mut groups: HashMap<K, Vec<T>> = HashMap::new();
    for item in items {
        groups.entry(key(&item)).or_default().push(item);
    }
    groups
}
