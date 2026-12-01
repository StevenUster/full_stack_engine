//! Dynamic SELECT/UPDATE/DELETE builders — entered via the derive-generated
//! `Table::find()`, `Table::update_set()` and `Table::delete_where()`.
//! Same operator vocabulary as the checked `find!` macro, so moving a query
//! between the two is mechanical. No `_opt` operators here: compose optional
//! filters with plain `if`.
//!
//! An UPDATE or DELETE without any `filter` refuses to run unless the caller
//! said `.all_rows()` — the builders' counterpart of the checked macros'
//! mandatory `all`. Filters here are composed at runtime, typically with
//! `if`, so "no filter" is usually a branch nobody meant to take: without
//! the guard, a condition that ends up absent would rewrite or delete the
//! whole table instead of failing.

use std::marker::PhantomData;

use sqlx::sqlite::SqliteRow;
use sqlx::{QueryBuilder, Sqlite};

use crate::Page;
use crate::column::{BindFn, Bindable, Col, Cond, Order, Subquery, bind_fn, quote_ident};

pub struct SelectBuilder<T> {
    table: &'static str,
    conds: Vec<Cond>,
    orders: Vec<String>,
    limit: Option<i64>,
    offset: Option<i64>,
    _marker: PhantomData<fn() -> T>,
}

impl<T> SelectBuilder<T>
where
    T: Send + Unpin + for<'r> sqlx::FromRow<'r, SqliteRow>,
{
    pub fn new(table: &'static str) -> Self {
        Self {
            table,
            conds: Vec::new(),
            orders: Vec::new(),
            limit: None,
            offset: None,
            _marker: PhantomData,
        }
    }

    /// Add a condition; multiple `filter` calls are ANDed.
    pub fn filter(mut self, cond: Cond) -> Self {
        self.conds.push(cond);
        self
    }

    pub fn order_by(mut self, order: Order) -> Self {
        self.orders.push(order.0);
        self
    }

    /// Negative values are clamped to 0: SQLite reads a negative LIMIT as
    /// "unlimited", and an unvalidated value must not turn a bounded query
    /// into a full-table read.
    pub fn limit(mut self, limit: i64) -> Self {
        self.limit = Some(limit.max(0));
        self
    }

    pub fn offset(mut self, offset: i64) -> Self {
        self.offset = Some(offset.max(0));
        self
    }

    /// This query as a subquery selecting one column, for [`Col::in_query`]:
    /// `SELECT "col" FROM "table" WHERE …` with the filters' binds, order
    /// and limit kept.
    pub fn column<U>(self, col: Col<U>) -> Subquery<U> {
        let mut sql = Cond::fragment(format!(
            "SELECT {} FROM {}",
            quote_ident(col.name()),
            quote_ident(self.table)
        ));
        for (i, cond) in self.conds.into_iter().enumerate() {
            sql.push_sql(if i == 0 { " WHERE (" } else { " AND (" });
            sql.append(cond);
            sql.push_sql(")");
        }
        if !self.orders.is_empty() {
            sql.push_sql(&format!(" ORDER BY {}", self.orders.join(", ")));
        }
        match (self.limit, self.offset) {
            (Some(limit), Some(offset)) => sql.push_sql(&format!(" LIMIT {limit} OFFSET {offset}")),
            (Some(limit), None) => sql.push_sql(&format!(" LIMIT {limit}")),
            (None, Some(offset)) => sql.push_sql(&format!(" LIMIT -1 OFFSET {offset}")),
            (None, None) => {}
        }
        Subquery {
            sql,
            _marker: PhantomData,
        }
    }

    pub async fn fetch_all(self, db: impl sqlx::SqliteExecutor<'_>) -> sqlx::Result<Vec<T>> {
        let mut qb = self.select_query(self.limit, self.offset);
        qb.build_query_as::<T>().fetch_all(db).await
    }

    pub async fn fetch_optional(
        self,
        db: impl sqlx::SqliteExecutor<'_>,
    ) -> sqlx::Result<Option<T>> {
        let mut qb = self.select_query(Some(self.limit.unwrap_or(1)), self.offset);
        qb.build_query_as::<T>().fetch_optional(db).await
    }

    pub async fn fetch_one(self, db: impl sqlx::SqliteExecutor<'_>) -> sqlx::Result<T> {
        let mut qb = self.select_query(Some(self.limit.unwrap_or(1)), self.offset);
        qb.build_query_as::<T>().fetch_one(db).await
    }

    pub async fn count(self, db: impl sqlx::SqliteExecutor<'_>) -> sqlx::Result<i64> {
        let mut qb = QueryBuilder::new(format!("SELECT COUNT(*) FROM {}", quote_ident(self.table)));
        push_where(&self.conds, &mut qb);
        qb.build_query_scalar::<i64>().fetch_one(db).await
    }

    /// COUNT + page in one call over the same filter. Runs two queries, so
    /// the executor must be reusable — pass a pool reference.
    pub async fn fetch_page(
        self,
        db: impl sqlx::SqliteExecutor<'_> + Copy,
        page: i64,
        per_page: i64,
    ) -> sqlx::Result<Page<T>> {
        let page = page.max(1);
        // SQLite reads a negative LIMIT as "unlimited" — a hostile per_page
        // must not dump the whole table.
        let per_page = per_page.max(1);

        let mut count_qb =
            QueryBuilder::new(format!("SELECT COUNT(*) FROM {}", quote_ident(self.table)));
        push_where(&self.conds, &mut count_qb);
        let total = count_qb.build_query_scalar::<i64>().fetch_one(db).await?;

        // Saturating: `page` often comes straight from a query param, and
        // `i64::MAX` must mean "empty page far past the end", not an
        // overflow panic (debug) or a wrapped-negative offset (release).
        let mut qb = self.select_query(Some(per_page), Some((page - 1).saturating_mul(per_page)));
        let rows = qb.build_query_as::<T>().fetch_all(db).await?;
        Ok(Page { rows, total })
    }

    fn select_query(
        &self,
        limit: Option<i64>,
        offset: Option<i64>,
    ) -> QueryBuilder<'static, Sqlite> {
        let mut qb = QueryBuilder::new(format!("SELECT * FROM {}", quote_ident(self.table)));
        push_where(&self.conds, &mut qb);
        if !self.orders.is_empty() {
            qb.push(format!(" ORDER BY {}", self.orders.join(", ")));
        }
        match (limit, offset) {
            (Some(limit), Some(offset)) => {
                qb.push(format!(" LIMIT {limit} OFFSET {offset}"));
            }
            (Some(limit), None) => {
                qb.push(format!(" LIMIT {limit}"));
            }
            (None, Some(offset)) => {
                qb.push(format!(" LIMIT -1 OFFSET {offset}"));
            }
            (None, None) => {}
        }
        qb
    }
}

