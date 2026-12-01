//! Exercises the dynamic (unchecked) query builder — query shapes composed
//! at runtime, the way an admin list page with user-selected sort and
//! optional filters would.

use std::sync::atomic::{AtomicU64, Ordering};

use fse_orm::insert;
use tests_app::tables::event::Event;
use tests_app::tables::product::{Product, ProductStatus};

static NEXT_DB: AtomicU64 = AtomicU64::new(0);

async fn setup() -> sqlx::SqlitePool {
    let copy = std::env::temp_dir().join(format!(
        "fse-orm-dynamic-{}-{}.db",
        std::process::id(),
        NEXT_DB.fetch_add(1, Ordering::Relaxed),
    ));
    std::fs::copy("db/test.db", &copy).expect("template db from build.rs");
    let options = sqlx::sqlite::SqliteConnectOptions::new()
        .filename(&copy)
        .foreign_keys(true);
    let db = sqlx::SqlitePool::connect_with(options).await.unwrap();

    let event = insert!(Event, &db, name = "Fair".to_string())
        .await
        .unwrap();
    for (slug, name, status, price) in [
        ("blue-shirt", "Blue Shirt", ProductStatus::Published, 20.0),
        ("red-shirt", "Red Shirt", ProductStatus::Published, 25.0),
        ("mug", "Coffee Mug", ProductStatus::Published, 8.0),
        ("old-cap", "Old Cap", ProductStatus::Archived, 5.0),
    ] {
        insert!(
            Product,
            &db,
            slug = slug.to_string(),
            name = name.to_string(),
            event_id = event.id,
            status = status,
            price = price
        )
        .await
        .unwrap();
    }
    db
}

#[tokio::test]
async fn runtime_composed_select() {
    let db = setup().await;

    // The shape is decided at runtime: optional search, user-picked sort.
    let search: Option<&str> = Some("Shirt");
    let sort_param = "price";

    let mut query = Product::find().filter(Product::STATUS.eq(ProductStatus::Published));
    if let Some(s) = search {
        query = query.filter(Product::NAME.contains(s));
    }
    let order = match sort_param {
        "price" => Product::PRICE.desc(),
        _ => Product::CREATED_AT.desc(),
    };
    let shirts = query.order_by(order).fetch_all(&db).await.unwrap();
    assert_eq!(
        shirts.iter().map(|p| p.slug.as_str()).collect::<Vec<_>>(),
        ["red-shirt", "blue-shirt"]
    );

    // FromRow decodes enum and json columns like the checked queries do.
    assert_eq!(shirts[0].status, ProductStatus::Published);
    assert_eq!(shirts[0].dimensions, None);

    // or / in_ / is_not_null / range — the long tail of admin filters.
    let either = Product::find()
        .filter(Product::SLUG.eq("mug").or(Product::SLUG.eq("old-cap")))
        .order_by(Product::ID.asc())
        .fetch_all(&db)
        .await
        .unwrap();
    assert_eq!(either.len(), 2);

    let in_list = Product::find()
        .filter(Product::SLUG.in_(vec!["mug".to_string(), "red-shirt".to_string()]))
        .fetch_all(&db)
        .await
        .unwrap();
    assert_eq!(in_list.len(), 2);
    assert!(
        Product::find()
            .filter(Product::SLUG.in_(Vec::<String>::new()))
            .fetch_all(&db)
            .await
            .unwrap()
            .is_empty()
    );

    let cheap = Product::find()
        .filter(Product::PRICE.lt(10.0))
        .count(&db)
        .await
        .unwrap();
    assert_eq!(cheap, 2);

    let one = Product::find()
        .filter(Product::SLUG.eq("mug"))
        .fetch_optional(&db)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(one.name, "Coffee Mug");
}

