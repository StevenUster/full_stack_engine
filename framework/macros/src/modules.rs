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

    // A proc macro's own file reads aren't tracked by cargo; `include_bytes!`
    // is — so enabling a module recompiles the app.
    let track = raw.is_some().then(|| {
        let path = toml_path.to_string_lossy().into_owned();
        quote! { const _: &[u8] = include_bytes!(#path); }
    });
    let defs = enabled.iter().map(|module| {
        let krate = format_ident!("{}", module.package.replace('-', "_"));
        let name = &module.package;
        let config = &module.config;
        quote! { ::#krate::module().app_config(#name, #config) }
    });
    Ok(quote! {
        {
            #track
            ::std::vec![#(#defs),*]
        }
    })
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
