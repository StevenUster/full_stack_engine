//! `fse.toml` — all optional, all defaulted to the starter layout, so a
//! fresh app needs no config file at all. Nothing app-specific lives in the
//! CLI itself: even the framework's required-columns contract arrives here.

use std::collections::BTreeMap;
use std::path::Path;

use color_eyre::eyre::{Result, WrapErr, eyre};
use serde::Deserialize;

#[derive(Debug, Deserialize)]
#[serde(default)]
pub struct OrmConfig {
    /// Folder holding one `#[derive(Table)]` struct per file.
    pub tables_dir: String,
    /// Plain sqlx migrations folder; generated and hand-written migrations
    /// interleave by timestamp.
    pub migrations_dir: String,
    /// Committed snapshot of the schema the generated migrations produce.
    pub snapshot_path: String,
    /// Env var holding the database URL.
    pub database_url_env: String,
    /// Columns that must exist, per table — e.g. the framework's auth
    /// contract on `users`. Shipped in the starter template, not hardcoded.
    pub required_columns: BTreeMap<String, Vec<String>>,
    /// The enabled modules (cargo package names), in priority order — from
    /// `[modules] enabled`, plus the pre-12 `[orm] modules` list. Their
    /// shipped `.fse/schema.json` snapshots merge into `fse migrate`;
    /// `fse sync` extracts their frontend sources into `.fse/modules/`.
    pub modules: Vec<String>,
}

impl Default for OrmConfig {
    fn default() -> Self {
        Self {
            tables_dir: "src/tables".into(),
            migrations_dir: "migrations".into(),
            snapshot_path: ".fse/schema.json".into(),
            database_url_env: "DATABASE_URL".into(),
            required_columns: BTreeMap::new(),
            modules: Vec::new(),
        }
    }
}

#[derive(Debug, Default, Deserialize)]
struct FseToml {
    #[serde(default)]
    orm: OrmConfig,
    #[serde(default)]
    modules: Option<toml::Table>,
}

/// `[modules] enabled` of a parsed fse.toml. The other keys of `[modules]`
/// are the modules' own config tables.
pub fn enabled_modules(modules: Option<&toml::Table>) -> Result<Vec<String>> {
    let Some(enabled) = modules.and_then(|m| m.get("enabled")) else {
        return Ok(Vec::new());
    };
    enabled
        .as_array()
        .and_then(|list| {
            list.iter()
                .map(|v| v.as_str().map(str::to_string))
                .collect::<Option<Vec<_>>>()
        })
        .ok_or_else(|| eyre!("fse.toml: modules.enabled must be a list of crate names"))
}

pub fn load(root: &Path) -> Result<OrmConfig> {
    let path = root.join("fse.toml");
    if !path.exists() {
        return Ok(OrmConfig::default());
    }
    let raw = std::fs::read_to_string(&path)
        .wrap_err_with(|| format!("cannot read {}", path.display()))?;
    let parsed: FseToml = toml::from_str(&raw).wrap_err("fse.toml is not valid TOML")?;
    let mut orm = parsed.orm;
    let mut modules = enabled_modules(parsed.modules.as_ref())?;
    for legacy in orm.modules.drain(..) {
        if !modules.contains(&legacy) {
            modules.push(legacy);
        }
    }
    orm.modules = modules;
    Ok(orm)
}

/// Reads `cfg.database_url_env` from `.env`/the environment, in that order.
/// `override_url` (from `--database-url`/test hooks) wins over both.
pub fn resolve_database_url(
    root: &Path,
    cfg: &OrmConfig,
    override_url: Option<&str>,
) -> Result<String> {
    if let Some(url) = override_url {
        return Ok(url.to_string());
    }
    dotenvy::from_path(root.join(".env")).ok();
    std::env::var(&cfg.database_url_env)
        .map_err(|_| eyre!("{} is not set (env or .env)", cfg.database_url_env))
}