/// `Cond::and`/`Cond::or` merge SQL fragments and bind lists by hand
/// (column.rs `combine`) — these assert the grouping actually holds against
/// real rows, including the zero-bind (`is_null`) boundary case.
#[tokio::test]
async fn nested_and_or_conditions_group_correctly() {
    let db = setup().await;
    let slugs = |rows: &[Product]| rows.iter().map(|p| p.slug.clone()).collect::<Vec<_>>();

    // status = published AND (slug = mug OR slug = old-cap): the OR must stay
    // grouped — ungrouped precedence would also match the archived old-cap.
    let rows = Product::find()
        .filter(Product::STATUS.eq(ProductStatus::Published))
        .filter(Product::SLUG.eq("mug").or(Product::SLUG.eq("old-cap")))
        .fetch_all(&db)
        .await
        .unwrap();
    assert_eq!(slugs(&rows), ["mug"]);

    // slug = old-cap OR (status = published AND price < 10).
    let rows = Product::find()
        .filter(
            Product::SLUG.eq("old-cap").or(Product::STATUS
                .eq(ProductStatus::Published)
                .and(Product::PRICE.lt(10.0))),
        )
        .order_by(Product::ID.asc())
        .fetch_all(&db)
        .await
        .unwrap();
    assert_eq!(slugs(&rows), ["mug", "old-cap"]);

    // A zero-bind condition (is_null) merged with a bound one — every product
    // has description NULL, so the OR arm is what matches.
    let rows = Product::find()
        .filter(Product::DESCRIPTION.is_null().or(Product::PRICE.gt(1000.0)))
        .fetch_all(&db)
        .await
        .unwrap();
    assert_eq!(rows.len(), 4);

    // ...and the mirror image, bound OR zero-bind.
    let rows = Product::find()
        .filter(
            Product::PRICE
                .gt(1000.0)
                .or(Product::DESCRIPTION.is_not_null()),
        )
        .fetch_all(&db)
        .await
        .unwrap();
    assert!(rows.is_empty());
}

#[tokio::test]
async fn pagination_and_writes() {
    let db = setup().await;

    let page = Product::find()
        .filter(Product::STATUS.eq(ProductStatus::Published))
        .order_by(Product::NAME.asc())
        .fetch_page(&db, 2, 2)
        .await
        .unwrap();
    assert_eq!(page.total, 3);
    assert_eq!(page.rows.len(), 1);
    assert_eq!(page.rows[0].name, "Red Shirt");

    // Dynamic partial update.
    let updated = Product::update_set()
        .set(Product::PRICE, 9.5)
        .set(Product::STATUS, ProductStatus::Draft)
        .filter(Product::SLUG.eq("mug"))
        .execute(&db)
        .await
        .unwrap();
    assert_eq!(updated, 1);
    let mug = Product::find()
        .filter(Product::SLUG.eq("mug"))
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(mug.price, 9.5);
    assert_eq!(mug.status, ProductStatus::Draft);

    // set() without filter is an error only when there is nothing to set.
    let err = Product::update_set()
        .filter(Product::ID.eq(1i64))
        .execute(&db)
        .await;
    assert!(err.is_err());

    // Dynamic delete.
    let deleted = Product::delete_where()
        .filter(Product::STATUS.eq(ProductStatus::Archived))
        .execute(&db)
        .await
        .unwrap();
    assert_eq!(deleted, 1);
    assert_eq!(Product::find().count(&db).await.unwrap(), 3);
}

/// An UPDATE/DELETE whose filters all ended up absent (the runtime-composed
/// case: every `if` skipped) must fail, not hit every row.
#[tokio::test]
async fn unfiltered_writes_need_all_rows() {
    let db = setup().await;

    let search: Option<&str> = None;
    let mut update = Product::update_set().set(Product::PRICE, 0.0);
    if let Some(slug) = search {
        update = update.filter(Product::SLUG.eq(slug));
    }
    let err = update.execute(&db).await.unwrap_err();
    assert!(matches!(err, sqlx::Error::InvalidArgument(_)), "{err:?}");
    assert!(err.to_string().contains(".all_rows()"), "{err}");

    let mut delete = Product::delete_where();
    if let Some(slug) = search {
        delete = delete.filter(Product::SLUG.eq(slug));
    }
    let err = delete.execute(&db).await.unwrap_err();
    assert!(matches!(err, sqlx::Error::InvalidArgument(_)), "{err:?}");

    // Nothing was touched.
    assert_eq!(Product::find().count(&db).await.unwrap(), 4);
    assert_eq!(
        Product::find()
            .filter(Product::PRICE.eq(0.0))
            .count(&db)
            .await
            .unwrap(),
        0
    );

    // Explicitly requested, it runs over every row.
    let updated = Product::update_set()
        .set(Product::ACTIVE, false)
        .all_rows()
        .execute(&db)
        .await
        .unwrap();
    assert_eq!(updated, 4);
    // all_rows() with a filter still filters.
    let deleted = Product::delete_where()
        .all_rows()
        .filter(Product::SLUG.eq("mug"))
        .execute(&db)
        .await
        .unwrap();
    assert_eq!(deleted, 1);
    let deleted = Product::delete_where()
        .all_rows()
        .execute(&db)
        .await
        .unwrap();
    assert_eq!(deleted, 3);
}

