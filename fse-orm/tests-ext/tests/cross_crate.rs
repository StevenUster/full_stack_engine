//! Queries across crates work exactly like within one: this crate inserts
//! and counts tests-app's `Event`, and loads it into its own `Booking`
//! through `include:`.

use fse_orm::{count, find, find_one, insert};
use tests_app::tables::event::Event;
use tests_ext::tables::booking::Booking;

#[tokio::test]
async fn another_crates_tables_are_queried_and_joined_like_local_ones() {
    let copy = std::env::temp_dir().join(format!("fse-orm-ext-{}.db", std::process::id()));
    std::fs::copy("db/test.db", &copy).expect("template db from build.rs");
    let options = sqlx::sqlite::SqliteConnectOptions::new()
        .filename(&copy)
        .foreign_keys(true);
    let db = sqlx::SqlitePool::connect_with(options).await.unwrap();

    let event = insert!(Event, &db, name = "Fair".to_string())
        .await
        .unwrap();
    insert!(Booking, &db, event_id = event.id, seats = 3i64)
        .await
        .unwrap();
    assert_eq!(count!(Event, &db, name == "Fair").await.unwrap(), 1);

    let booking = find_one!(Booking, &db, seats == 3, include: [event])
        .await
        .unwrap()
        .unwrap();
    assert_eq!(booking.event.unwrap().name, "Fair");
    let all = find!(Booking, &db, all, include: [event]).await.unwrap();
    assert_eq!(all.len(), 1);

    // The foreign key is real: deleting the event cascades.
    sqlx::query("DELETE FROM events")
        .execute(&db)
        .await
        .unwrap();
    assert_eq!(count!(Booking, &db, all).await.unwrap(), 0);

    db.close().await;
    let _ = std::fs::remove_file(copy);
}
