//! Proc macros for the fse ORM.

use proc_macro::TokenStream;

mod bind;
mod codegen;
mod db_enum;
mod filter;
mod find;
mod insert;
mod lookup;
mod relation;
mod table;
mod update;

/// Marks a struct as a database table and generates compile-time-checked
/// CRUD: `fetch`, `fetch_all`, `fetch_by_<unique>`, `count`, `update`,
/// `delete`. Use the `insert!` macro to create rows. All generated SQL is
/// literal, so `sqlx` verifies it against the real database schema at
/// compile time.
///
/// A field `#[orm(relation = fk_column)] name: Option<Target>` is a
/// Prisma-style relation, not a column: it stays `None` from every ordinary
/// constructor and is populated only when a `find!`/`find_one!` call asks
/// for it via `include: [name]`, via a real SQL JOIN through `fk_column`
/// (which must itself carry `#[orm(references(Target, ...))]`). A nullable
/// `fk_column` becomes a LEFT JOIN (the relation may be `None`); NOT NULL
/// becomes an INNER JOIN (always `Some`).
#[proc_macro_derive(Table, attributes(orm))]
pub fn derive_table(input: TokenStream) -> TokenStream {
    let item = syn::parse_macro_input!(input as syn::ItemStruct);
    table::expand(&item)
        .unwrap_or_else(syn::Error::into_compile_error)
        .into()
}

/// Marks a fieldless enum as a TEXT-stored database value (snake_case of the
/// variant name). Generates `as_str`/`FromStr`/`Display`/`VARIANTS`, the
/// sqlx `Type`/`Encode`/`Decode` impls and string-based serde impls — do not
/// also derive `Serialize`/`Deserialize` on it.
#[proc_macro_derive(DbEnum, attributes(orm))]
pub fn derive_db_enum(input: TokenStream) -> TokenStream {
    let item = syn::parse_macro_input!(input as syn::ItemEnum);
    db_enum::expand(&item)
        .unwrap_or_else(syn::Error::into_compile_error)
        .into()
}

fn expand_query(input: TokenStream, mode: find::Mode) -> TokenStream {
    let parsed = syn::parse_macro_input!(input as find::QueryInput);
    find::expand(&parsed, &mode)
        .unwrap_or_else(syn::Error::into_compile_error)
        .into()
}

/// `find!(Table, executor, filter [, order_by: ...][, limit: n][, offset: n][, include: [rel, ...]])`
/// → awaitable, yields `sqlx::Result<Vec<Table>>`. Filter grammar: `all`,
/// comparisons, `contains`/`starts_with`, `_opt` variants (empty string /
/// `None` mean "no filter"), `is_null`/`is_not_null`, `&&`, `||`. A
/// comparison value must convert into the column's Rust type
/// (`fse_orm::IntoColumn`), so a mistyped operand is a compile error.
///
/// `include: [field, ...]` eagerly loads Prisma-style relation fields
/// (`#[orm(relation = fk)] field: Option<Target>`) via a real SQL JOIN —
/// still a literal `sqlx::query!` call, so sqlx checks the joined columns
/// too. Not supported on `find_page!`/`count!`/`delete!`.
#[proc_macro]
pub fn find(input: TokenStream) -> TokenStream {
    expand_query(input, find::Mode::All)
}

/// `find_one!(Table, executor, filter [, include: [rel, ...]])` →
/// `sqlx::Result<Option<Table>>`.
#[proc_macro]
pub fn find_one(input: TokenStream) -> TokenStream {
    expand_query(input, find::Mode::One)
}

/// `find_page!(Table, executor, filter [, order_by: ...], page: p, per_page: n)`
/// → `sqlx::Result<Page<Table>>`: one filter definition drives both the
/// COUNT and the LIMIT/OFFSET SELECT. Runs two queries, so pass a pool.
#[proc_macro]
pub fn find_page(input: TokenStream) -> TokenStream {
    expand_query(input, find::Mode::Page)
}

/// `count!(Table, executor, filter)` → `sqlx::Result<i64>`.
#[proc_macro]
pub fn count(input: TokenStream) -> TokenStream {
    expand_query(input, find::Mode::Count)
}

/// `delete!(Table, executor, filter)` → `sqlx::Result<u64>` (rows deleted).
/// `all` is accepted — it deletes every row, so type it deliberately.
#[proc_macro]
pub fn delete(input: TokenStream) -> TokenStream {
    expand_query(input, find::Mode::Delete)
}

/// `update!(Table, executor, filter; col = value, ...)` → `sqlx::Result<u64>`
/// (rows updated). json/enum columns get the same conversions the derive
/// applies. Every value is converted into its field's Rust type through
/// `fse_orm::IntoColumn` before it is bound, so a value of the wrong type
/// (a `String` for an `f64` column) is a compile error — sqlx cannot check
/// SQLite parameter types itself.
#[proc_macro]
pub fn update(input: TokenStream) -> TokenStream {
    let parsed = syn::parse_macro_input!(input as update::UpdateInput);
    update::expand(&parsed)
        .unwrap_or_else(syn::Error::into_compile_error)
        .into()
}

/// `insert!(Table, executor, col = value, ...)` → `sqlx::Result<Table>`, the
/// full inserted row via `RETURNING`. Columns you omit that are nullable or
/// carry `#[orm(default = ...)]` are left out of the INSERT entirely — the
/// column's own SQL `DEFAULT`/implicit `NULL` fills it in, and the returned
/// row (converted through the same codegen `find!` uses) reflects the real
/// value, so a default is never reproduced in Rust. Omitting a NOT NULL
/// column with no default is a compile error. The recognized
/// auto-increment surrogate key (a lone `id: i64` primary key) can never be
/// assigned explicitly. Values are type-checked against their fields like
/// `update!`'s.
#[proc_macro]
pub fn insert(input: TokenStream) -> TokenStream {
    let parsed = syn::parse_macro_input!(input as insert::InsertInput);
    insert::expand(&parsed)
        .unwrap_or_else(syn::Error::into_compile_error)
        .into()
}
