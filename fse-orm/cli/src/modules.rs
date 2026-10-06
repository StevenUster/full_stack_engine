//! Module crates from the app's point of view: discovery via `cargo
//! metadata`, their shipped schema snapshots for `fse migrate`, `fse sync`
//! (copying their frontend sources into `.fse/modules/` where the app's
//! Astro build layers them in) and `fse module add/remove/list`.
//!
//! A module is a cargo crate whose `fse.toml` has a `[module]` table. The
//! app enables it under `[modules] enabled` — the list
//! `full_stack_engine::modules!()` turns into `ModuleDef`s at compile time.
//! `fse module add` is the one way in: it adds the cargo dependency, makes a
//! local module a workspace member and enables it, so the app's Rust code is
//! never edited.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use color_eyre::eyre::{Result, WrapErr, bail, eyre};
use fse_schema::{Schema, snapshot};
use toml_edit::{Array, DocumentMut, Item, Table, value};

use crate::config::OrmConfig;

pub struct ModuleInfo {
    pub name: String,
    pub version: String,
    /// The crate's source directory (inside the cargo registry or git
    /// checkout cache for remote modules, the folder for local ones).
    pub dir: PathBuf,
    /// Where cargo gets it from, for `fse module list`.
    pub source: String,
    /// Modules this one needs enabled (`[module] depends`).
    pub depends: Vec<String>,
    /// A path dependency: its tables are read from its source by the app's
    /// `fse migrate`, which also writes its `.fse/schema.json`.
    pub local: bool,
    /// Its `[orm] tables_dir`, relative to `dir`.
    pub tables_dir: String,
}

/// `[module]` of a module crate's own fse.toml.
struct Manifest {
    depends: Vec<String>,
    tables_dir: String,
}

fn read_manifest(name: &str, dir: &Path) -> Result<Manifest> {
    let path = dir.join("fse.toml");
    let not_a_module = || {
        eyre!(
            "`{name}` is not an fse module: {} has no [module] table",
            path.display()
        )
    };
    let raw = fs::read_to_string(&path).map_err(|_| not_a_module())?;
    let doc: toml::Table = raw
        .parse()
        .wrap_err_with(|| format!("{} is not valid TOML", path.display()))?;
    let module = doc
        .get("module")
        .and_then(toml::Value::as_table)
        .ok_or_else(not_a_module)?;
    let depends = match module.get("depends") {
        None => Vec::new(),
        Some(list) => list
            .as_array()
            .and_then(|l| {
                l.iter()
                    .map(|v| v.as_str().map(str::to_string))
                    .collect::<Option<Vec<_>>>()
            })
            .ok_or_else(|| {
                eyre!(
                    "{}: module.depends must be a list of crate names",
                    path.display()
                )
            })?,
    };
    let tables_dir = doc
        .get("orm")
        .and_then(|o| o.get("tables_dir"))
        .and_then(toml::Value::as_str)
        .unwrap_or("src/models")
        .to_string();
    Ok(Manifest {
        depends,
        tables_dir,
    })
}

