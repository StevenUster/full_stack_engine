//! Native replacement for `cargo sqlx prepare`, so a user of the framework
//! never needs `sqlx-cli` installed — just `fse`.
//!
//! Mechanism (see sqlx-macros-core's `query/mod.rs`): when a `query!`/
//! `query_as!`/`query_scalar!` call expands against a *live* `DATABASE_URL`
//! (i.e. not `SQLX_OFFLINE=true`), it writes its resolved metadata into
//! `SQLX_OFFLINE_DIR` as a side effect, if that env var points at an
//! existing directory. So all `cargo sqlx prepare` does — and all this
//! does — is: clear the old cache, force every query!-family call site to
//! re-expand (cargo's fingerprinting has no way to know an env var changed,
//! so source files are touched to force it), and run `cargo check --tests`
//! with that env var set.
//!
//! `--tests` (rather than a bare `cargo check`) matters because `cfg(test)`
//! is only enabled when checking test targets: integration tests under
//! `tests/` are separate targets that a plain `cargo check` never builds at
//! all, and `#[cfg(test)]` unit-test modules inside `src/` are compiled out
//! the same way. Either kind of query!-family call site — a fixture helper
//! in `tests/common/mod.rs`, or a `#[cfg(test)]` block in `src/` — would
//! silently never run its capture side effect without it. So both `src/`
//! and `tests/` need their `.rs` files touched, and `cargo check` needs
//! `--tests` to actually compile that code.
//!
//! The queries are captured into a fresh temporary directory and only
//! replace the committed cache once `cargo check` has succeeded. Clearing
//! `.sqlx/` first would leave it empty after a failed check — and an empty
//! cache breaks every offline (Docker) build until someone notices. The
//! same capture backs `fse prepare --check`, which compares instead of
//! replacing: CI's way to catch a query changed without refreshing the
//! cache.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::SystemTime;

use color_eyre::eyre::{Result, WrapErr, bail};

use crate::config::{self, OrmConfig};

/// One cache to capture: the app's own (`package: None`) or a local
/// module's.
struct Cache {
    dir: PathBuf,
    package: Option<String>,
    touch: Vec<PathBuf>,
}

fn caches(root: &Path, cfg: &OrmConfig) -> Result<Vec<Cache>> {
    // Local modules compile as part of the app, so their queries land in
    // the app's cache too — where sqlx looks for a workspace member's.
    let local_modules: Vec<_> = crate::modules::discover(root, cfg)?
        .into_iter()
        .filter(|m| m.local)
        .collect();
    let mut touch: Vec<PathBuf> = vec![root.join("src"), root.join("tests")];
    touch.extend(local_modules.iter().map(|m| m.dir.join("src")));
    let mut caches = vec![Cache {
        dir: root.join(".sqlx"),
        package: None,
        touch,
    }];
    // A module also keeps its own: compiled as a git or crates.io dependency
    // of another app, sqlx only looks inside the module.
    caches.extend(local_modules.iter().map(|module| Cache {
        dir: module.dir.join(".sqlx"),
        package: Some(module.name.clone()),
        touch: vec![module.dir.join("src"), module.dir.join("tests")],
    }));
    Ok(caches)
}

pub fn run(root: &Path, cfg: &OrmConfig, database_url: Option<&str>) -> Result<()> {
    let url = config::resolve_database_url(root, cfg, database_url)?;
    let caches = caches(root, cfg)?;

    println!("refreshing query cache ...");
    // Every capture first, then every replacement: a failing module build
    // leaves all caches as they were, not just its own.
    let mut captured = Vec::new();
    for cache in &caches {
        captured.push(capture(root, &url, cache)?);
    }
    let mut counts = Vec::new();
    for (cache, fresh) in caches.iter().zip(&captured) {
        counts.push(replace_query_files(fresh.path(), &cache.dir)?);
    }

    let count = counts[0];
    if count == 0 {
        println!(
            "warning: no queries found — nothing written to .sqlx (no find!/insert!/update!/query! call sites?)"
        );
    } else {
        let plural = if count == 1 { "query" } else { "queries" };
        println!(
            "wrote {count} {plural} to .sqlx — commit this directory so Docker builds work without a live database."
        );
    }

    for (module, &count) in caches.iter().zip(&counts).skip(1) {
        if count > 0 {
            println!(
                "module {}: {count} queries in {}",
                module.package.as_deref().unwrap_or_default(),
                module.dir.display()
            );
        }
    }
    Ok(())
}

/// `fse prepare --check`: captures every cache like [`run`], but only
/// compares — nothing under `.sqlx/` is written.
///
/// # Errors
///
/// When a cache is missing a query the code now has, or keeps one it no
/// longer has (or one with outdated metadata) — run `fse prepare`.
pub fn check(root: &Path, cfg: &OrmConfig, database_url: Option<&str>) -> Result<()> {
    let url = config::resolve_database_url(root, cfg, database_url)?;
    let mut stale = Vec::new();
    for cache in caches(root, cfg)? {
        let fresh = capture(root, &url, &cache)?;
        let diff = compare(&cache.dir, fresh.path())?;
        if !diff.is_clean() {
            stale.push(format!("{}: {diff}", cache.dir.display()));
        }
    }
    if !stale.is_empty() {
        bail!(
            "the query cache is out of date — run `fse prepare` and commit .sqlx:\n  {}",
            stale.join("\n  ")
        );
    }
    println!("query cache is up to date.");
    Ok(())
}

