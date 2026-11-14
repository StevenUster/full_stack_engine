//! `fse prepare` against tiny real crates: the query cache is replaced only
//! after `cargo check` succeeded, and `--check` compares without writing.

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use fse_cli::config::OrmConfig;
use fse_cli::prepare;

static NEXT: AtomicU64 = AtomicU64::new(0);

/// A dependency-free crate (so `cargo check` is quick and offline) with a
/// committed cache holding one query file and one file of the user's.
fn crate_with_cache(lib_rs: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "fse-cli-prepare-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed),
    ));
    fs::create_dir_all(root.join("src")).unwrap();
    fs::create_dir_all(root.join(".sqlx")).unwrap();
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"prepare-fixture\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[workspace]\n",
    )
    .unwrap();
    fs::write(root.join("src/lib.rs"), lib_rs).unwrap();
    fs::write(root.join(".sqlx/query-0123.json"), "{}").unwrap();
    fs::write(root.join(".sqlx/NOTES.md"), "mine").unwrap();
    root
}

const URL: Option<&str> = Some("sqlite::memory:");

#[test]
fn a_failed_build_leaves_the_cache_intact() {
    let root = crate_with_cache("pub fn broken( {}\n");
    let err = prepare::run(&root, &OrmConfig::default(), URL).unwrap_err();
    assert!(err.to_string().contains("cargo check"), "got: {err}");
    assert!(root.join(".sqlx/query-0123.json").exists());
    assert!(root.join(".sqlx/NOTES.md").exists());
}

#[test]
fn check_reports_a_stale_cache_and_writes_nothing() {
    // The crate has no queries, so the committed query file is stale.
    let root = crate_with_cache("pub fn fine() {}\n");
    let err = prepare::check(&root, &OrmConfig::default(), URL).unwrap_err();
    assert!(err.to_string().contains("1 no longer used"), "got: {err}");
    assert!(root.join(".sqlx/query-0123.json").exists());

    // Refreshing removes only stale query files, then the check passes.
    prepare::run(&root, &OrmConfig::default(), URL).unwrap();
    assert!(!root.join(".sqlx/query-0123.json").exists());
    assert!(root.join(".sqlx/NOTES.md").exists());
    prepare::check(&root, &OrmConfig::default(), URL).unwrap();
}
