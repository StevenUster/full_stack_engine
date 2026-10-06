//! `.fse/external.json` — the tables a crate may name but doesn't define:
//! for an app, its modules' tables; for a module, the tables of the modules
//! it depends on plus the app's `users`. Written by the app's `fse migrate`
//! (which locates every module through cargo), committed, and shipped
//! inside a published module. The query macros consult it after the
//! crate's own tables folder, so `find!(Contact, ...)` and
//! `references(Contact)` work across crates exactly as within one.

use serde::{Deserialize, Serialize};

use crate::error::Error;
use crate::model::TableDef;

pub const EXTERNAL_VERSION: u32 = 1;

/// Where `external.json` lives, relative to a crate root.
pub const EXTERNAL_PATH: &str = ".fse/external.json";

/// One table defined by another crate.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExternalTable {
    /// The crate defining it (`contacts`), or `None` for the app's tables
    /// as a module sees them — a module can't name a type of the app.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub krate: Option<String>,
    /// The struct's absolute path (`::contacts::models::contact::Contact`),
    /// when the crate can name it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    pub table: TableDef,
}

#[derive(Serialize, Deserialize)]
struct ExternalFile {
    version: u32,
    tables: Vec<ExternalTable>,
}

pub fn to_json(tables: &[ExternalTable]) -> String {
    let mut tables = tables.to_vec();
    tables.sort_by(|a, b| a.table.name.cmp(&b.table.name));
    let mut json = serde_json::to_string_pretty(&ExternalFile {
        version: EXTERNAL_VERSION,
        tables,
    })
    .expect("external tables serialize");
    json.push('\n');
    json
}

pub fn from_json(json: &str) -> Result<Vec<ExternalTable>, Error> {
    let file: ExternalFile = serde_json::from_str(json)
        .map_err(|e| Error::new(format!("invalid {EXTERNAL_PATH}: {e}")))?;
    if file.version != EXTERNAL_VERSION {
        return Err(Error::new(format!(
            "{EXTERNAL_PATH} version {} is not supported (expected {EXTERNAL_VERSION})",
            file.version
        )));
    }
    Ok(file.tables)
}

/// The absolute path of a struct in a crate, under the convention the whole
/// ORM assumes: one struct per file, file stem = `snake_case(struct)`, the
/// tables folder below `src/` mirrors the module tree.
#[must_use]
pub fn struct_path(krate: &str, tables_dir: &str, struct_name: &str) -> String {
    let module = tables_dir.strip_prefix("src/").unwrap_or(tables_dir);
    let mut path = format!("::{}", krate.replace('-', "_"));
    for segment in module.split('/').filter(|s| !s.is_empty()) {
        path.push_str("::");
        path.push_str(segment);
    }
    path.push_str("::");
    path.push_str(&crate::parse::to_snake_case(struct_name));
    path.push_str("::");
    path.push_str(struct_name);
    path
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn struct_paths_follow_the_file_convention() {
        assert_eq!(
            struct_path("fse-crm", "src/models", "SalesLead"),
            "::fse_crm::models::sales_lead::SalesLead"
        );
        assert_eq!(
            struct_path("shop", "src/db/tables", "Order"),
            "::shop::db::tables::order::Order"
        );
    }
}
