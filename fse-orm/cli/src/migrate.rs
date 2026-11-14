//! The `fse migrate` flow: parse the tables folder, diff against the
//! snapshot, write a plain sqlx migration, then apply everything pending.
//!
//! The snapshot records the schema the generated migrations produce, while
//! the database's `_sqlx_migrations` table tracks what has been applied. It
//! is written together with the migration file, so the edit-the-TODO-then-
//! rerun flow never generates the same migration twice — rerunning just
//! applies what is pending.
//!
//! But a migration generated *and* applied in the same run that fails to
//! apply is undone: its file is removed and the previous snapshot restored
//! (sqlx applies each migration in a transaction, so the database is
//! untouched too). Otherwise the snapshot would claim a schema the database
//! never reached, and a rerun after fixing the cause — the data, or the
//! struct — would diff against it and never regenerate the migration.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use color_eyre::eyre::{Result, WrapErr, bail};
use fse_schema::{Schema, diff_schemas, parse, snapshot};

use crate::config::{self, OrmConfig};

#[derive(Debug, Default)]
pub struct MigrateOpts {
    /// Print the pending diff without writing or applying anything.
    pub dry_run: bool,
    /// Skip the confirmation prompts (also required for non-interactive use).
    pub assume_yes: bool,
    /// Skip `cargo sqlx prepare` after applying.
    pub no_prepare: bool,
    /// Overrides the env var from fse.toml (used by tests).
    pub database_url: Option<String>,
}

#[derive(Debug)]
pub struct MigrateOutcome {
    /// The migration file written this run, if the schema changed.
    pub generated: Option<PathBuf>,
    /// The generated SQL contains a TODO and was not applied.
    pub needs_manual_edit: bool,
}

pub async fn run(root: &Path, opts: &MigrateOpts) -> Result<MigrateOutcome> {
    let cfg = config::load(root)?;

    // Module tables resolve app foreign keys and merge into the schema, so
    // their DDL lands in the app's own migrations. A published module ships
    // its tables as a snapshot; a local one is read from its source like the
    // app's own (its snapshot is written here, ready for publishing). Its
    // references may name earlier modules' structs and the app's (`User`).
    let app_sources = read_sources(&root.join(&cfg.tables_dir))?;
    let app_structs = parse::parse_sources_unresolved(&app_sources)?.tables;
    let mut external = Vec::new();
    let mut module_schemas = Vec::new();
    let modules = crate::modules::discover(root, &cfg)?;
    for module in &modules {
        let schema = if module.local {
            let dir = module.dir.join(&module.tables_dir);
            let sources = if dir.exists() {
                read_sources(&dir)?
            } else {
                Vec::new()
            };
            let known: Vec<_> = external.iter().chain(&app_structs).cloned().collect();
            let schema = parse::parse_sources_with_external(&sources, &known)
                .wrap_err_with(|| format!("module `{}`", module.name))?;
            if !opts.dry_run && !sources.is_empty() {
                let path = module.dir.join(".fse/schema.json");
                let current = fs::read_to_string(&path).ok();
                let fresh = snapshot::schema_to_json(&schema);
                if current.as_deref() != Some(fresh.as_str()) {
                    write_snapshot(
                        &path,
                        &snapshot::Snapshot {
                            schema: schema.clone(),
                            retained: Vec::new(),
                        },
                    )?;
                }
            }
            schema
        } else {
            crate::modules::load_schema(module)?
        };
        external.extend(schema.tables.iter().cloned());
        module_schemas.push((module.name.clone(), schema));
    }

    if app_sources.is_empty() {
        bail!("no .rs files in {}", root.join(&cfg.tables_dir).display());
    }
    let mut new_schema = parse::parse_sources_with_external(&app_sources, &external)?;
    if !opts.dry_run {
        write_external_tables(root, &cfg, &modules, &module_schemas, &new_schema)?;
    }
    for (name, schema) in module_schemas {
        new_schema.merge(schema, &name)?;
    }
    validate_required_columns(&new_schema, &cfg)?;

    let snapshot_path = root.join(&cfg.snapshot_path);
    let old_snapshot = read_snapshot(&snapshot_path)?;
    let mut old_schema = old_snapshot.schema.clone();
    // Tables of a removed module are never dropped. When the module is back,
    // its tables rejoin the old schema as they were left, so the diff only
    // carries what changed since.
    let mut retained = Vec::new();
    for table in old_snapshot.retained.iter().cloned() {
        if new_schema.table(&table.name).is_some() {
            old_schema.tables.push(table);
        } else {
            retained.push(table);
        }
    }
    old_schema.tables.sort_by(|a, b| a.name.cmp(&b.name));
    let new_snapshot = snapshot::Snapshot {
        schema: new_schema.clone(),
        retained,
    };

    let migrations_dir = root.join(&cfg.migrations_dir);
    let mut outcome = MigrateOutcome {
        generated: None,
        needs_manual_edit: false,
    };
    // The migration written by this run, to undo if it fails to apply.
    let mut generated: Option<Generated> = None;

    if let Some(migration) = diff_schemas(&old_schema, &new_schema)? {
        println!("Schema change: {}\n", migration.summary);
        println!("{}", migration.sql);
        if migration.destructive {
            println!("!! this migration is destructive (data is dropped)\n");
        }

        if opts.dry_run {
            println!("dry run: nothing written.");
            return Ok(outcome);
        }
        if !opts.assume_yes && !confirm(migration.destructive)? {
            println!("aborted: nothing written.");
            return Ok(outcome);
        }

        fs::create_dir_all(&migrations_dir)
            .wrap_err_with(|| format!("cannot create {}", migrations_dir.display()))?;
        let file = migrations_dir.join(format!(
            "{}_{}.sql",
            next_version(&migrations_dir)?,
            slug_or_default(&migration.filename_slug()),
        ));
        let previous_snapshot = fs::read(&snapshot_path).ok();
        fs::write(&file, &migration.sql)
            .wrap_err_with(|| format!("cannot write {}", file.display()))?;
        write_snapshot(&snapshot_path, &new_snapshot)?;
        println!("wrote {}", file.display());

        outcome.needs_manual_edit = migration.needs_manual_edit;
        outcome.generated = Some(file.clone());
        if migration.needs_manual_edit {
            println!(
                "\nThe migration needs a manual edit: see the TODO at the top and replace\n\
                 every fse_todo(...) placeholder (it fails on every database until you do).\n\
                 Then run `fse migrate` again to apply it."
            );
            return Ok(outcome);
        }
        generated = Some(Generated {
            file,
            snapshot_path: snapshot_path.clone(),
            previous_snapshot,
        });
    } else {
        // Keep the snapshot in existence even when nothing changed (first
        // run of an app whose migrations already match its structs), and
        // record a retained table rejoining unchanged.
        if !opts.dry_run && (!snapshot_path.exists() || new_snapshot != old_snapshot) {
            write_snapshot(&snapshot_path, &new_snapshot)?;
        }
        println!("schema up to date.");
    }

    if opts.dry_run {
        return Ok(outcome);
    }

    apply_pending(root, &cfg, opts, &migrations_dir, generated.as_ref()).await?;

    if !opts.no_prepare {
        crate::prepare::run(root, &cfg, opts.database_url.as_deref())?;
    }
    Ok(outcome)
}

