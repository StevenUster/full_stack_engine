//! The `fse` binary: scaffold an app (`fse new`), turn model changes into
//! migrations (`fse migrate`), and list the app's routes (`fse routes`).

use color_eyre::eyre::{Result, WrapErr};
use fse_cli::config;
use fse_cli::migrate::{self, MigrateOpts};
use fse_cli::modules;
use fse_cli::new::{self, NewOpts};
use fse_cli::prepare;

const HELP: &str = "\
fse — the full_stack_engine tool

USAGE:
    fse new <name> [--framework-path <repo>]
    fse migrate [--dry-run] [--yes] [--no-prepare]
    fse prepare [--check]
    fse routes
    fse sync
    fse module add <crate[@version] | git-url | folder> [--tag|--branch|--rev <ref>] [--package <crate>]
    fse module new <name>
    fse module remove <name>
    fse module list

`fse new <name>` creates a ready-to-run app in ./<name> (a .env with a
fresh secret included): then `cd <name> && fse migrate && cargo test`.
--framework-path depends on a local framework checkout instead of the
released crates.

`fse routes` prints every generated route with its required permission,
from the app's own binary (`cargo run -- --routes`), so it always matches
the framework version the app uses.

`fse migrate` is the one command for everything: it diffs the
#[model]/#[derive(Table)] structs in src/models against the committed snapshot
(.fse/schema.json), writes a plain sqlx migration, applies everything
pending to the database from DATABASE_URL (env or .env), then refreshes
the offline query cache (.sqlx/) — pass --no-prepare to skip that last
step. `fse prepare` runs just that last step on its own, e.g. after
editing a query without changing the schema. Both cover query!-family
call sites under src/ and tests/, including #[cfg(test)] code, and leave
.sqlx/ untouched when the build fails. `fse prepare --check` writes
nothing and fails when .sqlx/ is out of date — for CI (it needs a
migrated database at DATABASE_URL, like `fse prepare`).

A migration that fails to apply is undone when `fse migrate` generated it
in the same run (file removed, snapshot restored): fix the data or the
struct and rerun. One that needs a manual edit is written but not applied;
it fails on every database until its fse_todo(...) placeholders are
replaced.

Modules are crates that add models, routes, pages and more to the app.
`fse module add` installs one from crates.io, a (private) git repository
or a local folder such as modules/crm: it adds the cargo dependency and
enables it under [modules] in fse.toml, which `full_stack_engine::modules!()`
reads at compile time. Their shipped schema snapshots merge into
`fse migrate`; `fse sync` (run by add/remove) indexes their theme/ and
locales/ in .fse/modules/ for the theme build — commit that folder. `fse module remove` disables one and
keeps its tables and data.

OPTIONS:
    --dry-run     print the pending schema change, write nothing
    --yes, -y     skip confirmation prompts
    --no-prepare  skip refreshing the query cache after applying
    --check       (prepare) only verify .sqlx/ is up to date, write nothing

Configuration (all optional) lives in fse.toml under [orm]:
tables_dir, migrations_dir, snapshot_path, database_url_env and
[orm.required_columns] for framework-required table contracts.
";

/// `cargo run -q -- <flag>` in the app: a flag the framework handles itself
/// before booting (`--routes`).
fn run_app(root: &std::path::Path, flag: &str) -> Result<()> {
    let status = std::process::Command::new("cargo")
        .args(["run", "--quiet", "--", flag])
        .current_dir(root)
        .status()
        .wrap_err("cannot run cargo")?;
    if !status.success() {
        std::process::exit(status.code().unwrap_or(1));
    }
    Ok(())
}

/// The value after `--name` in `args`.
fn option<'a>(args: &'a [String], name: &str) -> Option<&'a String> {
    args.iter()
        .position(|a| a == name)
        .and_then(|i| args.get(i + 1))
}