/// `cargo metadata` of the app: every package of its dependency graph.
fn cargo_packages(root: &Path) -> Result<Vec<serde_json::Value>> {
    let output = Command::new("cargo")
        .args(["metadata", "--format-version", "1"])
        .current_dir(root)
        .output()
        .wrap_err("cannot run cargo metadata")?;
    if !output.status.success() {
        bail!(
            "cargo metadata failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    let mut meta: serde_json::Value =
        serde_json::from_slice(&output.stdout).wrap_err("cargo metadata output")?;
    match meta["packages"].take() {
        serde_json::Value::Array(packages) => Ok(packages),
        _ => bail!("cargo metadata output has no packages"),
    }
}

fn module_info(packages: &[serde_json::Value], name: &str) -> Result<ModuleInfo> {
    let package = packages
        .iter()
        .find(|p| p["name"].as_str() == Some(name))
        .ok_or_else(|| {
            eyre!("module crate `{name}` not found — is it a dependency in Cargo.toml?")
        })?;
    let manifest_path = package["manifest_path"]
        .as_str()
        .ok_or_else(|| eyre!("module `{name}`: no manifest_path"))?;
    let dir = PathBuf::from(manifest_path)
        .parent()
        .ok_or_else(|| eyre!("module `{name}`: bad manifest_path"))?
        .to_path_buf();
    let source = match package["source"].as_str() {
        None => format!("path {}", dir.display()),
        Some(s) if s.starts_with("git+") => {
            format!("git {}", s.trim_start_matches("git+"))
        }
        Some(s) if s.contains("crates.io") => "crates.io".to_string(),
        Some(s) => s.to_string(),
    };
    let manifest = read_manifest(name, &dir)?;
    Ok(ModuleInfo {
        name: name.to_string(),
        version: package["version"].as_str().unwrap_or("?").to_string(),
        dir,
        source,
        depends: manifest.depends,
        local: package["source"].is_null(),
        tables_dir: manifest.tables_dir,
    })
}

/// Locates every enabled module crate through `cargo metadata`. Each must
/// be an actual dependency of the app.
pub fn discover(root: &Path, cfg: &OrmConfig) -> Result<Vec<ModuleInfo>> {
    if cfg.modules.is_empty() {
        return Ok(Vec::new());
    }
    let packages = cargo_packages(root)?;
    cfg.modules
        .iter()
        .map(|name| module_info(&packages, name))
        .collect()
}

/// A module's shipped schema snapshot — the tables it contributes. A module
/// without models ships none.
pub fn load_schema(module: &ModuleInfo) -> Result<Schema> {
    let path = module.dir.join(".fse/schema.json");
    match fs::read_to_string(&path) {
        Ok(raw) => Ok(snapshot::schema_from_json(&raw)?),
        Err(_) => {
            let tables_dir = module.dir.join(&module.tables_dir);
            let has_tables = fs::read_dir(&tables_dir).is_ok_and(|entries| {
                entries.filter_map(Result::ok).any(|e| {
                    e.path().extension().is_some_and(|x| x == "rs") && e.file_name() != "mod.rs"
                })
            });
            if has_tables {
                bail!(
                    "module `{}` ships no schema snapshot ({}) — the module author must run \
                     `fse migrate` and include .fse/schema.json in the crate",
                    module.name,
                    path.display()
                );
            }
            Ok(Schema::default())
        }
    }
}

/// `fse sync`: writes `.fse/modules/modules.json` — the enabled modules in
/// order, with where the theme build finds each one's `theme/` (pages,
/// components, slots, public files) and `locales/`. A module inside the app
/// folder is used in place, so editing it needs no sync; any other (crates.io,
/// git, a path outside the app) is copied next to the index, which makes the
/// committed `.fse/modules/` all a theme build — Docker's included — needs.
/// The directory is regenerated wholesale, so removed modules disappear.
pub fn sync(root: &Path, cfg: &OrmConfig) -> Result<()> {
    let modules = discover(root, cfg)?;
    let base = root.join(".fse/modules");
    if base.exists() {
        fs::remove_dir_all(&base).wrap_err_with(|| format!("cannot clear {}", base.display()))?;
    }
    if modules.is_empty() {
        return Ok(());
    }
    fs::create_dir_all(&base).wrap_err_with(|| base.display().to_string())?;
    let root = root
        .canonicalize()
        .wrap_err_with(|| root.display().to_string())?;
    let mut entries = Vec::new();
    for module in &modules {
        let dir = module
            .dir
            .canonicalize()
            .unwrap_or_else(|_| module.dir.clone());
        let in_app = module.local && dir.starts_with(&root);
        let place = |sub: &str| -> Result<Option<String>> {
            let src = dir.join(sub);
            if !src.is_dir() {
                return Ok(None);
            }
            if in_app {
                let rel = src.strip_prefix(&root).expect("inside the app");
                return Ok(Some(format!("../../{}", rel.to_string_lossy())));
            }
            copy_dir(&src, &base.join(&module.name).join(sub))?;
            Ok(Some(format!("{}/{sub}", module.name)))
        };
        let theme = place("theme")?;
        let locales = place("locales")?;
        entries.push(serde_json::json!({
            "name": module.name,
            "version": module.version,
            "theme": theme,
            "locales": locales,
        }));
    }
    let index = serde_json::json!({ "version": 1, "modules": entries });
    let mut json = serde_json::to_string_pretty(&index).expect("json");
    json.push('\n');
    fs::write(base.join("modules.json"), json)
        .wrap_err("cannot write .fse/modules/modules.json")?;
    Ok(())
}

/// Copies a source tree, minus build output and installed packages.
fn copy_dir(src: &Path, dest: &Path) -> Result<()> {
    fs::create_dir_all(dest).wrap_err_with(|| dest.display().to_string())?;
    for entry in fs::read_dir(src).wrap_err_with(|| src.display().to_string())? {
        let entry = entry.wrap_err_with(|| src.display().to_string())?;
        let name = entry.file_name();
        if ["node_modules", "dist", ".astro"].contains(&name.to_string_lossy().as_ref()) {
            continue;
        }
        let from = entry.path();
        let to = dest.join(&name);
        if from.is_dir() {
            copy_dir(&from, &to)?;
        } else {
            fs::copy(&from, &to).wrap_err_with(|| from.display().to_string())?;
        }
    }
    Ok(())
}

// ━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━
// fse module add / remove / list
// ━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━

/// Where `fse module add` gets a module from.
#[derive(Debug, PartialEq, Eq)]
pub enum Source {
    /// A folder (normally `modules/<name>`).
    Path(PathBuf),
    /// A git repository; `reference` is `("tag"|"branch"|"rev", value)`.
    Git {
        url: String,
        reference: Option<(String, String)>,
    },
    /// A published crate, `name` or `name@version`.
    Registry(String),
}

impl Source {
    /// Classifies the argument of `fse module add`: an existing folder, a
    /// git URL, or else a crate name.
    #[must_use]
    pub fn parse(root: &Path, arg: &str, reference: Option<(String, String)>) -> Self {
        let looks_git = ["https://", "http://", "ssh://", "git@", "git://", "file://"]
            .iter()
            .any(|p| arg.starts_with(p))
            || arg.ends_with(".git");
        if looks_git {
            Self::Git {
                url: arg.to_string(),
                reference,
            }
        } else if root.join(arg).join("Cargo.toml").is_file() {
            Self::Path(PathBuf::from(arg))
        } else {
            Self::Registry(arg.to_string())
        }
    }
}

/// What `fse module add` did.
#[derive(Debug)]
pub struct Added {
    pub name: String,
    /// The module's folder.
    pub dir: PathBuf,
}

/// `fse module add`: the cargo dependency (`cargo add`, so Cargo.toml keeps
/// its formatting), workspace membership for a local folder, and the
/// `[modules] enabled` entry. Refuses a crate that is no fse module and a
/// module whose dependencies aren't enabled yet — and then leaves
/// Cargo.toml as it was.
pub fn add(root: &Path, source: &Source, package: Option<&str>) -> Result<Added> {
    let saved = SavedManifests::read(root)?;
    add_inner(root, source, package).inspect_err(|_| saved.restore(root))
}

/// Cargo.toml and Cargo.lock as they were, so a refused `fse module add`
/// leaves them byte-for-byte unchanged.
struct SavedManifests {
    cargo_toml: String,
    cargo_lock: Option<String>,
}

impl SavedManifests {
    fn read(root: &Path) -> Result<Self> {
        Ok(Self {
            cargo_toml: fs::read_to_string(root.join("Cargo.toml"))
                .wrap_err("cannot read Cargo.toml")?,
            cargo_lock: fs::read_to_string(root.join("Cargo.lock")).ok(),
        })
    }

    fn restore(&self, root: &Path) {
        let _ = fs::write(root.join("Cargo.toml"), &self.cargo_toml);
        match &self.cargo_lock {
            Some(lock) => {
                let _ = fs::write(root.join("Cargo.lock"), lock);
            }
            None => {
                let _ = fs::remove_file(root.join("Cargo.lock"));
            }
        }
    }
}

fn add_inner(root: &Path, source: &Source, package: Option<&str>) -> Result<Added> {
    let before = dependency_names(root)?;
    let mut cargo_args: Vec<String> = vec!["add".into()];
    let expected = match source {
        Source::Path(path) => {
            if root
                .join(path)
                .canonicalize()?
                .starts_with(root.canonicalize()?)
            {
                ensure_workspace(root)?;
            }
            cargo_args.extend(["--path".into(), path.display().to_string()]);
            Some(package_name(&root.join(path))?)
        }
        Source::Git { url, reference } => {
            cargo_args.extend(["--git".into(), url.clone()]);
            if let Some((kind, value)) = reference {
                cargo_args.extend([format!("--{kind}"), value.clone()]);
            }
            if let Some(package) = package {
                cargo_args.push(package.to_string());
            }
            package.map(str::to_string)
        }
        Source::Registry(spec) => {
            cargo_args.push(spec.clone());
            Some(spec.split('@').next().unwrap_or(spec).to_string())
        }
    };
    run_cargo(root, &cargo_args)?;

    let after = dependency_names(root)?;
    let name = match expected {
        Some(name) => name,
        None => {
            let new: Vec<&String> = after.iter().filter(|n| !before.contains(n)).collect();
            match new.as_slice() {
                [one] => (*one).clone(),
                _ => bail!(
                    "cannot tell which crate the repository provides — name it: \
                     fse module add <url> --package <crate>"
                ),
            }
        }
    };
    let packages = cargo_packages(root)?;
    let info = module_info(&packages, &name)?;
    let doc = read_fse_toml(root)?;
    let enabled = enabled_list(&doc);
    let missing: Vec<&String> = info
        .depends
        .iter()
        .filter(|d| !enabled.contains(d))
        .collect();
    if !missing.is_empty() {
        let list = missing
            .iter()
            .map(|m| format!("    fse module add {m}"))
            .collect::<Vec<_>>()
            .join("\n");
        bail!("`{name}` needs these modules enabled first:\n{list}");
    }

    edit_fse_toml(root, |doc| {
        let list = enabled_array(doc);
        if !list.iter().any(|v| v.as_str() == Some(name.as_str())) {
            list.push(name.as_str());
        }
        Ok(())
    })?;
    Ok(Added {
        name,
        dir: info.dir,
    })
}

/// What `fse module remove` left behind.
#[derive(Debug)]
pub struct Removed {
    /// Tables that stay in the database (and in the snapshot's `retained`).
    pub kept_tables: Vec<String>,
    /// A local module's folder, which is never deleted.
    pub folder: Option<PathBuf>,
}

/// `fse module remove`: disables the module and drops the cargo dependency.
/// Its tables and data stay: they move to the snapshot's `retained` list,
/// so `fse migrate` never generates a DROP for them, and re-adding the
/// module picks them up again.
pub fn remove(root: &Path, cfg: &OrmConfig, name: &str) -> Result<Removed> {
    if !cfg.modules.iter().any(|m| m == name) {
        bail!("`{name}` is not an enabled module (fse module list)");
    }
    let modules = discover(root, cfg)?;
    let dependents: Vec<&str> = modules
        .iter()
        .filter(|m| m.depends.iter().any(|d| d == name))
        .map(|m| m.name.as_str())
        .collect();
    if !dependents.is_empty() {
        bail!(
            "`{name}` is needed by {} — remove {} first",
            dependents.join(", "),
            if dependents.len() == 1 { "it" } else { "them" }
        );
    }
    let module = modules
        .into_iter()
        .find(|m| m.name == name)
        .expect("enabled modules were discovered");
    let module_tables: Vec<String> = load_schema(&module)?
        .tables
        .into_iter()
        .map(|t| t.name)
        .collect();

    let snapshot_path = root.join(&cfg.snapshot_path);
    let mut snap = crate::migrate::read_snapshot(&snapshot_path)?;
    let mut kept_tables = Vec::new();
    let (retain, keep): (Vec<_>, Vec<_>) = std::mem::take(&mut snap.schema.tables)
        .into_iter()
        .partition(|t| module_tables.contains(&t.name));
    snap.schema.tables = keep;
    for table in retain {
        kept_tables.push(table.name.clone());
        snap.retained.push(table);
    }
    if !kept_tables.is_empty() {
        crate::migrate::write_snapshot(&snapshot_path, &snap)?;
    }

    edit_fse_toml(root, |doc| {
        enabled_array(doc).retain(|v| v.as_str() != Some(name));
        if let Some(modules) = doc.get_mut("modules").and_then(Item::as_table_mut) {
            modules.remove(name);
        }
        Ok(())
    })?;
    run_cargo(root, &["remove".to_string(), name.to_string()])?;

    let folder = module
        .dir
        .canonicalize()
        .ok()
        .filter(|dir| root.canonicalize().is_ok_and(|r| dir.starts_with(r)));
    Ok(Removed {
        kept_tables,
        folder,
    })
}

/// `fse module new <name>`: scaffolds `modules/<name>` — a module crate
/// laid out like an app's `src/` — then enables it like `fse module add`.
/// Its dependencies copy the app's own specs for the framework crates, so a
/// path-dependency setup stays one.
pub fn scaffold(root: &Path, name: &str) -> Result<Added> {
    let valid = name.chars().next().is_some_and(|c| c.is_ascii_lowercase())
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_');
    if !valid {
        bail!(
            "module name `{name}`: use lowercase letters, digits, `-` and `_`, starting with a letter"
        );
    }
    let rel = PathBuf::from("modules").join(name);
    let dir = root.join(&rel);
    if dir.exists() {
        bail!("{} already exists", dir.display());
    }

    let app = read_cargo_toml(root)?;
    let mut deps = String::new();
    for krate in ["full_stack_engine", "actix-web", "serde", "fse-orm", "sqlx"] {
        let Some(spec) = app.get("dependencies").and_then(|d| d.get(krate)) else {
            continue;
        };
        let mut spec = spec.clone();
        // `path = "../framework"` is relative to the app; the module sits two
        // folders deeper.
        if let Some(table) = spec.as_table_like_mut()
            && let Some(path) = table.get("path").and_then(Item::as_str)
            && Path::new(path).is_relative()
        {
            table.insert("path", value(format!("../../{path}")));
        }
        // Optional features (otel, sentry, pdf) stay the app's choice.
        if krate == "full_stack_engine"
            && let Some(table) = spec.as_table_like_mut()
        {
            table.remove("features");
        }
        let line = match spec.as_value() {
            Some(v) => v.to_string(),
            None => spec.to_string(),
        };
        deps.push_str(&format!("{krate} = {}\n", line.trim()));
    }
    let title: String = name
        .split(['-', '_'])
        .map(|w| {
            let mut chars = w.chars();
            chars
                .next()
                .map(|c| c.to_uppercase().chain(chars).collect::<String>())
                .unwrap_or_default()
        })
        .collect::<Vec<_>>()
        .join(" ");
    let ident = name.replace('-', "_");

    let files: [(&str, String); 7] = [
        (
            "Cargo.toml",
            format!(
                "[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n\
                 [dependencies]\n{deps}"
            ),
        ),
        (
            "fse.toml",
            "# Marks this crate as an fse module (`fse module add`).\n[module]\n\
             # Modules that must be enabled first, by crate name.\ndepends = []\n\n\
             [orm]\ntables_dir = \"src/models\"\n"
                .to_string(),
        ),
        (
            "src/lib.rs",
            format!(
                "//! The {title} module — written like an app's `src/`: `#[model]` structs in\n\
                 //! `models/`, routes in `services/`, pages and slot contributions in\n\
                 //! `theme/src/`, translations in `locales/`. See the app's AGENTS.md.\n\n\
                 use crate::include_dir::{{Dir, include_dir}};\n\
                 pub use full_stack_engine::prelude::*;\n\n\
                 pub mod models;\npub mod services;\n\n\
                 static LOCALES: Dir<'_> = include_dir!(\"$CARGO_MANIFEST_DIR/locales\");\n\n\
                 /// What `{ident}` adds to an app beyond its models.\n\
                 pub fn module() -> ModuleDef {{\n    \
                 ModuleDef::new(\"{ident}\")\n        .locales(&LOCALES)\n        \
                 .routes(services::configure)\n}}\n"
            ),
        ),
        (
            "src/models/mod.rs",
            "//! One `#[model]` struct per file. Prefix table names with the module's\n\
             //! name (`#[orm(table = \"crm_contacts\")]`) so modules never collide.\n"
                .to_string(),
        ),
        (
            "src/services/mod.rs",
            "//! Hand-written routes. Take `CurrentUser` for the signed-in user and\n\
             //! check permissions by name — a module can't name the app's roles.\n\n\
             use crate::web;\n\npub fn configure(_cfg: &mut web::ServiceConfig) {}\n"
                .to_string(),
        ),
        (
            "locales/en.json",
            format!(
                "{{\n  \"modules\": {{\n    \"{name}\": {{\n      \"title\": \"{title}\"\n    }}\n  }}\n}}\n"
            ),
        ),
        (".gitignore", "/target\n".to_string()),
    ];
    for (file, contents) in files {
        let path = dir.join(file);
        fs::create_dir_all(path.parent().expect("has a parent"))
            .wrap_err_with(|| path.display().to_string())?;
        fs::write(&path, contents).wrap_err_with(|| format!("cannot write {}", path.display()))?;
    }
    add(root, &Source::Path(rel), None).inspect_err(|_| {
        let _ = fs::remove_dir_all(&dir);
    })
}

/// `fse module list`.
pub fn list(root: &Path, cfg: &OrmConfig) -> Result<()> {
    let modules = discover(root, cfg)?;
    if modules.is_empty() {
        println!("no modules enabled — add one with `fse module add <crate|git-url|folder>`.");
        return Ok(());
    }
    for module in modules {
        let depends = if module.depends.is_empty() {
            String::new()
        } else {
            format!("  (needs {})", module.depends.join(", "))
        };
        println!(
            "{} {}  {}{depends}",
            module.name, module.version, module.source
        );
    }
    Ok(())
}

fn run_cargo(root: &Path, args: &[String]) -> Result<()> {
    let status = Command::new("cargo")
        .args(args)
        .current_dir(root)
        .status()
        .wrap_err("cannot run cargo")?;
    if !status.success() {
        bail!("`cargo {}` failed", args.join(" "));
    }
    Ok(())
}

fn read_cargo_toml(root: &Path) -> Result<DocumentMut> {
    let path = root.join("Cargo.toml");
    fs::read_to_string(&path)
        .wrap_err_with(|| format!("cannot read {}", path.display()))?
        .parse()
        .wrap_err_with(|| format!("{} is not valid TOML", path.display()))
}

fn dependency_names(root: &Path) -> Result<Vec<String>> {
    Ok(read_cargo_toml(root)?
        .get("dependencies")
        .and_then(Item::as_table_like)
        .map(|deps| deps.iter().map(|(k, _)| k.to_string()).collect())
        .unwrap_or_default())
}

fn package_name(dir: &Path) -> Result<String> {
    let doc = read_cargo_toml(dir)?;
    doc.get("package")
        .and_then(|p| p.get("name"))
        .and_then(Item::as_str)
        .map(str::to_string)
        .ok_or_else(|| eyre!("{}/Cargo.toml has no package name", dir.display()))
}

/// A local module inside the app folder joins the app's workspace (path
/// dependencies inside a workspace become members), so it shares the app's
/// `Cargo.lock` and `target/`.
fn ensure_workspace(root: &Path) -> Result<()> {
    let mut doc = read_cargo_toml(root)?;
    if doc.contains_key("workspace") {
        return Ok(());
    }
    let mut workspace = Table::new();
    workspace.decor_mut().set_prefix(
        "\n# Local modules (modules/*) are path dependencies inside this folder,\n\
         # which makes them members: one Cargo.lock and target/ for all.\n",
    );
    doc.insert("workspace", Item::Table(workspace));
    let path = root.join("Cargo.toml");
    fs::write(&path, doc.to_string()).wrap_err_with(|| format!("cannot write {}", path.display()))
}

fn read_fse_toml(root: &Path) -> Result<DocumentMut> {
    let path = root.join("fse.toml");
    if !path.exists() {
        return Ok(DocumentMut::new());
    }
    fs::read_to_string(&path)
        .wrap_err_with(|| format!("cannot read {}", path.display()))?
        .parse()
        .wrap_err_with(|| format!("{} is not valid TOML", path.display()))
}

fn edit_fse_toml(root: &Path, edit: impl FnOnce(&mut DocumentMut) -> Result<()>) -> Result<()> {
    let mut doc = read_fse_toml(root)?;
    edit(&mut doc)?;
    let path = root.join("fse.toml");
    fs::write(&path, doc.to_string()).wrap_err_with(|| format!("cannot write {}", path.display()))
}

fn enabled_list(doc: &DocumentMut) -> Vec<String> {
    let names = |item: Option<&Item>| -> Vec<String> {
        item.and_then(Item::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default()
    };
    let mut list = names(doc.get("modules").and_then(|m| m.get("enabled")));
    for legacy in names(doc.get("orm").and_then(|o| o.get("modules"))) {
        if !list.contains(&legacy) {
            list.push(legacy);
        }
    }
    list
}

/// `[modules] enabled`, created when missing. The pre-12 `[orm] modules`
/// list moves into it on the first edit.
fn enabled_array(doc: &mut DocumentMut) -> &mut Array {
    let legacy: Vec<String> = doc
        .get_mut("orm")
        .and_then(Item::as_table_mut)
        .and_then(|orm| orm.remove("modules"))
        .and_then(|item| {
            item.as_array().map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect()
            })
        })
        .unwrap_or_default();
    if !doc.contains_key("modules") {
        let mut table = Table::new();
        table.decor_mut().set_prefix(
            "\n# Modules, in priority order — managed by `fse module add/remove`.\n\
             # `[modules.<name>]` tables configure one module each.\n",
        );
        doc.insert("modules", Item::Table(table));
    }
    let modules = doc["modules"].as_table_mut().expect("[modules] is a table");
    if !modules.contains_key("enabled") {
        // `enabled` before any `[modules.<name>]` sub-table.
        modules.insert("enabled", value(Array::new()));
        modules.sort_values_by(|a, _, b, _| (b.get() == "enabled").cmp(&(a.get() == "enabled")));
    }
    let list = modules["enabled"]
        .as_array_mut()
        .expect("modules.enabled is a list");
    for name in legacy {
        if !list.iter().any(|v| v.as_str() == Some(name.as_str())) {
            list.push(name);
        }
    }
    list
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sources_are_folders_git_urls_or_crates() {
        let root = std::env::temp_dir().join(format!("fse-source-{}", std::process::id()));
        fs::create_dir_all(root.join("modules/crm")).unwrap();
        fs::write(root.join("modules/crm/Cargo.toml"), "").unwrap();

        assert_eq!(
            Source::parse(&root, "modules/crm", None),
            Source::Path("modules/crm".into())
        );
        assert_eq!(
            Source::parse(&root, "git@github.com:me/crm.git", None),
            Source::Git {
                url: "git@github.com:me/crm.git".into(),
                reference: None
            }
        );
        assert_eq!(
            Source::parse(&root, "fse-crm@1.2", None),
            Source::Registry("fse-crm@1.2".into())
        );
        // A folder that isn't there is a crate name.
        assert_eq!(
            Source::parse(&root, "modules/shop", None),
            Source::Registry("modules/shop".into())
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn enabled_list_is_created_and_absorbs_the_legacy_one() {
        let mut doc: DocumentMut = "[orm]\nmodules = [\"blog\"]\ntables_dir = \"src/models\"\n\n\
                                    [modules.crm]\nlimit = 3\n"
            .parse()
            .unwrap();
        assert_eq!(enabled_list(&doc), ["blog"]);
        enabled_array(&mut doc).push("crm");
        let text = doc.to_string();
        assert!(!text.contains("modules = [\"blog\"]"), "{text}");
        let parsed: toml::Table = text.parse().unwrap();
        assert_eq!(
            parsed["modules"]["enabled"].as_array().unwrap().len(),
            2,
            "{text}"
        );
        assert_eq!(parsed["modules"]["crm"]["limit"].as_integer(), Some(3));
        // `enabled` comes before the sub-table, where it stays readable.
        assert!(
            text.find("enabled").unwrap() < text.find("[modules.crm]").unwrap(),
            "{text}"
        );
    }
}
