//! Every value a checked macro binds is converted into its field's Rust
//! type first (`fse_orm::IntoColumn`) — sqlx cannot type-check SQLite
//! parameters itself, so without that a `String` for an `f64` column would
//! compile and store TEXT in a REAL column, breaking every later read of the
//! row. The wrong types are compile errors (see the `compile_fail` examples
//! on `fse_orm::IntoColumn`); these are the forms that stay accepted, run
//! for real so what they store reads back as the struct's own types.

use std::sync::atomic::{AtomicU64, Ordering};

use fse_orm::{count, find, find_one, insert, update};
use tests_app::tables::event::Event;
use tests_app::tables::product::{Product, ProductStatus};
use tests_app::tables::review::Review;

static NEXT_DB: AtomicU64 = AtomicU64::new(0);

async fn setup() -> sqlx::SqlitePool {
    let copy = std::env::temp_dir().join(format!(
        "fse-orm-typed-{}-{}.db",
        std::process::id(),
        NEXT_DB.fetch_add(1, Ordering::Relaxed),
    ));
    std::fs::copy("db/test.db", &copy).expect("template db from build.rs");
    let options = sqlx::sqlite::SqliteConnectOptions::new()
        .filename(&copy)
        .foreign_keys(true);
    sqlx::SqlitePool::connect_with(options).await.unwrap()
}

#[tokio::test]
async fn borrowed_literal_and_widened_values_are_accepted() {
    let db = setup().await;
    let name = String::from("Fair");

    // `&String` for a String column.
    let event = insert!(Event, &db, name = &name).await.unwrap();
    assert_eq!(event.name, "Fair");

    // `&str` for String and Option<String>, an integer literal for f64,
    // an `i32` for i64, `Some(&str)` and a plain value for Option<_>.
    let event_id_i32 = i32::try_from(event.id).unwrap();
    let product = insert!(
        Product,
        &db,
        slug = "mug",
        name = "Mug",
        description = "ceramic",
        price = 8,
        event_id = event_id_i32,
        status = ProductStatus::Published
    )
    .await
    .unwrap();
    assert_eq!(product.price, 8.0);
    assert_eq!(product.description.as_deref(), Some("ceramic"));

    // Literal `None` (no turbofish needed) and `Some(&str)` on update.
    update!(Product, &db, id == product.id; description = None, name = "Big Mug")
        .await
        .unwrap();
    let mug = Product::fetch(&db, product.id).await.unwrap().unwrap();
    assert_eq!(mug.description, None);
    assert_eq!(mug.name, "Big Mug");
    update!(Product, &db, id == product.id; description = Some("blue"))
        .await
        .unwrap();
    let description: Option<&str> = Some("glazed");
    update!(Product, &db, id == product.id; description = description)
        .await
        .unwrap();
    assert_eq!(
        Product::fetch(&db, product.id)
            .await
            .unwrap()
            .unwrap()
            .description
            .as_deref(),
        Some("glazed")
    );

    // Nullable integer column: plain value, `Some`, `None`.
    let review = insert!(Review, &db, product_id = product.id, rating = 5)
        .await
        .unwrap();
    assert_eq!(review.product_id, Some(product.id));
    update!(Review, &db, id == review.id; product_id = None, comment = Some("ok".to_string()))
        .await
        .unwrap();
    let review = Review::fetch(&db, review.id).await.unwrap().unwrap();
    assert_eq!(review.product_id, None);
    assert_eq!(review.comment.as_deref(), Some("ok"));
}

#[tokio::test]
async fn filter_operands_take_the_column_type() {
    let db = setup().await;
    let event = insert!(Event, &db, name = "Fair").await.unwrap();
    for (slug, price) in [("mug", 8.0), ("cap", 5.0)] {
        insert!(
            Product,
            &db,
            slug = slug,
            name = slug,
            price = price,
            event_id = event.id,
            description = format!("{slug} description")
        )
        .await
        .unwrap();
    }

    let slug = String::from("mug");
    assert!(
        find_one!(Product, &db, slug == &slug)
            .await
            .unwrap()
            .is_some()
    );
    assert!(
        find_one!(Product, &db, slug == slug.as_str())
            .await
            .unwrap()
            .is_some()
    );
    // An integer literal against a REAL column, a float against it too.
    assert_eq!(count!(Product, &db, price > 6).await.unwrap(), 1);
    assert_eq!(count!(Product, &db, price < 6.5).await.unwrap(), 1);
    // A comparison on a nullable column takes the inner type.
    assert_eq!(
        count!(Product, &db, description == "cap description")
            .await
            .unwrap(),
        1
    );
    // Enum comparisons bind the stored text.
    assert_eq!(
        count!(Product, &db, status == ProductStatus::Draft)
            .await
            .unwrap(),
        2
    );

    // `_opt` operands: `Option<&str>` on a String column, literal `None`,
    // `Some(literal)`, and `Option<enum>`.
    let wanted: Option<&str> = Some("cap");
    assert_eq!(
        find!(Product, &db, slug.eq_opt(wanted))
            .await
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        find!(Product, &db, slug.eq_opt(None)).await.unwrap().len(),
        2
    );
    assert_eq!(
        find!(Product, &db, price.gte_opt(Some(6)))
            .await
            .unwrap()
            .len(),
        1
    );
    let status: Option<ProductStatus> = Some(ProductStatus::Published);
    assert_eq!(
        find!(Product, &db, status.eq_opt(status))
            .await
            .unwrap()
            .len(),
        0
    );
    assert_eq!(
        find!(Product, &db, description.eq_opt(Some("mug description")))
            .await
            .unwrap()
            .len(),
        1
    );
}
