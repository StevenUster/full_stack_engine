//! Integration tests for the migrate flow: real temp projects, real SQLite
//! databases, the full generate → apply → evolve cycle.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use fse_cli::migrate::{MigrateOpts, run};

static NEXT: AtomicU64 = AtomicU64::new(0);

fn project(tables: &[(&str, &str)]) -> (PathBuf, MigrateOpts) {
    let root = std::env::temp_dir().join(format!(
        "fse-cli-test-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed),
    ));
    write_tables(&root, tables);
    let opts = MigrateOpts {
        assume_yes: true,
        no_prepare: true,
        database_url: Some(format!("sqlite://{}", root.join("app.db").display())),
        ..MigrateOpts::default()
    };
    (root, opts)
}

fn write_tables(root: &Path, tables: &[(&str, &str)]) {
    let dir = root.join("src/tables");
    fs::create_dir_all(&dir).unwrap();
    for (name, code) in tables {
        fs::write(dir.join(name), code).unwrap();
    }
}

fn migration_files(root: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(root.join("migrations"))
        .map(|it| {
            it.map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default();
    names.sort();
    names
}

async fn table_columns(opts: &MigrateOpts, table: &str) -> Vec<String> {
    let pool = sqlx::SqlitePool::connect(opts.database_url.as_deref().unwrap())
        .await
        .unwrap();
    let rows: Vec<(String,)> =
        sqlx::query_as(&format!("SELECT name FROM pragma_table_info('{table}')"))
            .fetch_all(&pool)
            .await
            .unwrap();
    pool.close().await;
    rows.into_iter().map(|r| r.0).collect()
}

const EVENT: &str = "
#[derive(Table)]
pub struct Event {
    pub id: i64,
    pub name: String,
}
";

const EVENT_WITH_LOCATION: &str = "
#[derive(Table)]
pub struct Event {
    pub id: i64,
    pub name: String,
    pub location: Option<String>,
}
";

#[tokio::test]
async fn generates_applies_and_stays_idempotent() {
    let (root, opts) = project(&[("event.rs", EVENT)]);

    // First run: creates the table.
    let out = run(&root, &opts).await.unwrap();
    let generated = out.generated.expect("migration generated");
    assert!(
        generated
            .file_name()
            .unwrap()
            .to_string_lossy()
            .ends_with("_create_events.sql")
    );
    assert!(root.join(".fse/schema.json").exists());
    assert_eq!(table_columns(&opts, "events").await, ["id", "name"]);

    // Second run with no changes: nothing generated, nothing breaks.
    let out = run(&root, &opts).await.unwrap();
    assert!(out.generated.is_none());
    assert_eq!(migration_files(&root).len(), 1);

    // Evolve the struct: plain ALTER migration, applied.
    write_tables(&root, &[("event.rs", EVENT_WITH_LOCATION)]);
    let out = run(&root, &opts).await.unwrap();
    let sql = fs::read_to_string(out.generated.unwrap()).unwrap();
    assert_eq!(
        sql,
        "ALTER TABLE \"events\" ADD COLUMN \"location\" TEXT;\n"
    );
    assert_eq!(migration_files(&root).len(), 2);
    assert_eq!(
        table_columns(&opts, "events").await,
        ["id", "name", "location"]
    );
}

#[tokio::test]
async fn manual_edit_flow_applies_only_after_rerun() {
    let (root, opts) = project(&[("event.rs", EVENT)]);
    run(&root, &opts).await.unwrap();

    // A new NOT NULL column without default needs a hand-written backfill.
    write_tables(
        &root,
        &[(
            "event.rs",
            "
#[derive(Table)]
pub struct Event {
    pub id: i64,
    pub name: String,
    pub slug: String,
}
",
        )],
    );
    let out = run(&root, &opts).await.unwrap();
    assert!(out.needs_manual_edit);
    let file = out.generated.unwrap();
    let sql = fs::read_to_string(&file).unwrap();
    assert!(sql.contains("TODO"));
    // Not applied yet: the database still has the old shape.
    assert_eq!(table_columns(&opts, "events").await, ["id", "name"]);

    // Rerunning without editing it fails — even here, where the table is
    // empty and a NULL backfill would have slipped through — and leaves the
    // user's file alone.
    let err = run(&root, &opts).await.unwrap_err();
    assert!(format!("{err:?}").contains("fse_todo"), "got: {err:?}");
    assert!(file.exists());
    assert_eq!(table_columns(&opts, "events").await, ["id", "name"]);

    // Edit the TODO the way a user would, then rerun: applied, no new file.
    fs::write(
        &file,
        sql.replace("fse_todo('backfill NOT NULL column slug')", "name"),
    )
    .unwrap();
    let out = run(&root, &opts).await.unwrap();
    assert!(out.generated.is_none());
    assert_eq!(table_columns(&opts, "events").await, ["id", "name", "slug"]);
}

#[tokio::test]
async fn required_columns_contract_is_enforced() {
    let (root, opts) = project(&[("event.rs", EVENT)]);
    fs::write(
        root.join("fse.toml"),
        "[orm.required_columns]\nusers = [\"id\", \"email\", \"password\"]\n",
    )
    .unwrap();

    // No users table at all.
    let err = run(&root, &opts).await.unwrap_err();
    assert!(err.to_string().contains("`users` table"), "got: {err}");

    // Users table present but missing a required column.
    write_tables(
        &root,
        &[(
            "user.rs",
            "
#[derive(Table)]
pub struct User {
    pub id: i64,
    pub email: String,
}
",
        )],
    );
    let err = run(&root, &opts).await.unwrap_err();
    assert!(err.to_string().contains("`password`"), "got: {err}");
}

#[tokio::test]
async fn table_rebuild_preserves_child_rows_behind_cascade_fk() {
    const PRODUCT_CASCADE: &str = "
#[derive(Table)]
pub struct Product {
    pub id: i64,
    pub name: String,
    #[orm(references(Event, on_delete = cascade))]
    pub event_id: i64,
}
";
    const EVENT_UNIQUE_NAME: &str = "
#[derive(Table)]
pub struct Event {
    pub id: i64,
    #[orm(unique)]
    pub name: String,
}
";

    let (root, opts) = project(&[("event.rs", EVENT), ("product.rs", PRODUCT_CASCADE)]);
    run(&root, &opts).await.unwrap();

    // Insert a parent and a child the way the app would (FK enforcement on —
    // the sqlx default).
    let pool = sqlx::SqlitePool::connect(opts.database_url.as_deref().unwrap())
        .await
        .unwrap();
    sqlx::query("INSERT INTO events (name) VALUES ('fair')")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO products (name, event_id) VALUES ('mug', 1)")
        .execute(&pool)
        .await
        .unwrap();
    pool.close().await;

    // Adding UNIQUE to an existing column cannot be expressed with ALTER
    // TABLE, so events is rebuilt (create new shape, copy rows, DROP the old
    // table, rename). That DROP must not fire products' ON DELETE CASCADE.
    write_tables(&root, &[("event.rs", EVENT_UNIQUE_NAME)]);
    run(&root, &opts).await.unwrap();

    let pool = sqlx::SqlitePool::connect(opts.database_url.as_deref().unwrap())
        .await
        .unwrap();
    let events: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM events")
        .fetch_one(&pool)
        .await
        .unwrap();
    let products: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM products")
        .fetch_one(&pool)
        .await
        .unwrap();
    pool.close().await;
    assert_eq!(events, 1);
    assert_eq!(
        products, 1,
        "rebuilding a parent table must not cascade-delete child rows"
    );
}

#[tokio::test]
async fn table_rebuild_succeeds_behind_restrict_fk() {
    const PRODUCT_RESTRICT: &str = "
#[derive(Table)]
pub struct Product {
    pub id: i64,
    pub name: String,
    #[orm(references(Event, on_delete = restrict))]
    pub event_id: i64,
}
";
    const EVENT_UNIQUE_NAME: &str = "
#[derive(Table)]
pub struct Event {
    pub id: i64,
    #[orm(unique)]
    pub name: String,
}
";

    let (root, opts) = project(&[("event.rs", EVENT), ("product.rs", PRODUCT_RESTRICT)]);
    run(&root, &opts).await.unwrap();

    let pool = sqlx::SqlitePool::connect(opts.database_url.as_deref().unwrap())
        .await
        .unwrap();
    sqlx::query("INSERT INTO events (name) VALUES ('fair')")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO products (name, event_id) VALUES ('mug', 1)")
        .execute(&pool)
        .await
        .unwrap();
    pool.close().await;

    // With ON DELETE RESTRICT the rebuild's DROP TABLE must not fail the
    // migration: FK enforcement is off while migrations run.
    write_tables(&root, &[("event.rs", EVENT_UNIQUE_NAME)]);
    run(&root, &opts).await.unwrap();

    let pool = sqlx::SqlitePool::connect(opts.database_url.as_deref().unwrap())
        .await
        .unwrap();
    let products: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM products")
        .fetch_one(&pool)
        .await
        .unwrap();
    pool.close().await;
    assert_eq!(products, 1);
}

#[tokio::test]
async fn dry_run_writes_nothing() {
    let (root, mut opts) = project(&[("event.rs", EVENT)]);
    opts.dry_run = true;
    let out = run(&root, &opts).await.unwrap();
    assert!(out.generated.is_none());
    assert!(!root.join("migrations").exists());
    assert!(!root.join(".fse").exists());
    assert!(!root.join("app.db").exists());
}

async fn pool(opts: &MigrateOpts) -> sqlx::SqlitePool {
    sqlx::SqlitePool::connect(opts.database_url.as_deref().unwrap())
        .await
        .unwrap()
}

async fn exec(opts: &MigrateOpts, sql: &str) {
    let pool = pool(opts).await;
    sqlx::query(sql).execute(&pool).await.unwrap();
    pool.close().await;
}

async fn strings(opts: &MigrateOpts, sql: &str) -> Vec<String> {
    let pool = pool(opts).await;
    let rows: Vec<(String,)> = sqlx::query_as(sql).fetch_all(&pool).await.unwrap();
    pool.close().await;
    rows.into_iter().map(|r| r.0).collect()
}

const EVENT_UNIQUE_NAME: &str = "
#[derive(Table)]
pub struct Event {
    pub id: i64,
    #[orm(unique)]
    pub name: String,
}
";

#[tokio::test]
async fn failed_apply_undoes_the_generated_migration() {
    let (root, opts) = project(&[("event.rs", EVENT)]);
    run(&root, &opts).await.unwrap();
    let snapshot = fs::read_to_string(root.join(".fse/schema.json")).unwrap();
    exec(&opts, "INSERT INTO events (name) VALUES ('fair'), ('fair')").await;

    // Making `name` unique over duplicate rows fails to apply: nothing is
    // left behind that claims otherwise.
    write_tables(&root, &[("event.rs", EVENT_UNIQUE_NAME)]);
    let err = run(&root, &opts).await.unwrap_err();
    assert!(format!("{err:?}").contains("UNIQUE"), "got: {err:?}");
    assert_eq!(migration_files(&root).len(), 1, "generated file removed");
    assert_eq!(
        fs::read_to_string(root.join(".fse/schema.json")).unwrap(),
        snapshot,
        "snapshot restored"
    );

    // Fix the data and rerun: the migration is generated again and applied.
    exec(&opts, "DELETE FROM events WHERE id = 2").await;
    let out = run(&root, &opts).await.unwrap();
    let sql = fs::read_to_string(out.generated.unwrap()).unwrap();
    assert!(sql.contains("-- events(name) becomes UNIQUE"), "{sql}");
    assert_eq!(migration_files(&root).len(), 2);
    let err = {
        let pool = pool(&opts).await;
        let err = sqlx::query("INSERT INTO events (name) VALUES ('fair')")
            .execute(&pool)
            .await
            .unwrap_err();
        pool.close().await;
        err
    };
    assert!(err.to_string().contains("UNIQUE"));

    // Reverting the struct after a failure diffs against the real schema
    // too: no migration at all.
    let (root, opts) = project(&[("event.rs", EVENT)]);
    run(&root, &opts).await.unwrap();
    exec(&opts, "INSERT INTO events (name) VALUES ('fair'), ('fair')").await;
    write_tables(&root, &[("event.rs", EVENT_UNIQUE_NAME)]);
    let _ = run(&root, &opts).await.unwrap_err();
    write_tables(&root, &[("event.rs", EVENT)]);
    let out = run(&root, &opts).await.unwrap();
    assert!(out.generated.is_none());
}

#[tokio::test]
async fn rebuild_never_reuses_ids_of_deleted_rows() {
    let (root, opts) = project(&[("event.rs", EVENT)]);
    run(&root, &opts).await.unwrap();
    exec(
        &opts,
        "INSERT INTO events (name) VALUES ('a'), ('b'), ('c')",
    )
    .await;
    exec(&opts, "DELETE FROM events WHERE id = 3").await;

    write_tables(&root, &[("event.rs", EVENT_UNIQUE_NAME)]);
    let out = run(&root, &opts).await.unwrap();
    assert!(
        fs::read_to_string(out.generated.unwrap())
            .unwrap()
            .contains("CREATE TABLE \"events_new\"")
    );

    let pool = pool(&opts).await;
    let id: i64 = sqlx::query_scalar("INSERT INTO events (name) VALUES ('d') RETURNING id")
        .fetch_one(&pool)
        .await
        .unwrap();
    pool.close().await;
    assert_eq!(
        id, 4,
        "id 3 belonged to a deleted row and must stay retired"
    );
}

#[tokio::test]
async fn columns_sqlite_cannot_drop_in_place_are_dropped() {
    const RUN: &str = "
#[derive(Table)]
pub struct Run {
    pub id: i64,
    pub name: String,
}
";
    const REGISTRATION: &str = "
#[derive(Table)]
#[orm(unique(user_id, run_id))]
#[orm(index(user_id, note))]
pub struct Registration {
    pub id: i64,
    pub user_id: i64,
    #[orm(references(Run, on_delete = cascade))]
    pub run_id: i64,
    pub note: Option<String>,
}
";
    let (root, opts) = project(&[("run.rs", RUN), ("registration.rs", REGISTRATION)]);
    run(&root, &opts).await.unwrap();
    exec(&opts, "INSERT INTO runs (name) VALUES ('relay')").await;
    exec(
        &opts,
        "INSERT INTO registrations (user_id, run_id, note) VALUES (7, 1, 'hi')",
    )
    .await;

    // A column in a composite index: the index is dropped first.
    let without_note = REGISTRATION
        .replace("#[orm(index(user_id, note))]\n", "")
        .replace("    pub note: Option<String>,\n", "");
    write_tables(&root, &[("registration.rs", &without_note)]);
    run(&root, &opts).await.unwrap();
    assert_eq!(
        table_columns(&opts, "registrations").await,
        ["id", "user_id", "run_id"]
    );

    // A foreign-key column that is also in a composite unique: rebuilt.
    let without_run = without_note
        .replace("#[orm(unique(user_id, run_id))]\n", "")
        .replace(
            "    #[orm(references(Run, on_delete = cascade))]\n    pub run_id: i64,\n",
            "",
        );
    write_tables(&root, &[("registration.rs", &without_run)]);
    run(&root, &opts).await.unwrap();
    assert_eq!(
        table_columns(&opts, "registrations").await,
        ["id", "user_id"]
    );
    assert_eq!(
        strings(&opts, "SELECT CAST(user_id AS TEXT) FROM registrations").await,
        ["7"]
    );
}

#[tokio::test]
async fn optional_to_required_fills_existing_nulls_from_the_default() {
    let (root, opts) = project(&[("event.rs", EVENT_WITH_LOCATION)]);
    run(&root, &opts).await.unwrap();
    exec(
        &opts,
        "INSERT INTO events (name, location) VALUES ('a', NULL), ('b', 'Berlin')",
    )
    .await;

    write_tables(
        &root,
        &[(
            "event.rs",
            "
#[derive(Table)]
pub struct Event {
    pub id: i64,
    pub name: String,
    #[orm(default = \"tba\")]
    pub location: String,
}
",
        )],
    );
    let out = run(&root, &opts).await.unwrap();
    assert!(!out.needs_manual_edit);
    assert_eq!(
        strings(&opts, "SELECT location FROM events ORDER BY id").await,
        ["tba", "Berlin"]
    );
}

#[tokio::test]
async fn removed_enum_value_waits_for_a_manual_edit() {
    const ITEM: &str = "
#[derive(DbEnum)]
pub enum Status {
    Draft,
    Archived,
}

#[derive(Table)]
pub struct Item {
    pub id: i64,
    #[orm(default = \"draft\")]
    pub status: Status,
}
";
    let (root, opts) = project(&[("item.rs", ITEM)]);
    run(&root, &opts).await.unwrap();
    exec(
        &opts,
        "INSERT INTO items (status) VALUES ('draft'), ('archived')",
    )
    .await;

    // `Archived` becomes `Retired`: generated, not applied.
    write_tables(&root, &[("item.rs", &ITEM.replace("Archived", "Retired"))]);
    let out = run(&root, &opts).await.unwrap();
    assert!(out.needs_manual_edit);
    let file = out.generated.unwrap();
    let sql = fs::read_to_string(&file).unwrap();
    assert!(
        sql.contains("items.status: no longer allows 'archived'"),
        "{sql}"
    );

    // Unedited, it fails and stays for the user to edit.
    let _ = run(&root, &opts).await.unwrap_err();
    assert!(file.exists());

    fs::write(
        &file,
        sql.replace(
            "fse_todo('value for status rows outside the enum')",
            "'retired'",
        ),
    )
    .unwrap();
    let out = run(&root, &opts).await.unwrap();
    assert!(out.generated.is_none());
    assert_eq!(
        strings(&opts, "SELECT status FROM items ORDER BY id").await,
        ["draft", "retired"]
    );
}
