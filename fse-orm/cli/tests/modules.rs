//! `fse module add/remove` against real temp projects: real `cargo add`,
//! real SQLite, the full add → migrate → remove → re-add cycle. The
//! projects have no registry dependencies, so nothing touches the network.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use fse_cli::config;
use fse_cli::migrate::{MigrateOpts, run};
use fse_cli::modules::{self, Source};

static NEXT: AtomicU64 = AtomicU64::new(0);

fn write(root: &Path, rel: &str, contents: &str) {
    let path = root.join(rel);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, contents).unwrap();
}

/// An app with a `users` table and two local modules: `crm` (a `contacts`
/// table referencing the app's `User`) and `shop` (needs `crm`; an
/// `orders` table referencing crm's `Contact`).
fn app() -> (PathBuf, MigrateOpts) {
    let root = std::env::temp_dir().join(format!(
        "fse-modules-test-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed),
    ));
    write(
        &root,
        "Cargo.toml",
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[dependencies]\n",
    );
    write(&root, "src/lib.rs", "");
    write(
        &root,
        "fse.toml",
        "[orm]\ntables_dir = \"src/models\"\n\n[orm.required_columns]\nusers = [\"id\", \"email\"]\n",
    );
    write(
        &root,
        "src/models/user.rs",
        "#[derive(Table)]\npub struct User {\n    pub id: i64,\n    pub email: String,\n}\n",
    );
    module(
        &root,
        "crm",
        "[]",
        "contact.rs",
        "#[derive(Table)]\npub struct Contact {\n    pub id: i64,\n    pub name: String,\n    \
         #[orm(references(User))]\n    pub owner_id: Option<i64>,\n}\n",
    );
    module(
        &root,
        "shop",
        "[\"crm\"]",
        "order.rs",
        "#[derive(Table)]\npub struct Order {\n    pub id: i64,\n    \
         #[orm(references(Contact))]\n    pub contact_id: i64,\n}\n",
    );
    let opts = MigrateOpts {
        assume_yes: true,
        no_prepare: true,
        database_url: Some(format!("sqlite://{}", root.join("app.db").display())),
        ..MigrateOpts::default()
    };
    (root, opts)
}

fn module(root: &Path, name: &str, depends: &str, file: &str, code: &str) {
    let dir = format!("modules/{name}");
    write(
        root,
        &format!("{dir}/Cargo.toml"),
        &format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2024\"\n"),
    );
    write(root, &format!("{dir}/src/lib.rs"), "");
    write(
        root,
        &format!("{dir}/fse.toml"),
        &format!("[module]\ndepends = {depends}\n\n[orm]\ntables_dir = \"src/models\"\n"),
    );
    write(root, &format!("{dir}/src/models/{file}"), code);
}

fn add(root: &Path, name: &str) -> color_eyre::Result<modules::Added> {
    let source = Source::parse(root, &format!("modules/{name}"), None);
    modules::add(root, &source, None)
}