/// Writes `.fse/external.json` — the tables a crate may name but doesn't
/// define — for the app (every module's tables) and for each local module
/// (its dependencies' tables, plus the app's contract tables from
/// `[orm.required_columns]`, which it may reference but not name). A
/// published module ships its own.
fn write_external_tables(
    root: &Path,
    cfg: &OrmConfig,
    modules: &[crate::modules::ModuleInfo],
    module_schemas: &[(String, Schema)],
    app_schema: &Schema,
) -> Result<()> {
    use fse_schema::external::{self, ExternalTable};

    let tables_of = |module: &crate::modules::ModuleInfo| -> Vec<ExternalTable> {
        module_schemas
            .iter()
            .filter(|(name, _)| *name == module.name)
            .flat_map(|(_, schema)| &schema.tables)
            .map(|table| ExternalTable {
                krate: Some(module.name.clone()),
                path: Some(external::struct_path(
                    &module.name,
                    &module.tables_dir,
                    &table.struct_name,
                )),
                table: table.clone(),
            })
            .collect()
    };

    let app_external: Vec<ExternalTable> = modules.iter().flat_map(tables_of).collect();
    write_external(root, &app_external)?;

    for module in modules.iter().filter(|m| m.local) {
        // The modules it depends on, transitively.
        let mut deps: Vec<&str> = module.depends.iter().map(String::as_str).collect();
        let mut i = 0;
        while i < deps.len() {
            if let Some(dep) = modules.iter().find(|m| m.name == deps[i]) {
                for next in &dep.depends {
                    if !deps.contains(&next.as_str()) {
                        deps.push(next);
                    }
                }
            }
            i += 1;
        }
        let mut tables: Vec<ExternalTable> = modules
            .iter()
            .filter(|m| deps.contains(&m.name.as_str()))
            .flat_map(tables_of)
            .collect();
        tables.extend(
            app_schema
                .tables
                .iter()
                .filter(|t| cfg.required_columns.contains_key(&t.name))
                .map(|table| ExternalTable {
                    krate: None,
                    path: None,
                    table: table.clone(),
                }),
        );
        write_external(&module.dir, &tables)?;
    }
    Ok(())
}

