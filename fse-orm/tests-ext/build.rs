//! Writes .fse/external.json (tests-app's tables, with their paths) and
//! creates db/test.db from both crates' structs before this crate compiles.

use std::{env, fs, path::Path, path::PathBuf};

use fse_schema::external::{self, ExternalTable};

fn sources(dir: &Path) -> Vec<(String, String)> {
    let mut sources = Vec::new();
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_some_and(|e| e == "rs") {
            sources.push((
                path.file_name().unwrap().to_string_lossy().into_owned(),
                fs::read_to_string(&path).unwrap(),
            ));
        }
    }
    sources.sort();
    sources
}

fn main() {
    println!("cargo:rerun-if-changed=src/tables");
    println!("cargo:rerun-if-changed=../tests-app/src/tables");

    let manifest: PathBuf = env::var("CARGO_MANIFEST_DIR").unwrap().into();
    let base =
        fse_schema::parse::parse_sources(&sources(&manifest.join("../tests-app/src/tables")))
            .expect("tests-app tables must parse");
    let external: Vec<ExternalTable> = base
        .tables
        .iter()
        .map(|table| ExternalTable {
            krate: Some("tests-app".into()),
            path: Some(external::struct_path(
                "tests-app",
                "src/tables",
                &table.struct_name,
            )),
            table: table.clone(),
        })
        .collect();
    let external_path = manifest.join(external::EXTERNAL_PATH);
    fs::create_dir_all(external_path.parent().unwrap()).unwrap();
    let json = external::to_json(&external);
    if fs::read_to_string(&external_path).ok() != Some(json.clone()) {
        fs::write(&external_path, json).unwrap();
    }

    let own = fse_schema::parse::parse_sources_with_external(
        &sources(&manifest.join("src/tables")),
        &base.tables,
    )
    .expect("tests-ext tables must parse");

    let db_dir = manifest.join("db");
    fs::create_dir_all(&db_dir).unwrap();
    let db_path = db_dir.join("test.db");
    let _ = fs::remove_file(&db_path);
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let options = sqlx::sqlite::SqliteConnectOptions::new()
            .filename(&db_path)
            .create_if_missing(true);
        let pool = sqlx::SqlitePool::connect_with(options).await.unwrap();
        for table in base.tables.iter().chain(&own.tables) {
            let ddl = fse_schema::sql::create_table_sql(table);
            sqlx::query(&ddl)
                .execute(&pool)
                .await
                .unwrap_or_else(|e| panic!("generated DDL failed for {}: {e}\n{ddl}", table.name));
        }
        pool.close().await;
    });
    println!(
        "cargo:rustc-env=DATABASE_URL=sqlite://{}",
        db_path.display()
    );
}
