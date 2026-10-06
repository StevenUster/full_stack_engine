//! Expansion of `modules!()`: the app's enabled modules from `fse.toml`, as
//! `ModuleDef`s in priority order.
//!
//! ```toml
//! [modules]
//! enabled = ["crm", "ecommerce"]   # cargo package names; `fse module add` writes this
//!
//! [modules.ecommerce]              # handed to that module as its config
//! currency = "EUR"
//! ```
//!
//! expands to `vec![::crm::module().app_config(..), ::ecommerce::module().app_config(..)]`.
//! Every name must be a direct dependency of the app — which is what
//! `fse module add` guarantees.

use std::path::PathBuf;

use proc_macro2::{Span, TokenStream};
use quote::{format_ident, quote};

/// One enabled module: its package name and its `[modules.<name>]` table,
/// re-serialized as TOML (empty when it has none).
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Enabled {
    pub package: String,
    pub config: String,
}

pub(crate) fn expand(input: TokenStream) -> syn::Result<TokenStream> {
    if !input.is_empty() {
        return Err(syn::Error::new_spanned(
            input,
            "modules!() takes no arguments — enable modules with `fse module add`",
        ));
    }
    let manifest = PathBuf::from(
        std::env::var("CARGO_MANIFEST_DIR")
            .map_err(|_| error("CARGO_MANIFEST_DIR is not set — modules!() runs under cargo"))?,
    );
    let toml_path = manifest.join("fse.toml");
    let raw = match std::fs::read_to_string(&toml_path) {
        Ok(raw) => Some(raw),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
        Err(err) => return Err(error(&format!("reading {}: {err}", toml_path.display()))),
    };
    let enabled = match &raw {
        Some(raw) => parse_config(raw).map_err(|msg| error(&format!("fse.toml: {msg}")))?,
        None => Vec::new(),
    };

    let (synced, with_theme) = check_synced(&manifest, &enabled).map_err(|msg| error(&msg))?;

    // A proc macro's own file reads aren't tracked by cargo; `include_bytes!`
    // is — so enabling a module (or syncing) recompiles the app.
    let track = raw
        .is_some()
        .then_some(toml_path)
        .into_iter()
        .chain(synced)
        .map(|path| {
            let path = path.to_string_lossy().into_owned();
            quote! { const _: &[u8] = include_bytes!(#path); }
        });
    let defs = enabled.iter().map(|module| {
        let krate = format_ident!("{}", module.package.replace('-', "_"));
        let name = &module.package;
        let config = &module.config;
        let theme = with_theme
            .contains(&module.package)
            .then(|| quote! { .has_theme() });
        quote! { ::#krate::module().app_config(#name, #config) #theme }
    });
    Ok(quote! {
        {
            #(#track)*
            ::std::vec![#(#defs),*]
        }
    })
}

/// The theme build reads `.fse/modules/modules.json` (written by
/// `fse sync`, which `fse module add/remove` run); a stale one would build
/// the theme without a module's pages, or with an old version's. Checked
/// against `[modules] enabled` and, for versions, the app's `Cargo.lock`.
/// Returns the files read, for tracking, and the modules with theme
/// sources.
fn check_synced(
    manifest: &std::path::Path,
    enabled: &[Enabled],
) -> Result<(Vec<PathBuf>, Vec<String>), String> {
    if enabled.is_empty() {
        return Ok((Vec::new(), Vec::new()));
    }
    let index_path = manifest.join(".fse/modules/modules.json");
    let stale = |why: String| format!("{why} — run `fse sync` (and commit .fse/modules)");
    let raw = std::fs::read_to_string(&index_path)
        .map_err(|_| stale(".fse/modules/modules.json is missing".into()))?;
    let index: serde_json::Value = serde_json::from_str(&raw)
        .map_err(|e| stale(format!(".fse/modules/modules.json is invalid: {e}")))?;
    let synced: Vec<(&str, &str)> = index["modules"]
        .as_array()
        .map(|list| {
            list.iter()
                .map(|m| {
                    (
                        m["name"].as_str().unwrap_or(""),
                        m["version"].as_str().unwrap_or(""),
                    )
                })
                .collect()
        })
        .unwrap_or_default();
    let with_theme: Vec<String> = index["modules"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|m| m["theme"].is_string())
        .filter_map(|m| m["name"].as_str().map(str::to_string))
        .collect();
    let names: Vec<&str> = synced.iter().map(|(name, _)| *name).collect();
    let wanted: Vec<&str> = enabled.iter().map(|m| m.package.as_str()).collect();
    if names != wanted {
        return Err(stale(format!(
            ".fse/modules lists [{}], fse.toml enables [{}]",
            names.join(", "),
            wanted.join(", ")
        )));
    }

    let mut read = vec![index_path];
    let lock_path = manifest.join("Cargo.lock");
    if let Ok(lock) = std::fs::read_to_string(&lock_path)
        && let Ok(lock) = lock.parse::<toml::Table>()
    {
        let packages = lock
            .get("package")
            .and_then(toml::Value::as_array)
            .cloned()
            .unwrap_or_default();
        for (name, version) in &synced {
            let locked: Vec<&str> = packages
                .iter()
                .filter(|p| p.get("name").and_then(toml::Value::as_str) == Some(name))
                .filter_map(|p| p.get("version").and_then(toml::Value::as_str))
                .collect();
            if let [locked] = locked.as_slice()
                && locked != version
            {
                return Err(stale(format!(
                    "module `{name}` is {locked} in Cargo.lock, but .fse/modules has {version}"
                )));
            }
        }
        read.push(lock_path);
    }
    Ok((read, with_theme))
}

fn error(msg: &str) -> syn::Error {
    syn::Error::new(Span::call_site(), msg)
}

/// Reads `[modules]`: `enabled` (a list of package names) and one table per
/// enabled module. A table for a module that isn't enabled is an error — it
/// would silently configure nothing.
pub(crate) fn parse_config(raw: &str) -> Result<Vec<Enabled>, String> {
    let value: toml::Table = raw.parse().map_err(|e| format!("not valid TOML: {e}"))?;
    let Some(section) = value.get("modules") else {
        return Ok(Vec::new());
    };
    let table = section
        .as_table()
        .ok_or("[modules] must be a table".to_string())?;
    let names: Vec<String> = match table.get("enabled") {
        None => Vec::new(),
        Some(list) => list
            .as_array()
            .and_then(|l| {
                l.iter()
                    .map(|v| v.as_str().map(str::to_string))
                    .collect::<Option<Vec<_>>>()
            })
            .ok_or("modules.enabled must be a list of crate names")?,
    };
    for (key, value) in table {
        if key == "enabled" {
            continue;
        }
        if !value.is_table() {
            return Err(format!(
                "unknown key modules.{key} — [modules] holds `enabled` and one \
                 [modules.<name>] table per enabled module"
            ));
        }
        if !names.contains(key) {
            return Err(format!(
                "[modules.{key}] configures a module that isn't enabled (modules.enabled)"
            ));
        }
    }
    let mut seen = Vec::new();
    names
        .into_iter()
        .map(|package| {
            if seen.contains(&package) {
                return Err(format!("modules.enabled lists `{package}` twice"));
            }
            if package.is_empty()
                || !package
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
            {
                return Err(format!("`{package}` in modules.enabled is no crate name"));
            }
            seen.push(package.clone());
            let config = table
                .get(&package)
                .and_then(toml::Value::as_table)
                .map(|t| toml::to_string(t).expect("a parsed table serializes"))
                .unwrap_or_default();
            Ok(Enabled { package, config })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enabled_modules_keep_their_order_and_config() {
        assert_eq!(parse_config("[orm]\n").unwrap(), []);
        let enabled = parse_config(
            "[modules]\nenabled = [\"crm\", \"fse-shop\"]\n\n[modules.fse-shop]\ncurrency = \"EUR\"\n",
        )
        .unwrap();
        assert_eq!(enabled[0].package, "crm");
        assert_eq!(enabled[0].config, "");
        assert_eq!(enabled[1].package, "fse-shop");
        assert_eq!(enabled[1].config.trim(), "currency = \"EUR\"");
    }

    #[test]
    fn the_module_index_must_match_fse_toml_and_cargo_lock() {
        let root = std::env::temp_dir().join(format!("fse-modules-index-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join(".fse/modules")).unwrap();
        let enabled = parse_config("[modules]\nenabled = [\"crm\"]\n").unwrap();
        assert!(check_synced(&root, &[]).unwrap().0.is_empty());

        let err = check_synced(&root, &enabled).unwrap_err();
        assert!(err.contains("missing") && err.contains("fse sync"), "{err}");

        let index = |name: &str, version: &str| {
            std::fs::write(
                root.join(".fse/modules/modules.json"),
                format!(r#"{{"version":1,"modules":[{{"name":"{name}","version":"{version}"}}]}}"#),
            )
            .unwrap();
        };
        index("shop", "1.0.0");
        assert!(
            check_synced(&root, &enabled)
                .unwrap_err()
                .contains("[shop]")
        );

        index("crm", "1.0.0");
        std::fs::write(
            root.join("Cargo.lock"),
            "version = 4\n\n[[package]]\nname = \"crm\"\nversion = \"1.1.0\"\n",
        )
        .unwrap();
        let err = check_synced(&root, &enabled).unwrap_err();
        assert!(err.contains("1.1.0 in Cargo.lock"), "{err}");

        index("crm", "1.1.0");
        let (read, with_theme) = check_synced(&root, &enabled).unwrap();
        assert_eq!(read.len(), 2);
        assert!(with_theme.is_empty());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn mistakes_are_errors() {
        assert!(
            parse_config("[modules]\nenabled = [\"crm\"]\n[modules.shop]\nx = 1\n")
                .unwrap_err()
                .contains("isn't enabled")
        );
        assert!(parse_config("[modules]\nenabled = \"crm\"\n").is_err());
        assert!(parse_config("[modules]\nenable = [\"crm\"]\n").is_err());
        assert!(
            parse_config("[modules]\nenabled = [\"crm\", \"crm\"]\n")
                .unwrap_err()
                .contains("twice")
        );
        assert!(parse_config("[modules]\nenabled = [\"../crm\"]\n").is_err());
    }
}
