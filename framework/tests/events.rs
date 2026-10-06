//! `emit` runs every `#[on_event]` listener of the event's type — listeners
//! can live in any crate (module) — in their path order, and stops at the
//! first error.

#![deny(warnings)]

use std::sync::Mutex;

use full_stack_engine::events::{self, emit};
use full_stack_engine::models::{AppError, AppResult, Db};
use full_stack_engine::on_event;

static LOG: Mutex<Vec<String>> = Mutex::new(Vec::new());

struct OrderPlaced {
    total: i64,
}

struct Unheard;

/// Stands in for a module's listener.
mod crm {
    use super::*;

    #[on_event]
    pub async fn remember_customer(event: &OrderPlaced, _db: &Db) -> AppResult<()> {
        LOG.lock().unwrap().push(format!("crm {}", event.total));
        Ok(())
    }
}

/// Stands in for another module's.
mod loyalty {
    use super::*;

    #[on_event]
    pub async fn award_points(event: &OrderPlaced, _db: &Db) -> AppResult<()> {
        if event.total < 0 {
            return Err(AppError::BadRequest("negative".into()));
        }
        LOG.lock().unwrap().push(format!("loyalty {}", event.total));
        Ok(())
    }

    #[on_event]
    pub async fn zz_after(event: &OrderPlaced, _db: &Db) -> AppResult<()> {
        LOG.lock().unwrap().push(format!("after {}", event.total));
        Ok(())
    }
}

#[actix_web::test]
async fn listeners_run_in_order_and_stop_at_an_error() {
    let db = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
    assert_eq!(
        events::listeners_of::<OrderPlaced>(),
        [
            "events::crm::remember_customer",
            "events::loyalty::award_points",
            "events::loyalty::zz_after",
        ]
    );

    emit(&db, &OrderPlaced { total: 5 }).await.unwrap();
    assert_eq!(*LOG.lock().unwrap(), ["crm 5", "loyalty 5", "after 5"]);

    LOG.lock().unwrap().clear();
    let err = emit(&db, &OrderPlaced { total: -1 }).await.unwrap_err();
    assert!(matches!(err, AppError::BadRequest(_)));
    assert_eq!(
        *LOG.lock().unwrap(),
        ["crm -1"],
        "later listeners don't run"
    );

    // An event nobody listens to is fine.
    emit(&db, &Unheard).await.unwrap();
}
