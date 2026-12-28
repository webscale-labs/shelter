//! Helpers of the hand-written SQLite queries and their list pages.

use sea_orm::{ConnectionTrait, DbBackend, DbErr, Statement, TryGetable, Value};

/// Rows a list page shows.
pub const PAGE_SIZE: i64 = 25;

pub fn statement(sql: impl Into<String>, values: impl IntoIterator<Item = Value>) -> Statement {
    Statement::from_sql_and_values(DbBackend::Sqlite, sql, values)
}

/// The first column of the first row that `sql` gives, if there is one.
pub async fn scalar<T: TryGetable>(
    db: &impl ConnectionTrait,
    sql: impl Into<String>,
    values: impl IntoIterator<Item = Value>,
) -> Result<Option<T>, DbErr> {
    let row = db.query_one_raw(statement(sql, values)).await?;
    row.map(|row| row.try_get_by_index(0)).transpose()
}

/// The first column of all rows that `sql` gives.
pub async fn column<T: TryGetable, C: FromIterator<T>>(
    db: &impl ConnectionTrait,
    sql: impl Into<String>,
    values: impl IntoIterator<Item = Value>,
) -> Result<C, DbErr> {
    let rows = db.query_all_raw(statement(sql, values)).await?;
    rows.iter().map(|row| row.try_get_by_index(0)).collect()
}

/// Whether `sql` gives a row.
pub async fn exists(
    db: &impl ConnectionTrait,
    sql: impl Into<String>,
    values: impl IntoIterator<Item = Value>,
) -> Result<bool, DbErr> {
    Ok(db.query_one_raw(statement(sql, values)).await?.is_some())
}

/// A list page of [`PAGE_SIZE`] rows.
#[derive(Clone, Copy, Debug)]
pub struct Page {
    pub offset: i64,
}

impl Page {
    /// The page at the requested `offset`, clamped to what an `i32` on the client holds.
    pub fn at(offset: i64) -> Self {
        Self {
            offset: offset.clamp(0, i64::from(i32::MAX)),
        }
    }

    pub fn previous(self) -> Option<i64> {
        (self.offset > 0).then(|| (self.offset - PAGE_SIZE).max(0))
    }

    /// The offset of the next page of a list of `total` rows, if it has one.
    pub fn next(self, total: i64) -> Option<i64> {
        let next = self.offset + PAGE_SIZE;
        (next < total).then_some(next)
    }
}