async fn tables(opts: &MigrateOpts) -> Vec<String> {
    let pool = sqlx::SqlitePool::connect(opts.database_url.as_deref().unwrap())
        .await
        .unwrap();
    let rows: Vec<(String,)> = sqlx::query_as(
        "SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE '\\_%' ESCAPE '\\' \
         AND name != 'sqlite_sequence' ORDER BY name",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    pool.close().await;
    rows.into_iter().map(|r| r.0).collect()
}

#[tokio::test]
async fn add_migrate_remove_and_add_again() {
    let (root, opts) = app();

    // A module whose dependency isn't enabled is refused, and Cargo.toml is
    // left as it was.
    let manifest = fs::read_to_string(root.join("Cargo.toml")).unwrap();
    let err = add(&root, "shop").unwrap_err().to_string();
    assert!(err.contains("fse module add crm"), "{err}");
    assert_eq!(
        fs::read_to_string(root.join("Cargo.toml")).unwrap(),
        manifest
    );

    write(&root, "modules/crm/theme/src/pages/crm.astro", "CRM");
    add(&root, "crm").unwrap();
    add(&root, "shop").unwrap();
    // `fse module add` then syncs the index the theme build reads: a module
    // inside the app is used in place.
    modules::sync(&root, &config::load(&root).unwrap()).unwrap();
    let index: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(root.join(".fse/modules/modules.json")).unwrap())
            .unwrap();
    assert_eq!(index["modules"][0]["name"], "crm");
    assert_eq!(index["modules"][0]["theme"], "../../modules/crm/theme");
    assert_eq!(index["modules"][1]["name"], "shop");
    assert!(index["modules"][1]["theme"].is_null());
    let cargo = fs::read_to_string(root.join("Cargo.toml")).unwrap();
    assert!(
        cargo.contains("crm = { version = \"0.1.0\", path = \"modules/crm\" }"),
        "{cargo}"
    );
    assert!(cargo.contains("[workspace]"), "{cargo}");
    assert_eq!(config::load(&root).unwrap().modules, ["crm", "shop"]);

    // One app migration holds the app's and both modules' tables; the local
    // modules get their snapshots written for publishing.
    let out = run(&root, &opts).await.unwrap();
    let sql = fs::read_to_string(out.generated.unwrap()).unwrap();
    assert!(sql.contains("CREATE TABLE \"contacts\""), "{sql}");
    assert!(sql.contains("REFERENCES \"users\""), "{sql}");
    assert!(sql.contains("REFERENCES \"contacts\""), "{sql}");
    assert_eq!(tables(&opts).await, ["contacts", "orders", "users"]);
    assert!(root.join("modules/crm/.fse/schema.json").is_file());

    // What each crate's query macros may name beyond its own tables: the
    // app every module table (with its path), a module its dependencies'
    // tables plus the app's contract tables (which have no path).
    let external = |dir: &str| -> Vec<(Option<String>, String)> {
        let raw = fs::read_to_string(root.join(dir).join(".fse/external.json")).unwrap();
        fse_schema::external::from_json(&raw)
            .unwrap()
            .into_iter()
            .map(|e| (e.path, e.table.name))
            .collect()
    };
    assert_eq!(
        external(""),
        [
            (
                Some("::crm::models::contact::Contact".into()),
                "contacts".into()
            ),
            (Some("::shop::models::order::Order".into()), "orders".into()),
        ]
    );
    assert_eq!(external("modules/crm"), [(None, "users".into())]);
    assert_eq!(
        external("modules/shop"),
        [
            (
                Some("::crm::models::contact::Contact".into()),
                "contacts".into()
            ),
            (None, "users".into()),
        ]
    );

    // crm is needed by shop.
    let cfg = config::load(&root).unwrap();
    let err = modules::remove(&root, &cfg, "crm").unwrap_err().to_string();
    assert!(err.contains("needed by shop"), "{err}");

    // Removing shop keeps its table and data: no DROP is ever generated.
    let removed = modules::remove(&root, &cfg, "shop").unwrap();
    assert_eq!(removed.kept_tables, ["orders"]);
    assert_eq!(config::load(&root).unwrap().modules, ["crm"]);
    assert!(
        !fs::read_to_string(root.join("Cargo.toml"))
            .unwrap()
            .contains("shop")
    );
    assert!(run(&root, &opts).await.unwrap().generated.is_none());
    assert_eq!(tables(&opts).await, ["contacts", "orders", "users"]);

    // Back again: the table rejoins as it was — nothing to create — and a
    // later change to it migrates normally.
    add(&root, "shop").unwrap();
    assert!(run(&root, &opts).await.unwrap().generated.is_none());
    let snapshot = fs::read_to_string(root.join(".fse/schema.json")).unwrap();
    assert!(!snapshot.contains("\"retained\""), "{snapshot}");

    write(
        &root,
        "modules/shop/src/models/order.rs",
        "#[derive(Table)]\npub struct Order {\n    pub id: i64,\n    \
         #[orm(references(Contact))]\n    pub contact_id: i64,\n    pub note: Option<String>,\n}\n",
    );
    let out = run(&root, &opts).await.unwrap();
    let sql = fs::read_to_string(out.generated.unwrap()).unwrap();
    assert!(sql.contains("ADD COLUMN \"note\""), "{sql}");

    fs::remove_dir_all(root).unwrap();
}

#[test]
fn a_crate_without_a_module_table_is_refused() {
    let (root, _) = app();
    write(
        &root,
        "plain/Cargo.toml",
        "[package]\nname = \"plain\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    );
    write(&root, "plain/src/lib.rs", "");
    let err = modules::add(&root, &Source::Path("plain".into()), None)
        .unwrap_err()
        .to_string();
    assert!(err.contains("not an fse module"), "{err}");
    assert!(
        !fs::read_to_string(root.join("Cargo.toml"))
            .unwrap()
            .contains("plain")
    );
    fs::remove_dir_all(root).unwrap();
}