pub struct UpdateBuilder {
    table: &'static str,
    sets: Vec<(&'static str, BindFn)>,
    conds: Vec<Cond>,
    all_rows: bool,
}

impl UpdateBuilder {
    pub fn new(table: &'static str) -> Self {
        Self {
            table,
            sets: Vec::new(),
            conds: Vec::new(),
            all_rows: false,
        }
    }

    /// `set(Product::PRICE, 4.5)` — the column token keeps the value
    /// Rust-type-checked. json columns have no `Bindable` type, so they
    /// cannot be set here; use the checked `update!` or a full-row update.
    pub fn set<T: Bindable>(mut self, column: Col<T>, value: impl Into<T>) -> Self {
        self.sets.push((column.name(), bind_fn(value.into())));
        self
    }

    /// Add a condition; multiple `filter` calls are ANDed. Without any,
    /// [`execute`](Self::execute) refuses to run unless
    /// [`all_rows`](Self::all_rows) was called.
    pub fn filter(mut self, cond: Cond) -> Self {
        self.conds.push(cond);
        self
    }

    /// Opt in to updating every row when no `filter` is given. Filters
    /// added as well still apply.
    pub fn all_rows(mut self) -> Self {
        self.all_rows = true;
        self
    }

    /// Returns the number of updated rows.
    ///
    /// # Errors
    ///
    /// `sqlx::Error::InvalidArgument` without any `set`, or without any
    /// `filter` and no [`all_rows`](Self::all_rows) — nothing is executed.
    pub async fn execute(self, db: impl sqlx::SqliteExecutor<'_>) -> sqlx::Result<u64> {
        if self.sets.is_empty() {
            return Err(sqlx::Error::InvalidArgument(
                "UpdateBuilder needs at least one set()".into(),
            ));
        }
        refuse_unfiltered("UpdateBuilder", self.table, &self.conds, self.all_rows)?;
        let mut qb = QueryBuilder::new(format!("UPDATE {} SET ", quote_ident(self.table)));
        for (i, (name, bind)) in self.sets.iter().enumerate() {
            if i > 0 {
                qb.push(", ");
            }
            qb.push(format!("{} = ", quote_ident(name)));
            bind(&mut qb);
        }
        push_where(&self.conds, &mut qb);
        let result = qb.build().execute(db).await?;
        Ok(result.rows_affected())
    }
}

pub struct DeleteBuilder {
    table: &'static str,
    conds: Vec<Cond>,
    all_rows: bool,
}

impl DeleteBuilder {
    pub fn new(table: &'static str) -> Self {
        Self {
            table,
            conds: Vec::new(),
            all_rows: false,
        }
    }

    /// Add a condition; multiple `filter` calls are ANDed. Without any,
    /// [`execute`](Self::execute) refuses to run unless
    /// [`all_rows`](Self::all_rows) was called.
    pub fn filter(mut self, cond: Cond) -> Self {
        self.conds.push(cond);
        self
    }

    /// Opt in to deleting every row when no `filter` is given. Filters
    /// added as well still apply.
    pub fn all_rows(mut self) -> Self {
        self.all_rows = true;
        self
    }

    /// Returns the number of deleted rows.
    ///
    /// # Errors
    ///
    /// `sqlx::Error::InvalidArgument` without any `filter` and no
    /// [`all_rows`](Self::all_rows) — nothing is executed.
    pub async fn execute(self, db: impl sqlx::SqliteExecutor<'_>) -> sqlx::Result<u64> {
        refuse_unfiltered("DeleteBuilder", self.table, &self.conds, self.all_rows)?;
        let mut qb = QueryBuilder::new(format!("DELETE FROM {}", quote_ident(self.table)));
        push_where(&self.conds, &mut qb);
        let result = qb.build().execute(db).await?;
        Ok(result.rows_affected())
    }
}

/// The guard behind `all_rows`: an UPDATE/DELETE with no condition is an
/// error unless explicitly requested.
fn refuse_unfiltered(
    builder: &str,
    table: &str,
    conds: &[Cond],
    all_rows: bool,
) -> sqlx::Result<()> {
    if conds.is_empty() && !all_rows {
        return Err(sqlx::Error::InvalidArgument(format!(
            "{builder} on `{table}` has no filter and would affect every row; \
             add a filter, or call .all_rows() if every row is meant"
        )));
    }
    Ok(())
}

fn push_where(conds: &[Cond], qb: &mut QueryBuilder<'_, Sqlite>) {
    for (i, cond) in conds.iter().enumerate() {
        qb.push(if i == 0 { " WHERE (" } else { " AND (" });
        cond.apply(qb);
        qb.push(")");
    }
}