/// `fse module add|remove|list`.
fn module_command(root: &std::path::Path, args: &[String]) -> Result<()> {
    let usage = || -> ! {
        eprintln!(
            "usage: fse module add <crate[@version] | git-url | folder> \
             [--tag|--branch|--rev <ref>] [--package <crate>]\n       \
             fse module new <name>\n       fse module remove <name>\n       fse module list"
        );
        std::process::exit(2);
    };
    let target = args.get(1).filter(|a| !a.starts_with('-'));
    match args.first().map(String::as_str) {
        Some("add") => {
            let Some(target) = target else { usage() };
            let reference = ["tag", "branch", "rev"].into_iter().find_map(|kind| {
                option(args, &format!("--{kind}")).map(|v| (kind.to_string(), v.clone()))
            });
            let source = modules::Source::parse(root, target, reference);
            let added = modules::add(root, &source, option(args, "--package").map(String::as_str))?;
            println!("enabled module `{}` ({})", added.name, added.dir.display());
            let cfg = config::load(root)?;
            modules::sync(root, &cfg)?;
            println!("\nTables it brings:");
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .wrap_err("cannot start the tokio runtime")?;
            runtime.block_on(migrate::run(
                root,
                &MigrateOpts {
                    dry_run: true,
                    ..MigrateOpts::default()
                },
            ))?;
            println!("\nNext: `fse migrate` to create them, then `cargo run`.");
        }
        Some("new") => {
            let Some(name) = target else { usage() };
            let added = modules::scaffold(root, name)?;
            modules::sync(root, &config::load(root)?)?;
            println!(
                "created and enabled module `{}` in {}\n\nNext: add #[model] structs to its \
                 src/models/, then `fse migrate`.",
                added.name,
                added.dir.display()
            );
        }
        Some("remove") => {
            let Some(name) = target else { usage() };
            let cfg = config::load(root)?;
            let removed = modules::remove(root, &cfg, name)?;
            println!("removed module `{name}`");
            if !removed.kept_tables.is_empty() {
                println!(
                    "its tables stay in the database with their data: {}",
                    removed.kept_tables.join(", ")
                );
            }
            if let Some(folder) = removed.folder {
                println!("its folder stays: {}", folder.display());
            }
            modules::sync(root, &config::load(root)?)?;
        }
        Some("list") => modules::list(root, &config::load(root)?)?,
        _ => usage(),
    }
    Ok(())
}

fn main() -> Result<()> {
    color_eyre::install()?;

    let args: Vec<String> = std::env::args().skip(1).collect();
    let flag = |name: &str| args.iter().any(|a| a == name);
    let root = std::env::current_dir().wrap_err("cannot read the current directory")?;

    match args.first().map(String::as_str) {
        Some("migrate") => {
            let opts = MigrateOpts {
                dry_run: flag("--dry-run"),
                assume_yes: flag("--yes") || flag("-y"),
                no_prepare: flag("--no-prepare"),
                database_url: None,
            };
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .wrap_err("cannot start the tokio runtime")?;
            runtime.block_on(migrate::run(&root, &opts))?;
        }
        Some("prepare") => {
            let cfg = config::load(&root)?;
            if flag("--check") {
                prepare::check(&root, &cfg, None)?;
            } else {
                prepare::run(&root, &cfg, None)?;
            }
        }
        Some("new") => {
            let Some(name) = args.get(1).filter(|a| !a.starts_with('-')) else {
                eprintln!("usage: fse new <name> [--framework-path <repo>]");
                std::process::exit(2);
            };
            let framework_path = args
                .iter()
                .position(|a| a == "--framework-path")
                .and_then(|i| args.get(i + 1))
                .map(std::path::PathBuf::from);
            let dir = new::run(
                &root,
                &NewOpts {
                    name: name.clone(),
                    framework_path,
                },
            )?;
            println!(
                "Created {}\n\nNext:\n    cd {name}\n    fse migrate      # create the database + .sqlx cache\n    \
                 cargo test       # the example model's tests\n    cargo run        # http://localhost:8080\n\n\
                 Agents: start with AGENTS.md.",
                dir.display()
            );
        }
        Some("routes") => run_app(&root, "--routes")?,
        Some("sync") => {
            let cfg = config::load(&root)?;
            modules::sync(&root, &cfg)?;
            println!(
                "synced {} module(s) into .fse/modules — commit it, the theme build reads it.",
                cfg.modules.len()
            );
        }
        Some("module") => module_command(&root, &args[1..])?,
        None | Some("help") | Some("--help") | Some("-h") => print!("{HELP}"),
        Some(other) => {
            eprintln!("unknown command `{other}`\n\n{HELP}");
            std::process::exit(2);
        }
    }
    Ok(())
}