/// Writes `dir/.fse/external.json` when its content changes (an unchanged
/// file keeps the crate from recompiling); removes it when empty.
fn write_external(dir: &Path, tables: &[fse_schema::external::ExternalTable]) -> Result<()> {
    let path = dir.join(fse_schema::external::EXTERNAL_PATH);
    if tables.is_empty() {
        if path.exists() {
            fs::remove_file(&path).wrap_err_with(|| format!("cannot remove {}", path.display()))?;
        }
        return Ok(());
    }
    let json = fse_schema::external::to_json(tables);
    if fs::read_to_string(&path).ok().as_deref() == Some(json.as_str()) {
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).wrap_err_with(|| parent.display().to_string())?;
    }
    fs::write(&path, json).wrap_err_with(|| format!("cannot write {}", path.display()))
}

/// `(file name, contents)` of every `.rs` file of a tables folder.
fn read_sources(dir: &Path) -> Result<Vec<(String, String)>> {
    if !dir.exists() {
        bail!(
            "tables folder {} does not exist (set orm.tables_dir in fse.toml)",
            dir.display()
        );
    }
    let mut sources = Vec::new();
    for entry in fs::read_dir(dir).wrap_err_with(|| dir.display().to_string())? {
        let path = entry.wrap_err_with(|| dir.display().to_string())?.path();
        if path.extension().is_some_and(|e| e == "rs") {
            sources.push((
                path.file_name().unwrap().to_string_lossy().into_owned(),
                fs::read_to_string(&path).wrap_err_with(|| path.display().to_string())?,
            ));
        }
    }
    sources.sort();
    Ok(sources)
}

/// The framework contract from fse.toml: every listed table must exist and
/// carry the listed columns (e.g. what auth needs on `users`).
fn validate_required_columns(schema: &Schema, cfg: &OrmConfig) -> Result<()> {
    for (table_name, columns) in &cfg.required_columns {
        let Some(table) = schema.table(table_name) else {
            bail!(
                "fse.toml requires a `{table_name}` table, but no #[derive(Table)] struct defines it"
            );
        };
        for column in columns {
            if table.column(column).is_none() {
                bail!(
                    "fse.toml requires column `{column}` on `{table_name}` — the framework depends on it; add it back to the struct"
                );
            }
        }
    }
    Ok(())
}

/// The committed snapshot; an app without one starts from nothing.
pub(crate) fn read_snapshot(path: &Path) -> Result<snapshot::Snapshot> {
    if !path.exists() {
        return Ok(snapshot::Snapshot::default());
    }
    let raw =
        fs::read_to_string(path).wrap_err_with(|| format!("cannot read {}", path.display()))?;
    Ok(snapshot::snapshot_from_json(&raw)?)
}

pub(crate) fn write_snapshot(path: &Path, snapshot: &snapshot::Snapshot) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .wrap_err_with(|| format!("cannot create {}", parent.display()))?;
    }
    fs::write(path, snapshot::snapshot_to_json(snapshot))
        .wrap_err_with(|| format!("cannot write {}", path.display()))
}

/// sqlx migration version: current UTC timestamp, bumped past any version
/// already in the folder (hand-written or generated seconds apart).
fn next_version(migrations_dir: &Path) -> Result<u64> {
    let mut version: u64 = chrono::Utc::now()
        .format("%Y%m%d%H%M%S")
        .to_string()
        .parse()
        .expect("timestamp is numeric");
    let mut existing = Vec::new();
    if migrations_dir.exists() {
        for entry in
            fs::read_dir(migrations_dir).wrap_err_with(|| migrations_dir.display().to_string())?
        {
            let name = entry
                .wrap_err_with(|| migrations_dir.display().to_string())?
                .file_name();
            let name = name.to_string_lossy();
            let digits: String = name.chars().take_while(char::is_ascii_digit).collect();
            if let Ok(v) = digits.parse::<u64>() {
                existing.push(v);
            }
        }
    }
    while existing.contains(&version) {
        version += 1;
    }
    Ok(version)
}

/// A migration this run wrote, and the snapshot it replaced.
struct Generated {
    file: PathBuf,
    snapshot_path: PathBuf,
    /// The snapshot file's bytes before this run; `None` if there was none.
    previous_snapshot: Option<Vec<u8>>,
}