/// Replaces the query files in `cache_dir` with the freshly captured ones
/// in `fresh`. Returns how many there are now.
fn replace_query_files(fresh: &Path, cache_dir: &Path) -> Result<usize> {
    fs::create_dir_all(cache_dir)
        .wrap_err_with(|| format!("cannot create {}", cache_dir.display()))?;
    // New files in first, stale ones out after: interrupted halfway, the
    // cache holds a superset (harmless), never a gap.
    let captured = query_files(fresh)?;
    let mut names = Vec::new();
    for file in &captured {
        let name = file.file_name().expect("query file has a name");
        let target = cache_dir.join(name);
        fs::copy(file, &target).wrap_err_with(|| format!("cannot write {}", target.display()))?;
        names.push(name.to_owned());
    }
    // Only our own query-*.json files are ever removed, never anything else
    // a user may have placed in .sqlx.
    for old in query_files(cache_dir)? {
        if !names.iter().any(|n| Some(n.as_os_str()) == old.file_name()) {
            fs::remove_file(&old).wrap_err_with(|| format!("cannot remove {}", old.display()))?;
        }
    }
    Ok(captured.len())
}

/// One `cargo check` (of the whole app, or of `cache.package`) that writes
/// every query it compiles into a new temporary directory, returned on
/// success. The real cache is never touched here.
fn capture(root: &Path, url: &str, cache: &Cache) -> Result<TempDir> {
    for dir in &cache.touch {
        touch_rs_files(dir)?;
    }
    let out = TempDir::new()?;

    let mut command = Command::new("cargo");
    command.arg("check").arg("--tests");
    if let Some(package) = &cache.package {
        command.args(["-p", package]);
    }
    let status = command
        .current_dir(root)
        .env("DATABASE_URL", url)
        .env("SQLX_OFFLINE", "false")
        .env("SQLX_OFFLINE_DIR", out.path())
        .status()
        .wrap_err("failed to run `cargo check`")?;
    if !status.success() {
        bail!(
            "`cargo check` failed while capturing the query cache — fix the build error and \
             rerun (the existing .sqlx was left as it was)"
        );
    }
    Ok(out)
}

/// How a committed cache differs from a fresh capture.
#[derive(Debug, Default)]
struct CacheDiff {
    missing: usize,
    outdated: usize,
    extra: usize,
}

impl CacheDiff {
    fn is_clean(&self) -> bool {
        self.missing == 0 && self.outdated == 0 && self.extra == 0
    }
}

impl std::fmt::Display for CacheDiff {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} missing, {} outdated, {} no longer used",
            self.missing, self.outdated, self.extra
        )
    }
}

fn compare(committed: &Path, fresh: &Path) -> Result<CacheDiff> {
    let mut diff = CacheDiff::default();
    let fresh_files = query_files(fresh)?;
    for file in &fresh_files {
        let name = file.file_name().expect("query file has a name");
        let new = fs::read(file).wrap_err_with(|| file.display().to_string())?;
        match fs::read(committed.join(name)) {
            Ok(old) if old == new => {}
            Ok(_) => diff.outdated += 1,
            Err(_) => diff.missing += 1,
        }
    }
    for old in query_files(committed)? {
        if !fresh_files.iter().any(|f| f.file_name() == old.file_name()) {
            diff.extra += 1;
        }
    }
    Ok(diff)
}

/// A uniquely named directory under the system temp dir, removed (with
/// everything in it) when dropped — on success and on every error path.
struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Result<Self> {
        let nanos = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default();
        let dir = std::env::temp_dir().join(format!("fse-prepare-{}-{nanos}", std::process::id()));
        fs::create_dir_all(&dir).wrap_err_with(|| format!("cannot create {}", dir.display()))?;
        // sqlx writes the cache only into a directory given as an absolute
        // path that exists.
        let dir = dir
            .canonicalize()
            .wrap_err_with(|| format!("cannot resolve {}", dir.display()))?;
        Ok(Self(dir))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn query_files(dir: &Path) -> Result<Vec<PathBuf>> {
    if !dir.exists() {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    for entry in fs::read_dir(dir).wrap_err_with(|| dir.display().to_string())? {
        let path = entry.wrap_err_with(|| dir.display().to_string())?.path();
        let is_query_file = path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.starts_with("query-") && n.ends_with(".json"));
        if is_query_file {
            out.push(path);
        }
    }
    Ok(out)
}

/// Bumps the mtime of every `.rs` file under `dir` so `cargo check` treats
/// them as changed and re-expands their macros, including `query!`-family
/// calls whose SQL text hasn't changed — cargo's fingerprint has no way to
/// know `SQLX_OFFLINE_DIR` changed, and would otherwise skip them via
/// incremental compilation, silently never running the capture side effect.
fn touch_rs_files(dir: &Path) -> Result<()> {
    if !dir.exists() {
        return Ok(());
    }
    let now = SystemTime::now();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(current) = stack.pop() {
        for entry in fs::read_dir(&current).wrap_err_with(|| current.display().to_string())? {
            let path = entry
                .wrap_err_with(|| current.display().to_string())?
                .path();
            if path.is_dir() {
                stack.push(path);
            } else if path.extension().is_some_and(|e| e == "rs") {
                let file = fs::OpenOptions::new()
                    .write(true)
                    .open(&path)
                    .wrap_err_with(|| format!("cannot open {}", path.display()))?;
                file.set_modified(now)
                    .wrap_err_with(|| format!("cannot touch {}", path.display()))?;
            }
        }
    }
    Ok(())
}