/// `col IN (SELECT …)`: the subquery keeps its filters' binds in textual
/// order between the outer query's, and composes with `or`, `count`,
/// pagination and the write builders like any other condition.
#[tokio::test]
async fn subquery_conditions() {
    let db = setup().await;
    // A second event whose only product is a cheap published one.
    let market = insert!(Event, &db, name = "Market".to_string())
        .await
        .unwrap();
    insert!(
        Product,
        &db,
        slug = "pin".to_string(),
        name = "Pin".to_string(),
        event_id = market.id,
        status = ProductStatus::Published,
        price = 2.0
    )
    .await
    .unwrap();
    let names = |rows: &[Event]| rows.iter().map(|e| e.name.clone()).collect::<Vec<_>>();

    // Events with a published product under 5: a bind inside the subquery.
    let cheap = Event::find()
        .filter(
            Event::ID.in_query(
                Product::find()
                    .filter(Product::STATUS.eq(ProductStatus::Published))
                    .filter(Product::PRICE.lt(5.0))
                    .column(Product::EVENT_ID),
            ),
        )
        .fetch_all(&db)
        .await
        .unwrap();
    assert_eq!(names(&cheap), ["Market"]);

    // Binds before, inside and after the subquery stay in their places.
    let rows = Event::find()
        .filter(Event::NAME.ne("nobody"))
        .filter(
            Event::ID
                .in_query(
                    Product::find()
                        .filter(Product::SLUG.in_(["mug".to_string(), "old-cap".to_string()]))
                        .column(Product::EVENT_ID),
                )
                .or(Event::NAME.eq("Market")),
        )
        .filter(Event::NAME.starts_with("F").or(Event::NAME.eq("Market")))
        .order_by(Event::NAME.asc())
        .fetch_all(&db)
        .await
        .unwrap();
    assert_eq!(names(&rows), ["Fair", "Market"]);

    // An empty `in_` inside the subquery matches nothing.
    let none = Event::find()
        .filter(
            Event::ID.in_query(
                Product::find()
                    .filter(Product::ID.in_([]))
                    .column(Product::EVENT_ID),
            ),
        )
        .count(&db)
        .await
        .unwrap();
    assert_eq!(none, 0);

    // Order and limit are kept: only the event of the priciest product.
    let top = Event::find()
        .filter(
            Event::ID.in_query(
                Product::find()
                    .order_by(Product::PRICE.desc())
                    .limit(1)
                    .column(Product::EVENT_ID),
            ),
        )
        .fetch_page(&db, 1, 10)
        .await
        .unwrap();
    assert_eq!((top.total, names(&top.rows)), (1, vec!["Fair".to_string()]));

    // The write builders take it too.
    let archived = Product::update_set()
        .set(Product::STATUS, ProductStatus::Archived)
        .filter(
            Product::EVENT_ID.in_query(
                Event::find()
                    .filter(Event::NAME.eq("Market"))
                    .column(Event::ID),
            ),
        )
        .execute(&db)
        .await
        .unwrap();
    assert_eq!(archived, 1);
    let deleted = Product::delete_where()
        .filter(
            Product::EVENT_ID.in_query(
                Event::find()
                    .filter(Event::NAME.eq("Market"))
                    .column(Event::ID),
            ),
        )
        .execute(&db)
        .await
        .unwrap();
    assert_eq!(deleted, 1);
}
