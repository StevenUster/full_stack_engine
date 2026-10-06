//! An fse module: written exactly like an app's `src/`. `#[model]` structs
//! register themselves once the crate is linked; everything else the module
//! contributes goes through the `ModuleDef` that [`module`] returns, which
//! the app picks up through `full_stack_engine::modules!()`.
#![deny(warnings, unused_imports, dead_code, clippy::all, clippy::pedantic)]
#![allow(clippy::missing_errors_doc, clippy::must_use_candidate)]

use crate::include_dir::{Dir, include_dir};
use full_stack_engine::modules::ModuleDef;
pub use full_stack_engine::prelude::*;

pub mod models;

static LOCALES: Dir<'_> = include_dir!("$CARGO_MANIFEST_DIR/locales");

/// Everything this module adds beyond its models.
pub fn module() -> ModuleDef {
    ModuleDef::new("contacts").locales(&LOCALES)
}
