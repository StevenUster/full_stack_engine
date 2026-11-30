//! An fse module: written exactly like an app's `src/`. `#[model]` structs
//! register themselves once the crate is linked; everything else the module
//! contributes goes through the `ModuleDef` that [`module`] returns, which
//! the app picks up through `full_stack_engine::modules!()`.
//!
//! Handlers here can't name the app's role type, so they take
//! `CurrentUser` and check permissions by name.
#![deny(warnings, unused_imports, dead_code, clippy::all, clippy::pedantic)]
// Model hooks are `async fn` by the trait's design, also when one needs no
// await (clippy ≥ 1.99 flags those). `unknown_lints`: older clippy doesn't
// know that lint yet.
#![allow(unknown_lints, clippy::unused_async_trait_impl)]
#![allow(clippy::missing_errors_doc, clippy::must_use_candidate)]

use crate::include_dir::{Dir, include_dir};
pub use full_stack_engine::prelude::*;

pub mod commands;
pub mod csv;
pub mod models;
pub mod services;

static LOCALES: Dir<'_> = include_dir!("$CARGO_MANIFEST_DIR/locales");

/// `[modules.contacts]` in the app's fse.toml — every key optional.
#[derive(Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ContactsConfig {
    /// Field separator of the CSV export and import (`;` for spreadsheets
    /// in locales that write decimal commas).
    pub csv_delimiter: char,
}

impl Default for ContactsConfig {
    fn default() -> Self {
        Self { csv_delimiter: ',' }
    }
}

/// Everything this module adds beyond its models.
pub fn module() -> ModuleDef {
    ModuleDef::new("contacts")
        .locales(&LOCALES)
        .config::<ContactsConfig>()
        .routes(services::configure)
        .page_context("index", services::directory::dashboard_widget)
        .command(
            "import-contacts",
            "Import contacts from a CSV file: name, email, company",
            |ctx| Box::pin(commands::import_contacts(ctx)),
        )
}
