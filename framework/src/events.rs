//! In-process events: how modules react to each other without depending on
//! each other. Any `'static` type is an event; [`emit`] awaits every
//! listener of its type, in a stable order (by the listener's path):
//!
//! ```ignore
//! // the Ecommerce module
//! pub struct OrderPlaced { pub order_id: i64, pub customer_id: i64 }
//! events::emit(&data.db, &OrderPlaced { order_id, customer_id }).await?;
//!
//! // a bridge module depending on Ecommerce and CRM
//! #[on_event]
//! async fn log_purchase(event: &OrderPlaced, db: &Db) -> AppResult<()> {
//!     insert!(Activity, db, contact_id = event.customer_id, kind = "purchase".into()).await?;
//!     Ok(())
//! }
//! ```
//!
//! Listeners register through `inventory`, like `#[model]` structs — a
//! linked (enabled) module's listeners are active with no wiring, and an
//! event nobody listens to costs one lookup. They run in the emitter's task
//! on the same pool (not in a transaction); the first error stops the rest
//! and is returned to the emitter.
//!
//! The generated CRUD emits [`RowSaved`] and [`RowDeleted`] for every
//! `#[model]`, so a module can follow another module's records without
//! that module emitting anything.

use std::any::{Any, TypeId};
use std::sync::LazyLock;

use crate::error::AppResult;
use crate::models::{BoxFuture, Db};

/// One `#[on_event]` function, as the macro submits it.
pub struct Listener {
    /// The event type it takes.
    pub event: fn() -> TypeId,
    /// `module::path::function` — the order listeners run in.
    pub name: &'static str,
    pub run: for<'a> fn(&'a (dyn Any + Send + Sync), &'a Db) -> BoxFuture<'a, AppResult<()>>,
}

inventory::collect!(Listener);

static LISTENERS: LazyLock<Vec<&'static Listener>> = LazyLock::new(|| {
    let mut listeners: Vec<&'static Listener> = inventory::iter::<Listener>().collect();
    listeners.sort_by_key(|l| l.name);
    listeners
});

/// Runs every listener of `E` with `event`.
///
/// # Errors
///
/// The first listener error; later listeners don't run.
pub async fn emit<E: Any + Send + Sync>(db: &Db, event: &E) -> AppResult<()> {
    let id = TypeId::of::<E>();
    for listener in LISTENERS.iter().filter(|l| (l.event)() == id) {
        (listener.run)(event, db).await?;
    }
    Ok(())
}

/// The names of `E`'s listeners, in the order they run.
#[must_use]
pub fn listeners_of<E: Any>() -> Vec<&'static str> {
    let id = TypeId::of::<E>();
    LISTENERS
        .iter()
        .filter(|l| (l.event)() == id)
        .map(|l| l.name)
        .collect()
}

/// A row of a `#[model]` was created or updated through the generated CRUD
/// (after the model's `after_save` hook).
#[derive(Debug, Clone)]
pub struct RowSaved {
    /// The model's table (`"orders"`).
    pub table: &'static str,
    pub id: i64,
    pub created: bool,
    /// Who saved it.
    pub user_id: i64,
}

/// A row of a `#[model]` was deleted through the generated CRUD (after the
/// model's `after_delete` hook).
#[derive(Debug, Clone)]
pub struct RowDeleted {
    pub table: &'static str,
    pub id: i64,
    pub user_id: i64,
}