impl Generated {
    /// Removes the migration file and restores the snapshot, as if this run
    /// had never generated anything.
    fn undo(&self) -> Result<()> {
        fs::remove_file(&self.file)
            .wrap_err_with(|| format!("cannot remove {}", self.file.display()))?;
        match &self.previous_snapshot {
            Some(bytes) => fs::write(&self.snapshot_path, bytes),
            None => fs::remove_file(&self.snapshot_path),
        }
        .wrap_err_with(|| format!("cannot restore {}", self.snapshot_path.display()))
    }
}

fn slug_or_default(slug: &str) -> &str {
    if slug.is_empty() { "schema" } else { slug }
}

fn confirm(destructive: bool) -> Result<bool> {
    if destructive {
        print!("apply this DESTRUCTIVE migration? type `yes` to continue: ");
    } else {
        print!("write and apply? [Y/n] ");
    }
    std::io::stdout().flush().ok();
    let mut answer = String::new();
    std::io::stdin()
        .read_line(&mut answer)
        .wrap_err("cannot read from stdin")?;
    let answer = answer.trim().to_lowercase();
    Ok(if destructive {
        answer == "yes"
    } else {
        answer.is_empty() || answer == "y" || answer == "yes"
    })
}

async fn apply_pending(
    root: &Path,
    cfg: &OrmConfig,
    opts: &MigrateOpts,
    migrations_dir: &Path,
    generated: Option<&Generated>,
) -> Result<()> {
    if !migrations_dir.exists() {
        return Ok(());
    }
    let url = config::resolve_database_url(root, cfg, opts.database_url.as_deref())?;

    // Migrations must run with foreign-key enforcement OFF: a table rebuild
    // DROPs the old table, and with enforcement on that DROP fires child
    // tables' ON DELETE actions — CASCADE silently wipes their rows, RESTRICT
    // fails the migration. sqlx wraps every migration in a transaction, where
    // `PRAGMA foreign_keys` is a silent no-op, so it has to be set on the
    // connection itself. `pragma_foreign_key_check` below restores the safety
    // net once everything has been applied.
    let options = url
        .parse::<sqlx::sqlite::SqliteConnectOptions>()
        .wrap_err("invalid database url")?
        .create_if_missing(true)
        .foreign_keys(false);
    // A fresh app has no `data/` yet: create the database's directory, as
    // the app itself does at boot.
    if let Some(dir) = options.get_filename().parent()
        && !dir.as_os_str().is_empty()
    {
        std::fs::create_dir_all(root.join(dir))
            .wrap_err_with(|| format!("cannot create {}", dir.display()))?;
    }
    let pool = sqlx::SqlitePool::connect_with(options)
        .await
        .wrap_err("cannot open database")?;

    let migrator = sqlx::migrate::Migrator::new(migrations_dir.to_path_buf())
        .await
        .wrap_err("invalid migrations folder")?;
    if let Err(error) = migrator.run(&pool).await {
        pool.close().await;
        // The migration this run generated is the newest one and sqlx stops
        // at the first failure, so it was not applied (whether it failed
        // itself or an older pending one did): undo the generation so the
        // rerun diffs against what the database really has.
        let Some(generated) = generated else {
            return Err(error).wrap_err("migration failed");
        };
        generated
            .undo()
            .wrap_err("migration failed, and undoing its generation failed too")?;
        return Err(error).wrap_err(format!(
            "migration failed, nothing was changed: {} was removed and the schema snapshot \
             restored. Fix the cause (the data, or the struct) and rerun `fse migrate` to \
             generate it again",
            generated.file.display()
        ));
    }

    let violations: Vec<(String, Option<i64>, String)> =
        sqlx::query_as("SELECT \"table\", rowid, parent FROM pragma_foreign_key_check")
            .fetch_all(&pool)
            .await
            .wrap_err("foreign_key_check failed")?;
    pool.close().await;
    if !violations.is_empty() {
        let examples: Vec<String> = violations
            .iter()
            .take(5)
            .map(|(table, rowid, parent)| match rowid {
                Some(rowid) => format!("{table} rowid {rowid} -> missing {parent} row"),
                None => format!("{table} -> missing {parent} row"),
            })
            .collect();
        bail!(
            "migrations applied, but the database now has {} foreign key violation(s):\n  {}\n\
             fix the offending rows (or the migration that orphaned them) and rerun.",
            violations.len(),
            examples.join("\n  "),
        );
    }
    println!("database is up to date.");
    Ok(())
}
