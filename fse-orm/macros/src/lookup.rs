//! Table lookup for the query macros. `find!(Product, ...)` needs Product's
//! columns, but a function-like macro only sees tokens — so it parses the
//! tables folder itself, with the same fse-schema parser the derive and the
//! CLI use. Same-crate file reads are safe: editing a table file recompiles
//! the whole crate, so every macro re-expands.
//!
//! Tables of other crates — an app's modules, a module's dependencies, the
//! app's `users` as a module sees it — come from `.fse/external.json`,
//! which the app's `fse migrate` writes (see `fse_schema::external`). The
//! crate's own folder always wins; its foreign keys may name external
//! structs. `derive(Table)` embeds the file with `include_bytes!` (see
//! [`tracking`]) so rewriting it recompiles the crate.

use std::path::{Path, PathBuf};

use fse_schema::TableDef;
use fse_schema::external::{EXTERNAL_PATH, ExternalTable};
use proc_macro2::{Span, TokenStream};
use quote::{format_ident, quote};

pub fn load_table(struct_name: &str, span: Span) -> syn::Result<TableDef> {
    Ok(find(struct_name, span)?.0)
}

/// The fully-qualified path to a table struct (`crate::tables::event::Event`
/// for the crate's own, `::contacts::models::contact::Contact` for another
/// crate's), derived from `orm.tables_dir` under the convention this whole
/// macro system already assumes: one struct per file, file stem =
/// `snake_case(struct name)`, directory tree mirrors the module tree below
/// `src/`. Needed for a relation's target type: `include: [event]` never
/// spells `Event` at the call site, so the generated code cannot rely on
/// the caller having imported it — every other codegen path in this crate
/// has the same no-caller-imports invariant (see `codegen::override_type`).
pub fn table_path(struct_name: &str, span: Span) -> syn::Result<TokenStream> {
    find(struct_name, span)?
        .1
        .map_err(|msg| syn::Error::new(span, msg))
}

/// `const _: &[u8] = include_bytes!(".../.fse/external.json");` when the
/// crate has one: the file is read by the macros, which cargo doesn't
/// track — the embed makes it a tracked input of the crate.
pub fn tracking() -> TokenStream {
    let Ok(manifest) = manifest_dir(Span::call_site()) else {
        return TokenStream::new();
    };
    let path = manifest.join(EXTERNAL_PATH);
    if !path.is_file() {
        return TokenStream::new();
    }
    let path = path.to_string_lossy().into_owned();
    quote! { const _: &[u8] = include_bytes!(#path); }
}

fn manifest_dir(span: Span) -> syn::Result<PathBuf> {
    std::env::var("CARGO_MANIFEST_DIR")
        .map(PathBuf::from)
        .map_err(|_| syn::Error::new(span, "CARGO_MANIFEST_DIR is not set"))
}

/// A table by struct name, with its path (or why it has none).
fn find(struct_name: &str, span: Span) -> syn::Result<(TableDef, Result<TokenStream, String>)> {
    let manifest = manifest_dir(span)?;
    let external = read_external(&manifest, span)?;
    let tables_dir_rel = tables_dir_from_config(&manifest);
    let tables_dir = manifest.join(&tables_dir_rel);

    if tables_dir.exists() {
        let sources = read_sources(&tables_dir, span)?;
        let known: Vec<TableDef> = external.iter().map(|e| e.table.clone()).collect();
        let schema = fse_schema::parse::parse_sources_with_external(&sources, &known)
            .map_err(|e| syn::Error::new(span, e.message))?;
        if let Some(table) = schema
            .tables
            .into_iter()
            .find(|t| t.struct_name == struct_name)
        {
            return Ok((table, Ok(local_path(&tables_dir_rel, struct_name))));
        }
    }

    let matches: Vec<&ExternalTable> = external
        .iter()
        .filter(|e| e.table.struct_name == struct_name)
        .collect();
    match matches.as_slice() {
        [one] => {
            let path = match &one.path {
                Some(path) => syn::parse_str::<syn::Path>(path)
                    .map(|p| quote!(#p))
                    .map_err(|e| format!("{EXTERNAL_PATH}: bad path `{path}`: {e}")),
                None => Err(format!(
                    "`{struct_name}` is the app's table — a module can reference it \
                     (`references({struct_name})`), but not name its type"
                )),
            };
            Ok((one.table.clone(), path))
        }
        [] if !tables_dir.exists() => Err(syn::Error::new(
            span,
            format!(
                "tables folder {} does not exist (set orm.tables_dir in fse.toml)",
                tables_dir.display()
            ),
        )),
        [] => Err(syn::Error::new(
            span,
            format!(
                "no #[derive(Table)] struct named `{struct_name}` in {}{}",
                tables_dir.display(),
                if external.is_empty() {
                    String::new()
                } else {
                    " or in a module (.fse/external.json — run `fse migrate` after adding \
                     a module or changing its tables)"
                        .to_string()
                }
            ),
        )),
        several => Err(syn::Error::new(
            span,
            format!(
                "`{struct_name}` is defined by several modules ({}) — rename one of the structs",
                several
                    .iter()
                    .map(|e| e.krate.as_deref().unwrap_or("the app"))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        )),
    }
}

fn read_external(manifest: &Path, span: Span) -> syn::Result<Vec<ExternalTable>> {
    match std::fs::read_to_string(manifest.join(EXTERNAL_PATH)) {
        Ok(raw) => {
            fse_schema::external::from_json(&raw).map_err(|e| syn::Error::new(span, e.message))
        }
        Err(_) => Ok(Vec::new()),
    }
}

fn read_sources(tables_dir: &Path, span: Span) -> syn::Result<Vec<(String, String)>> {
    let mut sources = Vec::new();
    let entries = std::fs::read_dir(tables_dir)
        .map_err(|e| syn::Error::new(span, format!("{}: {e}", tables_dir.display())))?;
    for entry in entries {
        let path = entry
            .map_err(|e| syn::Error::new(span, e.to_string()))?
            .path();
        if path.extension().is_some_and(|e| e == "rs") {
            let code = std::fs::read_to_string(&path)
                .map_err(|e| syn::Error::new(span, format!("{}: {e}", path.display())))?;
            sources.push((
                path.file_name().unwrap().to_string_lossy().into_owned(),
                code,
            ));
        }
    }
    sources.sort();
    Ok(sources)
}

fn local_path(tables_dir: &str, struct_name: &str) -> TokenStream {
    let module = tables_dir.strip_prefix("src/").unwrap_or(tables_dir);
    let module_segments: Vec<syn::Ident> = module
        .split('/')
        .filter(|s| !s.is_empty())
        .map(|s| format_ident!("{s}"))
        .collect();
    let file_stem = format_ident!("{}", fse_schema::parse::to_snake_case(struct_name));
    let struct_ident = format_ident!("{struct_name}");
    quote! { crate::#(#module_segments::)* #file_stem::#struct_ident }
}

/// `orm.tables_dir` from fse.toml, defaulting to the starter layout.
fn tables_dir_from_config(manifest: &std::path::Path) -> String {
    let default = "src/tables".to_string();
    let Ok(raw) = std::fs::read_to_string(manifest.join("fse.toml")) else {
        return default;
    };
    let Ok(value) = raw.parse::<toml::Value>() else {
        return default;
    };
    value
        .get("orm")
        .and_then(|orm| orm.get("tables_dir"))
        .and_then(|v| v.as_str())
        .map(str::to_string)
        .unwrap_or(default)
}
