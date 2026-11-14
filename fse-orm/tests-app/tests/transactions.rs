//! `fse_orm::begin_immediate` against a real file database: a read-then-
//! write transaction must not fail just because another connection wrote
//! in between, which is exactly what a deferred `BEGIN` does.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use fse_orm::{count, insert};
use tests_app::tables::event::Event;

static NEXT_DB: AtomicU64 = AtomicU64::new(0);

async fn setup() -> sqlx::SqlitePool {
    let copy = std::env::temp_dir().join(format!(
        "fse-orm-tx-{}-{}.db",
        std::process::id(),
        NEXT_DB.fetch_add(1, Ordering::Relaxed),
    ));
    std::fs::copy("db/test.db", &copy).expect("template db from build.rs");
    let options = sqlx::sqlite::SqliteConnectOptions::new()
        .filename(&copy)
        .journal_mode(sqlx::sqlite::SqliteJournalMode::Wal)
        .busy_timeout(Duration::from_secs(5));
    sqlx::SqlitePool::connect_with(options).await.unwrap()
}

#[tokio::test]
async fn deferred_read_then_write_fails_after_a_concurrent_write() {
    let db = setup().await;
    insert!(Event, &db, name = "a").await.unwrap();

    let mut tx = db.begin().await.unwrap();
    count!(Event, &mut *tx, all).await.unwrap();
    // Another connection writes while the transaction only holds a read
    // snapshot...
    insert!(Event, &db, name = "b").await.unwrap();
    // ...so it can't become a writer: SQLITE_BUSY, despite busy_timeout.
    let err = insert!(Event, &mut *tx, name = "c").await.unwrap_err();
    assert!(err.to_string().contains("database is locked"), "{err}");
}

#[tokio::test]
async fn immediate_read_then_write_waits_its_turn() {
    let db = setup().await;
    insert!(Event, &db, name = "a").await.unwrap();

    let mut tx = fse_orm::begin_immediate(&db).await.unwrap();
    let seen = count!(Event, &mut *tx, all).await.unwrap();

    // The concurrent writer now waits for the transaction instead.
    let other = {
        let db = db.clone();
        tokio::spawn(async move { insert!(Event, &db, name = "b").await })
    };
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(!other.is_finished(), "the other writer must wait");

    insert!(Event, &mut *tx, name = "c").await.unwrap();
    assert_eq!(count!(Event, &mut *tx, all).await.unwrap(), seen + 1);
    tx.commit().await.unwrap();

    other.await.unwrap().unwrap();
    assert_eq!(count!(Event, &db, all).await.unwrap(), 3);
}
