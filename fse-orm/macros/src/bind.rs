//! Typed bind values for `insert!`, `update!` and the filters.
//!
//! sqlx cannot type-check a SQLite parameter (the driver reports only how
//! many there are), so a value is never handed to `sqlx::query!` as
//! written: it is converted into the struct field's own Rust type through
//! `fse_orm::IntoColumn` first, and a value of the wrong type is a compile
//! error. The field type is inferred from an accessor closure
//! (`|r: &Product| &r.price`), never spelled — the call site may not have
//! imported it (same no-caller-imports rule as `codegen::override_type`).
//!
//! A literal `None` (and the `x` of a literal `Some(x)`) is handled here
//! rather than by the trait: `Option<String>` accepts `Option<&str>` as well
//! as `Option<String>`, so a bare `None` on its own would be ambiguous.

use fse_schema::ColumnDef;
use proc_macro2::TokenStream;
use quote::{format_ident, quote, quote_spanned};
use syn::spanned::Spanned;

enum OptShape<'a> {
    None,
    Some(&'a syn::Expr),
    Other,
}

/// `None` / `Some(x)` written literally (also as `Option::None`,
/// `::core::option::Option::Some(x)`, ...), seen through the invisible
/// groups a `macro_rules!` caller wraps `$e:expr` in.
fn opt_shape(expr: &syn::Expr) -> OptShape<'_> {
    match expr {
        syn::Expr::Group(g) => opt_shape(&g.expr),
        syn::Expr::Paren(p) => opt_shape(&p.expr),
        syn::Expr::Path(p) if p.qself.is_none() && is_variant(&p.path, "None") => OptShape::None,
        syn::Expr::Call(call) if call.args.len() == 1 => match &*call.func {
            syn::Expr::Path(p) if p.qself.is_none() && is_variant(&p.path, "Some") => {
                OptShape::Some(&call.args[0])
            }
            _ => OptShape::Other,
        },
        _ => OptShape::Other,
    }
}

/// `path` is the `Option` variant `name`: `None`, `Option::None`,
/// `std::option::Option::None`, ... — without turbofish (`None::<T>`
/// already names its type).
fn is_variant(path: &syn::Path, name: &str) -> bool {
    let Some(last) = path.segments.last() else {
        return false;
    };
    if last.ident != name || !last.arguments.is_none() {
        return false;
    }
    let prefix: Vec<String> = path
        .segments
        .iter()
        .take(path.segments.len() - 1)
        .map(|s| s.ident.to_string())
        .collect();
    let prefix: Vec<&str> = prefix.iter().map(String::as_str).collect();
    matches!(
        prefix.as_slice(),
        [] | ["Option"] | ["option", "Option"] | ["std" | "core", "option", "Option"]
    )
}

/// `|__r: &Table| &__r.column` — only its type is used.
fn accessor(table_ident: &syn::Ident, column: &ColumnDef) -> TokenStream {
    let field = format_ident!("{}", column.name);
    quote! { |__r: &#table_ident| &__r.#field }
}

/// An `insert!`/`update!` value as the field's type (`Option<T>` for a
/// nullable column).
pub fn assigned(table_ident: &syn::Ident, column: &ColumnDef, value: &syn::Expr) -> TokenStream {
    let field = accessor(table_ident, column);
    let private = quote!(::fse_orm::__private);
    let span = value.span();
    if column.nullable {
        match opt_shape(value) {
            OptShape::None => quote_spanned!(span=> #private::column_none(#field)),
            OptShape::Some(inner) => quote_spanned!(span=>
                ::core::option::Option::Some(#private::column_inner_value(#field, #inner))
            ),
            OptShape::Other => quote_spanned!(span=> #private::column_value(#field, #value)),
        }
    } else {
        quote_spanned!(span=> #private::column_value(#field, #value))
    }
}

/// A comparison operand (`col == v`, `<`, ...): the column's value type,
/// with `Option` stripped for a nullable column (`col = NULL` never
/// matches; `is_null()` is the way to ask for NULL). The result is a
/// bindable local value: a `DbEnum`/`#[orm(text)]` value is bound as its
/// stored text, the same `as_str()` that `insert!`/`update!` store.
pub fn compared(table_ident: &syn::Ident, column: &ColumnDef, value: &syn::Expr) -> TokenStream {
    let field = accessor(table_ident, column);
    let private = quote!(::fse_orm::__private);
    let span = value.span();
    let typed = if column.nullable {
        quote_spanned!(span=> #private::column_inner_value(#field, #value))
    } else {
        quote_spanned!(span=> #private::column_value(#field, #value))
    };
    if column.is_enum {
        quote! { ::std::borrow::ToOwned::to_owned((#typed).as_str()) }
    } else {
        typed
    }
}

/// An `_opt` operand (`col.eq_opt(v)`): `Option` of the column's value
/// type — `None` means "no filter".
pub fn compared_opt(
    table_ident: &syn::Ident,
    column: &ColumnDef,
    value: &syn::Expr,
) -> TokenStream {
    let field = accessor(table_ident, column);
    let private = quote!(::fse_orm::__private);
    let span = value.span();
    let typed = match (opt_shape(value), column.nullable) {
        (OptShape::None, true) => quote_spanned!(span=> #private::column_none(#field)),
        (OptShape::None, false) => quote_spanned!(span=> #private::column_opt_none(#field)),
        (OptShape::Some(inner), true) => quote_spanned!(span=>
            ::core::option::Option::Some(#private::column_inner_value(#field, #inner))
        ),
        (OptShape::Some(inner), false) => quote_spanned!(span=>
            ::core::option::Option::Some(#private::column_value(#field, #inner))
        ),
        (OptShape::Other, true) => quote_spanned!(span=> #private::column_value(#field, #value)),
        (OptShape::Other, false) => {
            quote_spanned!(span=> #private::column_opt_value(#field, #value))
        }
    };
    if column.is_enum {
        quote! {
            (#typed).map(|__v| ::std::borrow::ToOwned::to_owned(__v.as_str()))
        }
    } else {
        typed
    }
}
